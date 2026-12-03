"""Inject release write faults into a scratch copy, then exercise stock CLI clients."""

import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile

from launch_windows import A, B, build, replace_once
from probe import kill_wait, until


def drill(client, injected, root, stage, restart):
    root.mkdir(mode=0o700)
    opts = dict(cwd=root, env={"CHILL_STATE_DIR": str(root)})
    record = root / f"{A}.json"
    intent = root / "release-intent"
    fault = root / stage

    def cli(*args, code=0, contains=""):
        result = subprocess.run([client, *args], **opts, capture_output=True, text=True, timeout=4)
        assert result.returncode == code and contains in result.stdout + result.stderr, result
        return result.stdout

    def start():
        return subprocess.Popen([injected, "serve"], **opts)

    def ready():
        result = subprocess.run([client, "status", A], **opts, capture_output=True, text=True, timeout=4)
        return result.stdout if result.returncode == 0 else False

    daemon = None
    try:
        retained = [f"{n:032x}" for n in range(16, 32)] if stage == "before-sync" else []
        if retained:
            daemon = start()
            until(lambda: (root / "control.sock").exists(), "fixture listener missing")
            for id in retained:
                assert cli("run", "--key", id, "--", "/usr/bin/printf", "retained") == "retained"
            kill_wait(daemon)
        record.write_text(json.dumps({"fingerprint": "legacy", "phase": "Granted"}))
        daemon = start()
        until(ready, "fault fixture did not start")
        offer = cli("status", A).split()[-1]
        fault.touch()
        visible = stage == "after-release"
        decision = None
        marker_inode = None
        for _ in range(2):
            cli("release", A, offer, code=125, contains="injected")
            saved = record.read_bytes()
            assert ("release" in json.loads(saved)) == visible
            assert not visible or decision is None or saved == decision
            decision = saved
            inode = record.stat().st_ino
            if stage == "before-intent":
                assert not intent.exists()
            else:
                assert intent.read_text() == A
                if stage == "after-intent":
                    assert intent.stat().st_ino != marker_inode
                    marker_inode = intent.stat().st_ino
            assert cli("status", A, contains="slot blocked").split()[-1] == offer
            cli("wait", A, code=125, contains="launch-unknown")
            assert record.read_bytes() == saved and record.stat().st_ino == inode
            cli("submit", "--key", B, "--", "/usr/bin/true", code=125, contains="slot blocked")

        if restart:
            kill_wait(daemon)
            if visible:
                daemon = start()
                assert daemon.wait(timeout=4) == 125, "replay admitted a visible unsynced release"
                assert not ready(), "failed repair started listening"
                inode = record.stat().st_ino
            fault.unlink()
            daemon = start()
            until(ready, "replay did not recover")
            if not visible:
                fresh = cli("status", A).split()[-1]
                assert fresh != offer
                cli("release", A, offer, code=1, contains="stale release offer")
                assert cli("status", A).split()[-1] == fresh
                assert record.read_bytes() == decision and record.stat().st_ino == inode
                offer = fresh
        else:
            fault.unlink()
        stale_cleanup = visible and not restart
        cleanup_fault = root / "cleanup-intent"
        if stale_cleanup:
            cleanup_fault.touch()
        confirmed = cli("release", A, offer, contains="launch-unknown slot-released origin=operator")
        if visible:
            assert record.read_bytes() == decision and record.stat().st_ino != inode
        if stale_cleanup:
            assert intent.read_text() == A
            b_record = root / f"{B}.json"
            cli("submit", "--key", B, "--", sys.executable, "-c",
                "import os,pathlib,time; stop=pathlib.Path('b-stop'); "
                "pathlib.Path('b-owner').write_text(f'{os.getppid()} {os.getsid(0)} {os.getpid()}'); "
                "pathlib.Path('b-live').touch(); "
                "deadline=time.monotonic()+15\n"
                "while not stop.exists() and time.monotonic()<deadline: time.sleep(.02)\n"
                "pathlib.Path('b-stopped').touch()")
            until(lambda: (root / "b-live").exists(), "B did not start")
            until(lambda: json.loads(b_record.read_bytes())["audit"]["started_ms"] is not None,
                  "B's start observation was not durable")
            live = cli("status", B, contains="running")
            before = b_record.read_bytes(), b_record.stat().st_ino
            assert cli("release", A, offer) == confirmed
            assert cli("status", B) == live and not (root / "b-stopped").exists()
            assert (b_record.read_bytes(), b_record.stat().st_ino) == before
            assert intent.read_text() == A

            # B's owner normally survives daemon loss. Lose this exact fixture owner
            # as well to exercise a fresh unresolved B and intent supersession.
            owner, session, workload = map(int, (root / "b-owner").read_text().split())
            assert owner == session and owner != daemon.pid and os.getpgid(workload) == workload
            os.kill(owner, signal.SIGKILL)
            kill_wait(daemon)
            daemon = start()
            until(ready, "stale A intent prevented startup")
            b_offer = cli("status", B, contains="slot blocked").split()[-1]
            assert cli("release", A, offer) == confirmed
            assert cli("status", B, contains="slot blocked").split()[-1] == b_offer
            (root / "b-stop").touch()
            until(lambda: (root / "b-stopped").exists(), "B did not stop")
            (root / "before-intent").touch()
            cli("release", B, b_offer, code=125, contains="injected")
            assert intent.read_text() == A
            (root / "before-intent").unlink()
            (root / "before-release").touch()
            cli("release", B, b_offer, code=125, contains="injected")
            assert intent.read_text() == B and "release" not in json.loads(b_record.read_bytes())
            (root / "before-release").unlink()
            cleanup_fault.unlink()
            cli("release", B, b_offer, contains="launch-unknown slot-released")
            print("PASS failed cleanup, durable intent supersession, and duplicate acknowledgement")
        assert not intent.exists()
        if retained:
            for _ in range(2):
                for id in retained:
                    cli("status", id, contains="finished_ms=")
                    assert cli("wait", id) == "retained"
                kill_wait(daemon)
                daemon = start()
                until(ready, "released legacy grant did not reopen")
            kill_wait(daemon)
            inode = record.stat().st_ino
            fault.touch()
            daemon = start()

            def healthy():
                assert daemon.poll() is None, "healthy restart attempted a release record write"
                return ready()

            until(healthy, "healthy restart did not listen with record writes failing")
            cli("status", A, contains="launch-unknown slot-released")
            assert cli("release", A, offer) == confirmed
            cli("wait", A, code=125, contains="launch-unknown slot-released")
            assert record.stat().st_ino == inode
            fault.unlink()
            print("PASS clean reopen performs no release record write")
        cli("run", "--key", f"{4:032x}" if stale_cleanup else B, "--", "/usr/bin/true")
        cli("wait", A, code=125, contains="launch-unknown slot-released")
        print(f"PASS {stage}, {'reopen' if restart else 'same-process retry'}")
    finally:
        try:
            if (root / "b-live").exists():
                (root / "b-stop").touch()
                until((root / "b-stopped").exists, "fixture B did not stop")
        finally:
            kill_wait(daemon)


