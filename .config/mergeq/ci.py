#!/usr/bin/env python3
"""Merge-queue CI entrypoint for this repository.

Runs, inside the flake's dev shell (so the toolchain is the one flake.lock pins):

  operator-ui  The operator-ui workflow's checks: pnpm install --frozen-lockfile,
               typecheck, lint (biome, compiler, boundaries, css-dupes,
               structure), unit tests, the production build, and the mocked
               Playwright e2e suites of both apps (FLIP and MG) on Chromium.
  selfci       The SelfCI suite the "selfci check" PR status runs
               (.config/selfci/ci.sh: cargo fmt, treefmt, clippy, tests, Lean
               proofs, dependency hygiene, release sync, OCI images).

Usage:
  python3 .config/mergeq/ci.py                  # every job, fastest first
  python3 .config/mergeq/ci.py --job operator-ui
  python3 .config/mergeq/ci.py --job selfci
"""

from __future__ import annotations

import argparse
import os
import platform
import shutil
import subprocess
import sys
import tempfile
import time
from collections.abc import Sequence
from pathlib import Path

SCRIPT_PATH = Path(__file__).resolve()
REPO_ROOT = SCRIPT_PATH.parents[2]
IN_SHELL = "MANIFOLD_CI_IN_NIX_SHELL"
JOBS = ("operator-ui", "selfci")


def run_step(name: str, cmd: Sequence[str], *, cwd: Path, env: dict[str, str]) -> int:
    print(f"==> {name}", flush=True)
    start = time.monotonic()
    rc = subprocess.run(list(cmd), cwd=cwd, env=env, check=False).returncode
    elapsed = time.monotonic() - start
    if rc == 0:
        print(f"[PASS] {name} ({elapsed:.2f}s)", flush=True)
    else:
        print(f"[FAIL] {name} (exit={rc}, {elapsed:.2f}s)", file=sys.stderr, flush=True)
    return rc


def run_steps(steps: Sequence[tuple[str, Sequence[str]]], *, cwd: Path, env: dict[str, str]) -> int:
    for name, cmd in steps:
        rc = run_step(name, cmd, cwd=cwd, env=env)
        if rc != 0:
            return rc
    return 0


def nix_patched_biome(ui_dir: Path, scratch: Path) -> Path | None:
    """Return a copy of the lockfile-pinned biome binary that runs on NixOS.

    The npm package ships a generic-Linux ELF for this machine whose
    interpreter (such as /lib64/ld-linux-x86-64.so.2) does not exist on NixOS
    without nix-ld.
    When that is the case, copy it and point the copy at the dev shell's
    glibc loader (the one node uses), so lint keeps the exact pinned version.
    Returns None when the shipped binary already runs as is.
    """
    arch = {"x86_64": "x64", "aarch64": "arm64", "arm64": "arm64"}.get(platform.machine())
    if arch is None:
        return None
    pkg = f"cli-linux-{arch}"
    elves = sorted(ui_dir.glob(f"node_modules/.pnpm/@biomejs+{pkg}@*/node_modules/@biomejs/{pkg}/biome"))
    if not elves or shutil.which("patchelf") is None:
        return None
    elf = elves[-1]
    interp = subprocess.run(["patchelf", "--print-interpreter", str(elf)], capture_output=True, text=True, check=False)
    if interp.returncode != 0 or Path(interp.stdout.strip()).exists():
        return None
    node = shutil.which("node")
    if node is None:
        return None
    loader = subprocess.run(
        ["patchelf", "--print-interpreter", os.path.realpath(node)], capture_output=True, text=True, check=False
    )
    if loader.returncode != 0 or not Path(loader.stdout.strip()).exists():
        return None
    patched = scratch / "biome"
    shutil.copy2(elf, patched)
    subprocess.run(["patchelf", "--set-interpreter", loader.stdout.strip(), str(patched)], check=True)
    print(f"biome: using {elf.name} from {elf.parents[2].name} with interpreter {loader.stdout.strip()}", flush=True)
    return patched


def job_operator_ui(env: dict[str, str]) -> int:
    ui_dir = REPO_ROOT / "operator-ui"
    rc = run_step("operator-ui: pnpm install --frozen-lockfile", ["pnpm", "install", "--frozen-lockfile"], cwd=ui_dir, env=env)
    if rc != 0:
        return rc
    with tempfile.TemporaryDirectory(prefix="manifold-ci-") as scratch:
        biome = nix_patched_biome(ui_dir, Path(scratch))
        ui_env = {**env, "BIOME_BINARY": str(biome)} if biome else env
        rc = run_operator_ui_checks(ui_dir, ui_env)
    if rc != 0:
        return rc
    return run_operator_ui_e2e(ui_dir, env)


def nix_build(*attrs: str) -> list[Path] | None:
    """Build packages from the flake's pinned nixpkgs and return their store paths."""
    out = subprocess.run(
        ["nix", "build", "--no-link", "--print-out-paths", "--inputs-from", str(REPO_ROOT), *(f"nixpkgs#{a}" for a in attrs)],
        capture_output=True,
        text=True,
        check=False,
    )
    if out.returncode != 0:
        print(out.stderr, file=sys.stderr, flush=True)
        return None
    return [Path(line) for line in out.stdout.split()]


