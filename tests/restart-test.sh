#!/usr/bin/env bash
# Boot the restart-test image and check that its service comes back after
# exiting.
#
#   restart-test.sh <bzImage>
#
# The service answers one request with its pid and exits. Three requests must
# therefore be answered by three different processes, and the console must
# show the supervisor restarting it.
set -euo pipefail

image=$1
qemu=${QEMU:-qemu-system-x86_64}
port=${PORT:-18081}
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
pids=()
while [ "${#pids[@]}" -lt 3 ]; do
  kill -0 "$qemu_pid" 2>/dev/null || fail "QEMU exited"
  [ "$(date +%s)" -lt "$deadline" ] || fail "only ${#pids[@]} of 3 answers within ${timeout}s"
  if answer=$(curl -fsS --noproxy '*' --max-time "${REQUEST_TIMEOUT:-5}" "http://127.0.0.1:$port/" 2>/dev/null); then
    pids+=("${answer#pid }")
  else
    sleep 0.2
  fi
done

[ "$(printf '%s\n' "${pids[@]}" | sort -u | wc -l)" -eq 3 ] ||
  fail "expected three different pids, got: ${pids[*]}"
restarts=$(grep -c 'nixamura: once exited (status 0x[0-9a-f]*), restarting in 500 ms' "$console" || true)
[ "$restarts" -ge 2 ] || fail "console shows $restarts restarts, expected at least 2"

echo "PASS: service restarted after each exit (pids ${pids[*]})"
