"""Fault and SIGKILL drill against a disposable copy of the current Rust runtime."""

from contextlib import contextmanager
import hashlib
import json
from pathlib import Path
import shutil
import subprocess as sp
import sys
import tempfile
import time

from launch_windows import build
from probe import until


ACTIVE, TARGET, NEXT, UNKNOWN = (f"{num:032x}" for num in range(1, 5))
PERSIST = "    temp.persist(path)?;"
REPLAY_SYNC = "        self.directory.sync_all()\n    }\n\n    pub fn root"
REPLAY_SYNC_FAULT = '''        if self.root.join("replay-sync-fault").exists() {
            return Err(io::Error::other("injected final replay directory sync failure"));
        }
''' + REPLAY_SYNC
FAULT_HOOK = '''    let injected = if data.windows(b"\\"phase\\":\\"Cancelled\\"".len())
            .any(|part| part == b"\\"phase\\":\\"Cancelled\\"") {
            fs::read_to_string(path.with_extension("cancel-fault")).unwrap_or_default()
        } else {
            String::new()
        };
        if injected == "exit-before-rename" {
            // Simulate abrupt loss of the daemon with its synced temp file still present.
            std::process::exit(82);
        }
        if injected == "before" {
            return Err(io::Error::other("injected cancellation failure before rename"));
        }
        temp.persist(path)?;
        if injected == "after" {
            return Err(io::Error::other("injected cancellation failure after persist"));
        }'''


def instrument(repo, copy):
    for name in ("Cargo.toml", "Cargo.lock"):
        shutil.copy2(repo / name, copy)
    shutil.copytree(repo / "src", copy / "src")
    for name in ("scheduler.rs", "storage.rs", "client.rs", "history.rs"):
        source = (copy / "src" / name).read_bytes()
        print(f"source sha256 {name} {hashlib.sha256(source).hexdigest()}", flush=True)
    storage = copy / "src" / "storage.rs"
    code = storage.read_text()
    assert code.count(PERSIST + "\n    directory.sync_all()") == 1
    assert code.count(REPLAY_SYNC) == 1
    storage.write_text(code.replace(PERSIST, FAULT_HOOK).replace(REPLAY_SYNC, REPLAY_SYNC_FAULT))
    return build(copy)


@contextmanager
def fixture_root():
    root = Path(tempfile.mkdtemp(dir="/tmp", prefix="wc-fault-"))
    try:
        yield root
    except BaseException:
        print(f"retained cancellation fixture: {root}", file=sys.stderr)
        raise
    else:
        shutil.rmtree(root)