if __name__ == "__main__":
    repo = Path(__file__).resolve().parents[2]
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="wc-release-") as scratch:
        copy = Path(scratch)
        for name in ("Cargo.toml", "Cargo.lock"):
            shutil.copy2(repo / name, copy)
        shutil.copytree(repo / "src", copy / "src")
        storage = copy / "src/storage.rs"
        replace_once(storage, "    temp.as_file().sync_all()?;", '''
        if path.extension().is_some_and(|ext| ext == "json") && path.with_file_name("before-sync").exists() {
            return Err(io::Error::other("injected error before file sync"));
        }
        temp.as_file().sync_all()?;''')
        replace_once(storage, "    temp.persist(path)?;", '''
        let job = path.extension().is_some_and(|ext| ext == "json");
        let intent = path.ends_with(RELEASE_INTENT);
        if intent && path.with_file_name("before-intent").exists() {
            return Err(io::Error::other("injected error before intent rename"));
        }
        if job && path.with_file_name("before-release").exists() {
            return Err(io::Error::other("injected error before rename"));
        }
        temp.persist(path)?;
        if intent && path.with_file_name("after-intent").exists() {
            return Err(io::Error::other("injected error after intent rename, before directory sync"));
        }
        if job && path.with_file_name("after-release").exists() {
            return Err(io::Error::other("injected error after rename, before directory sync"));
        }''')
        replace_once(storage, "        let _ = fs::remove_file(self.root.join(RELEASE_INTENT));", '''
        if self.root.join("cleanup-intent").exists() {
            return;
        }
        let _ = fs::remove_file(self.root.join(RELEASE_INTENT));''')
        binary = build(copy)
        for n, (stage, restart) in enumerate([
            ("before-sync", False), ("before-release", False), ("before-release", True),
            ("after-release", False), ("after-release", True),
            ("before-intent", False), ("after-intent", False), ("after-intent", True),
        ]):
            drill(Path(sys.argv[1]).resolve(), binary, copy / str(n), stage, restart)
