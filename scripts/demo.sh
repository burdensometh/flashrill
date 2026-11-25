#!/usr/bin/env bash
set -Eeuo pipefail
source "$(dirname -- "${BASH_SOURCE[0]}")/lib.sh"
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
root="$work/device"
pb() { "$bin" --root "$root" "$@"; }
pb format "$repo/config/demo.conf"

printf '\n== Program, overwrite, trim and recover ==\n'
sector_file 4 '\021' "$work/base"
sector_file 4 '\103' "$work/new"
sector_file 1 '\103' "$work/one"
sector_file 1 '\000' "$work/zero"
pb write 0 "$work/base"
pb write 0 "$work/new"
pb gc-plan
pb gc
pb wear-plan
pb wear
pb trim 1 2
pb trim 2 1 | grep 'removed=0'
pb checkpoint
pb recover
pb read 0 4 "$work/actual"
cat "$work/one" "$work/zero" "$work/zero" "$work/one" > "$work/expected"
cmp "$work/expected" "$work/actual"
sha256sum "$work/expected" "$work/actual"
pb verify
pb audit
pb map
stats=$(pb stats --blocks)
printf '%s\n' "$stats"
line=$(grep '^host_bytes=' <<<"$stats")
grep -q '^host_bytes=4096 programmed_bytes=6144 amplification=1.500000' <<<"$line"
recompute demo "$line"
printf 'demo=passed\n'
