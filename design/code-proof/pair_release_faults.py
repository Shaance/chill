"""Drive the capacity-two scratch build through the real CLI and attempt owners."""

import json
import os
from pathlib import Path
import signal
import subprocess
import sys

from launch_windows import A, B
from probe import kill_wait, until


C, D = "c" * 32, "d" * 32
WORK = r"""
import os, pathlib, signal, sys, time
job = sys.argv[1]
path = lambda suffix: pathlib.Path(job + suffix)
def record_term(*_):
    with path(".term").open("a") as signals:
        signals.write("term\n")
signal.signal(signal.SIGTERM, record_term)
with path(".starts").open("a") as starts:
    starts.write(f"{os.getppid()} {os.getpid()}\n")
path(".ready").touch()
print(job + " output", flush=True)
print(job + " diagnostic", file=sys.stderr, flush=True)
deadline = time.monotonic() + 60
while not path(".go").exists() and time.monotonic() < deadline:
    time.sleep(.02)
raise SystemExit((23 if job == "a" else 24) if path(".go").exists() else 96)
"""


def process_info(pid):
    return subprocess.check_output(
        ["/bin/ps", "-p", str(pid), "-o", "ppid=,lstart="],
        text=True, timeout=4,
    ).split(maxsplit=1)


def cleanup_pair(root, stopped, resume, sockets, daemon, original_error):
    errors = []

    def attempt(label, action, *args):
        try:
            action(*args)
        except BaseException as error:
            errors.append((label, error))

    for label in "ab":
        attempt(f"open fixture job {label} gate", (root / f"{label}.go").touch)
    for job in sorted(stopped):
        attempt(f"resume fixture owner for {job}", resume, job)
    for sock in sockets:
        attempt(f"retire fixture owner socket {sock.name}", until,
                lambda: not sock.exists(), "fixture attempt owner retained a socket", 8)
    attempt("reap fixture daemon", kill_wait, daemon)
    if errors:
        detail = "; ".join(f"{label}: {type(error).__name__}: {error}" for label, error in errors)
        cause = original_error if original_error is not None else errors[0][1]
        raise RuntimeError(f"pair release fixture cleanup failed: {detail}") from cause


