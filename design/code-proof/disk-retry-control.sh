#!/bin/sh
set -eu

root=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)
scratch=$(mktemp -d "${TMPDIR:-/tmp}/chill-first-grant.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
trap 'exit 1' HUP INT TERM

# The normal Linux suite has already run the unmodified fixtures. Keep one
# scratch target across all mutations so each build can reuse its dependencies.
cp "$root/Cargo.toml" "$root/Cargo.lock" "$scratch/"
cp -R "$root/src" "$root/tests" "$scratch/"
cd "$scratch"
cp src/scheduler.rs "$scratch/scheduler.original"

run_case() {
    label=$1
    name=$2
    panic=$3
    shift 3
    log="$scratch/$label.log"
    status=0
    CARGO_TARGET_DIR="$scratch/target" cargo test --locked --offline --jobs 2 \
        "$@" "$name" -- --exact --color never > "$log" 2>&1 || status=$?
    printf '\n%s (exit %s)\n' "$label" "$status"
    cat "$log"
    if [ -z "$panic" ]; then
        [ "$status" -eq 0 ] && grep -Fxq "test $name ... ok" "$log"
    else
        [ "$status" -eq 101 ] && grep -Fxq "test $name ... FAILED" "$log" &&
            awk -v name="$name" -v panic="$panic" '
                BEGIN { quote = sprintf("%c", 39) }
                index($0, "thread " quote name quote " ") == 1 && index($0, "panicked at ") {
                    if (getline > 0 && $0 == panic) found = 1
                }
                END { exit !found }
            ' "$log"
    fi
}

disk=disk_floor_retries_the_fifo_head_without_client_activity_even_while_paused
wake=scheduler::first_grant_tests::first_grant_pressure_wakes_on_mailbox_timeout_at_warning
fifo=scheduler::first_grant_tests::first_grant_pressure_resumes_fifo_at_warning
wake_panic='expected durable grant at Warning after an idle mailbox timeout'

timer_patch="$root/design/code-proof/drop-disk-retry.patch"
git apply "$timer_patch"
run_case drop-disk-timer "$disk" 'disk-blocked head did not wake without a client' --test m1
run_case drop-pressure-timer "$wake" "$wake_panic" --bin chill
git apply --reverse "$timer_patch"
cmp src/scheduler.rs "$scratch/scheduler.original"

python3 - <<'MUTATION'
from pathlib import Path

path = Path("src/scheduler.rs")
source = path.read_text()
original = "inbox.recv_timeout(timeout)"
if source.count(original) != 1:
    raise SystemExit("expected exactly one mailbox timeout")
path.write_text(source.replace(original, "inbox.recv_timeout(timeout.min(Duration::ZERO))"))
MUTATION
run_case busy-pressure-poll "$wake" 'first-grant actor woke before its idle mailbox timeout' --bin chill
cp "$scratch/scheduler.original" src/scheduler.rs

for mutation in bypass normal-only; do
    python3 - "$mutation" <<'PY'
from pathlib import Path
import sys

path = Path("src/scheduler.rs")
predicate = "read_pressure() == Some(host_memory::Level::Critical)"
replacement = {
    "bypass": "read_pressure().filter(|_| false) == Some(host_memory::Level::Critical)",
    "normal-only": "read_pressure() != Some(host_memory::Level::Normal)",
}[sys.argv[1]]
source = path.read_text()
if source.count(predicate) != 1:
    raise SystemExit("expected exactly one first-grant pressure predicate")
path.write_text(source.replace(predicate, replacement))
PY
    case "$mutation" in
        bypass)
            run_case bypass-critical "$fifo" 'premature durable grant under Critical' --bin chill
            ;;
        normal-only)
            run_case require-normal "$fifo" \
                'expected durable FIFO grant at Warning for cccccccccccccccccccccccccccccccc' --bin chill
            run_case require-normal-after-timeout "$wake" "$wake_panic" --bin chill
            ;;
    esac
    cp "$scratch/scheduler.original" src/scheduler.rs
done
cmp src/scheduler.rs "$root/src/scheduler.rs"
run_case restored-fifo "$fifo" '' --bin chill
run_case restored-wake "$wake" '' --bin chill
