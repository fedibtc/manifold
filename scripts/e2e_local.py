#!/usr/bin/env python3
"""Runs the full test suite, with the MG_E2E and FLIP_E2E tiers, on the working tree.

Usage: scripts/e2e_local.py [NEXTEST_ARG ...]   (in the dev shell)
Example: scripts/e2e_local.py -E 'binary(=integration_daemon_smoke)'

It does what the check `ci.tests` of default.nix does, with two differences:
  - the binaries of this workspace come from the incremental cargo target dir and
    not from the Nix store, so a second run reuses what the first one compiled;
  - it takes the tree as it is, with untracked files, and needs no commit.
What decides about a merge is that check, not this script.

Env:
  CARGO_PROFILE                build and test with this cargo profile (default: dev)
  CARGO_TARGET_DIR             default: target
  FLIP_E2E_SP_FEDIMINTD_BIN    fedimintd with the stability pool, for the liquidity
                               tests. Manifold's own dev shell sets it. Default: the
                               one that `cargo build` in fedi/ leaves in target-nix
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
from pathlib import Path

PROJECT = Path(__file__).resolve().parents[1]
# The binaries that defe starts as resources, and those that the tests start.
# nextest builds the test binaries.
PACKAGES = ("defe", "fedi-decentralized-push-gateway", "mg", "mg-cli", "fa-cli", "devmon")


def run(*command: str) -> None:
    status = subprocess.run(command, cwd=PROJECT, check=False).returncode
    if status != 0:
        sys.exit(f"error: {command[0]} failed with status {status}: {' '.join(command)}")


def tool(name: str, variable: str = "") -> str:
    """The path of a program from the dev shell. Without this, a test would die of
    a missing one in the middle of the run. The monorepo's shell has another Fedimint
    on PATH, for fedi/, and gives Manifold's in the variable."""
    path = os.environ.get(variable) or shutil.which(name)
    if path is None:
        sys.exit(f"error: {name!r} is not on PATH; run this in the dev shell")
    return path


def cargo_profile(profile: str) -> tuple[list[str], list[str], str]:
    """The profile's arguments for cargo build and for nextest, and its folder."""
    if profile in ("", "debug", "dev"):
        return [], [], "debug"
    return ["--profile", profile], ["--cargo-profile", profile], profile


def test_environment(bin_dir: Path) -> dict[str, str]:
    """What the check `ci.tests` sets too. Every path is given, although the tests
    would look on PATH, so that an error names the variable."""
    return {
        "MG_E2E": "1",
        # A failed test's folder stays, so the MGs log at INFO into files there. The
        # Nix check throws its sandbox away and has only errors, on stderr.
        "MG_E2E_LOG_FILES": "1",
        "MG_E2E_MANIFOLD_GUARDIAN_BIN": str(bin_dir / "fleet-manager"),
        "MG_E2E_MG_CLI_BIN": str(bin_dir / "fman-cli"),
        "MG_E2E_FA_CLI_BIN": str(bin_dir / "fa-cli"),
        "MG_E2E_FEDIMINT_CLI_BIN": tool("fedimint-cli", "MG_E2E_FEDIMINT_CLI_BIN"),
        "MG_E2E_BITCOIN_CLI_BIN": tool("bitcoin-cli"),
        "MG_E2E_ESPLORA_BIN": tool("esplora"),
        "FLIP_E2E_GATEWAYD_BIN": tool("gatewayd", "FLIP_E2E_GATEWAYD_BIN"),
        "FLIP_E2E_GATEWAY_CLI_BIN": tool("gateway-cli", "FLIP_E2E_GATEWAY_CLI_BIN"),
        "FLIP_E2E_FEDIMINTD_BIN": tool("fedimintd", "FLIP_E2E_FEDIMINTD_BIN"),
        "FLIP_E2E_FEDIMINT_CLI_BIN": tool("fedimint-cli", "FLIP_E2E_FEDIMINT_CLI_BIN"),
        "FLIP_E2E_BITCOIN_CLI_BIN": tool("bitcoin-cli"),
    }


def stability_pool_fedimintd() -> str | None:
    built = PROJECT.parent / "fedi/target-nix/debug/fedimintd"
    return os.environ.get("FLIP_E2E_SP_FEDIMINTD_BIN") or (str(built) if built.is_file() else None)


def main() -> None:
    nextest = subprocess.run([tool("cargo"), "nextest", "--version"], check=False, capture_output=True)
    if nextest.returncode != 0:
        sys.exit("error: cargo-nextest not found; run this in the dev shell")
    # The folder with the git dependencies that the build expects. The dev shell
    # makes it too, and then this does nothing.
    if shutil.which("link-external-deps"):
        run("link-external-deps", str(PROJECT))

    build_args, test_args, folder = cargo_profile(os.environ.get("CARGO_PROFILE", ""))
    # Absolute, because nextest starts each test in the folder of its package. The
    # dev shell may set CARGO_BUILD_TARGET_DIR, which this one overrides.
    target = PROJECT / (os.environ.get("CARGO_TARGET_DIR") or "target")
    os.environ["CARGO_TARGET_DIR"] = str(target)
    bin_dir = target / folder
    env = test_environment(bin_dir)
    run("cargo", "build", "--locked", *build_args, *(arg for name in PACKAGES for arg in ("-p", name)))

    os.environ.update(env)
    if sp_fedimintd := stability_pool_fedimintd():
        os.environ["FLIP_E2E_SP_FEDIMINTD_BIN"] = sp_fedimintd
    else:
        print("warning: FLIP_E2E_SP_FEDIMINTD_BIN is not set, so the liquidity tests will fail", file=sys.stderr)

    # A defe server for this run only, as in CI, and not the one of `just defe-serve`.
    defe = [str(bin_dir / "defe"), "--binary-path", str(bin_dir)]
    defe += ["--gatewayd-bin", env["FLIP_E2E_GATEWAYD_BIN"], "--gateway-cli-bin", env["FLIP_E2E_GATEWAY_CLI_BIN"]]
    tests = ["cargo", "nextest", "run", "--features", "fedi-decentralized-cloud-mg-telemetry/defe-test-support"]
    os.chdir(PROJECT)
    os.execv(defe[0], [*defe, "exec", *tests, *test_args, "--workspace", *sys.argv[1:]])


if __name__ == "__main__":
    main()
