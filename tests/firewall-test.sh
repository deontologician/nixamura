#!/usr/bin/env bash
# The compiled firewall.
#
#   firewall-test.sh <bzImage>
#
# The appliance allows TCP port 80 and nothing else. Port 80 must answer,
# which also needs loopback traffic (nginx to its backend) and replies on
# established connections to pass. A connection to another port must get no
# answer at all, and the image's counters must show packets dropped.
set -euo pipefail

image=$1
qemu=${QEMU:-qemu-system-x86_64}
open=${PORT:-18090}
closed=$((open + 1))
timeout=${TIMEOUT:-300}

work=$(mktemp -d)
console=$work/console.log

"$qemu" \
  -machine pc,accel=kvm:tcg -cpu max -m 1024 \
  -nodefaults -no-reboot -display none \
  -serial "file:$console" \
  -kernel "$image" \
  -append "loglevel=7 nixamura.report=5" \
  -netdev "user,id=n0,hostfwd=tcp:127.0.0.1:$open-:80,hostfwd=tcp:127.0.0.1:$closed-:8000" \
  -device virtio-net-pci,netdev=n0 &
qemu_pid=$!
trap 'kill "$qemu_pid" 2>/dev/null || true' EXIT

fail() {
  echo "FAIL: $1" >&2
  echo "--- guest console ---" >&2
  grep -a 'nixamura' "$console" >&2 || true
  exit 1
}

deadline=$(($(date +%s) + timeout))
until curl -fsS --noproxy '*' --max-time 5 -o /dev/null "http://127.0.0.1:$open/" 2>/dev/null; do
  kill -0 "$qemu_pid" 2>/dev/null || fail "QEMU exited before the service answered"
  [ "$(date +%s)" -lt "$deadline" ] || fail "no answer on the allowed port within ${timeout}s"
  sleep 0.5
done
grep -q 'nixamura: firewall installed' "$console" || fail "the firewall was not installed"

# The backend listens on 127.0.0.1:8000 only, so nothing answers here with
# or without a firewall; what differs is whether the packet is dropped.
if curl -sS --noproxy '*' --max-time 8 -o "$work/closed" "http://127.0.0.1:$closed/" 2>/dev/null &&
  [ -s "$work/closed" ]; then
  fail "a port the firewall does not allow answered"
fi
curl -fsS --noproxy '*' --max-time 5 -o /dev/null "http://127.0.0.1:$open/" || fail "the allowed port stopped answering"

field() { sed -n "s/.*nixamura: firewall: \([0-9]*\) packets accepted, \([0-9]*\) dropped.*/\\$1/p" "$console" | tail -1; }
reports=$(grep -c 'nixamura: firewall:' "$console" || true)
until [ "$(grep -c 'nixamura: firewall:' "$console" || true)" -gt "$((reports + 1))" ]; do
  [ "$(date +%s)" -lt "$deadline" ] || fail "no report on the console"
  sleep 1
done
accepted=$(field 1)
dropped=$(field 2)
[ "${accepted:-0}" -gt 0 ] || fail "the firewall accepted nothing"
[ "${dropped:-0}" -gt 0 ] || fail "the firewall dropped nothing"

echo "PASS: allowed port answers, closed port is silent ($accepted packets accepted, $dropped dropped)"
