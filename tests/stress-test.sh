#!/usr/bin/env bash
# Boot an image whose one service races threads, mappings, pipes, forks and
# signals on four CPUs, and check that every phase got its one right answer.
#
#   stress-test.sh <image directory> [linked-in]
#
# With "linked-in" the program must be part of the kernel image.
set -euo pipefail

image=$1
qemu=${QEMU:-qemu-system-x86_64}
timeout=${TIMEOUT:-900}
cpus=4

if [ "${2:-}" = linked-in ]; then
  grep -q ' nxm_prog_[a-z0-9]*_stress$' "$image/System.map" \
    || { echo "FAIL: stress is not in the kernel image" >&2; exit 1; }
fi

work=$(mktemp -d)
console=$work/console.log

"$qemu" \
  -machine pc,accel=tcg -cpu max -m 1024 -smp "$cpus,sockets=$cpus" \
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
until grep -q '^stress: done' "$console" 2>/dev/null; do
  kill -0 "$qemu_pid" 2>/dev/null || fail "QEMU exited"
  [ "$(date +%s)" -lt "$deadline" ] || fail "the program did not finish in ${timeout}s"
  sleep 2
done

expected='stress: counters 32000 32000 ok
stress: mappings 38400
stress: pipes 8004000
stress: forks 864
stress: signals 400 ok
stress: ran on more than one cpu
stress: done'
got=$(grep '^stress: ' "$console" | tr -d '\r')
[ "$got" = "$expected" ] || fail "the program printed something else"
grep -q "smp: Brought up 1 node, $cpus CPUs" "$console" || fail "the kernel did not bring up $cpus CPUs"
! grep -qE 'BUG|Oops|panic|traps:|rcu.*stall' "$console" || fail "the kernel reported a fault"
echo "$got"
echo "PASS: threads, mappings, pipes, forks and signals raced on $cpus CPUs and every phase got its answer"
