from __future__ import annotations

import contextlib
import io
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import claude_hook


class ClaudeHook(unittest.TestCase):
    def setUp(self) -> None:
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.outside = Path(folder.name)
        self.project = self.outside / "ui"
        self.project.mkdir()
        (self.project / "harness.config.json").write_text("{}")

    def pre_write(self, file: Path, tool: str = "Write") -> tuple[int, str]:
        with contextlib.redirect_stderr(io.StringIO()) as stderr:
            code = claude_hook.pre_write({"tool_name": tool, "tool_input": {"file_path": str(file)}})
        return code, stderr.getvalue()

    def test_name_of_a_new_file(self) -> None:
        # Its folders need not exist yet, and those above the project don't count.
        self.assertEqual(self.pre_write(self.project / "src/new/SeatTable.tsx")[0], 0)
        code, message = self.pre_write(self.project / "src/new/seat-table.tsx")
        self.assertEqual(code, 2)
        self.assertIn("Filename violation: src/new/seat-table.tsx", message)

    def test_name_of_an_existing_file(self) -> None:
        file = self.project / "seat-table.tsx"
        self.assertEqual(self.pre_write(file, "Edit")[0], 0)
        file.touch()
        self.assertEqual(self.pre_write(file)[0], 0)

    def test_file_outside_of_a_project(self) -> None:
        self.assertEqual(self.pre_write(self.outside / "notes.md")[0], 2)

    def test_only_git_commit_runs_the_gate(self) -> None:
        for command, gated in {
            "git commit -m x": True,
            "cd ui && git  commit": True,
            "true\ngit commit": True,
            "git status": False,
            "echo git commit": False,
        }.items():
            with self.subTest(command), mock.patch.object(claude_hook, "run_script", return_value=2) as gate:
                with contextlib.redirect_stderr(io.StringIO()):
                    code = claude_hook.pre_commit({"tool_input": {"command": command}})
                self.assertEqual((code, gate.called), (2, True) if gated else (0, False))

    def test_stop_hooks_block_only_once(self) -> None:
        with mock.patch.object(claude_hook, "run_script", return_value=2) as script:
            self.assertEqual(claude_hook.stop_gate({"stop_hook_active": True}), 0)
            self.assertEqual(claude_hook.stop_review({"stop_hook_active": True}), 0)
        script.assert_not_called()


if __name__ == "__main__":
    unittest.main()
