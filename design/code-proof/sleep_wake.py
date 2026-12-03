"""Bounded, attached macOS coordinator acceptance drill for issue 5."""

import argparse
from datetime import datetime, timezone
import fcntl
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import tempfile
import time

from probe import kill_wait, require, until
from sleep_evidence import MIN_GAP, check_parser, power_pair, read_power, sample, sleep_gap

JOBS = {"A": "a" * 32, "B": "b" * 32, "C": "c" * 32}
CODES = {"A": 23, "B": 0, "C": 24}
INTERRUPTS = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)
WAKE_GRACE = 8


def workload(job, deadline):
    # Share the teardown lock from before registration until all workload actions end.
    with open("fixture.lock", "rb") as lock:
        fcntl.flock(lock, fcntl.LOCK_SH)
        if Path("stop").exists() or sample()[1] >= deadline:
            return 125
        with open(f"{job}.start", "x") as marker:
            json.dump([os.getpid(), sample(), os.getppid(), os.getsid(0)], marker)
        if job == "A":
            # The gate closes on harness loss. A never has descendants.
            with socket.socket(socket.AF_UNIX) as gate:
                gate.settimeout(1)
                gate.connect("gate.sock")
                while sample()[1] < deadline:
                    try:
                        if gate.recv(1) == b"+":
                            break
                        return 125
                    except TimeoutError:
                        pass
                else:
                    return 125
        if job == "A":
            with open("A.end", "x") as marker:
                json.dump(sample(), marker)
        print(f"{job} stdout")
        print(f"{job} stderr", file=sys.stderr)
    return CODES[job]


def assert_no_sleep(before, after):
    gap = sleep_gap(before, after)
    require(gap < MIN_GAP, "negative control detected a suspend clock gap")
    return gap


def pause_control(daemon, argv, opts):
    before = sample()
    daemon.send_signal(signal.SIGSTOP)
    request = None
    try:
        def stopped():
            state = subprocess.run(["/bin/ps", "-o", "state=", "-p", str(daemon.pid)],
                                   capture_output=True, timeout=2, check=True).stdout
            return state.strip().startswith(b"T")

        until(stopped, "disposable coordinator did not stop")
        request = subprocess.Popen([*argv, "status", JOBS["A"]], stdout=subprocess.PIPE, **opts)
        try:
            request.wait(timeout=1.5)
        except subprocess.TimeoutExpired:
            pass
        else:
            raise RuntimeError("CLI status completed while the coordinator was stopped")
        after = sample()
        daemon.send_signal(signal.SIGCONT)
        stdout, _ = request.communicate(timeout=4)
        require(request.returncode == 0 and b" running pid=" in stdout,
                "CLI status did not recover after SIGCONT")
    finally:
        daemon.send_signal(signal.SIGCONT)
        kill_wait(request)

    gap = assert_no_sleep(before, after)
    # Mutation control on the same samples: treating stopped process time as
    # stopped host uptime must trip the negative check before power corroboration.
    try:
        assert_no_sleep(before, (after[0], before[1], after[2]))
    except RuntimeError:
        pass
    else:
        raise RuntimeError("negative control survived frozen-uptime mutation")
    print(f"PASS stopped coordinator delayed CLI status for {after[0] - before[0]:.3f}s; "
          f"suspend gap {gap:.6f}s; frozen-uptime mutation rejected")


def observe_sleep(armed, deadline, *, clock=sample, pause=time.sleep,
                  read=read_power, report=print):
    before = armed
    candidate = None
    readable = False
    next_query = 0
    while True:
        pause(0.5)
        now = clock()
        limit = deadline + WAKE_GRACE if candidate else deadline
        if before[1] < limit and sleep_gap(before, now) >= MIN_GAP:
            candidate = (before, now)
            next_query = now[1]
            limit = deadline + WAKE_GRACE
        if now[1] >= limit:
            break
        if candidate and now[1] >= next_query:
            next_query = now[1] + 2
            try:
                ok, pair = read(armed, *candidate, timeout=min(4, limit - now[1]))
            except subprocess.TimeoutExpired:
                ok, pair = False, None
            readable |= ok
            if pair and clock()[1] < limit:
                report(f"Observed pmset sleep/full wake {pair[0] - armed[2]:.1f}s/"
                       f"{pair[1] - armed[2]:.1f}s after arming; "
                       f"suspend gap {sleep_gap(*candidate):.3f}s")
                return True
        before = now
    reason = ("no suspend clock gap" if not candidate else
              "no matching full wake in pmset" if readable else "pmset evidence unavailable")
    report(f"INCONCLUSIVE physical sleep/wake ({reason})")
    return False


