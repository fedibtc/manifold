#!/usr/bin/env python3
"""Runs the Linux checks of default.nix in a `nixos/nix` Docker container.

Usage: scripts/ci_in_docker.py [TARGET ...]   (default: clippy)
Example: scripts/ci_in_docker.py cargoFmt clippy leanProofs

A target is an attribute of `ci` in default.nix; docs/local-linux-ci.md shows how
to list them, and why this takes a container.

Env:
  MAXJOBS    nix --max-jobs (default 2)
  CORES      nix --cores (default 6)
  IMAGE      container image (default nixos/nix:latest)
  CI_SYSTEM  the Nix system (default: that of the container, so nothing is emulated)

`tests` builds fedimintd with lto=fat, in one rustc process that needs well over
8 GiB. Give Docker Desktop about 24 GiB (Settings -> Resources -> Memory), or the
build is killed (exit 137). The other targets fit into the default of about 8 GiB.
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
from pathlib import Path

PROJECT = Path(__file__).resolve().parents[1]
# The container's root is a user that Nix trusts, so it may use these caches.
NIX_CONFIG = """\
substituters = https://cache.nixos.org https://fedibtc-public.cachix.org https://fedimint.cachix.org
trusted-public-keys = cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY= \
fedibtc-public.cachix.org-1:mfQdWhP6FRvPKgQJ02b7K14BWZTll/nZx64E/7AU9KE= \
fedimint.cachix.org-1:FpJJjy1iPVlvyv4OMiN5y9+/arFLPcnZhZVVCHCDYTs="""


def docker_command(repo: Path, targets: list[str]) -> list[str]:
    env = os.environ
    # The whole repository: default.nix also reads what is beside its folder.
    command = ["docker", "run", "--rm", "-v", "defe-nix:/nix", "-v", "defe-home:/root", "-v", f"{repo}:/work"]
    command += ["-e", f"NIX_CONFIG={NIX_CONFIG}", env.get("IMAGE") or "nixos/nix:latest"]
    command += ["nix-build", str("/work" / PROJECT.relative_to(repo) / "default.nix"), "--no-out-link"]
    command += ["--max-jobs", env.get("MAXJOBS") or "2", "--cores", env.get("CORES") or "6"]
    if env.get("CI_SYSTEM"):
        command += ["--argstr", "system", env["CI_SYSTEM"]]
    return command + [arg for target in targets for arg in ("-A", f"ci.{target}")]


def main() -> None:
    targets = sys.argv[1:] or ["clippy"]
    if shutil.which("docker") is None:
        sys.exit("error: docker is not on PATH")
    if subprocess.run(["docker", "info"], check=False, capture_output=True).returncode != 0:
        sys.exit("error: the Docker daemon does not answer (is Docker Desktop running?)")
    git = ["git", "-C", str(PROJECT), "rev-parse", "--show-toplevel"]
    repo = subprocess.run(git, check=False, stdout=subprocess.PIPE, text=True)
    if repo.returncode != 0:
        sys.exit("error: this needs a git checkout")
    # They keep the Nix store and the caches, so only the first run downloads.
    for volume in ("defe-nix", "defe-home"):
        if subprocess.run(["docker", "volume", "create", volume], check=False, stdout=subprocess.DEVNULL).returncode:
            sys.exit(f"error: cannot create the Docker volume {volume}")
    command = docker_command(Path(repo.stdout.strip()).resolve(), targets)
    print(f">>> building {' '.join(targets)}", flush=True)
    os.execvp("docker", command)


if __name__ == "__main__":
    main()
