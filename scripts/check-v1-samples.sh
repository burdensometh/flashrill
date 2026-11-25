#!/usr/bin/env bash
set -Eeuo pipefail
source "$(dirname -- "${BASH_SOURCE[0]}")/lib.sh"
left=${1:?"first v1 directory"}
right=${2:?"second v1 directory"}
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT

observe() {
    local device=$1 side=$2
    local i marker name
    for name in clean trimmed worn orphan pending-erase; do
        local copy="$work/$side/$name"
        mkdir -p "$copy"
        for f in checkpoint.v1 device.lock image.bin journal.v1; do
            cp -- "$device/$name/$f" "$copy/"
        done
        printf '\nfixture=%s\n' "$name"
        for marker in before after; do
            printf 'phase=%s\n' "$marker"
            "$bin" --root "$copy" stats --blocks | sed -E 's/^device=[0-9a-f]{32}/device=<generated>/'
            "$bin" --root "$copy" map
            "$bin" --root "$copy" trace 50
            "$bin" --root "$copy" audit
            "$bin" --root "$copy" read 0 8 - | sha256sum
            if [[ $marker == before ]]; then
                "$bin" --root "$copy" recover
            fi
        done
    done
}
observe "$left" a > "$work/a.txt"
observe "$right" b > "$work/b.txt"
diff -u "$work/a.txt" "$work/b.txt"
cat "$work/a.txt"
printf 'v1_semantic_equivalence=passed fixtures=5\n'
