#!/usr/bin/env bash
# Boot the image whose linked-in program forks and exits under
# Restart=always, and check that every process had data of its own.
#
#   procs-test.sh <image directory>
#
# Each run of the program must start from the initial values (counter=1,
# scratch=0), the child must see its own writes (counter=3, scratch=6), and
# the parent must not see them (counter=2, scratch=2).
set -euo pipefail

image=$1
qemu=${QEMU:-qemu-system-x86_64}
timeout=${TIMEOUT:-300}
runs=${RUNS:-3}

grep -q ' nxm_prog_[a-z0-9]*_procs$' "$image/System.map" \
  || { echo "FAIL: the program's entry point is not in the kernel image" >&2; exit 1; }

work=$(mktemp -d)
console=$work/console.log
: > "$console"

"$qemu" \
  -machine pc,accel=kvm:tcg -cpu max -m 1024 \
  -nodefaults -no-reboot -display none \
  -serial "file:$console" \
  -kernel "$image/bzImage" &
qemu_pid=$!
trap 'kill "$qemu_pid" 2>/dev/null || true' EXIT

fail() {
  echo "FAIL: $1" >&2
  echo "--- guest console ---" >&2
  cat "$console" >&2 || true
  exit 1
}

deadline=$(($(date +%s) + timeout))
until [ "$(grep -c '^procs: parent ' "$console" 2>/dev/null || true)" -ge "$runs" ]; do
  kill -0 "$qemu_pid" 2>/dev/null || fail "QEMU exited"
  [ "$(date +%s)" -lt "$deadline" ] || fail "fewer than $runs runs in ${timeout}s"
  sleep 2
done
kill "$qemu_pid" 2>/dev/null || true
wait "$qemu_pid" 2>/dev/null || true

# The serial console ends lines with CR LF.
tr -d '\r' < "$console" > "$work/console.txt"
console=$work/console.txt

! grep -qE 'BUG|Oops|panic|traps:|WARNING' "$console" || fail "the kernel reported a fault"
[ -z "$(grep '^procs: start ' "$console" | grep -v ' counter=1 scratch=0$')" ] \
  || fail "a run did not start from the initial data"
[ -z "$(grep '^procs: child ' "$console" | grep -v '^procs: child counter=3 scratch=6$')" ] \
  || fail "a child did not see its own writes"
[ -z "$(grep '^procs: parent ' "$console" | grep -v '^procs: parent counter=2 scratch=2 child-exit=7$')" ] \
  || fail "a parent saw its child's writes, or lost its own"
[ "$(grep '^procs: start ' "$console" | sed 's/.*pid=\([0-9]*\).*/\1/' | sort -u | wc -l)" -ge "$runs" ] \
  || fail "the runs were not separate processes"
grep -q 'procs exited (status 0x0), restarting' "$console" || fail "the supervisor did not restart the program"
grep '^procs: ' "$console" | head -6
echo "PASS: $runs runs of a linked-in program, each with its own data across fork and restart"
