"""Install from the published source assets and run the demo on a fresh Mac."""

import hashlib
import io
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time


PREVIEW_ROOT = "07f0672f0ad7c36186ca85a56292fa176095b7e2"
SOURCE = "03f0535f3ec71ada790c22791c2026489cf478df"
TREE = "c5298bc4d954ccd5e54d2560ae3a52d773a32d2e"
ARCHIVE_SHA256 = "8e2a25351d855029bf5de3a7e9e8682622149c992a6a8159b0105cea131ec5d2"
ARCHIVE_NAME = "chill-0.1.0-source.tar.gz"
RELEASE_URL = "https://github.com/Shaance/chill/releases/download/v0.1.0/"
JOB_A = '''
    i=0
    until [ -f "$CHILL_STATE_DIR/demo.go" ]; do
        [ "$i" -lt 600 ] || exit 70
        i=$((i + 1))
        sleep 0.2
    done
    printf "job A stdout\\n"
'''
JOB_B = '''
    printf "job B stdout\\n"
    printf "job B stderr\\n" >&2
    exit 7
'''


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def source_members(checkout):
    def git(*args):
        return subprocess.check_output(["git", "-C", checkout, *args], timeout=15)

    ancestry = git("rev-list", "--parents", SOURCE).decode().splitlines()
    require(ancestry == [f"{SOURCE} {PREVIEW_ROOT}", PREVIEW_ROOT], "unexpected preview source history")
    require(git("rev-parse", f"{SOURCE}^{{tree}}").strip() == TREE.encode(), "unexpected preview source tree")
    files = {}
    for entry in git("ls-tree", "-rz", SOURCE).split(b"\0")[:-1]:
        record, path = entry.split(b"\t", 1)
        mode, kind, blob = record.decode().split()
        name = path.decode()
        require(kind == "blob" and mode in {"100644", "100755"}, "unexpected source member type")
        require(all(part not in {"", ".", ".."} for part in name.split("/")), "unsafe source path")
        files[name] = (git("cat-file", "blob", blob), int(mode, 8) & 0o777)
    require(len(files) == 85, "unexpected archive member count")
    return files


def download_release(scratch):
    checksum_name = ARCHIVE_NAME + ".sha256"
    for name in (ARCHIVE_NAME, checksum_name):
        subprocess.run(
            ["/usr/bin/curl", "-q", "--fail", "--silent", "--show-error", "--location",
             "--proto", "=https", "--proto-redir", "=https", "--max-time", "60",
             "--output", name, RELEASE_URL + name],
            cwd=scratch, check=True,
        )
    checksum = (scratch / checksum_name).read_bytes()
    require(checksum == f"{ARCHIVE_SHA256}  {ARCHIVE_NAME}\n".encode(), "published checksum sidecar differs")
    subprocess.run(["/usr/bin/shasum", "-a", "256", "-c", checksum_name], cwd=scratch, check=True)
    archive = (scratch / ARCHIVE_NAME).read_bytes()
    actual = hashlib.sha256(archive).hexdigest()
    require(actual == ARCHIVE_SHA256, f"archive checksum mismatch: {actual}")
    print(f"Downloaded release archive and checksum anonymously: {RELEASE_URL}", flush=True)
    return archive


def unpack(archive, files, scratch):
    with tarfile.open(fileobj=io.BytesIO(archive), mode="r:gz") as bundle:
        members = bundle.getmembers()
        require(len(members) == len(files), "extracted member count differs")
        for item in members:
            require(item.isfile() and item.name.startswith("chill/"), "unexpected archive entry")
            name = item.name.removeprefix("chill/")
            expected, mode = files[name]
            with bundle.extractfile(item) as source:
                content = source.read()
            require((content, item.mode) == (expected, mode), "archive member differs from source")
            dest = scratch / "chill" / name
            dest.parent.mkdir(parents=True, exist_ok=True)
            with dest.open("xb") as stream:
                stream.write(content)
            dest.chmod(mode)
            require(dest.stat().st_mode & 0o777 == mode, "extracted mode differs")


def chill(cli, env, directory, *args, timeout=5):
    return subprocess.run([cli, *args], cwd=directory, env=env, capture_output=True, timeout=timeout)


def until(predicate, message, seconds=8):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if predicate():
            return
        time.sleep(0.05)
    raise RuntimeError(message)


