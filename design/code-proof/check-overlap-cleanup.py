"""Exercise overlap cleanup decisions without launching processes."""

from contextlib import redirect_stderr
from io import StringIO
import json
from pathlib import Path
from subprocess import CompletedProcess
from types import SimpleNamespace
import tempfile
import unittest
from unittest.mock import Mock, call, patch

import overlap_cargo
import overlap_cli
from overlap_fixture import cleanup


def observe_once(predicate, message, seconds):
    if not predicate():
        raise RuntimeError(message)


class CleanupTest(unittest.TestCase):
    def test_unsettled_request_keeps_custody_and_releases_other_gates(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            record = root / "job.json"
            original_bytes = json.dumps({"phase": "Granted", "nonce": [1] * 16}).encode()
            record.write_bytes(original_bytes)
            owner = root / "o-fixture"
            owner.touch()
            bad_gate = root / "missing" / "go"
            good_gate = root / "go"
            client, uncertain = Mock(returncode=0), Mock(returncode=1)
            daemon = Mock(pid=4242, args=["fixture-chill", "serve"])
            daemon.poll.return_value = None
            command = Mock(return_value=CompletedProcess([], 125, b"private output", b"private error"))
            original = AssertionError("original fixture failure")
            diagnostics = StringIO()
            with (
                patch("overlap_fixture.kill_wait") as reap,
                patch("overlap_fixture.until", observe_once),
                redirect_stderr(diagnostics),
            ):
                with self.assertRaisesRegex(AssertionError, "original fixture failure") as caught:
                    try:
                        raise original
                    finally:
                        self.assertFalse(cleanup(
                            root, [bad_gate, good_gate], {"job": client, "uncertain": uncertain},
                            daemon, original, command=command,
                        ))
                self.assertIs(caught.exception, original)
                self.assertEqual(reap.call_args_list, [call(client), call(uncertain)])
            command.assert_called_once_with("cancel", "job", timeout=1)
            self.assertTrue(good_gate.exists())
            self.assertTrue(owner.exists())
            self.assertEqual(record.read_bytes(), original_bytes)
            self.assertIn("daemon left untouched", diagnostics.getvalue())
            self.assertIn("PID 4242 (live)", diagnostics.getvalue())
            self.assertIn(str(root), diagnostics.getvalue())
            self.assertIn("cancel exit statuses: job=125", diagnostics.getvalue())
            self.assertNotIn("private output", diagnostics.getvalue())
            self.assertNotIn("private error", diagnostics.getvalue())

    def test_only_exact_settlement_allows_daemon_reap(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            (root / "job").mkdir()
            nonce = [1] * 16
            (root / "job.json").write_text(json.dumps({"phase": {"Exited": {}}, "nonce": nonce}))
            receipt = root / "job" / "receipt"
            client = Mock(returncode=0)
            daemon = Mock(pid=4242, args=["fixture-chill", "serve"])
            daemon.poll.return_value = None
            command = Mock()
            receipt.write_text(json.dumps([{"id": "job", "nonce": [2] * 16}, {}]))
            def publish(*args, **kwargs):
                receipt.write_text(json.dumps([{"id": "job", "nonce": nonce}, {}]))
                return CompletedProcess([], 125, b"", b"already finished")

            command.side_effect = publish
            with patch("overlap_fixture.kill_wait") as reap, patch("overlap_fixture.until", observe_once):
                self.assertTrue(cleanup(root, [], {"job": client}, daemon, None, command=command))
                self.assertEqual(reap.call_args_list, [call(client), call(daemon)])
            command.assert_called_once_with("cancel", "job", timeout=1)


    def test_overlap_callers_send_bounded_cleanup_commands_to_their_own_queue(self):
        for fixture in (overlap_cli, overlap_cargo):
            with self.subTest(fixture=fixture.__name__), tempfile.TemporaryDirectory() as scratch:
                root = Path(scratch) / "queue"
                binary = "/fixture/chill"
                daemon = Mock(pid=4242, args=[binary, "serve"])
                original = AssertionError("fixture stopped at startup")

                def check_route(queue, gates, clients, owner, failure, *, command, timeout=10):
                    self.assertEqual(queue, root)
                    self.assertIs(owner, daemon)
                    self.assertIs(failure, original)
                    self.assertEqual(clients, {})
                    command("cancel", "fixture-key", timeout=.25)
                    with patch("overlap_fixture.kill_wait") as reap:
                        self.assertTrue(cleanup(queue, gates, clients, owner, failure,
                                                command=command, timeout=timeout))
                    reap.assert_called_once_with(daemon)

                with (
                    patch.object(fixture.subprocess, "Popen", return_value=daemon),
                    patch.object(fixture, "until", side_effect=original),
                    patch.object(fixture, "cleanup", side_effect=check_route),
                    patch.object(fixture.subprocess, "run") as invoked,
                    self.assertRaises(AssertionError) as caught,
                ):
                    if fixture is overlap_cli:
                        fixture.drill(binary, root, "server", 300, 5000)
                    else:
                        root.mkdir()
                        fixture.run(root, SimpleNamespace(
                            binary=binary, min_cpu_idle=5000, max_swap_in=0, max_swap_out=0,
                        ), "/fixture/cargo")
                self.assertIs(caught.exception, original)
                self.assertEqual(invoked.call_args.args[0], [binary, "cancel", "fixture-key"])
                self.assertEqual(invoked.call_args.kwargs["cwd"], root)
                self.assertEqual(invoked.call_args.kwargs["env"]["CHILL_STATE_DIR"], str(root))
                self.assertEqual(invoked.call_args.kwargs["timeout"], .25)

    def test_interrupted_spawn_requires_terminal_evidence_before_daemon_reap(self):
        for fixture in (overlap_cli, overlap_cargo):
            for phase in ("missing", "queued", "foreign", "exact"):
                with self.subTest(fixture=fixture.__name__, phase=phase), tempfile.TemporaryDirectory() as scratch:
                    root = Path(scratch) / "queue"
                    binary = "/fixture/chill"
                    daemon = Mock(pid=4242, args=[binary, "serve"])
                    daemon.poll.return_value = None
                    original = KeyboardInterrupt()
                    diagnostics = StringIO()
                    job = fixture.A

                    def spawn(argv, **kwargs):
                        if argv == [binary, "serve"]:
                            return daemon
                        self.assertEqual(argv[1:5], ["submit", "--key", job, "--"])
                        if phase == "missing":
                            raise original
                        if phase == "queued":
                            record = {"phase": "Queued"}
                        else:
                            nonce = [1] * 16
                            record = {"phase": {"Exited": {}}, "nonce": nonce}
                            (root / job).mkdir()
                            identity = {"id": job, "nonce": nonce if phase == "exact" else [2] * 16}
                            (root / job / "receipt").write_text(json.dumps([identity, {"Exited": {}}]))
                        (root / f"{job}.json").write_text(json.dumps(record))
                        raise original

                    def command(argv, **kwargs):
                        self.assertEqual(argv, [binary, "status"], "unknown acceptance cannot authorize cancel")
                        return CompletedProcess(argv, 0, b"", b"")

                    with (
                        patch.object(fixture.subprocess, "Popen", side_effect=spawn),
                        patch.object(fixture.subprocess, "run", side_effect=command) as commands,
                        patch("overlap_fixture.kill_wait") as reap,
                        patch("overlap_fixture.until", observe_once),
                        redirect_stderr(diagnostics),
                        self.assertRaises(KeyboardInterrupt) as caught,
                    ):
                        if fixture is overlap_cli:
                            fixture.drill(binary, root, "server", 300, 5000)
                        else:
                            root.mkdir()
                            fixture.run(root, SimpleNamespace(
                                binary=binary, min_cpu_idle=5000, max_swap_in=0, max_swap_out=0,
                            ), "/fixture/cargo")
                    self.assertIs(caught.exception, original)
                    self.assertEqual((root / f"{job}.json").exists(), phase != "missing")
                    self.assertEqual(reap.call_args_list, [call(daemon)] if phase == "exact" else [])
                    self.assertEqual(commands.call_count, 1)
                    self.assertEqual("daemon left untouched" in diagnostics.getvalue(), phase != "exact")
                    self.assertEqual(job in diagnostics.getvalue(), phase != "exact")

if __name__ == "__main__":
    unittest.main()
