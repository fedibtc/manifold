#!/usr/bin/env python3
"""The Claude Code hooks of operator-ui, registered in .claude/settings.json.

Usage: scripts/claude_hook.py HOOK   (Claude Code sends the event as JSON on stdin)

  pre-write     before Write and Edit: the name of a new file follows the convention
  post-write    after Write and Edit: format and lint the file
  pre-commit    before Bash: a `git commit` has to pass the gate for staged files
  stop-gate     before Claude stops: uncommitted work has to pass the gate
  stop-review   before Claude stops: the reviewers look at the branch

Exits with 2 to send what it wrote to stderr back to Claude.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
from collections.abc import Callable
from pathlib import Path

from check_filename import filename_problem
from gate import CONFIG_NAME, SCRIPTS, find_project, git

SEND_BACK = 2


def send_back(message: str) -> int:
    print(message, file=sys.stderr)
    return SEND_BACK


def written_file(event: dict) -> Path | None:
    name = event.get("tool_input", {}).get("file_path")
    return Path(os.path.abspath(name)) if name else None


def run_script(name: str, *arguments: str) -> int:
    # stdout of a hook that passes is only for the transcript; what counts is stderr.
    return subprocess.run([sys.executable, str(SCRIPTS / name), *arguments], stdin=subprocess.DEVNULL).returncode


def pre_write(event: dict) -> int:
    # Protected folders are not checked here: the standards-hooks plugin does that,
    # also when Claude runs from the root of the monorepo, where this hook isn't
    # loaded. It reads agent-toolkit.json, the only place with their list.
    file = written_file(event)
    if file is None:
        return 0
    project = find_project(file.parent)
    if project is None:
        return send_back(f"harness: no {CONFIG_NAME} above {file} — fail closed.")
    is_new = event.get("tool_name") == "Write" and not file.is_file()
    if is_new and file.suffix in (".ts", ".tsx", ".js", ".jsx"):
        problem = filename_problem(str(file.relative_to(project)))
        if problem:
            return send_back(problem)
    return 0


def post_write(event: dict) -> int:
    file = written_file(event)
    if file is None or not file.is_file() or file.suffix not in (".ts", ".tsx", ".js", ".jsx", ".mjs"):
        return 0
    project = find_project(file.parent)
    if project is None:
        return 0
    tools = project / "node_modules" / ".bin"
    if not (tools / "biome").exists() or not (tools / "eslint").exists():
        return 0  # before `pnpm install`
    # What biome cannot parse, eslint reports.
    subprocess.run(
        [str(tools / "biome"), "format", "--write", str(file)],
        cwd=project,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    lint = subprocess.run(
        [str(tools / "eslint"), "--fix", str(file)],
        cwd=project,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    if lint.returncode == 0:
        return 0
    findings = "\n".join(lint.stdout.splitlines()[:40])
    return send_back(f"Lint errors remain in {file} — fix them now (rules trace to docs/clean-code.md):\n{findings}")


def pre_commit(event: dict) -> int:
    command = event.get("tool_input", {}).get("command", "")
    if not re.search(r"(^|[;&|]\s*)git\s+commit", command, re.MULTILINE):
        return 0
    if run_script("gate.py", "--staged") != 0:
        return send_back("Commit blocked by quality gate — resolve the findings above, restage, and retry.")
    return 0


def stop_gate(event: dict) -> int:
    # Claude already went on once because of a Stop hook: don't keep it going forever.
    if event.get("stop_hook_active"):
        return 0
    if not git(Path.cwd(), "diff", "--name-only", "--diff-filter=ACMR", "HEAD"):
        return 0
    if run_script("gate.py", "--changed") != 0:
        return send_back("Work does not pass the quality gate yet — fix the findings above before finishing.")
    return 0


def stop_review(event: dict) -> int:
    # codex is the only reviewer that runs from a shell.
    if event.get("stop_hook_active") or shutil.which("codex") is None:
        return 0
    if run_script("review.py") == SEND_BACK:
        return send_back("Blocking reviewer reported findings — address them before finishing.")
    return 0


HOOKS: dict[str, Callable[[dict], int]] = {
    "pre-write": pre_write,
    "post-write": post_write,
    "pre-commit": pre_commit,
    "stop-gate": stop_gate,
    "stop-review": stop_review,
}


def main() -> int:
    parser = argparse.ArgumentParser(description="The Claude Code hooks of operator-ui.")
    parser.add_argument("hook", choices=HOOKS)
    hook = HOOKS[parser.parse_args().hook]
    try:
        event = json.load(sys.stdin)
    except ValueError as error:
        sys.exit(f"error: the hook event is not JSON: {error}")
    return hook(event)


if __name__ == "__main__":
    sys.exit(main())
