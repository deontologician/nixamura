#!/usr/bin/env bash
# Boot the sealed-store image and check what its service saw.
#
#   sealed-test.sh <bzImage>
#
# The service reads a store file through a path fixed at compile time, asks
# for a file that is not there, and tries to change the store. The answers
# must be what an ordinary kernel would give for a read-only store.
set -euo pipefail

image=$1
qemu=${QEMU:-qemu-system-x86_64}
port=${PORT:-18084}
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

text='listen = 80; greeting = hello from a fixed path'
expected="config ${#text} $text
looped ${#text} $text
missing 2
write 1
unlink 1"
if [ "$answer" != "$expected" ]; then
  printf 'expected:\n%s\ngot:\n%s\n' "$expected" "$answer" >&2
  fail "the service saw something an ordinary kernel would not show it"
fi

if grep -q 'nixamura: unlisted system call' "$console"; then
  fail "the service made a system call the build removed"
fi

echo "PASS: reads from the sealed store, and refused changes to it, match the ordinary kernel"