def pair_drill(client, injected, root, stage, *, mutant=False):
    root.mkdir(mode=0o700)
    opts = dict(cwd=root, env={"CHILL_STATE_DIR": str(root)})
    records = {job: root / f"{job}.json" for job in (A, B, C, D)}
    intents = {job: root / "release-intents" / job for job in (A, B)}
    cut_a, cut_b = root / f"{stage}-{A}", root / f"before-release-{B}"
    owners = {}
    stopped = set()
    sockets = {}
    daemon = None
    original_error = None

    def command(*args):
        return subprocess.run([client, *args], **opts, capture_output=True, text=True, timeout=5)

    def cli(*args, code=0, contains=""):
        result = command(*args)
        assert result.returncode == code and contains in result.stdout + result.stderr, result
        return result.stdout

    def start(binary=injected):
        process = subprocess.Popen([binary, "serve"], **opts)
        try:
            until(lambda: command("status").returncode == 0, "pair daemon did not listen")
        except BaseException:
            kill_wait(process)
            raise
        return process

    def refuse(binary, reason, unchanged):
        result = subprocess.run([binary, "serve"], **opts, capture_output=True, text=True, timeout=5)
        assert result.returncode == 125 and reason in result.stderr, result
        assert all(path.read_bytes() == before for path, before in unchanged.items())

    def saved(*paths):
        return {path: path.read_bytes() for path in paths}

    def mark(job, nonce):
        return {"id": job, "nonce": nonce}

    def offer(job):
        status = cli("status", job, contains="slot blocked")
        return status.split()[-1]

    def captures(job, label):
        files = (root / f"{job}.out", root / f"{job}.err")
        expected = (f"{label} output\n".encode(), f"{label} diagnostic\n".encode())
        until(lambda: all(file.exists() and file.read_bytes() == bytes_
                          for file, bytes_ in zip(files, expected)), "original captures missing")
        return saved(*files)

    def resume(job):
        pid, generation = owners[job]
        if os.getsid(pid) != pid or process_info(pid)[1] != generation:
            raise RuntimeError("owner generation changed")
        os.kill(pid, signal.SIGCONT)
        stopped.remove(job)

    try:
        disk_probe = root / "fixture-volume"
        check_disk = stage == "before-release" and not mutant
        if check_disk:
            disk_probe.mkdir()
            (root / "admission-policy").write_text(json.dumps({
                "volume_floor": [{"path": str(disk_probe), "min_free_bytes": 1}],
            }))
        daemon = start()
        critical = root / "fixture-critical"
        for job, label in ((A, "a"), (B, "b")):
            if job == B:
                # A's exact owner is already running. This is an occupied-slot
                # recovery fixture, so first-slot pressure must not block B.
                critical.touch()
                if check_disk:
                    blocked = "f" * 32
                    disk_probe.rmdir()
                    cli("submit", "--key", blocked, "--", "/usr/bin/touch", "--", "disk.started")
                    until(lambda: "admission_wait=unknown" in cli("status", blocked),
                          "occupied slot did not enforce the missing volume floor")
                    row = json.loads((root / f"{blocked}.json").read_bytes())
                    assert row["phase"] == "Queued" and "nonce" not in row
                    cli("cancel", blocked, contains="cancelled")
                    assert not (root / "disk.started").exists()
                    disk_probe.mkdir()
            cli("submit", "--key", job, "--", sys.executable, "-c", WORK, label)
            until(lambda: (root / f"{label}.ready").exists(), f"job {label} did not run")
            grant = json.loads(records[job].read_bytes())
            nonce_prefix = bytes(grant["nonce"]).hex()[:10]
            sockets[job] = root / f"o-{nonce_prefix}"
            assert sockets[job].is_socket()
            owner, child = map(int, (root / f"{label}.starts").read_text().split())
            parent, generation = process_info(owner)
            assert int(parent) == daemon.pid and owner != daemon.pid
            assert os.getsid(owner) == owner and os.getpgid(child) == child
            assert os.getsid(child) == owner
            owners[job] = (owner, generation)
            until(lambda: "running" in cli("status", job), f"owner {label} was not reachable")
        a_output = captures(A, "a")
        b_output = captures(B, "b")
        a_grant, b_grant = (json.loads(records[job].read_bytes()) for job in (A, B))
        assert a_grant["phase"] == b_grant["phase"] == "Granted"
        assert len(a_grant["nonce"]) == len(b_grant["nonce"]) == 16
        assert a_grant["nonce"] != b_grant["nonce"]
        assert "paired_grant" not in a_grant
        assert b_grant["paired_grant"] == {
            "slot": "second", "peer_id": A, "peer_nonce": a_grant["nonce"],
        }
        critical.unlink()
        before_cancel = saved(records[B]) | b_output
        cli("cancel", A, contains="cancel_requested=term signalled")
        until((root / "a.term").exists, "exact live cancel never reached A")
        cli("cancel", A, contains="cancel_requested=term signalled")
        assert not (root / "b.term").exists() and saved(*before_cancel) == before_cancel
        assert "cancelling" in cli("status", A) and "running" in cli("status", B)
        for job in (C, D):
            cli("submit", "--key", job, "--", "/usr/bin/touch", "--", f"{job}.started")
        queue = cli("status")
        assert queue.index(f"{C} queued") < queue.index(f"{D} queued"), queue
        assert all(not (root / f"{job}.started").exists() for job in (C, D))

        if stage == "before-release" and not mutant:
            # Check the old unmarked image and mismatched links before the
            # supplied stock C=1 build rejoins the unchanged actual pair.
            snapshot = saved(*records.values()) | a_output | b_output
            kill_wait(daemon)
            legacy_b = dict(b_grant)
            del legacy_b["paired_grant"]
            records[B].write_text(json.dumps(legacy_b))
            refuse(client, "multiple unresolved launches", saved(*snapshot))
            records[B].write_text(json.dumps(dict(b_grant, nonce=a_grant["nonce"])))
            refuse(client, "duplicate launch nonce", saved(*snapshot))
            wrong_nonce = list(a_grant["nonce"])
            wrong_nonce[-1] ^= 1
            bad_link = dict(b_grant["paired_grant"], peer_nonce=wrong_nonce)
            records[B].write_text(json.dumps(dict(b_grant, paired_grant=bad_link)))
            refuse(client, "invalid paired launch grant", saved(*snapshot))
            records[B].write_bytes(snapshot[records[B]])

            daemon = start(client)
            cli("status", A, contains="cancelling")
            cli("status", B, contains="running")
            for job in (C, D):
                cli("status", job, contains="abandoned")
                assert not (root / f"{job}.started").exists()
            third = "e" * 32
            cli("submit", "--key", third, "--", "/usr/bin/touch", "--", "stock-third.started")
            cli("status", third, contains="queued")
            third_record = json.loads((root / f"{third}.json").read_bytes())
            assert third_record["phase"] == "Queued" and "nonce" not in third_record
            assert not (root / "stock-third.started").exists()
            held = [records[A], records[B], *a_output, *b_output]
            assert saved(*held) == {path: snapshot[path] for path in held}

            kill_wait(daemon)
            daemon = start()
            for job, expected in ((A, "cancelling"), (B, "running")):
                cli("status", job, contains=expected)
            cli("status", third, contains="abandoned")
            assert not (root / "stock-third.started").exists()

        for job, (owner, generation) in owners.items():
            assert os.getsid(owner) == owner and process_info(owner)[1] == generation
            stopped.add(job)
            os.kill(owner, signal.SIGSTOP)
        until(lambda: "slot blocked" in cli("status", A), "A had no offer")
        until(lambda: "slot blocked" in cli("status", B), "B had no offer")
        a_offer, b_offer = offer(A), offer(B)

        cut_b.touch()
        cli("release", B, b_offer, code=125, contains="injected")
        assert json.loads(intents[B].read_bytes()) == mark(B, b_grant["nonce"])
        cut_a.touch()
        if stage == "cleanup-intent":
            cli("release", A, a_offer, contains="slot-released")
        else:
            cli("release", A, a_offer, code=125, contains="injected")
        assert intents[A].exists() and intents[B].exists(), "two exact release intents did not coexist"
        assert json.loads(intents[A].read_bytes()) == mark(A, a_grant["nonce"])
        assert json.loads(intents[B].read_bytes()) == mark(B, b_grant["nonce"])
        assert "release" not in json.loads(records[B].read_bytes())
        released_a = records[A].read_bytes()
        assert ("release" in json.loads(released_a)) == (stage != "before-release")

        kill_wait(daemon)
        if stage == "after-release":
            refuse(injected, "injected error after rename", saved(*intents.values(), *records.values()))

        cut_a.unlink()
        if stage == "before-release":
            legacy = root / "release-intent"
            expected_a = intents[A].read_bytes()
            b_unchanged = saved(intents[B], records[B])
            legacy.write_text("invalid legacy ID")
            refuse(injected, "32 lowercase hexadecimal", saved(legacy, intents[A], records[A]) | b_unchanged)
            legacy.write_text(A)
            intents[A].write_text(json.dumps({"id": A}))
            refuse(injected, "missing field", saved(legacy, intents[A], records[A]) | b_unchanged)
            wrong_nonce = list(a_grant["nonce"])
            wrong_nonce[-1] ^= 1
            intents[A].write_text(json.dumps(mark(A, wrong_nonce)))
            refuse(injected, "release intent does not match grant",
                   saved(legacy, intents[A], records[A]) | b_unchanged)
            # Start migration from only the old A marker and independent keyed B.
            intents[A].unlink()
            failed_migration = root / f"after-intent-{A}"
            failed_migration.touch()
            refuse(injected, "injected error after intent rename",
                   saved(legacy, records[A]) | b_unchanged)
            failed_migration.unlink()
            # Leave the real post-rename image intact, including both A markers.
            coexisting = saved(legacy, intents[A], intents[B])
            assert coexisting[legacy] == A.encode()
            assert coexisting[intents[A]] == expected_a and coexisting[intents[B]] == b_unchanged[intents[B]]

        daemon = start()
        if stage == "before-release":
            assert saved(*b_unchanged) == b_unchanged
            assert not (root / "release-intent").exists()
            assert json.loads(intents[A].read_bytes()) == mark(A, a_grant["nonce"])
            cli("release", A, a_offer, code=1, contains="stale release offer")
            a_offer = offer(A)
            cli("release", A, a_offer, contains="slot-released")
        else:
            assert records[A].read_bytes() == released_a
        assert not intents[A].exists() and intents[B].exists()
        b_unchanged = saved(records[B], intents[B]) | b_output
        confirmed_a = json.loads(records[A].read_bytes())["release"]
        fresh_b = offer(B)

        cli("release", B, a_offer, code=1, contains="stale release offer")
        cli("release", A, a_offer, contains="slot-released")
        cli("cancel", A, code=125, contains="cannot cancel (launch-unknown)")
        (root / A / "receipt").write_text(json.dumps([mark(B, b_grant["nonce"]), "NotLaunched"]))
        cli("status", A, contains="launch-unknown")
        assert saved(*b_unchanged) == b_unchanged and offer(B) == fresh_b
        assert not (root / "b.term").exists()
        for job in (C, D):
            cli("status", job, contains="abandoned")
            assert not (root / f"{job}.started").exists()

        (root / "a.go").touch()
        resume(A)
        until(lambda: "exited code=23" in cli("status", A), "original A receipt was not adopted")
        for _ in range(2):
            replay = command("wait", A)
            assert (replay.returncode, replay.stdout, replay.stderr) == (23, "a output\n", "a diagnostic\n")
        assert json.loads(records[A].read_bytes())["release"] == confirmed_a
        assert saved(*a_output) == a_output and saved(*b_unchanged) == b_unchanged
        assert offer(B) == fresh_b

        cut_b.unlink()
        cli("release", B, fresh_b, contains="slot-released")
        assert not intents[B].exists()
        (root / "b.go").touch()
        resume(B)
        until(lambda: "exited code=24" in cli("status", B), "original B receipt was not adopted")
        replay_b = command("wait", B)
        assert (replay_b.returncode, replay_b.stdout, replay_b.stderr) == (24, "b output\n", "b diagnostic\n")
        assert not (root / "b.term").exists() and saved(*b_output) == b_output
        assert (root / "a.term").read_text() == "term\n"
        for file in ("a.starts", "b.starts"):
            assert len((root / file).read_text().splitlines()) == 1
        print(f"PASS pair {stage}: independent recovery, identity, outputs and queued FIFO order")
    except BaseException as error:
        original_error = error
        raise
    finally:
        cleanup_pair(root, stopped, resume, sockets.values(), daemon, original_error)
