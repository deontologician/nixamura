#!/usr/bin/env bash
# Boot the image whose benchmark program is linked into the kernel and check
# that it runs there and makes its system calls as function calls.
#
#   builtin-test.sh <image directory>
#
# The benchmark prints instructions per call (the timestamp counter under
# -icount shift=0 counts executed instructions). Through the `syscall`
# instruction a ring-0 getppid costs about 165; called directly it costs
# about 60. The limit sits between the two.
set -euo pipefail

image=$1
qemu=${QEMU:-qemu-system-x86_64}
timeout=${TIMEOUT:-600}
limit=${LIMIT:-110}

grep -q ' nxm_prog_[a-z0-9]*_bench$' "$image/System.map" \
  || { echo "FAIL: the program's entry point is not in the kernel image" >&2; exit 1; }

work=$(mktemp -d)
console=$work/console.log

# TCG on purpose: the instruction counts mean nothing under KVM.
"$qemu" \
  -machine pc,accel=tcg -cpu max -m 1024 -icount shift=0 \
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
until grep -q '^bench: done' "$console" 2>/dev/null; do
  kill -0 "$qemu_pid" 2>/dev/null || fail "QEMU exited"
  [ "$(date +%s)" -lt "$deadline" ] || fail "the benchmark did not finish in ${timeout}s"
  sleep 2
done

grep '^bench: ' "$console"
getppid=$(sed -n 's/^bench: getppid \([0-9]*\).*/\1/p' "$console")
[ -n "$getppid" ] || fail "no getppid figure"
[ "$getppid" -lt "$limit" ] \
  || fail "getppid took $getppid instructions; a direct call takes fewer than $limit"
! grep -qE 'BUG|Oops|panic|traps:' "$console" || fail "the kernel reported a fault"
echo "PASS: the program runs inside the kernel image; getppid takes $getppid instructions"
