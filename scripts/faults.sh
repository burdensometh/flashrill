#!/usr/bin/env bash
set -Eeuo pipefail
source "$(dirname -- "${BASH_SOURCE[0]}")/lib.sh"
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
root="$work/device"
pb() { "$bin" --root "$root" "$@"; }
sector_file 4 '\021' "$work/a"
sector_file 4 '\245' "$work/b"
pb format "$repo/config/demo.conf"
pb write 0 "$work/a"

printf '\n== Process loss after page header before payload ==\n'
launch_gate "$work/g1" program-header --root "$root" write 0 "$work/b"
kill -KILL "$child"
expect_exit 137 wait "$child"
pb read 0 4 "$work/check"
cmp "$work/a" "$work/check"
pb recover
pb stats | grep 'abandoned_torn=1'

printf '\n== Synchronized program, failed map publication ==\n'
launch_gate "$work/g2" before-logical-commit --root "$root" write 0 "$work/b"
: > "$gate.fail"
expect_exit 6 wait "$child"
pb read 0 4 "$work/check"
cmp "$work/a" "$work/check"
pb recover
pb stats | grep 'completed_orphans=4'

printf '\n== Durable logical map before physical erase ==\n'
pb trim 0 2
launch_gate "$work/g3" after-erase-sync --root "$root" gc
: > "$gate.fail"
expect_exit 6 wait "$child"
pb stats | grep 'erasing=1'
pb recover
pb recover
pb stats | grep 'erases=1 erase_retries=0'

printf '\n== Checkpoint installed while previous journal still exists ==\n'
launch_gate "$work/g4" after-checkpoint-install --root "$root" checkpoint
: > "$gate.fail"
expect_exit 6 wait "$child"
pb inspect | grep 'journal_base_lsn=0'
pb checkpoint
printf 'FRJ' >> "$root/journal.v1"
pb inspect | grep 'tail_bytes=3'
pb recover
pb inspect | grep 'tail_bytes=0'
pb verify
pb audit
printf 'faults=passed\n'
