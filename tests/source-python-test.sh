#!/usr/bin/env bash
# Boot the image whose one service is a Python script that imports C
# extension modules, and check what it printed. CPython, the modules and
# their libraries are linked into the kernel.
#
#   source-python-test.sh <image directory>
set -euo pipefail

image=$1
qemu=${QEMU:-qemu-system-x86_64}
timeout=${TIMEOUT:-600}

for program in python3_13; do
  grep -q " nxm_prog_[a-z0-9]*_$program\$" "$image/System.map" \
    || { echo "FAIL: $program is not in the kernel image" >&2; exit 1; }
done

work=$(mktemp -d)
console=$work/console.log

"$qemu" \
  -machine pc,accel=tcg -cpu max -m 2048 \
  -nodefaults -no-reboot -display none \
  -serial "file:$console" \
  -netdev user,id=n0 -device virtio-net-pci,netdev=n0 \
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
until grep -q '^python: done' "$console" 2>/dev/null; do
  kill -0 "$qemu_pid" 2>/dev/null || fail "QEMU exited"
  [ "$(date +%s)" -lt "$deadline" ] || fail "the script did not finish in ${timeout}s"
  sleep 2
done

expected='python: math 1414
python: struct 6d786e00
python: zlib 1099201112
python: sha256 8c4c4baaf6986451
python: json {"a": [1, 2.5, null]}
python: sqlite 45
python: threads [499500, 1999000, 4498500, 7998000]
python: socket hello
python: done'
got=$(grep '^python: ' "$console" | tr -d '\r')
[ "$got" = "$expected" ] || fail "the script printed something else"
! grep -qE 'BUG|Oops|panic|traps:' "$console" || fail "the kernel reported a fault"
echo "$got"
echo "PASS: stock CPython and its extension modules ran inside the kernel image"
