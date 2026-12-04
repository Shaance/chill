#!/bin/sh
set -eu

root=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)
scratch=$(mktemp -d "${TMPDIR:-/tmp}/chill-disk-retry.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
trap 'exit 1' HUP INT TERM

# The normal suite has already run this exact fixture on the unmodified scheduler.
cp "$root/Cargo.toml" "$root/Cargo.lock" "$scratch/"
cp -R "$root/src" "$root/tests" "$scratch/"
cd "$scratch"
git apply "$root/design/code-proof/drop-disk-retry.patch"

test_name=disk_floor_retries_the_fifo_head_without_client_activity_even_while_paused
status=0
CARGO_TARGET_DIR="$scratch/target" cargo test --locked --offline --jobs 2 --test m1 \
    "$test_name" -- --exact --color never > "$scratch/test.log" 2>&1 || status=$?
cat "$scratch/test.log"
if [ "$status" -ne 101 ] || ! grep -Fxq "test $test_name ... FAILED" "$scratch/test.log"; then
    printf 'Unexpected result for %s (exit %s)\n' "$test_name" "$status" >&2
    exit 1
fi
# Cargo also exits 101 on compilation errors. Require the named fixture's timeout.
awk -v name="$test_name" '
    BEGIN { quote = sprintf("%c", 39) }
    index($0, "thread " quote name quote " ") == 1 && index($0, "panicked at ") {
        if (getline > 0 && $0 == "disk-blocked head did not wake without a client") found = 1
    }
    END { exit !found }
' "$scratch/test.log"
