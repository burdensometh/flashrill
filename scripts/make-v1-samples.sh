#!/usr/bin/env bash
set -Eeuo pipefail
source "$(dirname -- "${BASH_SOURCE[0]}")/lib.sh"
out=${1:?"provide a new destination directory"}
[[ ! -e $out && ! -L $out ]]
mkdir -- "$out"
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
stage() {
    root="$out/$1"
    "$bin" --root "$root" format "$repo/config/demo.conf"
}
pb() { "$bin" --root "$root" "$@"; }

sector_file 1 '\021' "$work/one"
sector_file 1 '\377' "$work/ff"
sector_file 3 '\042' "$work/three"
sector_file 4 '\063' "$work/four"
sector_file 4 '\104' "$work/update"
cat "$work/one" "$work/ff" > "$work/two"

stage clean
pb write 0 "$work/two"
pb checkpoint
stage trimmed
pb write 0 "$work/three"
pb trim 1 1
pb checkpoint
stage worn
pb write 0 "$work/four"
pb write 0 "$work/update"
pb gc
pb wear
pb checkpoint
stage orphan
pb write 0 "$work/one"
launch_gate "$work/g1" before-logical-commit --root "$root" write 0 "$work/ff"
: > "$gate.fail"
expect_exit 6 wait "$child"
stage pending-erase
pb write 0 "$work/four"
pb write 0 "$work/update"
launch_gate "$work/g2" after-erase-sync --root "$root" gc
: > "$gate.fail"
expect_exit 6 wait "$child"

for label in clean trimmed worn orphan pending-erase; do
    root="$out/$label"
    printf 'fixture=%s\n' "$label"
    pb stats --blocks
    pb map
    pb audit
done
