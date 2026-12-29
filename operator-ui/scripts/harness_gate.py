#!/usr/bin/env python3
"""Runs one of operator-ui's checks for the agent-harness CLI.

Usage: operator-ui/scripts/harness_gate.py [STAGE]   (default: all)

The CLI starts each gate in the root of the Git worktree, without a shell, so the
gates in agent-harness.json can neither change the folder nor chain commands.
"""

from __future__ import annotations

import argparse
import subprocess
import sys
from pathlib import Path

OPERATOR_UI = Path(__file__).resolve().parents[1]
# In the order in which `all` runs them.
STAGES: dict[str, tuple[str, ...]] = {
    "install": ("pnpm install --frozen-lockfile",),
    "typecheck": ("pnpm -r run typecheck",),
    # With `run`: a bare `pnpm ci` is pnpm's own clean install.
    "lint": ("pnpm run ci",),
    # Architecture layers (shared <- features <- pages/app), which biome doesn't know.
    "boundaries": ("pnpm run lint:boundaries",),
    "style": ("node scripts/check-styles.mjs",),
    "structure": ("node scripts/check-structure.mjs",),
    "fallow": ("pnpm exec fallow dead-code", "pnpm exec fallow dupes"),
    "test": ("pnpm -r run test",),
}


def main() -> int:
    parser = argparse.ArgumentParser(description="Runs one of operator-ui's checks.")
    parser.add_argument("stage", nargs="?", default="all", choices=(*STAGES, "all"))
    stage = parser.parse_args().stage
    for name in STAGES if stage == "all" else (stage,):
        for command in STAGES[name]:
            try:
                returncode = subprocess.run(command.split(), cwd=OPERATOR_UI).returncode
            except FileNotFoundError as error:
                sys.exit(f"error: {error.filename} not found")
            if returncode != 0:
                return returncode
    return 0


if __name__ == "__main__":
    sys.exit(main())
