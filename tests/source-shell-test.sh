#!/usr/bin/env bash
# Boot the image whose one service is a shell script and check what the
# stock programs it runs printed. All of them are linked into the kernel.
#
#   source-shell-test.sh <image directory>
set -euo pipefail

image=$1
qemu=${QEMU:-qemu-system-x86_64}
timeout=${TIMEOUT:-600}

for program in bash coreutils; do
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
until grep -q '^shell: done' "$console" 2>/dev/null; do
  kill -0 "$qemu_pid" 2>/dev/null || fail "QEMU exited"
  [ "$(date +%s)" -lt "$deadline" ] || fail "the script did not finish in ${timeout}s"
  sleep 2
done

expected='shell: start
shell: sum 8c4c4baaf6986451
shell: factor 1234567891011: 3 7 13 67 107 630803
shell: sorted 1 2 3 
shell: arithmetic 42 42
shell: done'
got=$(grep '^shell: ' "$console" | tr -d '\r')
[ "$got" = "$expected" ] || fail "the script printed something else"
! grep -qE 'BUG|Oops|panic|traps:' "$console" || fail "the kernel reported a fault"
echo "$got"
echo "PASS: stock bash and coreutils ran inside the kernel image"
