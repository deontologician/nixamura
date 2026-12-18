#!/usr/bin/env bash
# Boot a nixamura image in QEMU and check what it serves on port 80.
#
#   boot-test.sh <bzImage> <expected-response>
#
# The expected response is the full HTTP response (status line, headers,
# body) with the Date header removed; tests/expected-response.txt was captured
# from the stock NixOS baseline, so passing means the specialized image
# answers exactly as the unspecialized system does.
#
# Environment: QEMU (binary), PORT (host port), TIMEOUT (seconds),
# REQUESTS (how many times to repeat the request), APPEND (extra kernel
# parameters), REPORTS (wait for this many of the image's own reports after
# the requests; needs nixamura.report= in APPEND), CONSOLE_OUT (keep the
# console here), MACHINE (QEMU machine and its options, default pc) and
# GUEST (the guest's address, when APPEND gives it another than QEMU's
# default with ip=), NET_DEVICE (default virtio-net-pci; virtio-net-device on a machine whose
# devices are virtio over MMIO).
set -euo pipefail

image=$1
expected=$2
qemu=${QEMU:-qemu-system-x86_64}
port=${PORT:-18080}
timeout=${TIMEOUT:-300}
requests=${REQUESTS:-3}

work=$(mktemp -d)
console=$work/console.log

"$qemu" \
  -machine "${MACHINE:-pc},accel=kvm:tcg" -cpu max -m 1024 ${SMP:+-smp "$SMP,sockets=$SMP"} \
  -nodefaults -no-reboot -display none \
  -serial "file:$console" \
  -kernel "$image" \
  ${APPEND:+-append "$APPEND"} \
  -netdev "user,id=n0,hostfwd=tcp:127.0.0.1:$port-${GUEST:-}:80" \
  -device "${NET_DEVICE:-virtio-net-pci},netdev=n0" &
qemu_pid=$!
trap 'kill "$qemu_pid" 2>/dev/null || true' EXIT

fetch() {
  curl -sS -i --noproxy '*' --max-time 5 "http://127.0.0.1:$port/" 2>/dev/null |
    grep -v '^Date:'
}

fail() {
  echo "FAIL: $1" >&2
  echo "--- guest console ---" >&2
  cat "$console" >&2 || true
  exit 1
}

start=$(date +%s.%N)
deadline=$(($(date +%s) + timeout))
until fetch >"$work/response" && grep -q '^HTTP/1.1 200' "$work/response"; do
  kill -0 "$qemu_pid" 2>/dev/null || fail "QEMU exited before the service answered"
  [ "$(date +%s)" -lt "$deadline" ] || fail "no 200 response within ${timeout}s"
  sleep 0.2
done
ready=$(date +%s.%N)

for i in $(seq "$requests"); do
  fetch >"$work/response" || fail "request $i failed"
  diff -u "$expected" "$work/response" >&2 || fail "request $i: response differs from the baseline"
done

if [ -n "${REPORTS:-}" ]; then
  seen=$(grep -c 'nixamura: fixed paths:' "$console" || true)
  until [ "$(grep -c 'nixamura: fixed paths:' "$console" || true)" -ge "$((seen + REPORTS))" ]; do
    kill -0 "$qemu_pid" 2>/dev/null || fail "QEMU exited before reporting"
    [ "$(date +%s)" -lt "$deadline" ] || fail "no report on the console"
    sleep 1
  done
fi
if [ -n "${SMP:-}" ]; then
  grep -q "smp: Brought up 1 node, $SMP CPUs" "$console" || fail "the kernel did not bring up $SMP CPUs"
  ! grep -qE 'BUG|Oops|panic|traps:|rcu.*stall' "$console" || fail "the kernel reported a fault"
fi
if grep -q 'nixamura: unlisted system call' "$console"; then
  fail "a program made a system call the build removed"
fi
awk -v s="$start" -v r="$ready" 'BEGIN { printf "PASS: first 200 after %.1fs; ", r - s }'
echo "$requests responses identical to the baseline"
if [ -n "${CONSOLE_OUT:-}" ]; then cp "$console" "$CONSOLE_OUT"; fi
