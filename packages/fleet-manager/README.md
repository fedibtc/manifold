# Manifold Guardian 0.1 packaging

This directory contains the smallest useful packaging artifact for the
Manifold Guardian daemon described by
[`ARCH-manifold-guardian`](../../crates/mg/specs/ARCH-manifold-guardian.md):

- a Nix-built OCI image (`packages.fleet-manager-oci-image` in
  [`default.nix`](../../default.nix)) carrying the single `fleet-manager`
  binary, which is also the `fedimintd` its seats run;
- an entrypoint that wires Bitcoin mainnet and Bitcoin Core RPC settings into
  the daemon's 0.1 CLI args.

Real, shipping packages live outside this repo and pin the published GHCR
images: [umbrel-apps](https://github.com/getumbrel/umbrel-apps) (Umbrel) and
[manifold-fedimint-guardian-startos](https://github.com/Start9-Community/manifold-fedimint-guardian-startos)
(StartOS 0.4). Production packages are updated manually in those repositories;
see [production-releases.md](./production-releases.md). This directory owns
the image entrypoint and operator deployment contract.

The [secure-deployment checklist](./secure-deployment.md) is the authoritative
operator contract for MG's external production envelope. Nothing here
certifies an Umbrel, StartOS, VPS, or any other live deployment.

The `ci.fleetManagerOciImage` check inspects the OCI runtime contract of the
image that `release-container-images` publishes, with the real operator UI and
the release-profile daemon.

The bundled `fedimintd` is compiled into the daemon binary from the Fedimint
source pinned in `npins/sources.json`, at commit
[`86d01162c086`](https://github.com/fedibtc/fedimint/tree/86d01162c0863243f4b20cfcaec9deb05fa78d9f)
of the Fedi fork branch `fedi-release/v0.13.1-fedi7`. It
has no binary release. The pin records its exact source revision.
The image's `org.fedi.fedimintd.release` label is `0.13.1-fedi7.4`, while the typed DKG
identity in `FEDIMINTD_VERSION_0_1` is `0.12.0+fedi`. To update the source pin, change
the Fedimint entry in `npins/sources.json`, not this package. The
`fleet-manager-cli-contract` / OCI-image checks fail if the source pin, DKG constant,
this document, and image label drift apart.

## Runtime contract

The image runs:

```text
fleet-manager serve \
  --data-dir $FLEET_MANAGER_DATA_DIR \
  --manifold-environment $FLEET_MANAGER_MANIFOLD_ENVIRONMENT \
  --bitcoind-url $FLEET_MANAGER_BITCOIND_URL \
  --bitcoind-username $FLEET_MANAGER_BITCOIND_USERNAME \
  --bitcoind-password=$FLEET_MANAGER_BITCOIND_PASSWORD \
  [--esplora-url $FLEET_MANAGER_ESPLORA_URL] \
  [--admin-http-bind $FLEET_MANAGER_ADMIN_HTTP_BIND \
   --admin-http-auth $FLEET_MANAGER_ADMIN_HTTP_AUTH \
   --admin-http-password-file $FLEET_MANAGER_ADMIN_HTTP_PASSWORD_FILE] \
  [--forward-target $FLEET_MANAGER_FORWARD_TARGETS]
```

Seat capacity, price and the answer about a monthly data cap are configured durably during browser or admin-socket onboarding. The daemon presents the available-RAM recommendation from [REQ-seat-capacity-default](../../crates/mg/specs/REQ-seat-capacity-default.md); it is not a process-start argument.

`FLEET_MANAGER_MANIFOLD_ENVIRONMENT` is required and must match the FA and
FLIP deployment (`development`, `staging`, or `production`).
The profile supplies the Bitcoin network; this production package supplies an
operator-owned Bitcoin Core backend instead of any profile Esplora default.
`FLEET_MANAGER_ESPLORA_URL` optionally supplies a trusted, same-network Esplora
fallback for Core RPC errors, including requests for blocks Core has pruned.
It requires the Core settings above; the image supplies no default endpoint.
The push-gateway origin, the only origin MG invokes DKG completion callbacks
and Mobile notifications under, comes from the Manifold environment profile;
the package does not set it. Callback work restored under a changed origin
becomes `operator_blocked`. Telemetry collection
is independent: MG registers with the collector named in the authenticated
setup-payment policy once it has its Holder authorization.

The last three arguments are the operator dashboard and HTTP admin API
([`SPEC-operator-http`](../../crates/mg/specs/SPEC-operator-http.md)). The Nix
release binary embeds the dashboard, so this listener is the only way to reach
it in the image; there is no separate dashboard container. The entrypoint adds
the arguments only when `FLEET_MANAGER_ADMIN_HTTP_BIND` is set, and there is no
default bind address on purpose: `trusted-proxy` is sound only when an
authenticating platform proxy is the listener's sole peer, and `password`
additionally requires `FLEET_MANAGER_ADMIN_HTTP_PASSWORD_FILE`. Setting the auth
mode or the password file without a bind address fails startup rather than
starting a daemon with no dashboard.

`FLEET_MANAGER_FORWARD_TARGETS` lists the web UIs on the host that the
operator's linked phone may open over Guardian Link, as comma-separated
`NAME=ADDRESS` entries with addresses as seen from this container. On umbrelOS:
`host-ui=10.21.0.1:80,host-app-login=10.21.0.1:2000,mg-dashboard=10.21.0.1:<the
app's port>`, where the app's port is `port` in its `umbrel-app.yml` (8483 for
`manifold-fedimint-guardian`), so the dashboard is reached through umbrelOS's
app proxy and its login. The targets and the StartOS values are in
[`SPEC-guardian-link`](../../crates/mg/specs/SPEC-guardian-link.md#web-uis-on-the-host);
without any there is nothing to forward.

No package performs a runtime `fedimintd --version` probe or downloads a binary:
a seat's `fedimintd` is this very binary, spawned under a `fedimintd` argv[0].

## Seat iroh reachability

Each seat's `fedimintd` places its iroh UDP sockets at the seat's p2p and api
ports (the daemon binds those two on all interfaces; ui and metrics stay
loopback-only). Containerized packages should publish the seat port grid as
**UDP** so iroh can hole-punch direct peer paths instead of falling back to
public relays. Only UDP is published: in iroh mode fedimintd binds no TCP
listener at the p2p port, and the api port's plaintext WebSocket client API
(the same public API already served over iroh; admin verbs gated by the
seat's api auth) is deliberately left unpublished. The grid is 4 ports per seat
from `--first-port-base` (default 30000), and seat ordinals are
lifetime-monotonic — a decommissioned seat's ordinal is never reused — so a
fixed mapping such as 30000-30031 covers the first 8 seats a host ever
creates, not 8 concurrent seats. A seat allocated beyond the published range
still works but falls back to relays; extend the mapping (a package update)
to restore direct paths for later ordinals.

## Focused validation

From the repository root:

```sh
packages/fleet-manager/test_entrypoint.py
nix-build default.nix --no-out-link -A ci.fleetManagerCliContract \
  -A ci.fleetManagerReleaseSync -A ci.fleetManagerOciImage
```

The first checks what the entrypoint passes to the daemon. The others check that
the daemon takes these flags, that the Fedimint release is named the same
everywhere, and, on Linux only, the built image.

To build and load the image locally:

```sh
nix-build default.nix -A packages.fleet-manager-oci-image && docker load -i result
```

For a host that runs plain Docker Compose next to its own Bitcoin Core node,
[`compose.example.yaml`](./compose.example.yaml) runs this image as an
unprivileged user with a dedicated RPC user. It is an example to adapt, not a
supported package.

Package manifests are validated in their own repos
(umbrel-apps, manifold-fedimint-guardian-startos), not here.
