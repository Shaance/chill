"""Measure scheduler and owner during a held group, and check bounded fork progress."""

import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
from typing import NamedTuple

CLEAN, HELD = ("a" * 32, "b" * 32)
FORKS = 40
FORK_INTERVAL = 0.05
SAMPLE_SECONDS = 3
HELD_LEADER = """
import os, time
if os.fork() == 0:
    os.close(1)
    os.close(2)
    with open("helper-closed", "w") as marker:
        marker.write(str(os.getpid()))
    directory = os.getcwd()
    for _ in range(200):
        if not os.path.isdir(directory) or os.path.exists("release-helper"):
            os._exit(0)
        time.sleep(0.05)
    os._exit(124)
os._exit(23)
"""


class ProcessStat(NamedTuple):
    pid: int
    state: str
    parent: int
    group: int
    session: int
    user_ticks: int
    system_ticks: int
    start_ticks: int


def process_stat(pid):
    # Strip comm before indexing fields. It can contain spaces and parentheses.
    fields = Path(f"/proc/{pid}/stat").read_text().rsplit(") ", 1)[1].split()
    return ProcessStat(pid, fields[0], int(fields[1]), int(fields[2]), int(fields[3]),
                       int(fields[11]), int(fields[12]), int(fields[19]))


def held_pair(scheduler_pid, leader_pid, helper_pid, binary):
    leader = process_stat(leader_pid)
    assert leader.state == "Z" and leader.group == leader.pid, "owner lost the zombie leader pin"
    owner = process_stat(leader.parent)
    assert owner.parent == scheduler_pid and owner.pid == owner.group == owner.session == leader.session, (
        "zombie leader's parent is not the scheduler's attempt-owner child"
    )
    owner_proc = Path(f"/proc/{owner.pid}")
    assert (owner_proc / "exe").samefile(binary)
    assert (owner_proc / "cmdline").read_bytes().split(b"\0")[1:] == [b"--internal-attempt-owner", b""]
    helper = process_stat(helper_pid)
    assert helper.group == leader.group and helper.session == owner.session and helper.state not in ("Z", "X", "x"), (
        "pipe-closed helper no longer holds the fixture group"
    )
    scheduler = process_stat(scheduler_pid)
    assert scheduler.state not in ("Z", "X", "x") and owner.state not in ("Z", "X", "x"), (
        "CPU sample requires live processes"
    )
    return scheduler, owner, leader, helper


def report_cpu(label, before, after, elapsed):
    assert (before.pid, before.start_ticks) == (after.pid, after.start_ticks), "CPU sample identity changed"
    assert elapsed > 0 and before.user_ticks >= 0 and before.system_ticks >= 0
    user = after.user_ticks - before.user_ticks
    system = after.system_ticks - before.system_ticks
    assert user >= 0 and system >= 0, "process CPU counters regressed"
    hz = os.sysconf("SC_CLK_TCK")
    assert hz > 0
    print(f"{label} (PID {before.pid}): {user + system} CPU ticks "
          f"(user={user}, system={system}) over {elapsed:.3f}s (CLK_TCK={hz})", flush=True)


def group_progress(binary):
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="wc-linux-") as tmp:
        root = Path(tmp)
        opts = {"cwd": root, "env": {"CHILL_STATE_DIR": tmp}}

        def cli(*args, timeout=4):
            return subprocess.run([binary, *args], **opts, capture_output=True, text=True, timeout=timeout)

        with subprocess.Popen([binary, "serve"], **opts) as daemon:
            try:
                deadline = time.monotonic() + 4
                while not (root / "control.sock").exists():
                    assert time.monotonic() < deadline and daemon.poll() is None
                    time.sleep(0.01)
                started = time.monotonic()
                idle = process_stat(daemon.pid)
                time.sleep(SAMPLE_SECONDS)
                report_cpu("idle scheduler", idle, process_stat(daemon.pid), time.monotonic() - started)

                # The unrelated fork producer has at most one child outstanding.
                with subprocess.Popen([sys.executable, str(Path(__file__).resolve()), "forker"], cwd=root,
                                      stdout=subprocess.PIPE, text=True) as pressure:
                    deadline = time.monotonic() + 1
                    while not (root / "forking").exists():
                        assert time.monotonic() < deadline and pressure.poll() is None
                        time.sleep(0.01)
                    started = time.monotonic()
                    result = cli("run", "--key", CLEAN, "--", "/bin/echo", "clean", timeout=1.5)
                    elapsed = time.monotonic() - started
                    assert (result.returncode, result.stdout, result.stderr) == (0, "clean\n", ""), result
                    assert pressure.poll() is None, "completion occurred after the fork producer exited"
                    assert pressure.communicate(timeout=3)[0].strip() == str(FORKS)
                    assert pressure.returncode == 0
                    print(f"clean CLI result in {elapsed * 1000:.1f}ms during "
                          f"{FORKS} serial forks paced at {FORK_INTERVAL:.2f}s "
                          f"(CLI timeout 1.5s)", flush=True)

                cli("submit", "--key", HELD, "--", sys.executable, "-c", HELD_LEADER).check_returncode()
                deadline = time.monotonic() + 4
                leader_pid = None
                marker = root / "helper-closed"
                while True:
                    if leader_pid is None:
                        status = cli("status", HELD)
                        leader_pid = next((int(word[4:]) for word in status.stdout.split()
                                           if word.startswith("pid=")), None)
                    if leader_pid and marker.exists() and process_stat(leader_pid).state == "Z":
                        if helper := marker.read_text().strip():
                            break
                    assert time.monotonic() < deadline, "group did not reach the pipe-closed hold"
                    time.sleep(0.01)
                helper_pid = int(helper)
                started = time.monotonic()
                before = held_pair(daemon.pid, leader_pid, helper_pid, binary)
                time.sleep(SAMPLE_SECONDS)
                after = held_pair(daemon.pid, leader_pid, helper_pid, binary)
                elapsed = time.monotonic() - started
                assert all((first.pid, first.start_ticks) == (last.pid, last.start_ticks)
                           for first, last in zip(before, after)), (
                    "held-group process identity changed"
                )
                print(f"held group: scheduler={daemon.pid}, owner={before[1].pid}, "
                      f"zombie leader={leader_pid}, live pipe-closed helper={helper_pid}", flush=True)
                report_cpu("held scheduler", before[0], after[0], elapsed)
                report_cpu("held attempt owner", before[1], after[1], elapsed)
                assert "running pid=" in cli("status", HELD).stdout
                (root / "release-helper").touch()
                result = cli("wait", HELD)
                assert (result.returncode, result.stdout, result.stderr) == (23, "", ""), result
                print("held group released with leader exit 23 (CLI timeout 4s)", flush=True)
            finally:
                (root / "release-helper").touch()
                daemon.kill()
                daemon.wait(timeout=4)


if __name__ == "__main__":
    if sys.argv[1] == "forker":
        for index in range(FORKS):
            pid = os.fork()
            if pid == 0:
                os._exit(0)
            assert os.waitpid(pid, 0) == (pid, 0)
            if index == 0:
                Path("forking").touch()
            time.sleep(FORK_INTERVAL)
        print(FORKS)
    else:
        group_progress(str(Path(sys.argv[1]).resolve(strict=True)))
