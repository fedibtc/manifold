#!/usr/bin/env python3
"""The quality gate, for the Claude hooks (see claude_hook.py) and by hand.

Usage:
  scripts/gate.py [--staged]          staged files
  scripts/gate.py --changed [BASE]    changes since BASE (default: where the branch
                                      left the default branch), uncommitted ones too
  scripts/gate.py --all [--e2e]       every file, with --e2e the end-to-end tests too

It checks the operator-ui that it is started in, or else its own. How much a check
counts is in harness.config.json under `checks`: block, block-new (the same), report
or off. Exits with 2 if a check that blocks fails.

Env:
  SKIP_TESTS_CHECK=1   accept changed sources without changed tests
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shlex
import shutil
import signal
import subprocess
import sys
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path

from check_filename import filename_problem

CONFIG_NAME = "harness.config.json"
SCRIPTS = Path(__file__).resolve().parent
CHECK_SECONDS = 300
E2E_SECONDS = 3600


def find_project(start: Path) -> Path | None:
    """The nearest folder with a harness.config.json, from `start` upwards."""
    return next((folder for folder in (start, *start.parents) if (folder / CONFIG_NAME).is_file()), None)


def load_config(project: Path) -> dict:
    try:
        return json.loads((project / CONFIG_NAME).read_text())
    except (OSError, ValueError) as error:
        sys.exit(f"error: cannot read {project / CONFIG_NAME}: {error}")


def git(project: Path, *arguments: str) -> str:
    result = subprocess.run(["git", *arguments], cwd=project, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    if result.returncode != 0:
        sys.exit(f"error: git {shlex.join(arguments)}: {result.stderr.strip()}")
    return result.stdout


def merge_base(project: Path) -> str:
    """Where the branch left the default branch: main, or master in the public repository."""
    for branch in ("origin/main", "origin/master"):
        found = subprocess.run(
            ["git", "merge-base", "HEAD", branch],
            cwd=project,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
        )
        if found.returncode == 0:
            return found.stdout.strip()
    return "HEAD"


def files_in_scope(project: Path, mode: str, base: str) -> list[str]:
    """Paths relative to `project`; files outside of it have other conventions."""
    diff = ("diff", "--name-only", "-z", "--relative", "--diff-filter=ACMR")
    if mode == "staged":
        # Those that are no longer on disk too: main() refuses them.
        return sorted(name for name in git(project, *diff, "--cached").split("\0") if name)
    if mode == "changed":
        listed = git(project, *diff, f"{base}...HEAD") + git(project, *diff, "HEAD")
    else:
        listed = git(project, "ls-files", "-z")
    return sorted(name for name in set(listed.split("\0")) if name and (project / name).is_file())


@dataclass
class Scope:
    project: Path
    mode: str
    config: dict
    code: list[str]

    @property
    def tests(self) -> list[str]:
        return [name for name in self.code if re.search(r"\.(test|spec|e2e)\.|(^|/)e2e/", name)]

    @property
    def sources(self) -> list[str]:
        support = re.compile(r"(^|/)(__mocks__|__fixtures__)/")
        return [name for name in self.code if name not in self.tests and not support.search(name)]


def run(scope: Scope, command: list[str], hint: str = "", seconds: int = CHECK_SECONDS) -> str | None:
    """None if `command` passes, else its output and `hint`."""
    try:
        process = subprocess.Popen(
            command,
            cwd=scope.project,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            errors="replace",
            start_new_session=True,
        )
    except FileNotFoundError:
        return f"{command[0]} not found"
    try:
        output, _ = process.communicate(timeout=seconds)
    except BaseException as error:
        # With what it started: npm and npx leave the real tool running.
        os.killpg(process.pid, signal.SIGKILL)
        if not isinstance(error, subprocess.TimeoutExpired):
            raise
        output = f"{process.communicate()[0]}\ntimed out after {seconds} s"
        return f"{output}\n{hint}".strip()
    return None if process.returncode == 0 else f"{output}\n{hint}".strip()


def find_tool(scope: Scope, name: str) -> str | None:
    """The program `name` of the project or on PATH. Without it its check is skipped."""
    found = shutil.which(name, path=str(scope.project / "node_modules" / ".bin")) or shutil.which(name)
    if found is None:
        print(f"gate: {name} is not installed; its check was skipped.", file=sys.stderr)
    return found


def check_filenames(scope: Scope) -> str | None:
    problems = [problem for name in scope.code if (problem := filename_problem(name))]
    return "\n".join(problems) or None


def check_eslint(scope: Scope) -> str | None:
    command = ["npx", "--no-install", "eslint", *scope.code, "--no-error-on-unmatched-pattern"]
    return run(scope, command, "→ Fix the lint errors above; rules trace to docs/clean-code.md.")


def check_dispatch_props(scope: Scope) -> str | None:
    hits = [
        f"{name}:{number}:{line}"
        for name in scope.sources
        for number, line in enumerate((scope.project / name).read_text(errors="replace").splitlines(), 1)
        if "Dispatch<SetStateAction" in line
    ]
    if not hits:
        return None
    hint = "→ Setter type crossing a boundary: expose onChange/onCommit instead (docs/clean-code.md §2)."
    return "\n".join([*hits, hint])


def check_tests_accompany(scope: Scope) -> str | None:
    if os.environ.get("SKIP_TESTS_CHECK") == "1" or not scope.sources or scope.tests:
        return None
    return "\n".join(
        [
            "Source files changed with no test changes:",
            *(f"  {name}" for name in scope.sources),
            "→ Tests accompany code (docs/clean-code.md §8). Add/adjust tests, or SKIP_TESTS_CHECK=1 for genuine"
            " no-behavior changes (renames, comments).",
        ]
    )


def check_related_tests(scope: Scope) -> str | None:
    command = shlex.split(scope.config.get("testCommand", ""))
    if not command or not scope.sources:
        return None
    return run(scope, [*command, *scope.sources], "→ Related tests failing: fix before proceeding.")


def check_duplication(scope: Scope) -> str | None:
    fallow = find_tool(scope, "fallow")
    hint = (
        "→ New duplication vs baseline. Extract (rule of three) or justify + refresh baseline:"
        " npx fallow dupes --save-baseline"
    )
    return run(scope, [fallow, "audit", "--format", "json"], hint) if fallow else None


def check_jsx_shapes(scope: Scope) -> str | None:
    return run(scope, ["node", str(SCRIPTS / "jsx-shape-dupes.mjs"), "--fail", "apps", "packages"])


def check_knip(scope: Scope) -> str | None:
    knip = find_tool(scope, "knip")
    return run(scope, [knip]) if knip else None


def check_gitleaks(scope: Scope) -> str | None:
    gitleaks = find_tool(scope, "gitleaks")
    what = ["protect", "--staged"] if scope.mode == "staged" else ["detect"]
    return run(scope, [gitleaks, *what, "--no-banner"]) if gitleaks else None


def check_semgrep(scope: Scope) -> str | None:
    semgrep = find_tool(scope, "semgrep")
    return run(scope, [semgrep, "scan", "--config", "auto", "--error", "--quiet", *scope.code]) if semgrep else None


def check_ratchet(scope: Scope) -> str | None:
    return run(scope, ["node", str(SCRIPTS / "ratchet.mjs"), "check"])


def check_boundaries(scope: Scope) -> str | None:
    return run(scope, ["npm", "run", "-s", "lint:boundaries"], "→ Boundary lint failed.")


def check_compiler(scope: Scope) -> str | None:
    return run(scope, ["npm", "run", "-s", "lint:compiler"], "→ Compiler lint failed.")


def check_e2e(scope: Scope) -> str | None:
    command = scope.config.get("e2eCommand")
    # Through a shell: the command is two, joined with `&&`.
    return run(scope, ["bash", "-c", command], seconds=E2E_SECONDS) if command else None


# By their names in harness.config.json.
CHECKS: dict[str, Callable[[Scope], str | None]] = {
    "filename": check_filenames,
    "eslint": check_eslint,
    "dispatchPropGrep": check_dispatch_props,
    "testsAccompanyCode": check_tests_accompany,
    "relatedTests": check_related_tests,
    "duplication": check_duplication,
    "jsxShapes": check_jsx_shapes,
    "knip": check_knip,
    "gitleaks": check_gitleaks,
    "semgrep": check_semgrep,
    "ratchet": check_ratchet,
    "boundaries": check_boundaries,
    "compiler": check_compiler,
    "e2e": check_e2e,
}


def print_findings(title: str, findings: list[str]) -> None:
    if findings:
        print(f"\n── gate: {title} ──", *(f"{finding}\n" for finding in findings), sep="\n", file=sys.stderr)


def main() -> int:
    parser = argparse.ArgumentParser(description="The quality gate.")
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--staged", action="store_true", help="staged files (the default)")
    modes.add_argument("--changed", nargs="?", const="", metavar="BASE", help="changes since BASE")
    modes.add_argument("--all", action="store_true", help="every file")
    parser.add_argument("--e2e", action="store_true", help="run the end-to-end tests too")
    args = parser.parse_args()

    project = find_project(Path.cwd()) or SCRIPTS.parent
    config = load_config(project)
    mode = "all" if args.all else "staged" if args.changed is None else "changed"
    base = (args.changed or merge_base(project)) if mode == "changed" else ""
    code = [name for name in files_in_scope(project, mode, base) if re.search(r"\.(tsx?|jsx?|mjs)$", name)]
    if not code:
        print("gate: no code files in scope — pass.")
        return 0

    # The checks read the disk, so they would not see what is about to be committed.
    missing = [name for name in code if not (project / name).is_file()]
    if missing:
        print("gate: BLOCKED — staged, but not on disk; stage the rename or removal:", *missing, file=sys.stderr)
        return 2

    scope = Scope(project, mode, config, code)
    reports: list[str] = []
    failures: list[str] = []
    for name, check in CHECKS.items():
        level = config.get("checks", {}).get(name, "off")
        if level == "off" or (name == "e2e" and not args.e2e):
            continue
        finding = check(scope)
        if finding is not None:
            (reports if level == "report" else failures).append(f"[{name}]\n{finding}")

    print_findings("advisory findings (non-blocking)", reports)
    print_findings("BLOCKED — fix the following", failures)
    if failures:
        return 2
    print("gate: all checks passed.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
