# Decentralized Federations

Shared monorepo for the Federation Decentralization Scaling project. Contains component design docs, the cross-component protocol, and reference Rust types.

## Contributing

Bug reports and feature ideas are welcome! For external contributions,
please open a brief issue rather than a pull request. See our
[contribution guidelines](./CONTRIBUTING.md).

For security-sensitive bugs, please follow our
[private reporting instructions](./SECURITY.md#reporting).

## Repository structure

| Path | Description |
| --- | --- |
| `crates/fa-client/` | Consumer-neutral, stateful Federation Ambassador library - [start here](./crates/fa-client/specs/ARCH-fa-client.md) |
| `crates/fa-cli/` | Development/test-only terminal and E2E consumer of `fa-client` |
| `crates/mg/` | Manifold Guardian (MG): `core` (the daemon and the capability traits it defines), `fedimint` and `nostr` (implementations of them), `bin` (the composition root) |
| `crates/setup-payment-publisher/` | Production custodian tool for signing and publishing the common setup-payment federation policy |
| `crates/` | Remaining Rust workspace crates: shared domain/service types, daemons, and test infrastructure |
| `docs/fedi-app/` | Fedi app design (the primary `fa-client` consumer) |
| `crates/liquidity-manager-daemon/` | FLIP (Federation Liquidity Provisioner) daemon - [start here](./crates/liquidity-manager-daemon/specs/ARCH-liquidity-manager.md) |
| `docs/liquidity-manager/` | FLIP open-items tracker, trust-validation implementation guide, and Docker packaging notes |
| `crates/mg/specs/` | Manifold Guardian (MG) design - [start here](./crates/mg/specs/ARCH-manifold-guardian.md) |
| `packages/fleet-manager/` | Manifold Guardian 0.1 Umbrel/StartOS package skeletons |

## Development environment

Run `nix-shell` in this directory before Cargo commands. In a shared checkout, use the root `npins/sources.json`; the standalone tree includes its own copy.

Cargo takes Fedimint and `librocksdb-sys` from commits of our forks, which `Cargo.toml` names. Our patches to them are commits there. Keep the Fedimint commit equal to the `fedimint-manifold` pin.

In a shared checkout the PeerBadge SDK, Stability Pool and fedi-social are directories next to this one. In the standalone tree, `Cargo.toml` names published commits of the first two. Its shell links fedi-social, from the `fedi` pin in `npins/sources.json`, under `.nix-deps/`.

## `defe` development test runner

This workspace includes `defe`, a local client/server helper for integration tests that need temporary resources such as a Nostr relay.

Smoke-test the server/client loop from the repository root with:

```bash
cargo build -p defe -p defe-client
target/debug/defe exec target/debug/defe-cli ping
# or run the server through Cargo after building the client:
cargo run -p defe -- exec target/debug/defe-cli ping
```

Wrap a command that needs a relay or push-gateway lease with:

```bash
target/debug/defe exec target/debug/defe-cli --request-relay -- sh -c 'echo "$DEV_DEFE_NOSTR_RELAY_URL"'
target/debug/defe exec target/debug/defe-cli --request-relay=exclusive -- <cmd> [args...]
target/debug/defe exec target/debug/defe-cli --request-push-gateway -- sh -c 'echo "$DEV_DEFE_PUSH_GATEWAY_URL"'
target/debug/defe exec target/debug/defe-cli --request-bitcoind -- sh -c 'echo "$DEV_DEFE_BITCOIND_URL"'
```

`defe-cli --request-relay` exports `DEV_DEFE_NOSTR_RELAY_URL`, `DEV_DEFE_NOSTR_RELAY_PORT`, and `DEV_DEFE_NOSTR_RELAY_DATA_DIR` for the child command. `defe-cli --request-push-gateway` exports `DEV_DEFE_PUSH_GATEWAY_URL`, `DEV_DEFE_PUSH_GATEWAY_PORT`, `DEV_DEFE_PUSH_GATEWAY_APP_ID`, and `DEV_DEFE_PUSH_GATEWAY_DATABASE_PATH`. `defe-cli --request-bitcoind` starts Bitcoin Core in regtest mode and exports `DEV_DEFE_BITCOIND_URL`, `DEV_DEFE_BITCOIND_RPC_HOST`, `DEV_DEFE_BITCOIND_RPC_PORT`, `DEV_DEFE_BITCOIND_P2P_PORT`, `DEV_DEFE_BITCOIND_RPC_USERNAME`, `DEV_DEFE_BITCOIND_RPC_PASSWORD`, and `DEV_DEFE_BITCOIND_DATA_DIR`; Manifold Guardian E2E tests pass these through to `--bitcoind-*` daemon args. In all cases the wrapper keeps the lease alive until the child exits. Regular workspace tests should use fake or lightweight resources and do not require `nostr-rs-relay` or `bitcoind`; the low-level `defe`/`defe-client` real relay probes are opt-in ignored tests gated by `DEV_DEFE_RUN_REAL_NOSTR_RELAY_TESTS=1`.

Build managed resource binaries before using a persistent server, or add the Cargo profile output directory to the managed-binary search path:

```bash
cargo build -p defe -p defe-client -p fedi-decentralized-push-gateway
cargo run -p defe -- --binary-path target/debug exec target/debug/defe-cli --request-push-gateway -- <cmd>
```

For iterative local development, start a persistent dev server from the Nix dev shell:

```bash
nix-shell
just defe-serve
```

In another `nix-shell` terminal, run tests normally:

```bash
cargo test
# or
cargo nextest run
```

The dev shell exports `DEFE_SOCKET="$PWD/.defe.sock"` and sets `DEV_DEFE_SOCKET_PATH` to the same workspace-local socket so tests using `AsyncDefeClient::connect_from_env().await` can connect to the persistent server. `just defe-serve` uses the same default when `DEFE_SOCKET` is unset, then does one initial build and starts `systemfd` socket activation plus `cargo watch` to restart the built `defe` binary with request logging enabled on stderr. It watches `${CARGO_TARGET_DIR:-target}/<profile-dir>` and defaults to `debug`; `CARGO_PROFILE=debug` and `CARGO_PROFILE=dev` both use `target/debug`, while `CARGO_PROFILE=release` or a custom profile uses `target/<profile>`.

Outside this persistent dev-server workflow, crates that use `AsyncDefeClient::connect_from_env().await` need either a running server with `DEV_DEFE_SOCKET_PATH` set, or the command must be wrapped by `defe exec`. The unpublished `tests-e2e` crate contains ordinary, non-ignored cross-project tests using this path. Unlike the opt-in ignored probes above, it is expected to request real relay and push-gateway resources through a running `defe` server. Run it under a one-shot server with:

```bash
target/debug/defe --binary-path target/debug exec cargo test -p tests-e2e
```

Plain workspace test runs outside `defe exec` or `just defe-serve` should exclude this crate, because `cargo test -p tests-e2e` is expected to fail without `DEV_DEFE_SOCKET_PATH`.

## CI packaging

On Linux, run `nix-build default.nix -A ci.clippy -A ci.tests --no-out-link` for the workspace checks. The OCI runtime checks are separate `ci` attributes in `default.nix`.

## Image publishing

Fedi's own CI builds the Manifold Guardian, FLIP liquidity-manager, cloud MG
telemetry and push gateway images from a commit of this repository's `master`
and publishes them to the `ghcr.io/fedibtc/manifold-fman`, `manifold-flip`,
`manifold-cloud-fman-telemetry` and `manifold-push-gateway` GHCR packages. A
push to `master` publishes nothing: each publish names its commit. No workflow
in this repository publishes images.

The full commit hash is the image tag, and it serves `linux/amd64` and
`linux/arm64`. No other tag is written: `master` and the `-amd64` and `-arm64`
tags are left over from an earlier workflow and no longer change. GHCR lets a tag
be moved, so deployments pin and roll back to `<commit>@sha256:<index digest>`,
with the digest from the successful build.

The build is `.config/release/manifold-images.sh`, which you can run on an
x86-64 Linux machine with Nix, Git and Python 3:

```bash
.config/release/manifold-images.sh
```

It writes one OCI layout per image to `out/release/manifold-images/` and
uploads nothing. amd64 is `packages.release-container-images` from
`default.nix`. arm64 is `packages.release-container-images-aarch64-linux`,
which cross-compiles the daemons with the flakebox `aarch64-linux` toolchain and
takes the image base packages from `pkgsCross.aarch64-multiplatform`. Each
target contains all four release-profile images. The script also runs the OCI
checks in `ci`, which inspect the amd64 images.

The push gateway image carries no dashboard and no embedded UI, so it is the
only one whose contents do not depend on `operator-ui/`. It is the
same `push-gateway-oci-image` the OCI runtime-contract check already inspects,
so publishing adds a destination rather than a new artifact shape.

Each Nix-built daemon binary embeds its own operator dashboard, built from
`operator-ui/`, and serves it from the listener that already carries its
operator API: `/api` for Manifold Guardian, `/admin` for FLIP. Ordinary Cargo builds
omit those assets. There is no separate dashboard image and no reverse-proxy
sidecar, because the daemon and its dashboard are one origin by construction —
which is what MG's same-origin session cookie and FLIP's bearer token need.
The dashboard shell and its hashed assets load before authentication; the API
namespaces keep their existing authentication.

Manifold Guardian serves the dashboard only when the deployment enables the operator
HTTP listener; see [`packages/fleet-manager`](./packages/fleet-manager/README.md).
