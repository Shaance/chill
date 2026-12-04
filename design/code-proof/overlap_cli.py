"""Exercise configured overlap through real CLI, scheduler, and attempt owners."""

import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import tempfile

from launch_windows import A, B, UNKNOWN as C, build, replace_once
from overlap_fixture import cleanup, spawn_submit
from probe import kill_wait, until


D = f"{4:032x}"
TEST_BUDGET_INTERACTIVE = 200
TEST_BUDGET_SERVER = 250
GRANT_CAPTURE = """pub fn read_resources() -> Resources {
    capture(Duration::from_millis(100), true)
}"""
FIXTURE_CAPTURE = """pub fn read_resources() -> Resources {
    use std::sync::atomic::{AtomicU32, Ordering};
    static STEP: AtomicU32 = AtomicU32::new(0);
    static SWAP_OUT_PAGES: AtomicU32 = AtomicU32::new(0);
    let tick = STEP.fetch_add(1, Ordering::Relaxed) + 1;
    let out_pages = if std::path::Path::new("paging-blocked").is_file() {
        let delta = 1 + tick % 2;
        SWAP_OUT_PAGES.fetch_add(delta, Ordering::Relaxed) + delta
    } else {
        SWAP_OUT_PAGES.load(Ordering::Relaxed)
    };
    let nanos = u64::from(tick) * 1_000_000_000;
    Resources {
        memory: Sample {
            level: Some(if std::path::Path::new("warn-pressure").is_file() {
                Level::Warning
            } else {
                Level::Normal
            }),
            clock: Ok(ClockStamp {
                awake_ticks: nanos,
                continuous_before: nanos,
                continuous_after: nanos,
                timebase: Timebase { numer: 1, denom: 1 },
            }),
            sampled_unix_ms: 1_000 + u64::from(tick),
            swap: Some(SwapCounters {
                page_bytes: 4096,
                in_pages: u64::from(100 + 3 * tick - (tick % 2)),
                out_pages: u64::from(out_pages),
            }),
        },
        cpu: Some(CpuTicks([(100 + tick) * tick, 10 * tick, 0, 0])),
    }
}"""
PATH_INSPECTION = """fn inspect_search_path(path: &Path) -> io::Result<fs::Metadata> {
    fs::symlink_metadata(path)
}"""
STALLED_INSPECTION = """fn inspect_search_path(path: &Path) -> io::Result<fs::Metadata> {
    if path.parent().and_then(Path::file_name) == Some(OsStr::new("blocked-prefix")) {
        let root = std::env::current_dir()?;
        fs::write(root.join("lookup-entered"), b"")?;
        let deadline = Instant::now() + Duration::from_secs(15);
        while !root.join("lookup-continue").is_file() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        if !root.join("lookup-continue").is_file() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "fixture probe stayed blocked"));
        }
    }
    fs::symlink_metadata(path)
}"""
WORK = """#!/bin/sh
{entry_check}[ "$#" -eq {argument_count} ] &&
    [ "$1" = "--offline" ] && [ "$2" = "--locked" ] &&
    [ "$3" = "--jobs" ] && [ "$4" = "2" ] &&
    [ "$5" = "--bin" ] && [ "$6" = "{bin_name}" ] &&
    [ "$7" = "--target-dir" ] && [ "$8" = {target} ] || exit 96
{feature_check}
[ "$FIXTURE_LABEL" = "{label}" ] || exit 97
printf '%s\n' "$$" >> starts
printf '%s\n' "{label} output"
printf '%s\n' "{label} error" >&2
: > ready
attempts=0
while [ ! -f go ] && [ "$attempts" -lt 400 ]; do
    /bin/sleep .05
    attempts=$((attempts + 1))
done
[ -f go ] || exit 95
exit {exit_code}
"""
SNAPSHOT_INCUMBENT = """IFS= read -r incumbent < {record} || [ -n "$incumbent" ] || exit 94
printf '%s' "$incumbent" > incumbent-at-start.json || exit 94
"""


