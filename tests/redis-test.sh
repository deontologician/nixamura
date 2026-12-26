#!/usr/bin/env bash
# Boot the redis image (the stock NixOS redis module) and talk to it.
#
#   redis-test.sh <bzImage>
set -euo pipefail

image=$1
qemu=${QEMU:-qemu-system-x86_64}
port=${PORT:-18082}
timeout=${TIMEOUT:-300}

work=$(mktemp -d)
console=$work/console.log

"$qemu" \
  -machine pc,accel=kvm:tcg -cpu max -m "${MEM:-1024}" \
  -nodefaults -no-reboot -display none \
  -serial "file:$console" \
  -kernel "$image" \
  -netdev "user,id=n0,hostfwd=tcp:127.0.0.1:$port-:6379" \
  -device virtio-net-pci,netdev=n0 &
qemu_pid=$!
trap 'kill "$qemu_pid" 2>/dev/null || true' EXIT

fail() {
  echo "FAIL: $1" >&2
  echo "--- guest console ---" >&2
  cat "$console" >&2 || true
  exit 1
}

cli() { redis-cli -h 127.0.0.1 -p "$port" "$@" 2>/dev/null; }

start=$(date +%s)
deadline=$((start + timeout))
until [ "$(cli ping || true)" = PONG ]; do
  kill -0 "$qemu_pid" 2>/dev/null || fail "QEMU exited"
  [ "$(date +%s)" -lt "$deadline" ] || fail "no PONG within ${timeout}s"
  sleep 0.5
done
took=$(($(date +%s) - start))

[ "$(cli set nixamura residual)" = OK ] || fail "SET failed"
[ "$(cli get nixamura)" = residual ] || fail "GET returned something else"
# The unit's LimitNOFILE=10032 reached the process: redis derives maxclients
# from it (limit minus 32 reserved descriptors).
[ "$(cli config get maxclients | tail -1)" = 10000 ] || fail "LimitNOFILE not applied"
# Readiness came through the notify socket, not a timeout.
grep -q 'nixamura: redis ready' "$console" || fail "no readiness message on the console"

echo "PASS: stock redis module answered after ${took}s (PING, SET, GET, LimitNOFILE)"
