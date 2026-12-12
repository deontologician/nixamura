#!/usr/bin/env bash
# Boot the image whose one service uses thread-local variables from several
# threads and check what it printed. The program is linked into the kernel.
#
#   source-tls-test.sh <image directory>
set -euo pipefail

image=$1
qemu=${QEMU:-qemu-system-x86_64}
timeout=${TIMEOUT:-600}

for program in tls; do
  grep -q " nxm_prog_[a-z0-9]*_$program\$" "$image/System.map" \
    || { echo "FAIL: $program is not in the kernel image" >&2; exit 1; }
done

work=$(mktemp -d)
console=$work/console.log

"$qemu" \
  -machine pc,accel=tcg -cpu max -m 1024 \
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
until grep -q '^tls: done' "$console" 2>/dev/null; do
  kill -0 "$qemu_pid" 2>/dev/null || fail "QEMU exited"
  [ "$(date +%s)" -lt "$deadline" ] || fail "the program did not finish in ${timeout}s"
  sleep 2
done

expected='tls: initial values
tls: created
tls: threads 30
tls: main 100 main 0 fork 0
tls: done'
got=$(grep '^tls: ' "$console" | tr -d '\r')
[ "$got" = "$expected" ] || fail "the program printed something else"
! grep -qE 'BUG|Oops|panic|traps:' "$console" || fail "the kernel reported a fault"
echo "$got"
echo "PASS: thread-local variables work in a program inside the kernel image"
