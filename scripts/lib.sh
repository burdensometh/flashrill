#!/usr/bin/env bash
# Shared fixture helpers; source from the runnable examples.
repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
bin=${FLASHRILL_BIN:-"$repo/target/debug/flashrill"}
test -x "$bin"

sector_file() {
    local sectors=$1 byte=$2 path=$3
    dd if=/dev/zero bs=512 count="$sectors" status=none | tr '\000' "$byte" > "$path"
}

await_gate() {
    local directory=$1 name=$2 deadline=$((SECONDS + 20)) file
    while (( SECONDS < deadline )); do
        for file in "$directory/$name".*.ready; do
            if [[ -f $file ]]; then
                printf '%s\n' "${file%.ready}"
                return
            fi
        done
        sleep .04
    done
    printf 'gate was not reached: %s\n' "$name" >&2
    return 1
}

launch_gate() {
    local directory=$1 name=$2
    shift 2
    mkdir -p "$directory"
    : > "$directory/$name.arm"
    "$bin" --gates "$directory" --gate-timeout-ms 25000 "$@" &
    child=$!
    gate=$(await_gate "$directory" "$name")
    printf 'gate=%s ' "$name"
    cat "$gate.ready"
    printf '\n'
}

expect_exit() {
    local wanted=$1 result=0
    shift
    "$@" || result=$?
    printf 'exit=%s expected=%s\n' "$result" "$wanted"
    test "$result" = "$wanted"
}

recompute() {
    local label=$1 line=$2 host physical
    host=$(sed -n 's/.*host_bytes=\([0-9][0-9]*\).*/\1/p' <<<"$line")
    physical=$(sed -n 's/.*programmed_bytes=\([0-9][0-9]*\).*/\1/p' <<<"$line")
    test -n "$host" && test -n "$physical"
    printf 'reference=%s wa_numerator=%s wa_denominator=%s\n' "$label" "$physical" "$host"
}
