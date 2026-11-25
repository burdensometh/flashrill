#!/usr/bin/env bash
set -Eeuo pipefail
source "$(dirname -- "${BASH_SOURCE[0]}")/lib.sh"
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
for scenario in sparse churn; do
    for attempt in first second; do
        device="$work/$scenario-$attempt"
        "$bin" --root "$device" format "$repo/config/demo.conf"
        "$bin" --root "$device" workload "$repo/config/$scenario.trace" | tee "$work/$scenario-$attempt.log"
        grep '^workload_verified_sectors=' "$work/$scenario-$attempt.log" > "$work/$scenario-$attempt.result"
        "$bin" --root "$device" audit
    done
    cmp "$work/$scenario-first.result" "$work/$scenario-second.result"
    printf 'workload_repeatable=%s\n' "$scenario"
done
