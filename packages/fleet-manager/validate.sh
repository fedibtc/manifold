#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/../.."

bash -n packages/fleet-manager/entrypoint.sh
bash -n packages/fleet-manager/validate.sh

grep -q -- '--manifold-environment' packages/fleet-manager/entrypoint.sh

# `--option=value` makes a value beginning with `-` unambiguously an option
# value to clap. The stub receives precisely what the release entrypoint execs.
tmp_dir="$(mktemp -d)"
trap 'rm -rf "$tmp_dir"' EXIT
cat >"$tmp_dir/fleet-manager" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$@" >"$FLEET_MANAGER_CAPTURED_ARGV"
EOF
chmod +x "$tmp_dir/fleet-manager"
capture="$tmp_dir/argv"
PATH="$tmp_dir:$PATH" \
  FLEET_MANAGER_CAPTURED_ARGV="$capture" \
  FLEET_MANAGER_MANIFOLD_ENVIRONMENT=development \
  FLEET_MANAGER_BITCOIND_URL=http://127.0.0.1:18443 \
  FLEET_MANAGER_BITCOIND_USERNAME=operator \
  FLEET_MANAGER_BITCOIND_PASSWORD=-leading-hyphen-password \
  packages/fleet-manager/entrypoint.sh
grep -Fx -- '--bitcoind-password=-leading-hyphen-password' "$capture"

# Production starts with its local Bitcoin node and no Esplora fallback.
env -u FLEET_MANAGER_ESPLORA_URL \
  PATH="$tmp_dir:$PATH" FLEET_MANAGER_CAPTURED_ARGV="$capture" \
  FLEET_MANAGER_MANIFOLD_ENVIRONMENT=production \
  FLEET_MANAGER_BITCOIND_URL=http://bitcoin:8332 \
  FLEET_MANAGER_BITCOIND_USERNAME=operator \
  FLEET_MANAGER_BITCOIND_PASSWORD=test-password \
  packages/fleet-manager/entrypoint.sh
grep -Fx -- 'production' "$capture"
# The push gateway comes from the Manifold environment, never the package.
if grep -q -- 'push-gateway' "$capture"; then
  echo 'The entrypoint must not pass a push gateway to the daemon' >&2
  exit 1
fi
if grep -q -- '--esplora-url' "$capture"; then
  echo 'Absent Esplora fallback must not be passed to the daemon' >&2
  exit 1
fi

# An explicit fallback accompanies Core; it never replaces its credentials.
PATH="$tmp_dir:$PATH" FLEET_MANAGER_CAPTURED_ARGV="$capture" \
  FLEET_MANAGER_MANIFOLD_ENVIRONMENT=production \
  FLEET_MANAGER_BITCOIND_URL=http://bitcoin:8332 \
  FLEET_MANAGER_BITCOIND_USERNAME=operator \
  FLEET_MANAGER_BITCOIND_PASSWORD=test-password \
  FLEET_MANAGER_ESPLORA_URL=https://mempool.space/api \
  packages/fleet-manager/entrypoint.sh
grep -Fx -- '--esplora-url' "$capture"
grep -Fx -- 'https://mempool.space/api' "$capture"
grep -Fx -- 'http://bitcoin:8332' "$capture"
grep -Fx -- 'operator' "$capture"
grep -Fx -- '--bitcoind-password=test-password' "$capture"

if env -u FLEET_MANAGER_BITCOIND_URL \
  PATH="$tmp_dir:$PATH" FLEET_MANAGER_CAPTURED_ARGV="$capture" \
  FLEET_MANAGER_MANIFOLD_ENVIRONMENT=production \
  FLEET_MANAGER_ESPLORA_URL=https://mempool.space/api \
  packages/fleet-manager/entrypoint.sh 2>"$tmp_dir/error"; then
  echo 'Production must refuse a missing Bitcoin Core connection' >&2
  exit 1
fi
grep -q 'FLEET_MANAGER_BITCOIND_URL' "$tmp_dir/error"
# The daemon requires the `serve` subcommand; the entrypoint must invoke it.
grep -q 'fleet-manager serve' packages/fleet-manager/entrypoint.sh

# The image is built with Nix, not a vendored Dockerfile. Guard against a
# Dockerfile creeping back in and assert that default.nix still exposes the
# image, its checks and its container-load app.
test ! -e packages/fleet-manager/Dockerfile
grep -q 'fleet-manager-oci-image = fleetManagerContainerImage;' default.nix
grep -q 'fleetManagerOciImage = fleetManagerContainerImageCheck;' default.nix
grep -q 'fleetManagerCliContract = ' default.nix
grep -q 'fleetManagerReleaseSync = ' default.nix
grep -q 'fleet-manager-container-load = {' default.nix

if [ "${1:-}" = --runtime-only ]; then
  exit 0
elif command -v nix-build >/dev/null 2>&1; then
  # Enforce the CLI contract the image entrypoint depends on (the `serve`
  # subcommand and its flags), the fedimint release-identity synchronization,
  # and, on Linux, the produced OCI image's runtime contract.
  checks=(-A ci.fleetManagerCliContract -A ci.fleetManagerReleaseSync)
  if [ "$(uname -s)" = Linux ]; then
    checks+=(-A ci.fleetManagerOciImage)
  fi
  nix-build default.nix --no-out-link "${checks[@]}"
else
  echo "nix-build not found; skipped fleet-manager image + CLI-contract checks" >&2
fi
