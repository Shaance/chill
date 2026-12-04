"""Probe the lifetime of an isolated process group with a sole child reaper."""

import errno
import os
import select
import signal
import sys
import time
from contextlib import ExitStack, contextmanager

CASE_SECONDS = 5
CHILD = """
import os, select, signal, sys

mode = sys.argv[1]
if mode == "helper":
    os.close(1)
    os.close(2)
if not select.select([0], [], [], 10)[0] or os.read(0, 1) != b"q":
    os._exit(125)
if mode == "signal":
    os.kill(os.getpid(), signal.SIGTERM)
    os._exit(126)
os._exit(23 if mode == "exit" else 0)
"""


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def until_ready(check, deadline, description):
    while time.monotonic() < deadline:
        result = check()
        if result is not None:
            return result
        time.sleep(0.01)
    raise TimeoutError(description)


def reap_ready(pid):
    waited, status = os.waitpid(pid, os.WNOHANG)
    return os.waitstatus_to_exitcode(status) if waited else None


def pipe(stack):
    reader, writer = os.pipe()
    return (
        stack.enter_context(open(reader, "rb", buffering=0)),
        stack.enter_context(open(writer, "wb", buffering=0)),
    )


@contextmanager
def member(mode, outputs, pgid=0):
    """Own one direct child and its release pipe."""
    with ExitStack() as stack:
        child_input, release = pipe(stack)
        pid = os.posix_spawn(
            sys.executable,
            [sys.executable, "-I", "-c", CHILD, mode],
            os.environ,
            file_actions=[
                (os.POSIX_SPAWN_DUP2, source.fileno(), target)
                for target, source in enumerate((child_input, *outputs))
            ],
            setpgroup=pgid,
            setsigmask=(),
            setsigdef=(signal.SIGTERM,),
        )
        try:
            child_input.close()
            yield pid, release
        finally:
            # A consumed child may already have a recycled PID. Check the
            # direct child relationship before sending any cleanup signal.
            try:
                status = reap_ready(pid)
            except ChildProcessError:
                pass
            else:
                if status is None:
                    try:
                        os.kill(pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass  # The child may have exited since the nonblocking wait.
                    until_ready(
                        lambda: reap_ready(pid),
                        time.monotonic() + CASE_SECONDS,
                        f"cleanup did not reap {mode} child",
                    )


def observe(pid):
    return os.waitid(os.P_PID, pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)


def query_group(pgid):
    try:
        os.killpg(pgid, 0)
    except OSError as exc:
        if exc.errno in (errno.EPERM, errno.ESRCH):
            return errno.errorcode[exc.errno]
        raise
    return "0"


def probe(mode, expected_code, expected_status, expected_exit):
    deadline = time.monotonic() + CASE_SECONDS
    with ExitStack() as stack:
        stdout, child_output = pipe(stack)
        stderr, child_error = pipe(stack)
        outputs = (child_output, child_error)
        leader, release = stack.enter_context(member(mode, outputs))
        live_group = query_group(leader)
        require(live_group == "0", f"live leader group query returned {live_group}")
        if mode == "exit":
            helper, release_helper = stack.enter_context(member("helper", outputs, leader))
            require(os.getpgid(helper) == leader, "helper did not join the leader's group")
        for writer in outputs:
            writer.close()

        if sys.platform == "darwin":
            waited, _, _ = os.wait4(leader, os.WNOHANG)
            require(waited == 0, "wait4 reaped the leader before its release")
        release.write(b"q")
        first = until_ready(lambda: observe(leader), deadline, "leader did not exit")
        require(
            (first.si_pid, first.si_code, first.si_status) == (leader, expected_code, expected_status),
            f"{mode}: unexpected leader exit {first}",
        )
        try:
            second = observe(leader)
        except ChildProcessError as exc:
            raise RuntimeError("second waitid returned ECHILD: first wait consumed exit") from exc
        require(second == first, f"{mode}: exit observation changed from {first} to {second}")

        if mode == "exit":
            for stream in (stdout, stderr):
                ready, _, _ = select.select([stream], [], [], max(0, deadline - time.monotonic()))
                require(ready and stream.read(1) == b"", "expected EOF on both capture pipes")
            require(observe(helper) is None, "helper exited before the pipe EOF check")
            live_group = query_group(leader)
            require(live_group == "0", f"live helper group query returned {live_group}")
            require(observe(helper) is None, "helper exited during the live group query")
            print("capture: both pipes EOF, leader exited, helper still alive, group query=0")
            release_helper.write(b"q")
            require(
                until_ready(lambda: reap_ready(helper), deadline, "helper did not exit") == 0,
                "unexpected helper exit",
            )

        zombie_group = query_group(leader)
        require(zombie_group in ("0", "EPERM"), f"{mode}: zombie-only group returned {zombie_group}")
        if sys.platform == "darwin":
            waited, status, usage = os.wait4(leader, os.WNOHANG)
            require(waited == leader, "wait4 did not reap the exact observed leader")
            require(usage.ru_maxrss > 0, "wait4 reported no positive max RSS")
            reaped = os.waitstatus_to_exitcode(status)
            reaper = "wait4"
            print(f"{mode}: Darwin wait4 peak RSS={usage.ru_maxrss} bytes")
        else:
            reaped = reap_ready(leader)
            reaper = "waitpid"
        require(reaped == expected_exit, f"{mode}: {reaper} returned {reaped}, expected {expected_exit}")
        reaped_group = query_group(leader)
        require(reaped_group == "ESRCH", f"{mode}: group query after reap returned {reaped_group}")
        try:
            reap_ready(leader)
        except ChildProcessError:
            pass
        else:
            raise RuntimeError(f"{mode}: waitpid should report ECHILD after one reap")

        print(
            f"{mode}: waitid twice matched (code={first.si_code}, status={first.si_status}), "
            f"zombie-only group={zombie_group}, {reaper} exit={reaped}, "
            f"group after reap={reaped_group}, second waitpid=ECHILD"
        )


if __name__ == "__main__":
    if not hasattr(os, "waitid"):
        sys.exit("os.waitid required (Python 3.13+ on macOS)")
    signal.signal(signal.SIGCHLD, signal.SIG_DFL)
    print(f"{sys.platform}, Python {sys.version.split()[0]}", flush=True)
    probe("exit", os.CLD_EXITED, 23, 23)
    probe("signal", os.CLD_KILLED, signal.SIGTERM, -signal.SIGTERM)
