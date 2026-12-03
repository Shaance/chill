"""Exercise the launch fence through the actual chill CLI."""

import fcntl
import json
import os
from pathlib import Path
import socket
import signal
import subprocess
import sys
import tempfile
import time


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def until(predicate, message, seconds=4):
    deadline = time.monotonic() + seconds
    while not predicate():
        require(time.monotonic() < deadline, message)
        time.sleep(0.02)


def hold(root):
    # The probe launcher can die without leaving an unbounded child or a descendant.
    gate = root / "release"
    # Closing the append flushes this invocation's marker before it can block.
    with (root / "a.starts").open("a") as starts:
        starts.write("start\n")
    with (root / "a.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        (root / "a.owner").write_text(f"{os.getppid()} {os.getsid(0)}")
        (root / "a.pid").write_text(str(os.getpid()))
        (root / "a.lock-ready").touch()
        until(lambda: gate.exists() or not root.exists(), "A's gate expired", seconds=15)
    (root / "a.finished").touch()


def observe_overlap(root, marker):
    with (root / "a.lock").open("a") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            result = "overlap"
        else:
            result = "clear"
        (root / marker).write_text(result)


def kill_wait(process):
    if process is not None and process.poll() is None:
        process.kill()
        process.wait(timeout=4)


def check_start_marker(root):
    root.mkdir()
    invocation = [sys.executable, str(Path(__file__).resolve()), "hold", str(root)]
    starts = root / "a.starts"
    children = []
    try:
        children.append(subprocess.Popen(invocation))
        until((root / "a.lock-ready").exists, "first A did not acquire its lock")
        children.append(subprocess.Popen(invocation))
        until(lambda: starts.read_text() == "start\nstart\n",
              "duplicate A did not record its start while blocked")
        require(all(child.poll() is None for child in children) and not (root / "a.finished").exists(),
                "the duplicate was observed only after A finished")
        print("PASS duplicate A records a start while the first A holds the lock", flush=True)
    finally:
        (root / "release").touch()
        try:
            for child in children:
                require(child.wait(timeout=4) == 0, "start marker control workload failed")
        finally:
            for child in children:
                kill_wait(child)


def check_restart(binary, root):
    options = {"cwd": root, "env": {"CHILL_STATE_DIR": str(root)}}
    probe = [sys.executable, str(Path(__file__).resolve())]
    daemon = None
    caller = None

    def cli(*args):
        return subprocess.run([binary, *args], capture_output=True, text=True, timeout=4, **options)

    def ok(*args):
        result = cli(*args)
        require(result.returncode == 0, f"{args[0]} exited {result.returncode}: {result.stderr}")
        return result.stdout.strip()

    def start_daemon():
        nonlocal daemon
        daemon = subprocess.Popen([binary, "serve"], **options)

        def serving():
            require(daemon.poll() is None, "serve exited before readiness")
            try:
                with socket.socket(socket.AF_UNIX) as connection:
                    connection.connect(str(root / "control.sock"))
            except (FileNotFoundError, ConnectionRefusedError):
                return False
            return True

        until(serving, "control socket did not become ready")

    args_a = ("submit", "--key-file", "a.key", "--", *probe, "hold", str(root))
    args_b = ("submit", "--key-file", "b.key", "--", *probe, "observe", str(root), "b.started")
    args_q = ("submit", "--key-file", "q.key", "--", *probe, "observe", str(root), "q.started")
    starts = root / "a.starts"
    try:
        start_daemon()
        rival = cli("serve")
        require(rival.returncode == 125 and "already owns" in rival.stderr, "second daemon acquired state")
        caller = subprocess.Popen([binary, "run", *args_a[1:]], stdout=subprocess.DEVNULL, **options)
        until((root / "a.lock-ready").exists, "A never acquired its workload lock")
        require(caller.poll() is None, "client exited before the disconnect test")
        kill_wait(caller)
        require(caller.returncode < 0, "client did not die while A was running")
        a_id = (root / "a.key").read_text().strip()
        require("running pid=" in ok("status", a_id), "live scheduler did not observe A")
        durable_a = root / f"{a_id}.json"
        grant = json.loads(durable_a.read_text())
        require(grant["phase"] == "Granted" and grant["audit"]["granted_ms"] is not None,
                "A has no durable grant record")
        q_id = ok(*args_q)
        require("queued reason=slot-occupied" in ok("status", q_id), "second pre-crash request did not queue")
        print("PASS one daemon, A survives lost caller with durable grant, Q queued", flush=True)

        owner, session = map(int, (root / "a.owner").read_text().split())
        require(owner == session and owner != daemon.pid,
                "A did not report its dedicated owner as its session leader")
        kill_wait(daemon)
        # Losing only the scheduler now reattaches. Kill this fixture’s owner
        # too to exercise an unresolved grant without a real receipt.
        os.kill(owner, signal.SIGKILL)
        require(not (root / "a.finished").exists(), "A exited before the restart test")
        start_daemon()
        report = ok("status", a_id)
        require(any(word in report for word in ("cannot_verify", "launch-unknown")) and "finished_ms=" not in report, "A lost its uncertain status")
        require("abandoned" in ok("status", q_id) and not (root / "q.started").exists(),
                "the old queue ran after restart")
        require(ok(*args_a) == a_id, "same-key retry changed A's identity")
        require(starts.read_text() == "start\n", "same-key retry relaunched A")
        require(json.loads(durable_a.read_text()) == grant, "restart or retry rewrote A's durable grant")
        print("PASS A cannot be verified after owner loss, same-key retry leaves one start, Q abandoned", flush=True)

        fresh = cli(*args_b)
        if fresh.returncode == 0:
            b_id = fresh.stdout.strip()
            ok("wait", b_id)
            observation = (root / "b.started").read_text()
            raise RuntimeError(f"fresh B started beside unresolved A; B observed {observation}")
        require(fresh.returncode == 125 and a_id in fresh.stderr and "launch-unknown" in fresh.stderr,
                "B was refused for a reason other than A's unresolved grant")
        b_id = (root / "b.key").read_text().strip()
        require(not (root / f"{b_id}.json").exists(), "B was accepted durably despite refusal")
        print("PASS fresh B refused while orphan A is live", flush=True)

        (root / "release").touch()
        until((root / "a.finished").exists, "A did not leave its workload")
        refused = cli(*args_b)
        require(refused.returncode == 125 and a_id in refused.stderr and "launch-unknown" in refused.stderr,
                "A finishing independently freed the slot without reconciled evidence")
        require(not (root / "b.started").exists(), "B spawned after A finished without reconciliation")
        require(starts.read_text() == "start\n", "duplicate A start found after A finished")
        print("PASS exactly one A start and no automatic regrant after A finishes", flush=True)
    finally:
        try:
            kill_wait(caller)
            (root / "release").touch()
            if starts.exists():
                until((root / "a.finished").exists, "A cleanup failed")
        finally:
            kill_wait(daemon)


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "hold":
        hold(Path(sys.argv[2]))
    elif len(sys.argv) == 4 and sys.argv[1] == "observe":
        observe_overlap(Path(sys.argv[2]), sys.argv[3])
    elif len(sys.argv) == 2:
        # Keep the pathname within the macOS Unix socket limit.
        with tempfile.TemporaryDirectory(prefix="wc-proof-", dir="/tmp") as directory:
            binary = str(Path(sys.argv[1]).resolve(strict=True))
            root = Path(directory)
            check_start_marker(root / "marker-control")
            check_restart(binary, root)
    else:
        raise SystemExit(f"usage: {sys.argv[0]} PATH_TO_CHILL")
