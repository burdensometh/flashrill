#!/usr/bin/env bash
set -Eeuo pipefail
source "$(dirname -- "${BASH_SOURCE[0]}")/lib.sh"
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
root="$work/device"
pb() { "$bin" --root "$root" "$@"; }
sector_file 4 '\001' "$work/base"
sector_file 1 '\007' "$work/seven"
sector_file 1 '\011' "$work/eleven"
pb format "$repo/config/demo.conf"
pb write 0 "$work/base"

printf '\n== Process loss before the barrier leaves the complete old value ==\n'
launch_gate "$work/g1" before-batch-commit --root "$root" \
    batch tx-live write 1 "$work/seven" trim 2 2
kill -KILL "$child"
expect_exit 137 wait "$child"
pb read 0 4 "$work/old"
cmp "$work/base" "$work/old"
pb confirm tx-live
pb recover
pb read 0 4 "$work/still-old"
cmp "$work/base" "$work/still-old"

printf '\n== One barrier makes the writes and the discard visible together ==\n'
pb batch tx-live write 1 "$work/seven" trim 2 2
pb read 0 4 "$work/new"
printf 'expected=1,7,0,0 observed=%s\n' "$(od -An -tu1 -w1 "$work/new" | paste -sd, -)"

printf '\n== Lost acknowledgment is confirmed again without reprogramming ==\n'
launch_gate "$work/g2" after-batch-commit --root "$root" \
    batch tx-lost write 0 "$work/eleven" trim 3 1
: > "$gate.fail"
expect_exit 6 wait "$child"
before=$(pb stats | grep '^host_bytes=')
pb confirm tx-lost
pb confirm tx-lost
after=$(pb stats | grep '^host_bytes=')
test "$before" = "$after"
printf 'reconfirm_unchanged=%s\n' "$after"

printf '\n== A committed token cannot silently be reused for new work ==\n'
result=0
"$bin" --root "$root" batch tx-lost write 2 "$work/seven" > "$work/reuse" 2>&1 || result=$?
printf 'exit=%s expected=2\n' "$result"
test "$result" = 2
grep 'already committed' "$work/reuse"
pb verify
pb audit
printf 'batches=passed\n'
