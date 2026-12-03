#!/bin/sh
set -eu

: "${TLA2TOOLS:?Set TLA2TOOLS to the absolute path to tla2tools.jar}"
java_bin=${JAVA:-java}
output_dir=$(mktemp -d "${TMPDIR:-/tmp}/queue-recovery.XXXXXX")
trap 'rm -rf "$output_dir"' EXIT
trap 'exit 1' HUP INT TERM
cd "$(dirname "$0")"

check() {
    model=$1
    name=$2
    expected_exit=$3
    expected_message=$4
    output_file="$output_dir/$name.log"

    status=0
    "$java_bin" -Xmx256m -XX:+UseParallelGC -cp "$TLA2TOOLS" tlc2.TLC \
        -workers 1 -fp 0 -lncheck final -metadir "$output_dir/$name" \
        -config "$name.cfg" "$model.tla" > "$output_file" 2>&1 || status=$?

    summary=$(grep -E '^[0-9]+ states generated' "$output_file" || true)
    if [ "$status" -ne "$expected_exit" ] || ! grep -Fq "$expected_message" "$output_file" || [ -z "$summary" ]; then
        cat "$output_file" >&2
        printf '%s exited %s (expected %s, %s, and a state count)\n' \
            "$name" "$status" "$expected_exit" "$expected_message" >&2
        return 1
    fi
    printf '%s (exit %s)\n%s\n' "$name" "$status" "$summary"
}

check QueueRecovery safety 0 'No error has been found.'
check QueueRecovery disconnect-mutant 12 'Invariant NoOverlappingWork is violated.'
check QueueRecovery restart-mutant 12 'Invariant NoOverlappingWork is violated.'
check QueueRecovery progress 0 'No error has been found.'
check QueueRecovery unfair-progress 13 'Temporal properties were violated.'
check QueuedCancellation cancellation-safe 0 'No error has been found.'
check QueuedCancellation cancellation-late-mutant 12 'Invariant GrantAndCancelAreExclusive is violated.'
check QueuedCancellation cancellation-retry-mutant 12 'Invariant CancelledNeverSpawns is violated.'
