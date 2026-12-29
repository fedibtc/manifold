from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from gate import CHECKS, SCRIPTS, Scope, files_in_scope, merge_base, run

GATE = SCRIPTS / "gate.py"


class GateTest(unittest.TestCase):
    """In a repository that has the project in a folder, as the monorepo does."""

    def setUp(self) -> None:
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.repo = Path(folder.name).resolve()
        self.project = self.repo / "ui"
        self.project.mkdir()
        self.git("init", "--quiet", "--initial-branch=work")
        self.configure()
        self.write("ui/apps/old.ts")
        self.git("add", ".")
        self.commit()
        self.git("update-ref", "refs/remotes/origin/master", "HEAD")

    def git(self, *arguments: str) -> None:
        identity = ["-c", "user.name=test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false"]
        subprocess.run(["git", *identity, *arguments], cwd=self.repo, check=True)

    def commit(self) -> None:
        self.git("commit", "--quiet", "--no-verify", "--message=test")

    def configure(self, **settings: object) -> None:
        (self.project / "harness.config.json").write_text(json.dumps(settings))

    def write(self, name: str, text: str = "x\n") -> None:
        file = self.repo / name
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text(text)

    def gate(self, *arguments: str, cwd: Path | None = None, **env: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [sys.executable, str(GATE), *arguments],
            cwd=cwd or self.project,
            env={**os.environ, **env},
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )

    def test_scope(self) -> None:
        self.write("ui/apps/committed.ts")
        self.write("ui/apps/removed.ts")
        self.git("add", ".")
        self.commit()
        self.write("ui/apps/staged é.ts")
        self.write("other/outside.ts")
        self.git("add", ".")
        self.write("ui/apps/old.ts", "changed\n")
        self.write("ui/apps/untracked.ts")
        (self.project / "apps/removed.ts").unlink()

        self.assertEqual(files_in_scope(self.project, "staged", ""), ["apps/staged é.ts"])
        self.assertEqual(
            files_in_scope(self.project, "changed", merge_base(self.project)),
            ["apps/committed.ts", "apps/old.ts", "apps/staged é.ts"],
        )
        self.assertEqual(
            files_in_scope(self.project, "all", ""),
            ["apps/committed.ts", "apps/old.ts", "apps/staged é.ts", "harness.config.json"],
        )

    def test_level_decides_what_a_finding_does(self) -> None:
        self.write("ui/apps/bad-name.ts")
        self.git("add", ".")
        for level, exit_code in {"block": 2, "block-new": 2, "report": 0, "off": 0}.items():
            with self.subTest(level):
                self.configure(checks={"filename": level})
                result = self.gate("--staged")
                self.assertEqual(result.returncode, exit_code, result.stderr)
                self.assertEqual("camelCase: badName.ts" in result.stderr, level != "off")

    def test_a_staged_file_that_is_gone_from_disk_does_not_pass(self) -> None:
        self.write("ui/apps/bad-name.ts")
        self.git("add", ".")
        (self.project / "apps/bad-name.ts").rename(self.project / "apps/goodName.ts")
        result = self.gate("--staged")
        self.assertEqual(result.returncode, 2)
        self.assertIn("apps/bad-name.ts", result.stderr)

    def test_sources_need_tests(self) -> None:
        self.configure(checks={"testsAccompanyCode": "block"})
        self.write("ui/apps/price.ts")
        self.git("add", ".")
        self.assertEqual(self.gate().returncode, 2)
        self.assertEqual(self.gate(SKIP_TESTS_CHECK="1").returncode, 0)
        self.write("ui/apps/price.test.ts")
        self.git("add", ".")
        self.assertEqual(self.gate().returncode, 0)

    def test_e2e_command_is_a_shell_command(self) -> None:
        self.configure(checks={"e2e": "block"}, e2eCommand="true && NAME=second sh -c 'echo $NAME; exit 1'")
        self.assertEqual(self.gate("--all").returncode, 0)
        result = self.gate("--all", "--e2e")
        self.assertEqual(result.returncode, 2)
        self.assertIn("[e2e]\nsecond", result.stderr)

    def test_bad_input_does_not_pass(self) -> None:
        self.assertIn("no-such-ref", self.gate("--changed", "no-such-ref").stderr)
        (self.project / "harness.config.json").write_text("{")
        result = self.gate("--all")
        self.assertEqual(result.returncode, 1)
        self.assertIn("error: cannot read", result.stderr)

    def test_timeout_ends_what_the_command_started(self) -> None:
        scope = Scope(self.project, "all", {}, [])
        # The inner sleep keeps the output open.
        self.assertEqual(
            run(scope, ["sh", "-c", "echo begun; sleep 60; true"], seconds=1), "begun\n\ntimed out after 1 s"
        )


class Settings(unittest.TestCase):
    def test_every_check_has_a_level(self) -> None:
        levels = json.loads((SCRIPTS.parent / "harness.config.json").read_text())["checks"]
        # The standards-hooks plugin takes care of protectedDirs.
        self.assertEqual(set(CHECKS), set(levels) - {"protectedDirs"})


if __name__ == "__main__":
    unittest.main()