def demo(call, state, consumer, replay):
    until(lambda: call(consumer, "status").returncode == 0, "foreground scheduler did not start")
    key_a, key_b = state / "first.key", state / "second.key"
    call(consumer, "submit", "--key-file", key_a, "--", "/bin/sh", "-c", JOB_A).check_returncode()

    def running():
        status = call(consumer, "status", "--key-file", key_a)
        return status.returncode == 0 and b"running pid=" in status.stdout

    until(running, "Job A never occupied the slot")
    call(replay, "submit", "--key-file", key_b, "--", "/bin/sh", "-c", JOB_B).check_returncode()
    queued = call(replay, "status", "--key-file", key_b)
    require(queued.returncode == 0 and b"queued reason=slot-occupied" in queued.stdout, "Job B was not queued behind Job A")
    (state / "demo.go").touch()
    a = call(consumer, "wait", "--key-file", key_a, timeout=20)
    require((a.returncode, a.stdout, a.stderr) == (0, b"job A stdout\n", b""), "Job A output or exit code differs")
    for directory in (consumer, replay):
        b = call(directory, "wait", "--key-file", key_b, timeout=20)
        require((b.returncode, b.stdout, b.stderr) == (7, b"job B stdout\n", b"job B stderr\n"), "Job B output or replay differs")


def settle(call, state, consumer, daemon):
    try:
        (state / "demo.go").touch()
        paused = call(consumer, "service", "pause")
        require((paused.returncode, paused.stdout) == (0, b"admission=paused\n"), "could not fence new submissions")

        def drained():
            status = call(consumer, "status")
            return status.returncode == 0 and not status.stdout and not any(state.glob("o-*"))

        until(drained, "queue or detached owner did not settle")
    finally:
        if daemon.poll() is None:
            daemon.terminate()
        try:
            daemon.wait(timeout=3)
        except subprocess.TimeoutExpired:
            daemon.kill()
            daemon.wait(timeout=3)


def main(checkout):
    require(sys.platform == "darwin", "run this check on a fresh Mac")
    scratch = Path(tempfile.mkdtemp(prefix="chill-first-use.", dir="/tmp")).resolve()
    cleanup_confirmed = True
    try:
        require(not scratch.is_relative_to(checkout.resolve()), "scratch is inside checkout")
        files = source_members(checkout)
        archive = download_release(scratch)
        unpack(archive, files, scratch)
        print(f"Archive verified: {ARCHIVE_SHA256} ({len(files)} regular files and modes)", flush=True)
        source, consumer, replay, state = (scratch / part for part in ("chill", "consumer", "replay", "state"))
        for directory in (consumer, replay, state):
            directory.mkdir(mode=0o700)
        env = os.environ.copy()
        for key in ("CHILL_STATE_DIR", "WORKSTATION_COORDINATOR_STATE_DIR", "CARGO_TARGET_DIR", "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER"):
            env.pop(key, None)
        env.update(CARGO_HOME=str(scratch / "cargo-home"), CHILL_STATE_DIR=str(state))
        subprocess.run(["cargo", "build", "--locked"], cwd=source, env=env, check=True, timeout=480)
        cli = source / "target/debug/chill"

        def call(directory, *args, timeout=5):
            return chill(cli, env, directory, *args, timeout=timeout)

        version = call(consumer, "--version")
        require((version.returncode, version.stdout, version.stderr) == (0, b"chill 0.1.0\n", b""), "unexpected CLI version")
        print("Built chill 0.1.0 from the verified archive outside the checkout", flush=True)
        cleanup_confirmed = False
        daemon = subprocess.Popen([cli, "serve"], cwd=consumer, env=env)
        try:
            demo(call, state, consumer, replay)
        finally:
            prior_failure = sys.exc_info()[0] is not None
            try:
                settle(call, state, consumer, daemon)
                cleanup_confirmed = True
            except Exception:
                if not prior_failure:
                    raise
                print("Owned queue teardown could not be confirmed", file=sys.stderr)
        print("Queue contention, two saved-key replays, and owned cleanup verified", flush=True)
    finally:
        if cleanup_confirmed:
            shutil.rmtree(scratch)
            print("Removed isolated downloads, build, and queue", flush=True)
        else:
            print("Retained isolated queue because teardown was unconfirmed", file=sys.stderr)


if __name__ == "__main__":
    main(Path(sys.argv[1]))