def check_observation_window():
    wall = datetime(2026, 1, 1, tzinfo=timezone.utc).timestamp()
    armed = (0, 0, wall)

    def row(seconds, event):
        stamp = datetime.fromtimestamp(wall + seconds, timezone.utc)
        return f"{stamp:%Y-%m-%d %H:%M:%S %z} {event}"

    sleep = row(3, "Sleep Entering Sleep state")
    full_wake = row(3604, "Wake Wake from")
    dark_wake = row(3604, "DarkWake DarkWake from")
    waking = [(2, 2, wall + 2), (3604, 4, wall + 3604),
              (3606, 6, wall + 3606), (3612, 12, wall + 3612)]

    def run(samples, rows):
        times = iter(samples)
        now = armed

        def clock():
            nonlocal now
            now = next(times)
            return now

        def read(armed, before, after, timeout):
            assert 0 < timeout <= 4
            return True, power_pair(rows, armed, before, after, now)

        return observe_sleep(armed, 4, clock=clock, pause=lambda _: None,
                             read=read, report=lambda _: None)

    assert run(waking, [sleep, full_wake])
    assert not run(waking, [sleep, dark_wake])
    assert run([*waking[:2], (3605, 5, wall + 3605), (7206, 6, wall + 7206),
                (7207, 7, wall + 7207)],
               [sleep, dark_wake, row(3605, "Sleep Entering Sleep state"),
                row(7206, "Wake DarkWake to FullWake from")])
    assert not run([(2, 2, wall + 2), (4, 4, wall + 4)], [sleep, full_wake])
    print("PASS awake-window fixtures (long sleep/full wake, DarkWake, stop-only)")


def teardown(root, daemon, gate):
    # Close admission before allowing A to leave. A late exec can only return 125.
    (root / "stop").touch()
    kill_wait(daemon)
    if gate is not None:
        gate.close()
    with (root / "fixture.lock").open("rb") as lock:
        def fixture_actions_ended():
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                return False
            return True

        until(fixture_actions_ended, "fixture workload did not release its lock")
        pids = set()
        for marker in root.glob("?.start"):
            pid, _, parent, session = json.loads(marker.read_text())
            pids.add(str(pid))
            if parent == session and daemon is not None and parent != daemon.pid:
                # The per-attempt owner is the session leader and the workload's
                # original parent. Observe its exit without signalling it.
                pids.add(str(parent))
        if pids:
            def fixtures_exited():
                result = subprocess.run(["/bin/ps", "-p", ",".join(pids), "-o", "pid="],
                                        capture_output=True, timeout=2)
                return result.returncode == 1 and not result.stdout.strip()

            until(fixtures_exited, "registered fixture process did not exit")
    require(daemon is None or daemon.poll() is not None, "coordinator not reaped")


