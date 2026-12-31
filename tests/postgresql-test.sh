#!/usr/bin/env bash
# Boot the PostgreSQL image (the stock NixOS module) and query it.
#
#   postgresql-test.sh <bzImage>
set -euo pipefail

image=$1
qemu=${QEMU:-qemu-system-x86_64}
port=${PORT:-18083}
timeout=${TIMEOUT:-600}

work=$(mktemp -d)
console=$work/console.log

"$qemu" \
  -machine pc,accel=kvm:tcg -cpu max -m "${MEMORY:-2048}" \
  -nodefaults -no-reboot -display none \
  -serial "file:$console" \
  -kernel "$image" \
  -netdev "user,id=n0,hostfwd=tcp:127.0.0.1:$port-:5432" \
  -device virtio-net-pci,netdev=n0 &
qemu_pid=$!
trap 'kill "$qemu_pid" 2>/dev/null || true' EXIT

fail() {
  echo "FAIL: $1" >&2
  echo "--- guest console ---" >&2
  cat "$console" >&2 || true
  exit 1
}

sql() { psql -h 127.0.0.1 -p "$port" -U postgres -d "$1" -Atc "$2" 2>/dev/null; }

start=$(date +%s)
deadline=$((start + timeout))
# The database is created by postgresql-setup, which is ordered after the
# server's readiness, so this only succeeds once both units have run.
until [ "$(sql residual 'select 6 * 7' || true)" = 42 ]; do
  kill -0 "$qemu_pid" 2>/dev/null || fail "QEMU exited"
  [ "$(date +%s)" -lt "$deadline" ] || fail "no answer from the 'residual' database within ${timeout}s"
  sleep 1
done
took=$(($(date +%s) - start))

ready=$(grep -n 'nixamura: postgresql ready' "$console" | cut -d: -f1)
[ -n "$ready" ] || fail "no readiness message on the console"
[ "$(sql residual 'create table t as select 1 as x; select count(*) from t' | tail -1)" = 1 ] || fail "cannot write"

# A procedural language the server loads as a plugin: PL/Perl brings
# libperl in with it.
perl=$(sql residual "create extension plperl; create function nxm_join(text, int) returns text as 'return join(q{-}, (\$_[0]) x \$_[1]);' language plperl; select nxm_join('ab', 3)" | tail -1)
[ "$perl" = ab-ab-ab ] || fail "PL/Perl: expected ab-ab-ab, got '$perl'"

# With JIT set: the server compiles a query with LLVM, which it loads as a
# plugin.
if [ -n "${JIT:-}" ]; then
  [ "$(sql residual 'select pg_jit_available()' | tail -1)" = t ] || fail "JIT is not available"
  plan=$(sql residual "set jit_above_cost = 0; explain (analyze) select sum(x) from generate_series(1, 1000) as g(x)")
  grep -q '^JIT:' <<< "$plan" || fail "the query was not compiled: $plan"
  echo "PASS: a query was compiled by the JIT ($(grep -A1 '^JIT:' <<< "$plan" | tail -1 | xargs))"
fi

echo "PASS: stock PostgreSQL module answered after ${took}s (notify readiness, then postgresql-setup created the database; PL/Perl ran a function)"
