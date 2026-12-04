"""Exercise a rejected TERM through the unmodified Darwin CLI and durable result."""

import array
import errno
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time

JOB = "a" * 32
LEGACY = "b" * 32
LEADER = """
import array, os, socket
with socket.socket(socket.AF_UNIX) as peer:
    peer.connect("capture.sock")
    peer.sendmsg([str(os.getpid()).encode()],
                 [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array("i", [1]))])
os._exit(23)
"""


def probe(binary):
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="wc-term-") as tmp, \
            socket.socket(socket.AF_UNIX) as listener:
        root = Path(tmp)
        listener.bind(str(root / "capture.sock"))
        listener.listen()
        listener.settimeout(4)
        opts = {"cwd": root, "env": {"CHILL_STATE_DIR": tmp}}

        def cli(*args):
            return subprocess.run([binary, *args], **opts, capture_output=True, text=True, timeout=4)

        for restart in (False, True):
            with subprocess.Popen([binary, "serve"], **opts) as daemon:
                try:
                    deadline = time.monotonic() + 4
                    while True:
                        with socket.socket(socket.AF_UNIX) as connection:
                            try:
                                connection.connect(str(root / "control.sock"))
                                break
                            except (FileNotFoundError, ConnectionRefusedError):
                                assert time.monotonic() < deadline and daemon.poll() is None
                        time.sleep(0.01)
                    if not restart:
                        result = cli("submit", "--key", JOB, "--", sys.executable, "-c", LEADER)
                        assert result.returncode == 0, result
                        # The harness holds one writer, preserving the daemon's wait pin
                        # while the sole group member becomes a zombie.
                        fds = array.array("i")
                        conn, _ = listener.accept()
                        with conn:
                            conn.settimeout(4)
                            data, ancillary, _, _ = conn.recvmsg(32, socket.CMSG_SPACE(fds.itemsize))
                        for level, kind, payload in ancillary:
                            assert (level, kind) == (socket.SOL_SOCKET, socket.SCM_RIGHTS)
                            fds.frombytes(payload)
                        assert len(fds) == 1
                        with os.fdopen(fds[0], "wb"):
                            pgid = int(data)
                            deadline = time.monotonic() + 4
                            while True:
                                try:
                                    os.killpg(pgid, 0)
                                except PermissionError as error:
                                    assert error.errno == errno.EPERM
                                    break
                                assert time.monotonic() < deadline, "group never became zombie-only"
                                time.sleep(0.01)
                            for _ in range(2):
                                result = cli("cancel", JOB)
                                assert result.returncode == 125 and "no-signalable-member" in result.stderr, result
                        result = cli("wait", JOB)
                        assert (result.returncode, result.stdout, result.stderr) == (23, "", ""), result
                    result = cli("cancel", JOB)
                    assert result.returncode == 125 and "no-signalable-member" in result.stderr, result
                    status = cli("status", JOB)
                    assert status.returncode == 0 and "exited code=23 cancel_requested=term no-signalable-member" in status.stdout, status
                    record = json.loads((root / f"{JOB}.json").read_text())
                    phase = record["phase"]["Exited"]
                    assert phase["cancel_requested"] == "term_no_signalable_member", phase
                    if restart:
                        result = cli("cancel", LEGACY)
                        assert result.returncode == 125 and "acceptance-unknown" in result.stderr, result
                finally:
                    daemon.kill()
                    daemon.wait(timeout=4)
                    (root / "control.sock").unlink(missing_ok=True)
            if not restart:
                phase["cancel_requested"] = "term"
                del record["audit"]
                # The synthetic legacy row represents a separate launch.
                record["nonce"][-1] ^= 1
                (root / f"{LEGACY}.json").write_text(json.dumps(record))
    print("Darwin zombie-only group query: EPERM; live and terminal retries exit 125, durable leader exit 23")


if __name__ == "__main__":
    probe(str(Path(sys.argv[1]).resolve(strict=True)))