def require_incumbent_exit_at_start(snapshot, nonce, outcome):
    incumbent = json.loads(snapshot.read_bytes())
    phase = incumbent["phase"]
    assert (
        incumbent.get("nonce") == nonce
        and isinstance(phase, dict)
        and phase.get("Exited", {}).get("outcome") == outcome
    ), "successor entered before the original surviving incumbent's exit was adopted"


def require_compared_inputs(reading, min_idle, *, paging_denied=False):
    fields = dict(field.split("=", 1) for field in reading.split() if "=" in field)
    tick = int(fields["advice_checked_at_ms"]) - 1000
    assert tick >= 2, reading
    # Independently derive the between-capture deltas from the capture number
    # on this specific answer. An adjacent capture uses different operands.
    idle = 99 + 2 * tick
    expected = {
        "advice_paging_window_us": 1_000_000,
        "advice_paging_page_bytes": 4096,
        "advice_swap_in_pages": 2 if tick % 2 else 4,
        "advice_swap_out_pages": (1 + tick % 2) if paging_denied else 0,
        "advice_max_swap_in_bytes_per_sec": 16384,
        "advice_max_swap_out_bytes_per_sec": 0,
    }
    if paging_denied:
        assert fields.get("advice_cpu") == "not_compared", reading
        assert "advice_cpu_idle_ticks" not in fields, reading
    else:
        expected.update(advice_cpu_idle_ticks=idle, advice_cpu_total_ticks=idle + 10,
                        advice_min_cpu_idle_basis_points=min_idle)
    for name, value in expected.items():
        assert fields.get(name) == str(value), (name, value, reading)
    return tick


