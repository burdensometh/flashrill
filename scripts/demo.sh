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

printf '\n== Atomic version-conditional batch over non-adjacent sectors ==\n'
v0=$(pb map 0 1 | sed -n 's/^lba=0 .* version=\([0-9][0-9]*\).*/\1/p')
v3=$(pb map 3 1 | sed -n 's/^lba=3 .* version=\([0-9][0-9]*\).*/\1/p')
test -n "$v0" && test -n "$v3"
printf '0 %s\n3 %s\n' "$v0" "$v3" > "$work/plan"
sector_file 2 '\127' "$work/paired"
pb write-conditional "$work/plan" "$work/paired"
pb read 0 4 "$work/actual"
dd if="$work/paired" of="$work/first" bs=512 count=1 status=none
dd if="$work/paired" of="$work/last" bs=512 skip=1 status=none
cat "$work/first" "$work/zero" "$work/zero" "$work/last" > "$work/expected"
cmp "$work/expected" "$work/actual"
# The stale plan now conflicts on both targets and writes nothing.
pb write-conditional "$work/plan" "$work/paired" > "$work/conflict.log" 2>&1 || true
grep -q 'LBA 0' "$work/conflict.log"
grep -q 'LBA 3' "$work/conflict.log"
pb read 0 4 "$work/unchanged"
cmp "$work/actual" "$work/unchanged"
printf 'conditional=passed\n'
printf 'demo=passed\n'
