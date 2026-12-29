#!/usr/bin/env python3
"""Has every enabled reviewer in harness.config.json review the changes since a base.

Usage: scripts/review.py [BASE]   (default: where the branch left the default branch)

Each reviewer gets its own section, so that none hides what another found. Exits with
2 if a reviewer that is marked as blocking fails.
"""

from __future__ import annotations

import argparse
import shutil
import subprocess
import sys
from pathlib import Path

from gate import SCRIPTS, find_project, git, load_config, merge_base


def main() -> int:
    parser = argparse.ArgumentParser(description="Has every enabled reviewer review the changes since a base.")
    parser.add_argument("base", nargs="?", help="default: where the branch left the default branch")
    args = parser.parse_args()

    project = find_project(Path.cwd()) or SCRIPTS.parent
    base = git(project, "rev-parse", "--verify", f"{args.base or merge_base(project)}^{{commit}}").strip()
    if not git(project, "diff", "--name-only", f"{base}...HEAD") and not git(project, "diff", "--name-only", "HEAD"):
        print(f"review: empty diff vs {base} — nothing to review.")
        return 0

    blocked = False
    for reviewer in load_config(project)["reviewers"]:
        if not reviewer.get("enabled", True):
            continue
        name = reviewer["name"]
        # The reviewer prints below its heading, so nothing may wait in our buffer.
        print(f"\n════════ Reviewer: {name} ════════", flush=True)
        if reviewer["type"] == "subagent":
            print(f"(runs inside Claude Code — invoke the '{reviewer['agent']}' subagent; skipped in shell context)")
        elif reviewer["type"] == "external":
            print("(external PR reviewer — runs via its GitHub App on pull requests; nothing to do locally)")
        elif reviewer["type"] == "cli":
            command = reviewer["command"].replace("{base}", base)
            program = command.split()[0]
            if shutil.which(program) is None:
                print(f"({program} not installed — skipped)")
            elif subprocess.run(["bash", "-c", command], cwd=project).returncode != 0:
                blocking = reviewer.get("blocking", False)
                blocked = blocked or blocking
                print(f"({name} reported findings — {'BLOCKING' if blocking else 'advisory'})")

    print(flush=True)
    if blocked:
        print("review: a blocking reviewer failed.", file=sys.stderr)
        return 2
    print("review: complete (advisory reviewers never block).")
    return 0


if __name__ == "__main__":
    sys.exit(main())
