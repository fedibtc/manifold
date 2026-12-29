from __future__ import annotations

import contextlib
import dataclasses
import io
import os
import socket
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import live_stack

# Answers a login like the real daemon: 401 to a wrong password.
DAEMON = f"""#!{sys.executable}
import http.server, sys
class Handler(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        self.send_response(401 if self.path == "/api/auth" else 404)
        self.end_headers()
address = [value for value in sys.argv if value.startswith("--admin-http-bind=")][0]
http.server.HTTPServer(("127.0.0.1", int(address.split(":")[-1])), Handler).serve_forever()
"""


class LiveStack(unittest.TestCase):
    def setUp(self) -> None:
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name).resolve()
        with socket.create_server(("127.0.0.1", 0)) as free:
            port = free.getsockname()[1]
        self.stack = dataclasses.replace(live_stack.STACKS["mg"], admin_port=port)
        env = {"MG_DAEMON_REPO": str(self.root), "MG_DATA_DIR": str(self.root / "data")}
        for patch in (mock.patch.object(live_stack, "DEV_DIR", self.root), mock.patch.dict(os.environ, env)):
            patch.start()
            self.addCleanup(patch.stop)
        output = contextlib.redirect_stdout(io.StringIO())
        output.__enter__()
        self.addCleanup(output.__exit__, None, None, None)

    def install(self, program: str) -> None:
        binary = self.root / "target/debug/fleet-manager"
        binary.parent.mkdir(parents=True)
        binary.write_text(program)
        binary.chmod(0o755)

    def test_start_and_find_the_daemon(self) -> None:
        self.install(DAEMON)
        self.assertFalse(live_stack.daemon_answers(self.stack))
        self.stack.state_dir.mkdir(parents=True)
        (self.stack.state_dir / "admin-password").touch(mode=0o644)
        live_stack.start_daemon(self.stack)
        pid = live_stack.recorded_daemon(self.stack)
        assert pid is not None
        self.addCleanup(os.waitpid, pid, 0)
        self.addCleanup(os.kill, pid, 9)
        self.assertTrue(live_stack.daemon_answers(self.stack))
        self.assertEqual(os.getsid(pid), pid)
        password = self.stack.state_dir / "admin-password"
        self.assertEqual(password.read_text(), "mg-local-admin-password")
        self.assertEqual(password.stat().st_mode & 0o777, 0o600)

    def test_daemon_that_ends_at_once(self) -> None:
        self.install("#!/bin/sh\nexit 3\n")
        with self.assertRaisesRegex(SystemExit, "ended with exit code 3"):
            live_stack.start_daemon(self.stack)

    def test_number_of_another_process_is_not_the_daemon(self) -> None:
        self.assertIsNone(live_stack.recorded_daemon(self.stack))
        other = subprocess.Popen(["sleep", "60"])
        self.addCleanup(other.wait)
        self.addCleanup(other.kill)
        self.stack.state_dir.mkdir(parents=True)
        self.stack.pid_file.write_text(f"{other.pid}\n")
        self.assertIsNone(live_stack.recorded_daemon(self.stack))

    def test_lsof_is_optional(self) -> None:
        with mock.patch.dict(os.environ, {"PATH": str(self.root)}):
            self.assertEqual(live_stack.listeners(self.stack.ui_port), [])

    def test_a_process_that_ignores_the_request_is_only_killed_by_force(self) -> None:
        script = "import signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); print(flush=True); time.sleep(60)"
        other = subprocess.Popen([sys.executable, "-c", script], stdout=subprocess.PIPE)
        assert other.stdout is not None
        self.addCleanup(other.stdout.close)
        self.addCleanup(other.wait)
        self.addCleanup(other.kill)
        other.stdout.readline()
        with mock.patch.object(live_stack.time, "sleep"):
            live_stack.stop(other.pid, force=False)
            self.assertIsNone(other.poll())
            live_stack.stop(other.pid)
        self.assertEqual(other.wait(), -9)


if __name__ == "__main__":
    unittest.main()