def drill(binary, stage, restart):
    with fixture_root() as root:
        opts = {"cwd": root, "env": {"CHILL_STATE_DIR": str(root)}}
        gate = root / "gate"
        fault = root / f"{TARGET}.cancel-fault"
        replay_fault = root / "replay-sync-fault"
        target_record = root / f"{TARGET}.json"
        target_path = ("--key", TARGET, "--", "/bin/sh", "-c", "echo launch >> target-marker")
        hold = (
            "printf 'before\\n'; printf 'diagnostic\\n' >&2; "
            ": > active-started; i=0; while [ ! -e gate ] && [ \"$i\" -lt 1000 ]; do "
            "/bin/sleep 0.01; i=$((i + 1)); done; "
            "printf 'after\\n'; exit 7"
        )
        stage_name = "before rename" if stage == "before" else "after persist"
        daemon = None

        def check(*args, code=0, out="", err=""):
            result = sp.run([binary, *args], **opts, capture_output=True, text=True, timeout=4)
            assert result.returncode == code and out in result.stdout and err in result.stderr, (args, result)
            return result

        def await_file(name):
            deadline = time.monotonic() + 4
            while not (root / name).exists():
                if time.monotonic() >= deadline:
                    raise RuntimeError(f"fixture timed out waiting for {name}")
                time.sleep(0.01)

        def start():
            nonlocal daemon
            daemon = sp.Popen([binary, "serve"], **opts, stderr=sp.PIPE, text=True)
            deadline = time.monotonic() + 3
            while time.monotonic() < deadline and daemon.poll() is None:
                result = sp.run([binary, "status", UNKNOWN], **opts, capture_output=True, text=True, timeout=1)
                if result.returncode == 125 and "unknown job ID" in result.stderr:
                    return
                time.sleep(0.01)
            raise RuntimeError("fixture daemon did not become ready")

        def stop():
            nonlocal daemon
            daemon.kill()
            assert daemon.wait(timeout=3) == -9, daemon.stderr.read()
            daemon.stderr.close()
            daemon = None

        def wait_active():
            active = check("wait", ACTIVE, code=7)
            assert (active.stdout, active.stderr) == ("before\nafter\n", "diagnostic\n"), active

        def stop_fixture():
            if daemon is not None:
                if daemon.poll() is None:
                    stop()
                else:
                    print(daemon.stderr.read(), file=sys.stderr)
                    daemon.stderr.close()

        def record_version():
            info = target_record.stat()
            return info.st_ino, info.st_mtime_ns, info.st_ctime_ns, target_record.read_bytes()

        verified = False
        try:
            start()
            check("submit", "--key", ACTIVE, "--", "/bin/sh", "-c", hold)
            await_file("active-started")
            check("status", ACTIVE, out="running pid=")
            check("submit", *target_path)
            check("status", TARGET, out="queued")
            fault.write_text(stage)
            if stage == "exit-before-rename":
                check("cancel", TARGET, code=125, err="could not be confirmed")
                assert daemon.wait(timeout=3) == 82
                daemon.stderr.close()
                daemon = None
                assert list(root.glob(".record-*")), "the crash did not leave a real temp record"
                start()
                assert not list(root.glob(".record-*")), "replay left the interrupted temp record"
                check("status", TARGET, out=f"{TARGET} abandoned")
                check("run", *target_path, code=125, err="abandoned")
                assert not (root / "target-marker").exists()
                print("daemon exit before rename: replay removed leftover temp file and abandoned target", flush=True)
                verified = True
                return
            check("cancel", TARGET, code=125, err=f"injected cancellation failure {stage_name}")
            assert json.loads(target_record.read_text())["phase"] == (
                "Queued" if stage == "before" else "Cancelled"
            )
            check("status", TARGET, out="cancellation-pending")
            check("run", *target_path, code=125, err="cancellation-pending")
            check("status", ACTIVE, out="running pid=")

            if restart:
                stop()  # Kill before another successful record write can sync the directory.
                fault.unlink()
                if stage == "after":
                    original = record_version()
                    stale_socket = (root / "control.sock").stat().st_ino
                    replay_fault.touch()
                    refusal = check("serve", code=125, err="injected final replay directory sync failure")
                    assert refusal.stdout == "" and (root / "control.sock").stat().st_ino == stale_socket
                    assert record_version() == original
                    replay_fault.unlink()
                start()
                check("status", ACTIVE, out="running pid=")
                gate.touch()
                terminal = "abandoned" if stage == "before" else "cancelled"
                check("status", TARGET, out=f"{TARGET} {terminal}")
                if terminal == "abandoned":
                    check("cancel", TARGET, code=125, err="job was abandoned")
                else:
                    check("cancel", TARGET, out=f"{TARGET} cancelled")
                    assert record_version() == original
                    print("post-rename withdrawal: failed final sync refused startup; successful replay preserved record",
                          flush=True)
                check("run", *target_path, code=125, err=terminal)
            else:
                check("cancel", TARGET, code=125, err=f"injected cancellation failure {stage_name}")
                check("submit", "--key", NEXT, "--", "/bin/echo", "next ran")
                check("status", NEXT, out="queued")
                gate.touch()
                wait_active()
                successor = check("wait", NEXT)
                assert successor.stdout == "next ran\n", successor
                check("status", TARGET, out="cancellation-pending")
                fault.unlink()
                check("status", TARGET, out="cancellation-pending")
                check("cancel", TARGET, out=f"{TARGET} cancelled")
                check("run", *target_path, code=125, err="cancelled")
                original = record_version()
                stop()
                start()
                check("status", TARGET, out=f"{TARGET} cancelled")
                assert record_version() == original
                terminal = "cancelled; active output and successor completed"

            assert not (root / "target-marker").exists()
            assert all(not (root / f"{TARGET}.{ext}").exists() for ext in ("out", "err"))
            print(f"{stage_name} / {'SIGKILL and reopen' if restart else 'explicit retry'}: "
                  f"{terminal}; zero target launches", flush=True)
            verified = True
        finally:
            try:
                try:
                    gate.touch(exist_ok=True)
                    if verified:
                        if restart:
                            wait_active()
                        # All launched jobs have adopted receipts. Each owner
                        # removes its socket only after joining its publisher.
                        until(lambda: not list(root.glob("o-*")), "fixture owners did not retire")
                finally:
                    stop_fixture()
            except Exception as error:
                if verified:
                    raise
                print(f"fixture teardown also failed: {error}", file=sys.stderr)


if __name__ == "__main__":
    repo = Path(__file__).resolve().parents[2]
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="wc-fault-src-") as scratch:
        binary = instrument(repo, Path(scratch))
        for stage in ("before", "after"):
            drill(binary, stage, restart=False)
            drill(binary, stage, restart=True)
        drill(binary, "exit-before-rename", restart=True)
