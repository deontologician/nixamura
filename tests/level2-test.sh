#!/usr/bin/env bash
# Level 2, and guard injection.
#
#   level2-test.sh <bzImage> <expected-response> <special.json> <boot-test.sh>
#
# Boots the image twice and expects the same answers both times.
#
# First as built: the image's counters must show calls taking descriptor-kind
# recipes, and no specialized entry missing its argument guard.
#
# Then with nixamura.inject=1, which makes every specialization guard report
# a miss: argument guards, descriptor-kind guards, fixed-path guards. The
# whole image then runs on its fallback paths. The answers must not change,
# and the counters must show that nothing specialized ran.
set -euo pipefail

image=$1
expected=$2
special=$3
boot=$4
work=$(mktemp -d)

grep -q '"level": 2' "$special" || { echo "FAIL: the image was not built at level 2" >&2; exit 1; }
grep -q '"entries_with_recipes": [1-9]' "$special" || { echo "FAIL: no entry has a recipe" >&2; exit 1; }

last() { sed -n "s/.*nixamura: $1.*/\\0/p" "$2" | tail -1; }
field() { sed -n "s/.*nixamura: $1/\\1/p" "$2" | tail -1; }
fail() {
  echo "FAIL: $1" >&2
  grep 'nixamura' "$2" >&2 || true
  exit 1
}

REQUESTS=20 REPORTS=2 APPEND="loglevel=7 nixamura.report=5" CONSOLE_OUT=$work/plain.log \
  bash "$boot" "$image" "$expected"
last 'specialized calls:' "$work/plain.log"
last 'descriptor kinds:' "$work/plain.log"
hits=$(field 'specialized calls: \([0-9]*\) hits.*' "$work/plain.log")
misses=$(field 'specialized calls: [0-9]* hits, \([0-9]*\) misses.*' "$work/plain.log")
recipes=$(field 'descriptor kinds: \([0-9]*\) calls took a recipe.*' "$work/plain.log")
[ "${hits:-0}" -gt 0 ] || fail "no specialized entry was used" "$work/plain.log"
[ "${misses:-1}" -eq 0 ] || fail "$misses specialized calls missed their argument guard" "$work/plain.log"
[ "${recipes:-0}" -gt 0 ] || fail "no call took a descriptor-kind recipe" "$work/plain.log"

REQUESTS=20 REPORTS=2 APPEND="loglevel=7 nixamura.report=5 nixamura.inject=1" CONSOLE_OUT=$work/inject.log PORT=18085 \
  bash "$boot" "$image" "$expected"
grep -q 'nixamura: guard injection on' "$work/inject.log" || fail "guard injection did not switch on" "$work/inject.log"
last 'specialized calls:' "$work/inject.log"
last 'descriptor kinds:' "$work/inject.log"
hits=$(field 'specialized calls: \([0-9]*\) hits.*' "$work/inject.log")
misses=$(field 'specialized calls: [0-9]* hits, \([0-9]*\) misses.*' "$work/inject.log")
recipes=$(field 'descriptor kinds: \([0-9]*\) calls took a recipe.*' "$work/inject.log")
[ "${hits:-1}" -eq 0 ] || fail "$hits specialized calls ran with every guard forced to miss" "$work/inject.log"
[ "${misses:-0}" -gt 0 ] || fail "no guard missed under injection" "$work/inject.log"
[ "${recipes:-1}" -eq 0 ] || fail "$recipes calls took a recipe under injection" "$work/inject.log"

echo "PASS: level 2 answers as the baseline does on its specialized paths and, with every guard forced to miss, on its fallback paths"
