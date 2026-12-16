#!/usr/bin/env bash
# Boot an image and require one protocol-level answer from its service.
#
#   smoke-test.sh <name> <bzImage> <guest port> <tcp|udp> <probe>
set -euo pipefail

name=$1 image=$2 guest_port=$3 proto=$4 probe=$5
qemu=${QEMU:-qemu-system-x86_64}
port=${PORT:-18090}
timeout=${TIMEOUT:-600}

work=$(mktemp -d)
console=$work/console.log

"$qemu" \
  -machine pc,accel=kvm:tcg -cpu max -m "${MEMORY:-2048}" \
  -nodefaults -no-reboot -display none \
  -serial "file:$console" \
  -kernel "$image" \
  -append "console=ttyS0 print-fatal-signals=1" \
  -netdev "user,id=n0,hostfwd=$proto:127.0.0.1:$port-:$guest_port" \
  -device virtio-net-pci,netdev=n0 2>/dev/null &
qemu_pid=$!
trap 'kill "$qemu_pid" 2>/dev/null || true' EXIT

fail() {
  echo "FAIL: $name: $1" >&2
  echo "--- guest console (last 60 lines) ---" >&2
  tr -d '\r' < "$console" | tail -60 >&2 || true
  exit 1
}

start=$(date +%s)
deadline=$((start + timeout))
until answer=$(nixamura probe 127.0.0.1 "$port" "$probe" 2>"$work/err"); do
  kill -0 "$qemu_pid" 2>/dev/null || fail "QEMU exited"
  [ "$(date +%s)" -lt "$deadline" ] || fail "$(cat "$work/err") after ${timeout}s"
  sleep 1
done
# An answer is not enough: sshd sent its banner here while the process that
# takes over after it died of SIGSYS. The kernel reports every process killed
# by a signal that means a crash (print-fatal-signals), and none may be.
sleep 5
if grep -a "fatal signal" "$console" > "$work/fatal"; then
  fail "answered ($answer), but a process crashed: $(tr -d '\r' < "$work/fatal" | head -1)"
fi
echo "PASS: $name answered after $((($(date +%s) - start) - 5))s: $answer"
