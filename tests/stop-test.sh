#!/usr/bin/env bash
# Boot an image, ask it to stop as Firecracker would (Ctrl-Alt-Del on the
# keyboard controller), and require a clean stop: the service was signalled,
# what it wrote reached the disk, the disk was unmounted, and the machine
# ended by itself.
#
#   stop-test.sh <bzImage>
#
# The machine is QEMU's microvm with a keyboard controller added, which is
# the device Firecracker asks through.
#
# Environment: QEMU, PORT, TIMEOUT, MACHINE (default microvm).
set -euo pipefail

image=$1
qemu=${QEMU:-qemu-system-x86_64}
port=${PORT:-18096}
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
    -machine "${MACHINE:-microvm},accel=kvm:tcg" -cpu max -m 1024 \
    -nodefaults -no-reboot -display none \
    -serial "file:$work/console.log" \
    -monitor "unix:$work/monitor,server,nowait" \
    -kernel "$image" \
    -append "console=ttyS0 print-fatal-signals=1" \
    -drive "file=$disk,format=raw,if=none,id=d0" \
    -device i8042 \
    -device "virtio-blk-device,drive=d0" \
    -netdev "user,id=n0,hostfwd=tcp:127.0.0.1:$port-:80" \
    -device "virtio-net-device,netdev=n0" &
  qemu_pid=$!
  trap 'kill "$qemu_pid" 2>/dev/null || true' EXIT
  local deadline=$(($(date +%s) + timeout))
  until answer=$(curl -sS --noproxy '*' --max-time 5 "http://127.0.0.1:$port/" 2>/dev/null); do
    kill -0 "$qemu_pid" 2>/dev/null || fail "QEMU exited"
    [ "$(date +%s)" -lt "$deadline" ] || fail "no answer after ${timeout}s"
    sleep 1
  done
  echo "sendkey ctrl-alt-delete" | socat - "unix-connect:$work/monitor" > /dev/null
  deadline=$(($(date +%s) + timeout))
  while kill -0 "$qemu_pid" 2>/dev/null; do
    [ "$(date +%s)" -lt "$deadline" ] || fail "the machine did not end after being asked to stop"
    sleep 1
  done
  trap - EXIT
  log=$(tr -d '\r' < "$work/console.log")
  grep -q "boots: asked to stop" <<< "$log" || fail "the service was not signalled"
  grep -q "nixamura: boots: stopped" <<< "$log" || fail "the unit was not seen to stop"
  grep -q "nixamura: stopped" <<< "$log" || fail "the stop did not finish"
  if grep -q "still running after\|unmounting .* failed\|fatal signal" <<< "$log"; then fail "the stop was not clean"; fi
  dumpe2fs -h "$disk" 2>/dev/null | grep -q "^Filesystem state: *clean" || fail "the disk is not marked clean"
  if dumpe2fs -h "$disk" 2>/dev/null | grep "^Filesystem features" | grep -q needs_recovery; then
    fail "the disk was not unmounted"
  fi
  echo "$answer"
}

first=$(boot)
[ "$first" = "boots 1, last stopped: never" ] || fail "first boot answered: $first"
second=$(boot)
[ "$second" = "boots 2, last stopped: boot 1 by signal 2" ] || fail "second boot answered: $second"
echo "PASS: asked to stop, the image signals its units, writes the disk out, unmounts it and ends the machine: $first; $second"
