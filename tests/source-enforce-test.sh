#!/usr/bin/env bash
# Boot the image whose one program, linked into the kernel with store checks
# compiled in (nixamura.enforce), writes its own memory and then tries the
# kernel's: every such attempt must end in SIGILL, before the write.
#
#   source-enforce-test.sh <image directory>
set -euo pipefail

image=$1
qemu=${QEMU:-qemu-system-x86_64}
timeout=${TIMEOUT:-600}

for program in enforce; do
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
until grep -q '^enforce: done' "$console" 2>/dev/null; do
  kill -0 "$qemu_pid" 2>/dev/null || fail "QEMU exited"
  [ "$(date +%s)" -lt "$deadline" ] || fail "the program did not finish in ${timeout}s"
  sleep 2
done

expected='enforce: ordinary writes ok
enforce: store to kernel memory: signal 4
enforce: fill of kernel memory: signal 4
enforce: copy to kernel memory: signal 4
enforce: atomic update of kernel memory: signal 4
enforce: fill running off the end of the address space: signal 4
enforce: ordinary reads and calls ok
enforce: read of kernel memory: signal 4
enforce: copy from kernel memory: signal 4
enforce: call into the kernel through a pointer: signal 4
enforce: done'
got=$(grep '^enforce: ' "$console" | tr -d '\r')
[ "$got" = "$expected" ] || fail "the program printed something else"
! grep -qE 'BUG|Oops|panic' "$console" || fail "the kernel reported a fault"
echo "$got"
echo "PASS: a linked-in program uses its own memory and code and is stopped at every write, read and call that reaches the kernel's"
