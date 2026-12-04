"""Stock Chill plus a real installed rustup Cargo driver; no sensor substitution."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

from launch_windows import A, B
from overlap_fixture import cleanup, spawn_submit
from probe import until


class DeliberateFailure(Exception):
    pass


BUILD = r"""
use std::{fs, io::Write, time::{Duration, Instant}};

fn main() {
    let label = env!("CARGO_PKG_NAME");
    let mut starts = fs::OpenOptions::new().create(true).append(true).open("starts").unwrap();
    writeln!(starts, "{}", std::process::id()).unwrap();
    drop(starts);
    fs::write("ready", "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(45);
    while !std::path::Path::new("go").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(std::path::Path::new("go").exists(), "fixture gate expired");
    println!("cargo:warning=chill-overlap-completed-{label}");
}
"""


def write_project(path, name):
    path.mkdir()
    (path / "src").mkdir()
    (path / "Cargo.toml").write_text(
        f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2021"\n'
    )
    (path / "Cargo.lock").write_text(
        f'version = 3\n\n[[package]]\nname = "{name}"\nversion = "0.1.0"\n'
    )
    (path / "src" / "lib.rs").write_text("pub fn fixture() -> bool { true }\n")
    (path / "build.rs").write_text(BUILD)


def run(root, args, cargo):
    projects = {A: (root / "a", "chill_overlap_a"), B: (root / "b", "chill_overlap_b")}
    for path, name in projects.values():
        write_project(path, name)
    (root / "admission-policy").write_text(json.dumps({
        "volume_floor": [{"path": str(root), "min_free_bytes": 1}],
        "overlap": {
            "cargo": str(cargo),
            "max_jobs": 1,
            "build": {"memory_bytes": 256 << 20, "scratch_bytes": 32 << 20},
            "check": {"memory_bytes": 256 << 20, "scratch_bytes": 32 << 20},
            "profile": {"server": {
                "memory_budget_bytes": 576 << 20,
                "margin_bytes": 64 << 20,
                "min_cpu_idle_basis_points": args.min_cpu_idle,
                "max_swap_in_bytes_per_sec": args.max_swap_in,
                "max_swap_out_bytes_per_sec": args.max_swap_out,
            }},
        },
    }))
    clients = {}
    original = None
    cleaned = False
    daemon = subprocess.Popen(
        [args.binary, "serve"], cwd=root, env={"CHILL_STATE_DIR": str(root)}
    )

    def command(*cli, timeout=8):
        return subprocess.run(
            [args.binary, *cli], cwd=root, env={"CHILL_STATE_DIR": str(root)},
            capture_output=True, timeout=timeout,
        )

    def status(job):
        reply = command("status", job)
        assert reply.returncode == 0, reply
        return reply.stdout

    def record(job):
        return json.loads((root / f"{job}.json").read_bytes())

    def begin(job):
        path, _ = projects[job]
        env = dict(os.environ, CHILL_STATE_DIR=str(root), CARGO_TARGET_DIR=str(path / "target"),
                   CARGO_TERM_COLOR="never")
        client = spawn_submit(
            clients, job, args.binary, ["cargo", "check", "-j", "1", "--locked", "--offline"],
            cwd=path, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        )
        output, error = client.communicate(timeout=8)
        assert client.returncode == 0, (job, output, error)
        try:
            until(lambda: (path / "ready").exists() and b" running " in status(job),
                  "real Cargo build script did not reach its gate", 18)
        except RuntimeError as error:
            raise RuntimeError(f"{error}: {status(job).decode(errors='replace').strip()}") from error

    try:
        try:
            until(lambda: command("status").returncode == 0, "stock Chill did not listen")
            begin(A)
            first = record(A)
            assert first["phase"] == "Granted" and "paired_grant" not in first
            if args.fail_after_grant:
                raise DeliberateFailure("deliberate failure after the first real durable grant")

            begin(B)
            second = record(B)
            assert second["phase"] == "Granted" and second["paired_grant"] == {
                "peer_id": A, "peer_nonce": first["nonce"], "slot": "second",
            }
            assert first["nonce"] != second["nonce"]
            assert all(b" running " in status(job) for job in projects)
            starts = [(path / "starts").read_text() for path, _ in projects.values()]
            assert starts[0] != starts[1] and all(len(start.splitlines()) == 1 for start in starts)
            for path, _ in projects.values():
                (path / "go").touch()
            for (job, (path, name)), grant in zip(projects.items(), (first, second)):
                original_wait = command("wait", job)
                replay = command("wait", job)
                assert original_wait.returncode == replay.returncode == 0
                assert (original_wait.stdout, original_wait.stderr) == (replay.stdout, replay.stderr)
                assert f"chill-overlap-completed-{name}".encode() in replay.stderr
                receipt = (root / job / "receipt").read_bytes()
                identity, _ = json.loads(receipt)
                assert identity == {"id": job, "nonce": grant["nonce"]}
                assert (path / "target" / "debug").is_dir()
                assert len((path / "starts").read_text().splitlines()) == 1
                print(f"{name} exit=0 stdout_sha256={hashlib.sha256(replay.stdout).hexdigest()} "
                      f"stderr_sha256={hashlib.sha256(replay.stderr).hexdigest()} "
                      f"receipt_sha256={hashlib.sha256(receipt).hexdigest()}")
        except BaseException as error:
            original = error
            raise
        finally:
            gates = [path / "go" for path, _ in projects.values()]
            cleaned = cleanup(root, gates, clients, daemon, original, command=command, timeout=25)
    except DeliberateFailure as error:
        if not cleaned:
            raise
        assert all((path / "go").exists() for path, _ in projects.values())
        assert daemon.poll() is not None
        print(f"PASS failure unwind: {error}; exact Cargo receipt adopted and owner retired")
    else:
        assert not args.fail_after_grant
        print("PASS stock Chill admitted two live Cargo checks and replayed their exact results")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--min-cpu-idle", type=int, required=True, metavar="BASIS_POINTS")
    parser.add_argument("--max-swap-in", type=int, required=True, metavar="BYTES_PER_SECOND")
    parser.add_argument("--max-swap-out", type=int, required=True, metavar="BYTES_PER_SECOND")
    parser.add_argument("--fail-after-grant", action="store_true")
    args = parser.parse_args()
    if not 1 <= args.min_cpu_idle <= 10_000 or min(args.max_swap_in, args.max_swap_out) < 0:
        parser.error("invalid explicit CPU or paging reserve")
    if os.uname().sysname != "Darwin":
        parser.error("stock grant evidence requires macOS")
    driver = shutil.which("cargo")
    if driver is None:
        parser.error("cargo must be available in the ordinary PATH")
    cargo = Path(driver).absolute()
    search = [Path(entry) for entry in os.get_exec_path()]
    try:
        rustup_proxy = cargo.samefile(cargo.with_name("rustup"))
        position = search.index(cargo.parent)
    except (OSError, ValueError) as error:
        parser.error(f"cannot establish the installed proxy and PATH order: {error}")
    if not rustup_proxy or not 0 < position < 64 or not all(p.is_absolute() for p in search[:position]):
        parser.error("expected a rustup Cargo proxy reached through the normal, non-leading PATH")
    args.binary = args.binary.resolve(strict=True)
    digest = hashlib.sha256(args.binary.read_bytes()).hexdigest()
    print(f"stock chill sha256={digest}, cargo PATH position={position + 1}/{len(search)}")
    root = Path(tempfile.mkdtemp(dir="/tmp", prefix="chill-cargo-"))
    try:
        run(root, args, cargo)
        assert hashlib.sha256(args.binary.read_bytes()).hexdigest() == digest
    except BaseException:
        print(f"Retained real Cargo evidence for diagnosis: {root}")
        raise
    else:
        shutil.rmtree(root)


if __name__ == "__main__":
    main()
