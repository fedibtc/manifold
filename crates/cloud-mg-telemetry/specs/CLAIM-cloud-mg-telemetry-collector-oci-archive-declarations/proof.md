# Proof: Checked cloud MG telemetry collector OCI archive declarations

## Scope and model

Scope: `default.nix` and its pinned sources,
`.config/release/{manifold-images.sh,build-oci-archive.py}`,
`crates/cloud-mg-telemetry/{Cargo.toml,src/**}`,
`docs/telemetry/cloud-collector-testing.md`, and this claim and proof.

The model covers successful Linux evaluation of one explicitly invocable Nix
check and the exact archive derivation it inspects. “Declares” means an OCI
configuration value or a final-rootfs fact checked in that archive. Configured
publication wiring means only that the release script names the same derivation
and converts its archive into the layout meant for GHCR.

## Axioms

The archive-tooling assumption in
[the claim](../CLAIM-cloud-mg-telemetry-collector-oci-archive-declarations.md)
is trusted. Actual publication, GHCR behavior, registry
persistence and contents, tag/digest identity, runtime overrides, secret
delivery, network policy, and deployment selection are outside the claim.

## Argument

1. **[test, code] Exact archive and process declaration.**
   `cloudFmanTelemetryContainerImageCheck` consumes
   `cloudFmanTelemetryContainerImage`, converts and unpacks it, and checks its
   entrypoint, null `Cmd`, `10001:10001` user, and working directory.
   `releaseContainerImages` selects that same derivation.
2. **[test] Final-rootfs executables and data directory.** The check rejects
   escaping or non-executable entrypoint and healthcheck paths in the merged
   rootfs. It requires the image-local data path to be a real mode-`0700`
   directory and verifies that its final-layer entry has UID/GID 10001.
3. **[test] Closed OCI metadata.** The check compares both exposed ports, the
   sole data-volume declaration, healthcheck, OCI labels, and the complete
   environment against exact expected values.
4. **[test, enum] Seven environment defaults.** The expected environment is
   public bind, private bind, data path, key-file path, metrics cadence, journal
   cadence, and `SSL_CERT_FILE`. No other
   environment entry or application-secret value can satisfy the equality.
5. **[code] Configured publication route.** `manifold-images.sh` builds the
   release aggregate of each architecture, and `build-oci-archive.py` converts
   its cloud-collector member, `cloud-fman-telemetry-image`, with `skopeo copy
   docker-archive:` into `manifold-cloud-fman-telemetry.tar`, the layout meant for
   the GHCR package of that name. The upload itself is not in this repository.
   This establishes source correspondence only.
6. **[enum] Invocation boundary.** The release script invokes both collector
   checks, `ci.cloudFmanTelemetryCliContract` and `ci.cloudFmanTelemetryOciImage`,
   on the amd64 archive and stops if one fails. Outside a release, the guarantee
   is conditional on explicit successful invocation.

## Evidence boundary

The exact defaults bind the private listener to `0.0.0.0:8176` and omit
`CLOUD_FMAN_TELEMETRY_PRIVATE_BIND_ISOLATED=true`, public base URL,
environment, and key id. They deliberately do not form a standalone successful
production configuration.

## Residuals

Runtime user, entrypoint, environment, and mount overrides do not change what
the archive declares. Failed or absent publication, a different registry
object, and deployment by another digest do not contradict source-level wiring.

## Weakest links

Tool fidelity is axiomatic. The publication route is `code`, and the exhaustive
environment categorization is `enum`; the archive facts themselves are
checked by the named derivation.
