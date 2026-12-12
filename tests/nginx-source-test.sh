#!/usr/bin/env bash
# The appliance whose nginx was compiled from source into the kernel image:
# nginx's entry point must be a kernel symbol, and the image must answer as
# the baseline does.
#
#   nginx-source-test.sh <image directory> <expected-response> <boot-test.sh>
set -euo pipefail

image=$1
expected=$2
boot=$3

grep -q ' nxm_prog_[a-z0-9]*_nginx$' "$image/System.map" \
  || { echo "FAIL: nginx's entry point is not in the kernel image" >&2; exit 1; }

bash "$boot" "$image/bzImage" "$expected"
echo "PASS: nginx runs inside the kernel image and answers as the baseline does"
