#!/bin/sh
set -eu

root=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)
scratch=$(mktemp -d "${TMPDIR:-/tmp}/chill-pressure-proof.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
trap 'exit 1' HUP INT TERM
target=${CARGO_TARGET_DIR:-$scratch/target}
case "$target" in
    /*) ;;
    *) target="$(pwd)/$target" ;;
esac
export CARGO_TARGET_DIR="$target"

decision=pressure_monitor::tests::pressure_decides_once_until_full_recovery
exploration=pressure_monitor::tests::pressure_finite_episode_exploration
mailbox=server::tests::pressure_does_not_keep_the_listener_mailbox_alive
namespace=server::tests::pressure_reports_one_dry_decision_with_an_empty_scheduler
split=pressure_monitor::tests::pressure_split_capture_never_seeds_the_paging_baseline
reclaim=pressure_report_is_opt_in_and_historical
capture_time=pressure_report::tests::pressure_delayed_consumer_retains_capture_time
rounding=host_memory::tests::pressure_awake_rounding_does_not_invalidate_capture
tolerance=host_memory::tests::pressure_detects_sleep_and_bounds_clock_skew
bridge=pressure_monitor::tests::pressure_sleep_between_samples_cannot_bridge_a_streak
diagnostic=pressure_init_failure_emits_one_sanitized_diagnostic_and_serves_queue
queue_counts=server::tests::pressure_defers_decision_until_the_scheduler_queue_is_empty
clock_order=host_memory::tests::pressure_clock_read_order_cannot_mask_sleep
uncertainty=host_memory::tests::pressure_ambiguous_sleep_and_outer_capture_limit_are_rejected
exact_tolerance=host_memory::tests::pressure_clock_rejects_fractional_excess_suspend
rollback=pressure_monitor::tests::pressure_counter_rollback_cannot_seed_until_the_trusted_floor_returns
start_order=server::tests::pressure_thread_start_failure_reports_once_and_queue_responds
advisory=scheduler::admission_preview_tests::accepted_preview_keeps_rollback_and_missing_evidence_out_of_grant_authority

matches_mutant_failure() {
    grep -Fxq "test $1 ... FAILED" "$scratch/test.log" || return 1
    # Cargo also exits 101 on compilation errors. Read the assertion from the
    # named Rust test's panic message so a compiler diagnostic cannot stand in for it.
    awk -v name="$1" -v reason="$2" '
        BEGIN { quote = sprintf("%c", 39) }
        index($0, "thread " quote name quote " ") == 1 && index($0, "panicked at ") {
            if (getline > 0 && index($0, reason)) found = 1
        }
        END { exit !found }
    ' "$scratch/test.log"
}

run_case() {
    test_name=$1
    expected_status=$2
    expected_message=$3
    status=0
    if [ "$test_name" = "$reclaim" ] || [ "$test_name" = "$diagnostic" ]; then
        set -- --test m1
    else
        set -- --bin chill
    fi
    cargo test --locked --offline --jobs 1 "$@" "$test_name" -- --exact --color never \
        > "$scratch/test.log" 2>&1 || status=$?
    cat "$scratch/test.log"
    if [ "$status" -eq "$expected_status" ]; then
        if [ "$expected_status" -eq 0 ]; then
            grep -Fxq "$expected_message" "$scratch/test.log" && return 0
        elif matches_mutant_failure "$test_name" "$expected_message"; then
            printf 'Matched mutant assertion for %s (Cargo exit %s)\n' "$test_name" "$status"
            return 0
        fi
    fi
    printf 'Unexpected result for %s (exit %s)\n' "$test_name" "$status" >&2
    exit 1
}

cd "$root"
for name in "$decision" "$exploration" "$mailbox" "$namespace" "$split" "$reclaim" "$capture_time" \
    "$rounding" "$tolerance" "$bridge" "$diagnostic" "$queue_counts" "$clock_order" \
    "$uncertainty" "$exact_tolerance" "$rollback" \
    host_memory::tests::pressure_rejects_invalid_clock_order_and_timebase \
    pressure_monitor::tests::pressure_clock_rollback_or_duplicate_requires_a_new_baseline \
    "$start_order" "$advisory" \
    pressure_monitor::tests::pressure_restart_marks_old_pending_observation_and_restarts_evidence \
    pressure_monitor::tests::pressure_streaks_require_comparable_and_quiet_windows \
    pressure_monitor::tests::pressure_discards_retained_unexpected_action_or_identity \
    pressure_report::tests::pressure_retention_reads_only_regular_non_symlink_files; do
    run_case "$name" 0 "test $name ... ok"
done

# Integration tests can link target/debug/chill. Keep every mutant binary out
# of the target used by the stock build and positive tests.
export CARGO_TARGET_DIR="$scratch/mutant-target"
mkdir "$scratch/source"
cp Cargo.toml Cargo.lock "$scratch/source/"
cp -R src "$scratch/source/"
mkdir "$scratch/source/tests"
cp tests/m1.rs "$scratch/source/tests/"
cd "$scratch/source"
python3 - <<'PY'
from pathlib import Path

source = Path("src/pressure_monitor.rs")
original = source.read_bytes()
before = b"if !episode.decided\n"
after = b"if true\n"
if original.count(before) != 1:
    raise SystemExit("Could not identify the single dry-decision guard")
source.write_bytes(original.replace(before, after, 1))
PY

run_case "$decision" 101 'the first verified empty queue makes one decision'
run_case "$exploration" 101 'the finite exploration found a duplicate dry decision in one epoch'
cp "$root/src/pressure_monitor.rs" src/pressure_monitor.rs

python3 - <<'PY'
from pathlib import Path

def replace(path, old, new):
    source = Path(path)
    original = source.read_bytes()
    if original.count(old) != 1:
        raise SystemExit(f"Could not identify the mutation site in {path}")
    source.write_bytes(original.replace(old, new, 1))

replace(
    "src/server.rs",
    b"thread::Builder::new().spawn(move || {\n        pressure_report::run",
    b"let owner = sender.upgrade();\n    thread::Builder::new().spawn(move || {\n        let _owner = owner;\n        pressure_report::run",
)
PY
run_case "$mailbox" 101 'the pressure observer kept the listener mailbox open'
cp "$root/src/server.rs" src/server.rs
python3 - <<'PY'
from pathlib import Path

source = Path("src/pressure_report.rs")
original = source.read_bytes()
before = b'"pressure/monitor.json"'
if original.count(before) != 1:
    raise SystemExit("Could not identify the pressure report namespace")
source.write_bytes(original.replace(before, b'"pressure-monitor.json"', 1))
PY
run_case "$namespace" 101 'monitor output contaminated the queue job namespace'
cp "$root/src/pressure_report.rs" src/pressure_report.rs
python3 - <<'PY'
from pathlib import Path

source = Path("src/host_memory.rs")
original = source.read_bytes()
before = b"    end.check_window(start)?;\n"
if original.count(before) != 1:
    raise SystemExit("Could not identify the suspended-capture guard")
source.write_bytes(original.replace(before, b"", 1))
PY
run_case "$split" 101 'sleep-spanning capture was not rejected'
cp "$root/src/host_memory.rs" src/host_memory.rs

python3 - <<'PY'
from pathlib import Path

source = Path("src/pressure_report.rs")
original = source.read_bytes()
before = b'    reclaim_staging(report_directory, &directory).map_err(|_| "directory")?;\n'
if original.count(before) != 1:
    raise SystemExit("Could not identify staging reclaim")
source.write_bytes(original.replace(before, b"", 1))
PY
run_case "$reclaim" 101 'monitored restart kept an abandoned staging file'
cp "$root/src/pressure_report.rs" src/pressure_report.rs

python3 - <<'PY'
from pathlib import Path

source = Path("src/pressure_report.rs")
original = source.read_bytes()
epoch = b"Monitor::new(epoch, first.sampled_unix_ms, previous.as_deref())"
before = b"        monitor.observe(reading, &queue);"
after = b"        monitor.observe(Sample { sampled_unix_ms: crate::execution::now_ms(), ..reading }, &queue);"
if original.count(before) != 1 or original.count(epoch) != 1:
    raise SystemExit("Could not identify the observation and epoch timestamps")
source.write_bytes(original.replace(before, after, 1).replace(epoch,
    b"Monitor::new(epoch, crate::execution::now_ms(), previous.as_deref())", 1))
PY
run_case "$capture_time" 101 'delayed evidence was stamped at report time'
cp "$root/src/pressure_report.rs" src/pressure_report.rs

for mutant in M7a M7b M8 M9 M10 M11 M12 M13 M14 M15 M16; do
    python3 - "$mutant" <<'PY'
from pathlib import Path
import sys

mutations = {
    "M7a": ("host_memory", b"if timebase.exceeds_ns(least_suspend, MAX_SUSPEND_NS) {",
        b"if timebase.nanos(self.continuous_after) - timebase.nanos(earlier.continuous_after)"
        b" > timebase.nanos(self.awake_ticks) - timebase.nanos(earlier.awake_ticks) {"),
    "M7b": ("host_memory", b"const MAX_SUSPEND_NS: u128 = 1_000_000;",
        b"const MAX_SUSPEND_NS: u128 = u64::MAX as u128;"),
    "M8": ("host_memory/paging",
        b"let interval_ns = end.elapsed_ns_since(start).map_err(|error| match error {\n"
        b"            CaptureError::Suspended => Gap::InterSampleSuspended,\n"
        b"            other => other.into(),\n        })?;",
        b"let interval_ns = u128::from(end.mono_us().unwrap() - start.mono_us().unwrap()) * 1_000;"),
    "M9": ("pressure_report",
        b'            eprintln!("chill: pressure monitor initialization failed ({category})");\n', b""),
    "M10": ("server", b"held: jobs.len() - queued,\n                queued,",
        b"held: 0,\n                queued: 0,"),
    "M11": ("host_memory",
        b"let continuous_before = continuous();\n    let awake_ticks = awake();\n"
        b"    let continuous_after = continuous();",
        b"let awake_ticks = awake();\n    let _ = continuous();\n"
        b"    let continuous_after = continuous();\n    let continuous_before = continuous_after;"),
    "M12": ("host_memory", b"if timebase.exceeds_ns(most_suspend, MAX_SUSPEND_NS) {", b"if false {"),
    "M13": ("host_memory", b"ticks * u128::from(self.numer) > limit_ns * u128::from(self.denom)",
        b"ticks * u128::from(self.numer) / u128::from(self.denom) > limit_ns"),
    "M14": ("host_memory/paging", b"self.0 = Some(Baseline::Quarantined(floor));",
        b"self.0 = Some(Baseline::Ready(sample));"),
    "M15": ("server",
        b"let listener = start_listener()?;\n    if start_monitor().is_err() {",
        b"let monitor = start_monitor();\n    let listener = start_listener()?;\n    if monitor.is_err() {"),
    "M16": ("scheduler",
        b'        self.storage\n            .write(&id, &record)\n'
        b'            .map_err(|error| io::Error::other(format!("could not confirm acceptance: {error}")))?;\n'
        b'        if let Some((next_sampler, _)) = preview {\n'
        b'            self.admission_preview = next_sampler;\n        }',
        b'        if let Some((next_sampler, _)) = preview {\n'
        b'            self.admission_preview = next_sampler;\n        }\n'
        b'        self.storage\n            .write(&id, &record)\n'
        b'            .map_err(|error| io::Error::other(format!("could not confirm acceptance: {error}")))?;'),
}
module, before, after = mutations[sys.argv[1]]
source = Path("src", module + ".rs")
original = source.read_bytes()
if original.count(before) != 1:
    raise SystemExit(f"Could not identify {sys.argv[1]} in {source}")
source.write_bytes(original.replace(before, after, 1))
PY
    case "$mutant" in
        M7a) run_case "$rounding" 101 'rounding alone invalidated an awake capture';;
        M7b) run_case "$tolerance" 101 'one second of sleep was accepted';;
        M8) run_case "$bridge" 101 'sleep between samples was treated as a comparable window';;
        M9) run_case "$diagnostic" 101 'expected one sanitized initialization diagnostic';;
        M10) run_case "$queue_counts" 101 'the pressure observer treated held and queued work as empty';;
        M11) run_case "$clock_order" 101 'late continuous reading hid a sleep-spanning capture';;
        M12) run_case "$uncertainty" 101 'ambiguous suspension was treated as comparable';;
        M13) run_case "$exact_tolerance" 101 'fractional duration beyond the limit was accepted';;
        M14)
            run_case "$rollback" 101 'regressed counters replaced the trusted floor'
            run_case "$advisory" 101 'failed: f'
            grep -Fq 'swap_out_pages: 10' "$scratch/test.log"
            ;;
        M15) run_case "$start_order" 101 'the optional observer took the required listener thread';;
        M16)
            run_case "$advisory" 101 'left == right'
            grep -Eq '^[[:space:]]*left: Rollback$' "$scratch/test.log"
            grep -Fq 'right: Observed { window_start_mono_us: 1000000, window_us: 4000000, swap_in_pages: 0, swap_out_pages: 1 }' "$scratch/test.log"
            ;;
    esac
    cp "$root/src/host_memory.rs" "$root/src/pressure_monitor.rs" "$root/src/pressure_report.rs" \
        "$root/src/scheduler.rs" "$root/src/server.rs" src/
    cp "$root/src/host_memory/paging.rs" src/host_memory/paging.rs
done
diff -r src "$root/src"
