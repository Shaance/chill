"""Run the hosted Clippy step as one ordinary, keyed Chill job."""

import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

from probe import require, until


CLIPPY = ("cargo", "clippy", "--all-targets", "--locked", "--", "-D", "warnings")


def terminal_status(invoke, key):
    if not key.is_file():
        return None
    job = key.read_bytes().strip()
    if not re.fullmatch(rb"[0-9a-f]{32}", job):
        return None
    reply = invoke("status", "--key-file", key)
    if reply.returncode or not reply.stdout.startswith(job + b" "):
        return None
    line = reply.stdout.splitlines()[0][len(job) + 1:]
    outcome = re.match(rb"(exited code=([0-9]+)|signaled signal=([0-9]+))(?: |$)", line)
    if outcome:
        normal, signal = outcome.groups()[1:]
        code = int(normal) if normal is not None else 128 + int(signal)
        complete = not line[outcome.end():].startswith(
            (b"output-truncated", b"output-incomplete", b"output-expired")
        )
        return code, complete
    if line.split(b" ", 1)[0] in (b"spawn-failed", b"abandoned", b"cancelled"):
        return 125, False
    return None


def run(built):
    root = Path(tempfile.mkdtemp(prefix="chill-ci-", dir="/tmp"))
    state, key, cli = root / "q", root / "clippy.key", root / "chill"
    env = dict(os.environ, CHILL_STATE_DIR=str(state))
    env.pop("WORKSTATION_COORDINATOR_STATE_DIR", None)
    daemon = primary = exit_code = None
    spawn_attempted = submission_attempted = False
    settled = None

    def invoke(*args, capture=True, timeout=3):
        return subprocess.run(
            [cli, *args], env=env, capture_output=capture, timeout=timeout,
        )

    def ready():
        require(daemon.poll() is None, "the owned Chill daemon exited before readiness")
        if (state / "control.sock").exists():
            reply = invoke("status")
            return reply.returncode == 0 and not reply.stdout.strip()
        return False

    try:
        state.mkdir(mode=0o700)
        shutil.copy2(built, cli)
        spawn_attempted = True
        daemon = subprocess.Popen([cli, "serve"], env=env)
        until(ready, "the owned Chill daemon did not become ready")
        submission_attempted = True
        # The ordinary keyed run submits once and waits with both streams attached.
        result = invoke("run", "--key-file", key, "--", *CLIPPY, capture=False, timeout=None)
        settled = terminal_status(invoke, key)
        require(settled is not None, "Chill did not confirm a terminal Clippy result")
        require(settled[0] == result.returncode, "Chill wait did not replay the Clippy exit")
        exit_code = result.returncode
        if not settled[1]:
            message = "Chill did not retain complete Clippy output"
            require(exit_code != 0, message)
            print(message, file=sys.stderr)
        return exit_code
    except BaseException as error:
        primary = error
        raise
    finally:
        try:
            require(not spawn_attempted or daemon is not None, "daemon launch custody is unknown")
            if submission_attempted and settled is None:
                settled = terminal_status(invoke, key)
            require(not submission_attempted or settled is not None, "Clippy job settlement is unknown")
            if daemon is not None:
                until(lambda: not list(state.glob("o-*")), "Clippy attempt owner did not retire")
                if daemon.poll() is None:
                    daemon.terminate()
                daemon.wait(timeout=4)
            shutil.rmtree(root)
        except BaseException as error:
            pid = daemon.pid if daemon is not None else "unknown"
            note = f"Chill cleanup unresolved: {error}; kept {root}; daemon PID {pid}; key {key}"
            if primary is None and not exit_code:
                raise RuntimeError(note) from error
            print(note, file=sys.stderr)


if __name__ == "__main__":
    raise SystemExit(run(Path(sys.argv[1]).resolve(strict=True)))
