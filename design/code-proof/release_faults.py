"""Inject release write faults into a scratch copy, then exercise stock CLI clients."""

import hashlib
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
from pair_release_faults import pair_drill


def verify_stock_marker_migration(client, root):
    root.mkdir(mode=0o700)
    opts = dict(cwd=root, env={"CHILL_STATE_DIR": str(root)})
    record = root / f"{A}.json"
    legacy = root / "release-intent"
    original = b'{"fingerprint":"stock-migration","phase":"Granted"}'
    record.write_bytes(original)
    legacy.write_text(A)
    daemon = subprocess.Popen([client, "serve"], **opts)
    try:
        def held():
            status = subprocess.run(
                [client, "status", A], **opts, capture_output=True, text=True, timeout=4,
            )
            return status.returncode == 0 and "slot blocked" in status.stdout

        until(held, "supplied uninstrumented daemon did not preserve the legacy hold")
        marker = root / "release-intents" / A
        assert marker.is_file(), "supplied uninstrumented daemon did not migrate the legacy marker"
        assert json.loads(marker.read_bytes()) == {"id": A, "nonce": None}
        assert not legacy.exists() and record.read_bytes() == original
    finally:
        kill_wait(daemon)
    print("PASS supplied uninstrumented daemon migrated exact legacy marker without releasing")


def drill(client, injected, root, stage, restart):
    root.mkdir(mode=0o700)
    opts = dict(cwd=root, env={"CHILL_STATE_DIR": str(root)})
    record = root / f"{A}.json"
    intent = root / "release-intents" / A
    b_intent = intent.with_name(B)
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
                assert json.loads(intent.read_text()) == {"id": A, "nonce": None}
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
            assert json.loads(intent.read_text()) == {"id": A, "nonce": None}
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
            assert json.loads(intent.read_text()) == {"id": A, "nonce": None}

            # B's owner normally survives daemon loss. Lose this exact fixture owner
            # as well to exercise a fresh unresolved B beside completed A's marker.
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
            assert json.loads(intent.read_text()) == {"id": A, "nonce": None}
            assert not b_intent.exists()
            (root / "before-intent").unlink()
            (root / "before-release").touch()
            cli("release", B, b_offer, code=125, contains="injected")
            assert json.loads(b_intent.read_text()) == {"id": B, "nonce": json.loads(b_record.read_bytes())["nonce"]}
            assert json.loads(intent.read_text()) == {"id": A, "nonce": None}
            assert "release" not in json.loads(b_record.read_bytes())
            (root / "before-release").unlink()
            cleanup_fault.unlink()
            cli("release", B, b_offer, contains="launch-unknown slot-released")
            assert not b_intent.exists() and intent.exists()
            kill_wait(daemon)
            daemon = start()
            until(ready, "stale A marker did not repair on healthy reopen")
            print("PASS failed cleanup, independent durable intents, and duplicate acknowledgement")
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
    copy = Path(tempfile.mkdtemp(dir="/tmp", prefix="wc-release-"))
    try:
        client = Path(sys.argv[1]).resolve()
        stock_digest = hashlib.sha256(client.read_bytes()).digest()
        verify_stock_marker_migration(client, copy / "stock-marker")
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
        let intent = path.parent().is_some_and(|parent| parent.ends_with(RELEASE_INTENTS));
        let state = if intent { path.parent().and_then(Path::parent) } else { path.parent() };
        let fault = |stage: &str| state.is_some_and(|state| {
            state.join(stage).exists()
                || path.file_stem().is_some_and(|id| state.join(format!("{stage}-{}", id.to_string_lossy())).exists())
        });
        if intent && fault("before-intent") {
            return Err(io::Error::other("injected error before intent rename"));
        }
        if job && fault("before-release") {
            return Err(io::Error::other("injected error before rename"));
        }
        temp.persist(path)?;
        if intent && fault("after-intent") {
            return Err(io::Error::other("injected error after intent rename, before directory sync"));
        }
        if job && fault("after-release") {
            return Err(io::Error::other("injected error after rename, before directory sync"));
        }''')
        replace_once(storage, "        let _ = fs::remove_file(self.root.join(RELEASE_INTENTS).join(id));", '''
        if self.root.join("cleanup-intent").exists() || self.root.join(format!("cleanup-intent-{id}")).exists() {
            return;
        }
        let _ = fs::remove_file(self.root.join(RELEASE_INTENTS).join(id));''')
        binary = build(copy, target=copy / "target")
        for n, (stage, restart) in enumerate([
            ("before-sync", False), ("before-release", False), ("before-release", True),
            ("after-release", False), ("after-release", True),
            ("before-intent", False), ("after-intent", False), ("after-intent", True),
        ]):
            drill(client, binary, copy / str(n), stage, restart)

        scheduler = copy / "src/scheduler.rs"
        replace_once(scheduler, "const ADMISSION_CAPACITY: usize = 1;",
                     "const ADMISSION_CAPACITY: usize = 2;")
        replace_once(scheduler, "            host_memory::read_pressure,", """
            || Some(if critical.exists() {
                host_memory::Level::Critical
            } else {
                host_memory::Level::Normal
            }),""")
        replace_once(scheduler, "    fn advance(&mut self) -> io::Result<()> {",
                     """    fn advance(&mut self) -> io::Result<()> {
        let critical = self.storage.root().join("fixture-critical");""")
        binary = build(copy, target=copy / "target")
        for stage in ("before-release", "after-release", "cleanup-intent"):
            pair_drill(client, binary, copy / f"pair-{stage}", stage)
        replace_once(storage,
                     "        // Establish the parent entry even when a previous writer saw an unsynced directory.",
                     '''
        // Mutant: one scalar slot overwrites every other pending marker.
        for sibling in fs::read_dir(&directory)? {
            let sibling = sibling?.path();
            if sibling != path {
                fs::remove_file(sibling)?;
            }
        }''')
        binary = build(copy, target=copy / "target")
        try:
            pair_drill(client, binary, copy / "scalar-mutant",
                       "before-release", mutant=True)
        except AssertionError as failed:
            if str(failed) != "two exact release intents did not coexist":
                raise
            print("PASS scalar overwrite was rejected by the simultaneous-intent witness")
        else:
            raise AssertionError("scalar overwrite was not detected")
        assert hashlib.sha256(client.read_bytes()).digest() == stock_digest, "supplied binary changed"
    except BaseException:
        print(f"Release fault scratch retained: {copy}", file=sys.stderr)
        raise
    else:
        shutil.rmtree(copy)
