#!/usr/bin/env python3
"""Builds the Manifold service images that a release publishes, for amd64 and arm64,
with the checks on the amd64 ones. arm64 is cross-compiled, so this needs an x86-64
machine. Nothing is uploaded here.

Usage: .config/release/manifold_images.py
Outputs in out/release/manifold-images:
  <image>.tar    one uncompressed OCI layout with both architectures, per image
  manifest.json  {job, git_sha, files}, with the SHA-256 of each file
"""

from __future__ import annotations

import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent
PROJECT = SCRIPTS.parents[1]
JOB = "manifold-images"
# The published name of each image, and its name in the release aggregates.
IMAGES = {
    "manifold-fman": "fleet-manager-image",
    "manifold-flip": "liquidity-manager-image",
    "manifold-cloud-fman-telemetry": "cloud-fman-telemetry-image",
    "manifold-push-gateway": "push-gateway-image",
}
CHECKS = (
    "ci.cloudFmanTelemetryCliContract",
    "ci.cloudFmanTelemetryOciImage",
    "ci.fleetManagerCliContract",
    "ci.fleetManagerOciImage",
    "ci.liquidityManagerOciImage",
    "ci.pushGatewayOciImage",
)


def run(*command: str, env: dict[str, str] | None = None) -> None:
    status = subprocess.run(command, env=env, check=False).returncode
    if status != 0:
        sys.exit(f"error: {command[0]} failed with status {status}: {' '.join(command)}")


def git(*args: str) -> str:
    result = subprocess.run(["git", "-C", str(PROJECT), *args], check=False, stdout=subprocess.PIPE, text=True)
    if result.returncode != 0:
        sys.exit(f"error: git {' '.join(args)} failed")
    return result.stdout.strip()


def nix_build(*args: str) -> None:
    run("nix-build", "--option", "experimental-features", "", *args)


def build(out: Path, links: Path) -> None:
    default_nix = str(PROJECT / "default.nix")
    print("==> release images", flush=True)
    nix_build(default_nix, "--out-link", f"{links}/amd64", "-A", "packages.release-container-images")
    nix_build(default_nix, "--out-link", f"{links}/arm64", "-A", "packages.release-container-images-aarch64-linux")

    print("==> checks on the images", flush=True)
    nix_build(default_nix, "--no-out-link", *(arg for check in CHECKS for arg in ("-A", check)))

    print("==> OCI layouts", flush=True)
    skopeo = f"with import {default_nix} {{ }}; (import sources.nixpkgs {{ }}).skopeo"
    nix_build("--out-link", f"{links}/skopeo", "-E", skopeo)
    env = {**os.environ, "PATH": f"{links}/skopeo/bin:{os.environ['PATH']}"}
    for name, image in IMAGES.items():
        archives = [f"{arch}={links}/{arch}/{image}" for arch in ("amd64", "arm64")]
        run(sys.executable, str(SCRIPTS / "build-oci-archive.py"), f"{out}/{name}.tar", *archives, env=env)


def write_manifest(out: Path, sha: str) -> None:
    files = {path.name: hashlib.sha256(path.read_bytes()).hexdigest() for path in sorted(out.iterdir())}
    manifest = json.dumps({"job": JOB, "git_sha": sha, "files": files}, indent=2)
    (out / "manifest.json").write_text(manifest + "\n")


def main() -> None:
    out = Path(git("rev-parse", "--show-toplevel"), "out/release", JOB)
    if out.exists():
        shutil.rmtree(out)
    out.mkdir(parents=True)
    sha = git("rev-parse", "HEAD")
    with tempfile.TemporaryDirectory() as links:
        build(out, Path(links))
    write_manifest(out, sha)
    print(f"==> done: {out}")
    for path in sorted(out.iterdir()):
        print(f"{path.stat().st_size:>12} {path.name}")


if __name__ == "__main__":
    main()
