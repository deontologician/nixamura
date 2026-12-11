#!/usr/bin/env bash
# Boot the deep-chain image and check what its service saw.
#
#   deep-test.sh <bzImage> <special.json>
#
# The service's pwrite calls get their length and offset from functions two
# and three calls above libc's wrapper. The build must have copied the
# functions in between, once per set of constants; an exception thrown
# beneath the copies must unwind through them and run their destructors; and
# the kernel must report the calls arriving at the entries made for exactly
# those arguments, with no guard missing.
set -euo pipefail

image=$1
special=$2
qemu=${QEMU:-qemu-system-x86_64}
port=${PORT:-18086}
timeout=${TIMEOUT:-300}

work=$(mktemp -d)
console=$work/console.log

"$qemu" \
  -machine pc,accel=kvm:tcg -cpu max -m 1024 \
  -nodefaults -no-reboot -display none \
  -serial "file:$console" \
  -kernel "$image" \
  -netdev "user,id=n0,hostfwd=tcp:127.0.0.1:$port-:80" \
  -device virtio-net-pci,netdev=n0 &
qemu_pid=$!
trap 'kill "$qemu_pid" 2>/dev/null || true' EXIT

fail() {
  echo "FAIL: $1" >&2
  echo "--- guest console ---" >&2
  cat "$console" >&2 || true
  exit 1
}

deadline=$(($(date +%s) + timeout))
until answer=$(curl -fsS --noproxy '*' --max-time 5 "http://127.0.0.1:$port/" 2>/dev/null); do
  kill -0 "$qemu_pid" 2>/dev/null || fail "QEMU exited"
  [ "$(date +%s)" -lt "$deadline" ] || fail "no answer within ${timeout}s"
  sleep 0.5
done
for _ in 1 2 3; do
  again=$(curl -fsS --noproxy '*' --max-time 5 "http://127.0.0.1:$port/") || fail "no second answer"
  [ "$again" = "$answer" ] || fail "answers differ between requests"
done

expected="five 5
three 3
thrown from beneath a copy
unwound 1
back HELLO"
if [ "$answer" != "$expected" ]; then
  printf 'expected:\n%s\ngot:\n%s\n' "$expected" "$answer" >&2
  fail "the service did not behave as its source says"
fi

# The build: one entry per set of constants, reached through copies three deep.
five='pwrite64(_, _, 0x5, 0x1092, _)'
three='pwrite64(_, _, 0x3, 0x1092, _)'
grep -qF "\"call\": \"$five\"" "$special" || fail "no entry for $five"
grep -qF "\"call\": \"$three\"" "$special" || fail "no entry for $three"
depth=$(sed -n 's/.*"deepest_copy_chain": \([0-9]*\).*/\1/p' "$special")
[ "${depth:-0}" -ge 3 ] || fail "copies only ${depth:-0} calls deep"

# The run: both entries used, and no guard found its constants wrong.
until grep -q 'nixamura: specialized calls:' "$console"; do
  [ "$(date +%s)" -lt "$deadline" ] || fail "no report on the console"
  sleep 1
done
sleep 6
grep 'nixamura: ' "$console" | grep -v 'nixamura: entry' | tail -8
grep -F "nixamura: entry $five" "$console" | tail -1 | grep -q hits || fail "nothing arrived at $five"
grep -F "nixamura: entry $three" "$console" | tail -1 | grep -q hits || fail "nothing arrived at $three"
if grep -q 'nixamura: specialized call .* missed' "$console"; then
  fail "a specialized entry found its constants wrong"
fi
if grep -q 'nixamura: unlisted system call' "$console"; then
  fail "the service made a system call the build removed"
fi

echo "PASS: constants fixed three calls up reach their own kernel entries; exceptions unwind through the copies"
