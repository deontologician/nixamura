#!/usr/bin/env bash
# Boot the fixed-path image and check what its service saw.
#
#   fixed-test.sh <bzImage> <special.json>
#
# The service reads a store file through a path fixed at compile time, asks
# for a file that is not there, and tries to change the store. The answers
# must be what an ordinary kernel would give, and the image's own counters
# must show that the opens were answered from the build's resolution. Of the
# two functions that read the file, the one with a single read makes no
# system call at all; the one that reads in a loop opens it through the
# kernel, without a path walk.
set -euo pipefail

image=$1
special=$2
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

# The build must have fixed the path in the kernel, and folded the function
# that reads it once into the program.
grep -q '"resolves_to": "/nix/store/' "$special" || fail "the build fixed no path"
grep -q '"folded_reads_done": 1' "$special" || fail "the build folded no read into the program"

# Wait for one report from the image, then read its counters.
until grep -q 'nixamura: fixed paths:' "$console"; do
  [ "$(date +%s)" -lt "$deadline" ] || fail "no report on the console"
  sleep 1
done
grep 'nixamura: ' "$console" | tail -20
if grep -q 'nixamura: unlisted system call' "$console"; then
  fail "the service made a system call the build removed"
fi
opens=$(sed -n 's/.*nixamura: fixed paths: \([0-9]*\) opens.*/\1/p' "$console" | tail -1)
[ "${opens:-0}" -ge 4 ] || fail "only ${opens:-0} opens were answered from the build's resolution"

echo "PASS: fixed-path opens and reads match the ordinary kernel ($opens opens without a path walk)"
