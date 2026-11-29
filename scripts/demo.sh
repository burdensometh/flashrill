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

printf '\n== Quarantine a live block, then drain it into retirement ==\n'
qroot="$work/quarantine"
qb() { "$bin" --root "$qroot" "$@"; }
sector_file 4 '\031' "$work/qbase"
sector_file 4 '\047' "$work/qnew"
qb format "$repo/config/demo.conf"
qb write 0 "$work/qbase"
qb write 0 "$work/qnew"
qb checkpoint
source=$(qb map | sed -n '1s/.*ppa=\([0-9]*\):.*/\1/p')
qb quarantine "$source" | grep 'quarantine=applied'
qb stats --blocks | grep -E "^block=$source .*state=quarantined:operator .*role=quarantined"
# The live pages survive the withdrawal and are still readable.
qb read 0 4 "$work/qbefore"
cmp "$work/qnew" "$work/qbefore"
# A restart alone does not end the quarantine.
qb recover >/dev/null
qb stats --blocks | grep -E "^block=$source .*state=quarantined:operator"
qb drain "$source" | grep 'health=retired:operator'
qb stats --blocks | grep -E "^block=$source .*state=retired:operator .*quarantine_lsn=Some\([0-9]+\)"
qb read 0 4 "$work/qafter"
cmp "$work/qnew" "$work/qafter"
qb checkpoint
qb verify
printf 'quarantine=passed\n'
