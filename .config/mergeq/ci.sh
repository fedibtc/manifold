#!/usr/bin/env bash
set -euo pipefail

# Standard repo CI entrypoint for `fedibtc/manifold` invoked by `mergeq`
# (`trusted-ci`), `robo.ci.run(...)`, and local checks.
#
# Runs:
#   1. `selfci`: full Nix CI suite (`cargoFmt`, `treefmt`, `clippy`, `leanProofs`,
#      `cargoDependencyHygiene`, `fleetManagerReleaseSync`, `fleetManagerCliContract`,
#      OCI images, and full Rust nextest suite).
#   2. `operator-ui`: `pnpm install --frozen-lockfile`, `typecheck`, `biome` lint
#      (with NixOS glibc dynamic-loader fallback for the pinned npm binary),
#      ESLint compiler/boundaries/css-dupes/structure checks, Vitest unit suite,
#      and Vite production builds.
#
# Usage:
#   ./.config/mergeq/ci.sh                  # run both selfci + operator-ui
#   ./.config/mergeq/ci.sh --job selfci     # run selfci only
#   ./.config/mergeq/ci.sh --job operator-ui

JOB="all"
while [ $# -gt 0 ]; do
  case "$1" in
    --job)
      JOB="${2:?missing value for --job}"
      shift 2
      ;;
    --all)
      JOB="all"
      shift
      ;;
    -h|--help)
      echo "usage: $0 [--all | --job <selfci|operator-ui|all>]"
      exit 0
      ;;
    *)
      echo "unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

run_selfci() {
  echo "=== [manifold CI] Running selfci check (Rust + Lean + OCI + fmt) ==="
  local tmp_roots
  tmp_roots="$(mktemp -d "${TMPDIR:-/tmp}/manifold-selfci-roots.XXXXXX")"
  trap 'rm -rf "$tmp_roots"' RETURN

  if [ -x ./.github/scripts/root-flake-archive ]; then
    nix flake archive --accept-flake-config --no-update-lock-file --json > "$tmp_roots/archive.json"
    ./.github/scripts/root-flake-archive "$tmp_roots/archive.json" "$tmp_roots/roots"
  fi
  nix run --accept-flake-config .#selfci-check -- -b HEAD -c HEAD -p
}

run_operator_ui() {
  echo "=== [manifold CI] Running operator-ui checks (typecheck + lint + test + build) ==="
  nix develop --accept-flake-config --command bash -euo pipefail -c '
    cd operator-ui
    pnpm install --frozen-lockfile
    pnpm run typecheck

    # Run pinned @biomejs/biome: on NixOS without nix-ld, invoke the ELF via
    # the Nix glibc dynamic loader directly so we keep exact lockfile version parity.
    if ! pnpm run lint 2>/dev/null; then
      biome_elf=$(find node_modules/.pnpm -path "*@biomejs/cli-linux-x64/biome" -type f 2>/dev/null | head -n 1 || true)
      glibc_ld=$(ldd "$(command -v node)" 2>/dev/null | awk "/ld-linux/ {print \$1; exit}" || true)
      if [ -n "$biome_elf" ] && [ -n "$glibc_ld" ] && [ -x "$glibc_ld" ]; then
        "$glibc_ld" "$biome_elf" check .
      else
        echo "ERROR: biome lint failed and no NixOS glibc loader fallback found" >&2
        exit 1
      fi
    fi

    pnpm run lint:compiler
    pnpm run lint:boundaries
    pnpm run lint:css-dupes
    pnpm run lint:structure
    pnpm run test
    pnpm run build
  '
}

case "$JOB" in
  all)
    run_selfci
    run_operator_ui
    ;;
  selfci)
    run_selfci
    ;;
  operator-ui)
    run_operator_ui
    ;;
  *)
    echo "unknown --job '$JOB' (expected: all, selfci, operator-ui)" >&2
    exit 2
    ;;
esac