def nix_chromium() -> str | None:
    """Return a Chromium from the flake's pinned nixpkgs, for Linux hosts.

    Playwright's own Chromium download is a generic-Linux build that does not
    start on NixOS, so on Linux the e2e run uses nixpkgs' Chromium instead.
    Returns None elsewhere, where Playwright's download runs as is.
    """
    if not sys.platform.startswith("linux"):
        return None
    paths = nix_build("chromium")
    if not paths:
        return None
    chromium = paths[-1] / "bin" / "chromium"
    return str(chromium) if chromium.exists() else None


def nix_fonts_conf(scratch: Path) -> Path | None:
    """Write a fontconfig file that lists fonts from the flake's pinned nixpkgs.

    A bare Linux sandbox may have no fonts at all (no /etc/fonts, nothing in
    the home directory). Chromium then cannot lay out or edit text: typing into
    an input inserts nothing, and some pages crash the renderer. Pointing
    FONTCONFIG_FILE at a known font set makes the e2e run independent of what
    the host happens to have installed.
    """
    paths = nix_build("dejavu_fonts", "liberation_ttf")
    if not paths:
        return None
    dirs = "".join(f"<dir>{p / 'share' / 'fonts'}</dir>" for p in paths)
    conf = scratch / "fonts.conf"
    conf.write_text(
        '<?xml version="1.0"?>\n'
        '<!DOCTYPE fontconfig SYSTEM "urn:fontconfig:fonts.dtd">\n'
        f"<fontconfig>{dirs}<cachedir>{scratch / 'fontconfig-cache'}</cachedir></fontconfig>\n"
    )
    return conf


def run_operator_ui_e2e(ui_dir: Path, env: dict[str, str]) -> int:
    """The mocked Playwright e2e suites of both apps, as the operator-ui workflow runs them."""
    chromium = nix_chromium()
    if chromium is None:
        if sys.platform.startswith("linux"):
            print("[FAIL] operator-ui: no Chromium from nixpkgs for the e2e run", file=sys.stderr, flush=True)
            return 1
        rc = run_step(
            "operator-ui: playwright install chromium", ["pnpm", "exec", "playwright", "install", "chromium"], cwd=ui_dir, env=env
        )
        if rc != 0:
            return rc
        return run_operator_ui_e2e_suites(ui_dir, env)
    with tempfile.TemporaryDirectory(prefix="manifold-e2e-") as scratch:
        fonts_conf = nix_fonts_conf(Path(scratch))
        if fonts_conf is None:
            print("[FAIL] operator-ui: no fonts from nixpkgs for the e2e run", file=sys.stderr, flush=True)
            return 1
        print(f"operator-ui e2e: using {chromium} with fonts from {fonts_conf}", flush=True)
        e2e_env = {**env, "E2E_CHROMIUM_PATH": chromium, "FONTCONFIG_FILE": str(fonts_conf)}
        return run_operator_ui_e2e_suites(ui_dir, e2e_env)


def run_operator_ui_e2e_suites(ui_dir: Path, env: dict[str, str]) -> int:
    for app in ("flip", "mg"):
        rc = run_step(
            f"operator-ui: playwright e2e ({app})",
            ["pnpm", "exec", "playwright", "test", "--reporter=line"],
            cwd=ui_dir,
            env={**env, "E2E_APP": app},
        )
        if rc != 0:
            return rc
    return 0


def run_operator_ui_checks(ui_dir: Path, env: dict[str, str]) -> int:
    scripts = [
        "typecheck",
        "lint",
        "lint:compiler",
        "lint:boundaries",
        "lint:css-dupes",
        "lint:structure",
        "test",
        "build",
    ]
    steps = [(f"operator-ui: pnpm run {s}", ["pnpm", "run", s]) for s in scripts]
    return run_steps(steps, cwd=ui_dir, env=env)


def job_selfci(env: dict[str, str]) -> int:
    # Base and candidate are both the checked-out commit: the queue tests the
    # exact tree it is about to promote.
    return run_step(
        "selfci check",
        ["nix", "run", "--accept-flake-config", ".#selfci-check", "--", "-b", "HEAD", "-c", "HEAD", "-p"],
        cwd=REPO_ROOT,
        env=env,
    )


def run_ci(jobs: Sequence[str]) -> int:
    total_start = time.monotonic()
    env = {**os.environ, "CI": "1"}
    for job in jobs:
        rc = {"operator-ui": job_operator_ui, "selfci": job_selfci}[job](env)
        if rc != 0:
            print(f"CI failed in job {job}", file=sys.stderr, flush=True)
            return rc
    print(f"CI passed: {', '.join(jobs)} ({time.monotonic() - total_start:.2f}s)", flush=True)
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--job", choices=(*JOBS, "all"), default="all")
    args = parser.parse_args()
    jobs = JOBS if args.job == "all" else (args.job,)

    os.chdir(REPO_ROOT)
    if os.environ.get(IN_SHELL):
        return run_ci(jobs)
    if shutil.which("nix") is None:
        print("ERROR: nix not found in PATH", file=sys.stderr, flush=True)
        return 1
    os.environ[IN_SHELL] = "1"
    os.execvp(
        "nix",
        ["nix", "develop", "--accept-flake-config", "--command", sys.executable, str(SCRIPT_PATH), *sys.argv[1:]],
    )


if __name__ == "__main__":
    raise SystemExit(main())
