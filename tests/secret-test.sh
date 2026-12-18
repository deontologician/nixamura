#!/usr/bin/env bash
# Boot an image with a read-only disk made from a host directory, the way
# the launcher makes one, and require the service to answer with the value
# in it. Twice, with different values, from the same image.
#
#   secret-test.sh <bzImage>
#
# Environment: QEMU, PORT, TIMEOUT.
set -euo pipefail

image=$1
qemu=${QEMU:-qemu-system-x86_64}
port=${PORT:-18097}
timeout=${TIMEOUT:-300}
work=$(mktemp -d)

fail() {
  echo "FAIL: $1" >&2
  tr -d '\r' < "$work/console.log" | tail -40 >&2 || true
  exit 1
}

boot() {
  mkdir -p "$work/dir"
  echo "$1" > "$work/dir/token"
  # The launcher's command (nix/default.nix, runFirecracker).
  truncate -s 0 "$work/disk.img"
  truncate -s $(( $(du -sk "$work/dir" | cut -f1) * 2 + 1024 ))K "$work/disk.img"
  mke2fs -q -F -t ext4 -O ^has_journal -d "$work/dir" "$work/disk.img"
  "$qemu" \
    -machine "microvm,accel=kvm:tcg" -cpu max -m 1024 \
    -nodefaults -no-reboot -display none \
    -serial "file:$work/console.log" \
    -kernel "$image" \
    -drive "file=$work/disk.img,format=raw,if=none,id=d0,readonly=on" \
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
  kill "$qemu_pid"; wait "$qemu_pid" 2>/dev/null || true
  echo "$answer"
}

first=$(boot first-value)
[ "$first" = "token first-value read-only" ] || fail "first boot answered: $first"
second=$(boot another-value)
[ "$second" = "token another-value read-only" ] || fail "second boot answered: $second"
echo "PASS: one image, two starts, each with its own value from a read-only disk made from a directory: $first; $second"
