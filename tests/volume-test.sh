#!/usr/bin/env bash
# Boot an image twice on the same disk and require its state to carry over.
#
#   volume-test.sh <bzImage>
#
# Environment: QEMU, PORT, TIMEOUT, MACHINE (default pc), NET_DEVICE
# (default virtio-net-pci), BLK_DEVICE (default virtio-blk-pci).
set -euo pipefail

image=$1
qemu=${QEMU:-qemu-system-x86_64}
port=${PORT:-18095}
timeout=${TIMEOUT:-300}

work=$(mktemp -d)
disk=$work/data.img
truncate -s 64M "$disk"
mkfs.ext4 -q -F "$disk"

fail() {
  echo "FAIL: $1" >&2
  echo "--- guest console (last 40 lines) ---" >&2
  tr -d '\r' < "$work/console.log" | tail -40 >&2 || true
  exit 1
}

boot() {
  "$qemu" \
    -machine "${MACHINE:-pc},accel=kvm:tcg" -cpu max -m 1024 \
    -nodefaults -no-reboot -display none \
    -serial "file:$work/console.log" \
    -kernel "$image" \
    -append "console=ttyS0 print-fatal-signals=1" \
    -drive "file=$disk,format=raw,if=none,id=d0" \
    -device "${BLK_DEVICE:-virtio-blk-pci},drive=d0" \
    -netdev "user,id=n0,hostfwd=tcp:127.0.0.1:$port-:80" \
    -device "${NET_DEVICE:-virtio-net-pci},netdev=n0" &
  qemu_pid=$!
  # boot runs in a subshell: the trap is that subshell's.
  trap 'kill "$qemu_pid" 2>/dev/null || true' EXIT
  local deadline=$(($(date +%s) + timeout))
  until answer=$(curl -sS --noproxy '*' --max-time 5 "http://127.0.0.1:$port/" 2>/dev/null); do
    kill -0 "$qemu_pid" 2>/dev/null || fail "QEMU exited"
    [ "$(date +%s)" -lt "$deadline" ] || fail "no answer after ${timeout}s"
    sleep 1
  done
  # Power is cut, not shut down: what the service synced must be there.
  kill "$qemu_pid"; wait "$qemu_pid" 2>/dev/null || true
  if grep -a "fatal signal" "$work/console.log" > /dev/null; then fail "a process crashed"; fi
  echo "$answer"
}

first=$(boot)
[ "$first" = "boots 1 uid 990 owner 990 mode 750" ] || fail "first boot answered: $first"
second=$(boot)
[ "$second" = "boots 2 uid 990 owner 990 mode 750" ] || fail "second boot answered: $second"
echo "PASS: a disk formatted outside the image is the service's own, and its state survives a power cut: $first; $second"