def drill(binary, root, mode, seconds):
    argv = [binary]
    opts = dict(cwd=root, env={"CHILL_STATE_DIR": str(root)},
                stderr=subprocess.DEVNULL)
    daemon = gate = None
    (root / "fixture.lock").touch()
    deadline = sample()[1] + seconds + 30

    def cli(*args, code=0):
        result = subprocess.run([*argv, *args], **{**opts, "stderr": subprocess.PIPE},
                                stdout=subprocess.PIPE, timeout=4)
        require(result.returncode == code, f"unexpected CLI {args[0]} exit {result.returncode}")
        return result.stdout, result.stderr

    def status(job, state):
        out, err = cli("status", JOBS[job])
        require(not err and out.decode().startswith(f"{JOBS[job]} {state} "),
                f"{job} did not report {state}")

    def record(job, phase):
        saved = json.loads((root / f"{JOBS[job]}.json").read_bytes())
        actual = saved["phase"]
        require((actual == phase if isinstance(actual, str) else phase in actual),
                f"{job} durable phase is not {phase}")
        return saved["audit"]

    def submit(job):
        args = (sys.executable, "-B", str(Path(__file__).resolve()),
                "_workload", job, str(deadline))
        out, err = cli("submit", "--key", JOBS[job], "--owner", "sleep-proof", "--", *args)
        require((out, err) == (f"{JOBS[job]}\n".encode(), b""), f"{job} was not accepted")

    def empty_capture():
        return all(path.stat().st_size == 0 for pattern in ("*.out", "*.err")
                   for path in root.glob(pattern))

    def no_early_launch():
        a_pid = json.loads((root / "A.start").read_bytes())[0]
        status("A", f"running pid={a_pid}")
        status("B", "queued reason=slot-occupied")
        status("C", "cancelled")
        require(record("A", "Granted") == a and record("B", "Queued") == b
                and record("C", "Cancelled") == c, "pre-release durable state changed")
        require(empty_capture() and not any((root / name).exists()
                for name in ("A.end", "B.start", "C.start")), "idle wait produced output or work")

    try:
        with socket.socket(socket.AF_UNIX) as listener:
            listener.bind(str(root / "gate.sock"))
            listener.listen(1)
            listener.settimeout(4)
            daemon = subprocess.Popen([*argv, "serve"], stdout=subprocess.DEVNULL, **opts)
            until((root / "control.sock").exists, "coordinator socket did not appear")
            submit("A")
            gate, _ = listener.accept()
        until(lambda: b" running pid=" in cli("status", JOBS["A"])[0],
              "A did not report running")
        a = record("A", "Granted")
        submit("B")
        submit("C")
        status("C", "queued reason=slot-occupied")
        queued_c = record("C", "Queued")
        out, err = cli("cancel", JOBS["C"])
        require((out, err) == (f"{JOBS['C']} cancelled\n".encode(), b""), "C cancellation reply changed")
        b, c = record("B", "Queued"), record("C", "Cancelled")
        require(b["slot_occupied"] and queued_c["slot_occupied"]
                and a["started_ms"] <= b["submitted_ms"] <= queued_c["submitted_ms"]
                == c["submitted_ms"] <= c["finished_ms"]
                and b["granted_ms"] is None and c["granted_ms"] is None
                and c["started_ms"] is None, "pre-release audit order changed")
        no_early_launch()
        armed = sample()
        print("Ready: A running, B queued, C cancelled, fixture capture empty", flush=True)
        if mode == "negative":
            pause_control(daemon, argv, opts)
        else:
            print(f"Armed for {seconds}s of awake time. Leave normal power behavior in effect.",
                  flush=True)
            require(armed[1] + seconds + WAKE_GRACE + 8 < deadline, "setup consumed the fixture budget")
            if not observe_sleep(armed, armed[1] + seconds):
                return 2

        no_early_launch()
        release = sample()
        gate.sendall(b"+")
        for job in ("A", "B"):
            result = cli("wait", JOBS[job], code=CODES[job])
            require(result == (f"{job} stdout\n".encode(), f"{job} stderr\n".encode()),
                    f"{job} output differs")
            status(job, f"exited code={CODES[job]}")
        out, err = cli("wait", JOBS["C"], code=125)
        require(not out and err == f"chill: job {JOBS['C']}: cancelled\n".encode()
                and not (root / "C.start").exists()
                and record("C", "Cancelled") == c, "C cancellation did not remain terminal")
        end_a, end_b = record("A", "Exited"), record("B", "Exited")
        # An attempt-owner receipt replaces the scheduler's later start
        # observation with the original start timestamp.
        require(end_a["granted_ms"] == a["granted_ms"] <= end_a["started_ms"]
                <= a["started_ms"] <= end_a["finished_ms"] <= end_b["granted_ms"]
                <= end_b["started_ms"] <= end_b["finished_ms"]
                and c["finished_ms"] <= end_a["finished_ms"], "terminal durable audit order changed")
        a_end = json.loads((root / "A.end").read_text())
        b_start = json.loads((root / "B.start").read_text())[1]
        finished = sample()
        elapsed = finished[1] - release[1]
        require(release[0] <= a_end[0] <= b_start[0] <= finished[0] and elapsed <= 8,
                "fixture completion or handoff timing changed")
        print(f"PASS durable A → B order; C stayed cancelled; exact A=23/B=0/C=125; "
              f"idle capture 0 bytes; release to B start {b_start[1] - release[1]:.3f}s awake, "
              f"terminal checks {elapsed:.3f}s")
        return 0
    finally:
        handlers = {sig: signal.signal(sig, signal.SIG_IGN) for sig in INTERRUPTS}
        try:
            teardown(root, daemon, gate)
        finally:
            for sig, handler in handlers.items():
                signal.signal(sig, handler)


def interrupt(_signum, _frame):
    raise KeyboardInterrupt


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("negative", "natural", "parser"))
    parser.add_argument("binary", nargs="?")
    parser.add_argument("--seconds", type=int, default=300, help="natural awake-time window, 10–900s")
    args = parser.parse_args()
    if args.mode == "parser":
        check_parser()
        check_observation_window()
        return 0
    if sys.platform != "darwin" or not args.binary or not 10 <= args.seconds <= 900:
        parser.error("use macOS, supply a coordinator binary and choose 10–900 seconds")
    binary = str(Path(args.binary).resolve())
    for sig in INTERRUPTS:
        signal.signal(sig, interrupt)
    directory = tempfile.TemporaryDirectory(dir="/tmp", prefix="wc-sleep-")
    root = directory.name
    try:
        with directory as root:
            result = drill(binary, Path(root), args.mode, args.seconds if args.mode == "natural" else 10)
    except KeyboardInterrupt:
        print("Interrupted")
        result = 130
    require(not Path(root).exists(), "disposable state was not removed")
    print("PASS teardown: coordinator reaped, registered fixture workloads and owners gone, disposable state removed")
    if args.mode == "negative" and result == 0:
        print("PASS no physical sleep observed in stopped-process control")
    elif result == 0:
        print("PASS physical sleep and full wake independently corroborated")
    return result


if __name__ == "__main__":
    if len(sys.argv) == 4 and sys.argv[1] == "_workload":
        sys.exit(workload(sys.argv[2], float(sys.argv[3])))
    try:
        sys.exit(main())
    except RuntimeError as error:
        sys.exit(f"FAIL {error}")
    except (OSError, subprocess.SubprocessError, ValueError, KeyError, TypeError) as error:
        sys.exit(f"FAIL fixture could not complete ({type(error).__name__})")