def drill(binary, root, profile, budget, min_idle, *, deferred=None, concurrent=False,
          stall=False, first_job=A, unsupported_option=False, observe=False,
          restart_observe=False):
    root.mkdir(mode=0o700)
    search = root / "bin"
    search.mkdir()
    cargo = search / "cargo"
    cargo.symlink_to("/bin/sh")
    before = [root / f"empty-prefix-{n:02}" for n in range(12)]
    after = [root / f"empty-tail-{n:02}" for n in range(27)]
    for directory in before + after:
        directory.mkdir()
    blocked_prefix = root / "blocked-prefix"
    if stall:
        blocked_prefix.mkdir()
        shadow = blocked_prefix / "cargo"
        shadow.write_text('#!/bin/sh\nexec /bin/sh "$@"\n')
        shadow.chmod(0o700)
    if observe and deferred == "pressure":
        (root / "warn-pressure").touch()
    if observe and deferred == "paging":
        (root / "paging-blocked").touch()
    scratch = (2**64 - 2) // 2 if observe and deferred == "disk_below_floor" else 1
    policy = {
        "volume_floor": [{"path": str(root), "min_free_bytes": 1}],
        "overlap": {
            "cargo": str(cargo),
            "max_jobs": 2,
            "build": {"memory_bytes": 100, "scratch_bytes": scratch},
            "check": {"memory_bytes": 100, "scratch_bytes": 1},
            "profile": {profile: {
                "memory_budget_bytes": budget,
                "margin_bytes": 50,
                "min_cpu_idle_basis_points": min_idle,
                "max_swap_in_bytes_per_sec": 16384,
                "max_swap_out_bytes_per_sec": 0,
            }},
        },
    }
    if observe:
        policy["overlap"]["mode"] = "observe"
    if restart_observe:
        policy["overlap"]["mode"] = "grant"
    (root / "admission-policy").write_text(json.dumps(policy))
    jobs = {A: ("a", 7), B: ("b", 9)}
    if stall or restart_observe:
        jobs[C] = ("c", 11)
    if restart_observe:
        jobs[D] = ("d", 13)
    second_job = B if first_job == A else A
    # The successor snapshots its incumbent's adopted result at entry.
    if restart_observe:
        entry_witness = (D, second_job)
    elif observe and deferred == "eligible":
        entry_witness = (second_job, first_job)
    else:
        entry_witness = None
    bin_names = {"a": "log-reader", "b": "feed-cli", "c": "tag-index", "d": "feed-refresh"}
    target_dirs = {label: root / f"target {label}" for label, _ in jobs.values()}
    for job, (label, code) in jobs.items():
        cwd = root / label
        cwd.mkdir()
        expects_feature = unsupported_option and label == "b"
        entry_check = ""
        if entry_witness is not None and job == entry_witness[0]:
            incumbent = root / f"{entry_witness[1]}.json"
            entry_check = SNAPSHOT_INCUMBENT.format(record=shlex.quote(str(incumbent)))
        (cwd / "build").write_text(WORK.format(
            entry_check=entry_check,
            label=label, exit_code=code, bin_name=bin_names[label],
            target=shlex.quote(str(target_dirs[label])),
            argument_count=10 if expects_feature else 8,
            feature_check='[ "$9" = "--features" ] && [ "${10}" = "extra" ] || exit 98'
            if expects_feature else "",
        ))

    def route(label, shadow=False):
        cwd = root if label is None else root / label
        prefix = [blocked_prefix] if shadow else []
        entries = prefix + before + [search, cwd, Path("/usr/bin"), Path("/bin")] + after
        assert shadow or (len(entries) == 43 and entries[12] == search)
        env = {
            "CHILL_STATE_DIR": str(root),
            "PATH": os.pathsep.join(map(str, entries)),
        }
        if label is not None:
            env["FIXTURE_LABEL"] = label
        return dict(cwd=cwd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

    def command(*args, timeout=8):
        return subprocess.run([binary, *args], **route(None), timeout=timeout)

    def start(job, *, shadow=False):
        label, _ = jobs[job]
        argv = ["cargo", "build", "--offline", "--locked", "--jobs", "2",
                "--bin", bin_names[label], "--target-dir", str(target_dirs[label])]
        if unsupported_option and job == B:
            argv.extend(["--features", "extra"])
        return spawn_submit(clients, job, binary, argv, **route(label, shadow))

    def status(job):
        reply = command("status", job)
        assert reply.returncode == 0, reply
        return reply.stdout

    def record(job):
        return json.loads((root / f"{job}.json").read_bytes())

    def ungranted(job, phase):
        saved = record(job)
        assert saved["phase"] == phase and "nonce" not in saved and "paired_grant" not in saved
        assert not (root / job / "receipt").exists()
        assert not (root / jobs[job][0] / "starts").exists()

    def ready(job):
        label, _ = jobs[job]
        return (root / label / "ready").exists() and "running" in status(job)

    def open_gate(job):
        label, _ = jobs[job]
        (root / label / "go").touch()

    clients = {}
    original = None
    daemon = subprocess.Popen([binary, "serve"], cwd=root, env={"CHILL_STATE_DIR": str(root)})

    def accepted(child):
        stdout, stderr = child.communicate(timeout=8)
        assert child.returncode == 0, (stdout, stderr, child.returncode)

    def result(job, grant):
        label, code = jobs[job]
        for _ in range(2):
            reply = command("wait", job)
            assert (reply.returncode, reply.stdout, reply.stderr) == (
                code, f"{label} output\n", f"{label} error\n",
            ), reply
        identity, receipt = json.loads((root / job / "receipt").read_bytes())
        assert identity == {"id": job, "nonce": grant["nonce"]}
        assert receipt["Exited"]["outcome"] == {"Exit": code}
        assert len((root / label / "starts").read_text().splitlines()) == 1

    def paired(first_id, second_id):
        first, second = record(first_id), record(second_id)
        assert first["phase"] == second["phase"] == "Granted"
        assert "paired_grant" not in first
        assert second["paired_grant"] == {
            "peer_id": first_id, "peer_nonce": first["nonce"], "slot": "second",
        }
        assert first["nonce"] != second["nonce"] and ready(first_id) and ready(second_id)
        assert ((root / jobs[first_id][0] / "starts").read_bytes()
                != (root / jobs[second_id][0] / "starts").read_bytes())

    try:
        until(lambda: command("status").returncode == 0, "no overlap fixture listener")
        first_client = start(first_job)
        if concurrent:
            second_client = start(second_job)
            accepted(first_client)
            accepted(second_client)
            for job in (A, B):
                until(lambda: ready(job), "concurrent eligible workload did not reach its gate", 8)
            order = (B, A) if "paired_grant" in record(A) else (A, B)
            paired(*order)
        else:
            accepted(first_client)
            until(lambda: ready(first_job), "first workload never reached its gate", 8)
            second_client = start(second_job, shadow=stall)
            if stall:
                until((root / "lookup-entered").exists, "earlier PATH lookup did not stall", 8)
                # A real new eligible request and an ordinary status call still
                # pass through the listener while the preceding lookup is stuck.
                assert ready(A) and second_client.poll() is None
                accepted(start(C))
                until(lambda: ready(C), "other lookup did not get an ingress slot", 8)
                paired(A, C)
                assert second_client.poll() is None
                (root / "lookup-continue").touch()
                accepted(second_client)
                third_grant = record(C)
                open_gate(C)
                result(C, third_grant)
            else:
                accepted(second_client)
                if deferred is None:
                    until(lambda: ready(second_job), "second ordered workload did not reach its gate", 8)
                    paired(first_job, second_job)

        first = record(first_job)
        if deferred is not None:
            label = "second_slot_advice" if observe else "overlap_wait"
            reading = ""

            def expected_decision(decision):
                nonlocal reading
                reading = status(second_job)
                return f"{label}={decision}" in reading

            until(lambda: expected_decision(deferred), "expected profile decision not observed", 8)
            second = record(second_job)
            assert first["phase"] == "Granted" and "paired_grant" not in first
            problem = "observe mode consumed a second grant" if observe else "deferred contender acquired a grant"
            assert second["phase"] == "Queued" and "nonce" not in second, problem
            assert not (root / jobs[second_job][0] / "starts").exists() and ready(first_job)
            if observe:
                assert "advice_checked_at_ms=" in reading
                assert "admission_wait=" not in reading and "overlap_wait=" not in reading
                assert "second_slot_advice" not in second["audit"], "an observation wrote a queued row"
                if deferred in ("eligible", "paging", "pressure"):
                    expected_pressure = "warning" if deferred == "pressure" else "normal"
                    assert f"advice_pressure={expected_pressure}" in reading
                else:
                    assert "advice_pressure=" not in reading
                if deferred == "eligible":
                    require_compared_inputs(reading, min_idle)
                elif deferred == "paging":
                    denied_tick = require_compared_inputs(reading, min_idle, paging_denied=True)
                    # Keep the denial available until status has seen it.
                    (root / "paging-blocked").unlink()
                    until(lambda: expected_decision("eligible"),
                          "expected a fresh fitting comparison after paging cleared", 8)
                    assert require_compared_inputs(reading, min_idle) > denied_tick
                    ungranted(second_job, "Queued")
                else:
                    assert "advice_paging=not_compared" in reading and "advice_cpu=not_compared" in reading
        else:
            second = record(second_job)

        if restart_observe:
            accepted(start(C))
            assert " queued " in status(C)
            ungranted(C, "Queued")
            kill_wait(daemon)
            policy["overlap"]["mode"] = "observe"
            (root / "admission-policy").write_text(json.dumps(policy))
            try:
                daemon = subprocess.Popen([binary, "serve"], cwd=root, env={"CHILL_STATE_DIR": str(root)})
            except BaseException:
                print(
                    "Replacement scheduler launch unconfirmed; cleanup tracks only the original daemon.",
                    file=sys.stderr,
                )
                raise

            def replacement_listens():
                if daemon.poll() is not None:
                    raise RuntimeError("replacement scheduler exited before readiness")
                try:
                    return command("status", timeout=1).returncode == 0
                except subprocess.TimeoutExpired:
                    return False

            # Workload ready files predate the replacement listener.
            until(replacement_listens, "replacement scheduler did not listen", 8)
            until(lambda: ready(first_job) and ready(second_job), "original pair was not rejoined", 8)
            paired(first_job, second_job)
            assert record(first_job)["nonce"] == first["nonce"]
            assert record(second_job)["nonce"] == second["nonce"]
            assert "abandoned (daemon stopped before launch)" in status(C)
            ungranted(C, "Abandoned")
            assert command("wait", C).returncode == 125
            accepted(start(D))
            queued = status(D)
            assert " queued " in queued
            assert "second_slot_advice=" not in queued, "Observe advised while both original grants were held"
            ungranted(D, "Queued")

        finishing_checked_at = None
        if observe and deferred == "paging":
            receipt = root / first_job / "receipt"
            assert not receipt.exists() and not receipt.is_symlink(), receipt
            try:
                # Keep the real owner in finishing until its advice is observed.
                receipt.mkdir()
                open_gate(first_job)
                until(lambda: " saving-result " in status(first_job),
                      "incumbent did not enter the finishing window", 8)
                until(lambda: expected_decision("holder_not_running"),
                      "Observe did not reevaluate beside the finishing incumbent", 8)
                assert "second_slot_advice=holder_not_running" in reading.split(), reading
                finishing_checked_at = int(reading.split("advice_checked_at_ms=", 1)[1].split()[0])
                held = record(first_job)
                assert receipt.is_dir() and held["phase"] == "Granted" and held["nonce"] == first["nonce"]
                ungranted(second_job, "Queued")
            finally:
                if receipt.is_dir():
                    receipt.rmdir()
        else:
            open_gate(first_job)
        if restart_observe:
            result(first_job, first)
            assert record(first_job)["nonce"] == first["nonce"]
            until(lambda: "second_slot_advice=incumbent_estimate_unavailable" in status(D),
                  "Observe did not evaluate the queued successor beside the surviving grant", 8)
            assert ready(second_job)
            assert record(second_job)["nonce"] == second["nonce"]
            ungranted(D, "Queued")
        if deferred is not None:
            until(lambda: ready(second_job), "denied workload did not run after first settled", 8)
            second = record(second_job)
            assert second["phase"] == "Granted" and "paired_grant" not in second
        open_gate(second_job)
        if not restart_observe:
            result(first_job, first)
        result(second_job, second)
        if restart_observe:
            assert record(second_job)["nonce"] == second["nonce"]
            until(lambda: ready(D), "fresh successor did not run after both incumbents settled", 8)
            successor = record(D)
            assert successor["phase"] == "Granted" and "paired_grant" not in successor
            assert successor["nonce"] not in (first["nonce"], second["nonce"])
            open_gate(D)
            result(D, successor)
            ungranted(C, "Abandoned")
        if entry_witness is not None:
            started, incumbent = entry_witness
            grant = first if incumbent == first_job else second
            snapshot = root / jobs[started][0] / "incumbent-at-start.json"
            require_incumbent_exit_at_start(snapshot, grant["nonce"], {"Exit": jobs[incumbent][1]})
        if observe:
            retained = status(second_job)
            audit = record(second_job)["audit"].get("second_slot_advice")
            evidence = (retained, audit)
            assert audit is not None, evidence
            parts = [part.split("=", 1) for part in retained.split()
                     if part.startswith(("advice_", "second_slot_advice=")) and "=" in part]
            fields = dict(parts)
            assert len(fields) == len(parts), evidence
            check = audit["check"]
            finishing = {"decision": "deferred", "reason": "holder_not_running"}
            expected_retained = "eligible" if deferred == "paging" else deferred
            if check == finishing:
                # Settling the owner may replace the earlier measured decision.
                expected_retained = "holder_not_running"
                assert audit["inputs"] == {} and "pressure" not in audit, evidence
                assert fields == {
                    "second_slot_advice": "holder_not_running",
                    "advice_checked_at_ms": str(audit["checked_at_ms"]),
                    "advice_paging": "not_compared",
                    "advice_cpu": "not_compared",
                }, evidence
            else:
                expected_check = {"decision": expected_retained}
                if expected_retained not in ("eligible", "disk_below_floor"):
                    expected_check = {"decision": "deferred", "reason": expected_retained}
                assert check == expected_check, evidence
            if finishing_checked_at is not None:
                assert check == finishing and audit["checked_at_ms"] == finishing_checked_at, evidence
            assert fields.get("second_slot_advice") == expected_retained, evidence
            assert fields.get("advice_checked_at_ms") == str(audit["checked_at_ms"]), evidence
            if expected_retained == "eligible":
                require_compared_inputs(retained, min_idle)
        until(lambda: not list(root.glob("o-*")), "terminal attempt owner socket retained", 8)
    except BaseException as error:
        original = error
        raise
    finally:
        gates = [root / "lookup-continue", *(root / label / "go" for label, _ in jobs.values())]
        cleanup(root, gates, clients, daemon, original, command=command)
    if observe:
        source = "injected host reading" if deferred in ("eligible", "paging", "pressure") else "before host probe"
        print(f"PASS {root.name}: advice={deferred} ({source}), one grant during contention, contender ran once after release")
    elif restart_observe:
        print(f"PASS {root.name}: original grants replayed, old queue abandoned, fresh first grant after both settled")
    else:
        print(f"PASS {root.name}: exact two results and scoped grant ordering")


def main():
    if len(sys.argv) != 1:
        raise SystemExit("usage: overlap_cli.py")
    repo = Path(__file__).resolve().parents[2]
    root = Path(tempfile.mkdtemp(dir="/tmp", prefix="chill-overlap-"))
    try:
        copy = root / "source"
        copy.mkdir()
        for name in ("Cargo.toml", "Cargo.lock"):
            shutil.copy2(repo / name, copy)
        shutil.copytree(repo / "src", copy / "src")
        # Replace the grant-only capture and exercise a blocked PATH lookup.
        # The scheduler, launch and custody code are shared across every arm.
        replace_once(copy / "src/host_memory.rs", GRANT_CAPTURE, FIXTURE_CAPTURE)
        replace_once(copy / "src/overlap.rs", PATH_INSPECTION, STALLED_INSPECTION)
        binary = build(copy, target=copy / "target")
        drill(binary, root / "fitting", "server", TEST_BUDGET_SERVER, 5000, concurrent=True)
        drill(binary, root / "log-reader-first", "server", TEST_BUDGET_SERVER, 5000)
        drill(binary, root / "feed-cli-first", "server", TEST_BUDGET_SERVER, 5000, first_job=B)
        drill(binary, root / "budget-denial", "interactive", TEST_BUDGET_INTERACTIVE, 5000,
              deferred="reserve_budget")
        drill(binary, root / "cpu-denial", "server", TEST_BUDGET_SERVER, 9500,
              deferred="cpu_headroom")
        drill(binary, root / "stalled-path", "server", TEST_BUDGET_SERVER, 5000,
              deferred="candidate_unclassified", stall=True)
        drill(binary, root / "unsupported-option", "server", TEST_BUDGET_SERVER, 5000,
              deferred="candidate_unclassified", unsupported_option=True)
        for decision in ("eligible", "paging", "pressure", "disk_below_floor", "candidate_unclassified"):
            drill(binary, root / f"observe-{decision}", "server", TEST_BUDGET_SERVER, 5000,
                  deferred=decision, observe=True, unsupported_option=decision == "candidate_unclassified")
        drill(binary, root / "restart-grant-to-observe", "server", TEST_BUDGET_SERVER, 5000,
              restart_observe=True)
    except BaseException:
        print(f"Retained overlap fixture for diagnosis: {root}", file=sys.stderr)
        raise
    else:
        shutil.rmtree(root)


if __name__ == "__main__":
    main()
