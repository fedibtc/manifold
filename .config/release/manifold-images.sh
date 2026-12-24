#!/usr/bin/env bash
# Build the Manifold service images that a release publishes, for amd64 and
# arm64, with the checks on the amd64 ones. arm64 is cross-compiled, so this
# needs an x86-64 machine. Nothing is uploaded here.
#
# Outputs in out/release/manifold-images: one uncompressed OCI layout with both
# architectures per image (manifold-fman.tar, manifold-flip.tar,
# manifold-cloud-fman-telemetry.tar, manifold-push-gateway.tar),
# manifest.json {job, git_sha, files}.
set -euo pipefail

scripts="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
project="$(cd "$scripts/../.." && pwd)"
root="$(git -C "$scripts" rev-parse --show-toplevel)"
job=manifold-images
out="$root/out/release/$job"
rm -rf "$out"
mkdir -p "$out"
sha="$(git -C "$root" rev-parse HEAD)"
links="$(mktemp -d)"
trap 'rm -rf "$links"' EXIT

build() {
  nix-build --option experimental-features '' "$project/default.nix" "$@"
}

echo "==> release images"
build --out-link "$links/amd64" -A packages.release-container-images
build --out-link "$links/arm64" -A packages.release-container-images-aarch64-linux

echo "==> checks on the images"
build --no-out-link \
  -A ci.cloudFmanTelemetryCliContract \
  -A ci.cloudFmanTelemetryOciImage \
  -A ci.fleetManagerCliContract \
  -A ci.fleetManagerOciImage \
  -A ci.liquidityManagerOciImage \
  -A ci.pushGatewayOciImage

echo "==> OCI layouts"
nix-build --option experimental-features '' --out-link "$links/skopeo" \
  -E "with import $project/default.nix { }; (import sources.nixpkgs { }).skopeo"
while read -r name image; do
  PATH="$links/skopeo/bin:$PATH" python3 "$scripts/build-oci-archive.py" \
    "$out/$name.tar" "amd64=$links/amd64/$image" "arm64=$links/arm64/$image"
done <<'EOF'
manifold-fman fleet-manager-image
manifold-flip liquidity-manager-image
manifold-cloud-fman-telemetry cloud-fman-telemetry-image
manifold-push-gateway push-gateway-image
EOF

python3 - "$out" "$job" "$sha" <<'EOF'
import hashlib, json, pathlib, sys
out, job, sha = pathlib.Path(sys.argv[1]), sys.argv[2], sys.argv[3]
files = {p.name: hashlib.sha256(p.read_bytes()).hexdigest() for p in sorted(out.iterdir())}
(out / "manifest.json").write_text(json.dumps({"job": job, "git_sha": sha, "files": files}, indent=2) + "\n")
EOF
echo "==> done: $out"
ls -l "$out"
