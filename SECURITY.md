# Security notes

This repository is experimental infrastructure for decentralized federation components and local development tooling.

## FLIP advertisement ordering

See
[SPEC-flip-advertisement](crates/liquidity-manager-daemon/specs/SPEC-flip-advertisement.md)
for FLIP's relay ordering guarantees and withdrawal limits.

## Nix source inputs and public binary caches

The default development shell's PeerBadge SDK, Fedi, and Fedimint source
inputs are public and pinned in the lockfiles. Neither local builds nor CI need
a cross-repository GitHub token to fetch them.

The flake and Docker CI wrapper advertise the public `fedibtc-public` Cachix
cache alongside the Fedimint cache. SelfCI and the release workflow read
`fedibtc-public` and retain `fedibtc` for existing cached paths. Both workflows
use anonymous reads with `skipPush: true`. CI must not hold cache write access:
anyone who can publish signed paths can affect the binaries consumers
substitute. The release workflow still delivers container images to GHCR.

## Cloud MG telemetry private listener

`cloud-fman-telemetry` separates its authenticated public registration listener
from its private health, readiness, and Prometheus listener. The private
listener has no application-layer authentication. Bind it only to loopback or
an access-controlled telemetry network and deny ingress from the Internet and
untrusted workloads. A non-loopback bind requires an explicit runtime assertion
that deployment policy provides this isolation; the process cannot verify that
NetworkPolicy or an equivalent control exists or is enforced.
Its `/metrics` output contains vetted operational data and stable MG,
guardian-seat, and invite-derived federation identifiers; it never belongs on
the public registration route. The same private listener also serves
`GET /v1/federations`, which returns full invite codes; like `/metrics` it has
no application-layer authentication, so every caller admitted to the private
listener, Prometheus scrapers and health probes included, is trusted with every
exported invite. The private listener also serves `GET /v1/seat-capacity`
and `GET /v1/seat-readiness`. They return the target's public key, collector
times and fields decoded from the MG's own safe events, and no invite,
capability, endpoint or journal position. The collector checks those fields for
bounds and checks that the seat counts agree with each other; it cannot verify
that they are true.

## Image publishing credentials

`.github/workflows/publish.yml` is the only workflow that holds write access to
anything outside this repository. It runs solely on pushes to `master` and on
manual `workflow_dispatch`, never on `pull_request`, so a fork pull request
cannot reach the registry. Keep it that way: adding a `pull_request` trigger
would expose registry write access to untrusted contributors.

GHCR access is the workflow's own `GITHUB_TOKEN` with the `packages: write`
permission — repository-scoped and expiring with each job, so it adds no stored
secret and no cross-repository reach. The four `manifold-*` packages are being
recreated from post-scrub source and will be flipped **public** at the repo
cutover, after which consumers (staging Kubernetes, Umbrel devices) pull them
anonymously with no read credential to distribute or leak. The publish workflow
asserts the visibility expected for the current phase — private until the flip,
public after it — so an accidental visibility change is a loud failure, not a
silent policy change.

`packages: write` makes the job's `GITHUB_TOKEN` a registry write credential
for the job's whole lifetime, which is why the checkout runs with
`persist-credentials: false` — the token must not sit in `.git/config` through
the long build on this shared runner.

Published images must not bake in secrets. The fast Push Gateway and FLIP OCI
checks reject secret-like environment variables; the Manifold Guardian OCI check
asserts its declared entrypoint, runtime environment, volumes, and working
directory. The MG and FLIP checks package UI-enabled CI-profile daemons, which
forces Nix to fetch and build the real operator UI while keeping Rust checks on
one Cargo profile. They validate packaging shape, not the optimized binaries.
Every publish architecture consumes the system-qualified
`release-container-images` aggregate, and only the trusted publish workflow
builds and pushes those release-profile images. Supply deployment configuration
at runtime instead.

## GitHub Actions event allowlist

Use a
[GitHub Actions execution policy](https://docs.github.com/en/actions/how-tos/administer/control-workflow-execution)
to enforce a repository-wide event allowlist. New or edited workflow YAML
cannot enable events outside the list, including `pull_request_target` and
`issue_comment`. The allowlist controls event names only.
Keep the publishing and fork-PR safeguards in the workflow files, including
branch filters, job conditions, token permissions, and which code the workflows
trust. This rollout leaves actor restrictions unchanged.

1. Inspect the top-level `on:` in every file under
   [`.github/workflows/`](.github/workflows/) on `master`, including changes
   about to merge. Check recent runs for other branches and infrequent automation.
   Use the checked-in workflows as your baseline:

   | Workflow | Allowed events it uses |
   | --- | --- |
   | [`operator-ui.yml`](.github/workflows/operator-ui.yml) | `pull_request`, `push` to `master` |
   | [`selfci.yml`](.github/workflows/selfci.yml) | `pull_request`, `workflow_dispatch` |
   | [`publish.yml`](.github/workflows/publish.yml) | `push` to `master`, `workflow_dispatch` |

2. As a repository admin, open **Settings → Actions → Policies**. Record
   existing repository and inherited policies and their enforcement status.
   An applicable event policy replaces
   [GitHub's default `pull_request_target` policy](https://docs.github.com/en/actions/reference/security/securely-using-pull_request_target#default-policy-for-pull_request_target),
   and **Evaluate** does not block runs. If evaluating here would displace
   active protection, keep it in place and evaluate in a test repository first.
   In either repository, target all workflows, including new files. Under
   **Restrict events**, allow only `pull_request`, `push`, and
   `workflow_dispatch`. Leave **Restrict actors** unset. Start in **Evaluate**
   where it preserves existing protection.
3. Check **Settings → Actions → Policy insights** for would-block entries.
   Compare failures with the baseline. Verify required checks on a same-repository
   PR and confirm that fork PRs still follow the usual approval and job-skipping
   rules. On a normal `master` push, verify **Publish images** and the result in
   GHCR. Publishing does not require `release`. Dispatch **SelfCI** on a trusted
   ref. Verify manual **Publish images** at the next planned publish because it
   can move image tags.

   In **Actions**, compare recent **Dependabot Updates** logs with the baseline.
   GitHub exempts its [dynamic updater jobs](https://docs.github.com/en/code-security/concepts/supply-chain-security/dependabot-on-actions)
   from Actions policy checks. Check CI on new or updated Dependabot PRs
   separately: Manifold's PR workflows use `pull_request`.
4. After verifying the normal paths, set the Manifold policy to **Active** and
   repeat the checks as those events occur. If it blocks a legitimate run, use
   **Policy insights** to identify the event, workflow path, and blocking policy.
   If the new policy caused the regression, restore and verify the prior
   effective policy. Only return to **Evaluate** if doing so preserves prior
   active protections; otherwise keep enforcement on and fix the workflow or
   rule. Ask the policy owner to investigate inherited restrictions. After
   recovery, retrigger the check through its normal path. For publishing, use
   the next normal `master` push or dispatch the intended revision. Rerunning
   an old publish uses its original commit and can move an image tag backward.

   Review changes to workflow events against the allowlist in each workflow PR.
   Prefer an existing event to expanding the allowlist.

## Local development services

`defe`, `defe-cli`, and the push gateway resource are local test/development
tools. They bind to loopback or Unix sockets, allocate temporary resources, and
should not be exposed to untrusted networks. Treat paths, process binaries,
environment variables, and resource descriptors as local trusted inputs from
the same developer or CI job.

`MG_E2E_PAUSE_AFTER_PAYOUT_START` is a local fault-injection
seam honored only alongside `MG_E2E_LOCAL_IROH`: it writes a caller-selected
marker after a native payout commit and then deliberately stops making
progress before the MG database link. `MG_E2E_LEGACY_MODULES`, honored only
alongside it too, names a file whose presence makes the MG form federations
with Fedimint's v1 mint, Lightning, and wallet modules, as the payment
federations an MG joins may have. Never set any of these variables in a
production Manifold Guardian process.

The MG uses the effective feature policy (37710, or the legacy 37707
projection) to decide whether to start a guardian transfer; production defaults
to disabled without an admitted policy. The MG resumes stored transfers regardless of the current
start policy and keeps binding replacement and retired-seat removal available
to finish an existing move. The source durably fences and stops its guardian
and confirms its exact retirement backup before releasing the package. The
destination starts the imported guardian at once and backs it up like any
formed seat.
Recovery relies on the configured backup relay returning the latest published
state and on operators never restarting stale local snapshots. Publication
confirmation is not anti-rollback protection: a hostile relay replaying an older
live-seat backup, or a stale source database, can resurrect the source.
This limitation and the latest-backup premise are explicit in
[`SPEC-guardian-transfer`](crates/mg/specs/SPEC-guardian-transfer.md) and the
restore claim. Cryptographic authenticity alone does not establish freshness.

`fa-cli` is also locally invoked, trusted development/test tooling, but it may
contact Iroh relays, pinned remote MG endpoints, and wallet endpoints from
invites. Those endpoints and ordinary `fa-cli` state must remain test-only;
`fa-cli` is not a supported production FA application or wallet. Use only test
federations, credentials, tokens, and funds. Its explicit wallet-secret,
bearer-token, and completion-callback inputs retain the narrower hardened contracts documented in
[`crates/fa-cli/SECURITY.md`](crates/fa-cli/SECURITY.md).
Its development-only guardian-remittance command also trusts the caller's
explicit BtcDepositor account id and pre-sealed metadata and can irreversibly
move wallet value; it performs no production payer-policy validation and must
be used only with test accounts and test funds.

## Sensitive data

### Imported guardian custody

Transfer preserves the source guardian's native identity, not the
destination's mnemonic-derived seat keys; only the admin password is the
destination's own derived one. Imported Iroh secrets and threshold material
are confidential accepted state and belong only in the protected data root,
encrypted recovery payloads, and the Iroh connection between the two MGs
during the hand-over; never diagnostics.
Destination service identity and fee/payment wallets remain local.

The source verifies the FA's signature and ownership and independently requires
the destination's PeerBadge to satisfy its own canonical environment policy,
including fresh revocation checks on every transfer request. The source checks
admission before retirement and every package release; it fails closed if
credentials are missing or verification inputs are unavailable.
The source rejects subject mismatches and invalid issuance offline, before
network trust queries. It bounds concurrent admissions and rejects excess
requests without queueing shared RPC handlers.

Destinations must supply their credential envelope directly. The badge subject
co-signs both the envelope and the exact service-signed transfer request. The
source verifies this binding and applies its complete current trust policy
without advertisement discovery. It rejects missing, null, invalid, unsupported
or oversized proof without a discovery fallback. A complete valid request
remains replayable within the existing one-hour freshness window,
but the source repeats admission and fresh revocation checks on each replay.
This protocol guarantees neither the latest credential nor holder revocation.

Admission does not depend on the destination advertising spare capacity.
The FA retains responsibility for custody-history and holder-diversity checks.
The source does not pin the first destination. Single-host operation therefore
still assumes a non-conflicting FA. Removing a retired guardian deletes only
its local guardian material and then publishes an archive-less tombstone;
it does not prove erasure of historical backups, revoke secrets already held by
a past custodian, or justify forgetting that custodian in FA policy.

### Manifold Guardian bundled guardian process

MG links and directly spawns its pinned `fedimintd` as the guardian process.
Treat that code as part of MG's trusted computing base. The process boundary
contains lifecycle and crash effects; it does not establish a UID, mount,
network, PID, seccomp, or container boundary against a malicious child. A
compromised child can reach fleet authority under the shared single-tenant host
model, as recorded in
[`CLAIM-manifold-guardian-compromised-child-contained`](crates/mg/specs/CLAIM-manifold-guardian-compromised-child-contained.md).
This accepted lack of sandboxing is defense in depth only: it does not weaken
the required operator custody, data-root, admin-socket, credential, backup, or
network boundaries.

MG can pass an explicit Esplora URL alongside Bitcoin Core so the bundled
fedimintd can fetch blocks that Core has pruned. The existing backend also
falls back on other Core RPC errors, including transaction broadcast failures.
Use only an operator-approved, trusted endpoint serving the same Bitcoin
network; it can observe fallback requests, transaction contents, and timing.
The hybrid constructor does not probe or compare the endpoints' chain
identities; operators must configure both for the intended network. Lazy
primary-first chain identity lookup and runtime wallet/network and readiness
checks remain, but do not establish that the fallback matches the primary.
MG does not add a public fallback by default. Re-review this boundary when
the Fedimint pin or fallback endpoint changes.

FLIP treats every federation endpoint in an FA-supplied invite as an outbound
network capability. The default `GlobalOnly` policy accepts only canonical
`iroh://<node-id>` guardian endpoints and rejects every `ws`/`wss` endpoint
before DNS or connector work. The pinned WebSocket connector resolves names
internally and follows redirects, so a separate address check cannot constrain
the socket it eventually opens. Iroh instead authenticates an endpoint identity
and is Manifold's production guardian transport. The explicit
`AllowPrivate` setting admits WebSockets only for non-mainnet local/test
deployments at generation startup. An unconfigured daemon started with the flag
can currently retain it after Admin applies a mainnet setup; do not use that
live-apply sequence in production.

Canonical syntax does not constrain the direct or relay destinations learned
through Iroh discovery. A requester that already holds a valid, unrevoked MG
endorsement can substitute an Iroh node id it owns and publish addressing for
that node. Before end-to-end node authentication, FLIP may send an encrypted
discovery Ping and a QUIC handshake to the published UDP address. A discovered
relay may cause a TCP connection followed initially by a TLS ClientHello, or,
for a cleartext relay, the fixed empty `GET /relay` upgrade request. The
published relay name appears in addressing fields such as SNI and `Host`; a
successful relay handshake may continue with protocol-generated client and
relay frames. The requester cannot select an arbitrary method, path, body,
header set, or subsequent frame contents, use the connection as a general
proxy, read the destination's response, or receive that response through FLIP;
only a generic outcome or timing difference may provide a weak blind
reachability signal. This constrained behavior is an explicitly accepted
low-severity residual as of 2026-08-20, not proof of the broader
no-connection-attempt claim. Deploy FLIP with egress controls when it has
sensitive internal reachability;
otherwise maintaining patched Iroh and Fedimint forks is not required for this
residual. Refusals returned to the FA must not include the endpoint, resolver
result, redirect location, or dial detail.

FLIP's stability-deposit retry contract assumes one active process/runtime
generation per data root, SQLite database, and target-client directory. It
persists a random operation ID and immutable amount/fee tuple before effects,
serializes same-ID attempts, and accepts only an exact global operation-log
receipt whose versioned metadata matches that tuple. Ambiguous errors, crashes,
and cancellation races preserve or terminalize the fence; bounded operation
history is diagnostic only. Malformed, incomplete, or mismatched state requires
operator reconciliation and keeps its reservation. Backup and restore must move
FLIP allocation state and target-client operation logs from one common recovery
point. Revisit this contract before adding replicas, shared client storage,
parallel workers, another submission API, or changing either pinned client.

Do not commit real credentials, Firebase service-account material, Nostr private keys, Fedimint secrets, or production database contents. Tests must use generated or dummy keys and isolated temporary directories. The one deliberate exception is the development/staging placeholder issuer material in `crates/manifold-environment/fixtures/`: those environments' trust roots are declared publicly known and impersonatable (see the SECURITY BLOCKER in that crate), and committing their complete secrets is what pins one canonical issuer authority instead of a last-writer-wins relay event. Nothing production-trusted may ever join that exception.

Push-gateway hook URLs, hook tokens, Firebase/FCM registration tokens,
Firebase service-account material, and FCM OAuth access tokens are bearer or
credential material. They must be
redacted in debug/log output and omitted from client errors except for the
one-time hook token/create response intentionally returned to the authenticated
temporary management caller. That create response must be marked no-store/no-cache.
Generated public hook URLs must use an absolute `https://` origin in production
configuration; local/test insecure origins require an explicit loopback-only
escape hatch. Push-gateway API errors should use the stable sanitized JSON error
envelope rather than forwarding database, provider, parser, or credential details.

MG accepts a DKG completion hook only inside the FA-signed, versioned
`StartDkgWithCallbackRequest` for a seat that FA owns. The callback-free
`StartDkgRequest` is a distinct RPC/signing label; this prevents an older peer
from silently ignoring the callback and beginning DKG. Signature ownership
alone is not an SSRF defense: the daemon must match the parsed URL's origin to
its explicit deployment configuration, require the exact public hook path,
reject credentials, query, fragment and redirects, and permit HTTP only for an
explicitly enabled development loopback origin. Never log or format the
callback URL or its idempotency key. An MG with no configured callback origin
must discard the callback without parsing, persisting, or invoking it and allow
the signed DKG request to proceed. SQLite/WAL files and backups containing
pending callbacks are bearer-capability material. Delivery or a definitive
terminal outcome atomically clears the live plaintext bearer while retaining a
one-way, non-authorizing commitment and sanitized outcome. The commitment
remains confidential and redacted because it is derived from bearer material.
Startup recomputes the commitment for every resumable callback and fails closed
before invocation when the stored plaintext and commitment differ.
Logical clearing does not erase
old SQLite pages, WAL content, or backups, which remain sensitive through
compaction and retention. Invocation errors must discard reqwest's URL-bearing
error detail and expose only a sanitized class or status. MG retains and
parses at most 4,096 bytes from a rate-limit response body before reducing it to
the one recognized sanitized gateway code; larger frames and chunked bodies
remain ordinary retryable rate limits. Graceful shutdown cancels and joins each
in-process invocation before returning. Clearing or canceling local state cannot
retract a request the gateway already accepted; the stable idempotency key makes
that race safe to retry.

Push-gateway mobile app-open/deep-link context must be controlled by hook records
created through the management API. Public hook callers are untrusted and must
not be allowed to inject or override workflow/action/deep-link routing, app-open
behavior, notification kind, recipient identifiers, notification identifiers, or
gateway-reserved push `data` keys, including free-form `data.event_id`.

Push-gateway application logs and metrics must use sanitized route templates and
low-cardinality labels only. Do not log full hook URLs, query strings, hook path tokens, FCM tokens, credential JSON, OAuth access tokens, recipient identifiers,
or registration tokens in metrics. Push-gateway request ids are gateway-generated
and must not trust or propagate client-supplied values that could carry bearer
material.

The guardian telemetry capability is one rotatable bearer secret scoped to an
entire MG. It authorizes authenticated seat discovery, metrics access for
every Running seat, and the MG, seats-host and retained-seat safe-event
journals. It must never be logged, exposed through FA/operator listing APIs, or published on
Nostr. MG derives it from its protected mnemonic using a domain-separated
KDF and stores only its global monotone generation in SQLite. There is no
per-seat secret, generation, rotation, or re-enrollment state; rotation is one
MG-wide operation.

Registration sends the capability with an exact-body NIP-98 proof. In badged
admission mode it also carries current Holder authorization, and the receiver
must completely verify the Holder credential and require the NIP-98 signer to
equal its subject before encrypted persistence. An MG without a badge registers
only with the separate unbadged deployment described in the
[unbadged instance section of `ARCH-cloud-mg-telemetry`](specs/ARCH-cloud-mg-telemetry.md#unbadged-instance).
That deployment keeps the NIP-98 signature, freshness and replay checks but
skips Holder verification, so it relies on its own database, its resource
limits and relay-only connections instead. Receiver databases and backups contain the capability and require
credential-grade encryption and access control. Periodic idempotent
registration is the recovery mechanism after receiver state loss.

Authorization must precede seat lookup, child probing, journal enumeration, and
filesystem access. The proxy may fetch only a selected Running child's fixed
loopback metrics port, rejects redirects, and bounds frames, concurrency, time,
and response bytes. Raw Prometheus bodies, invite codes, journal identifiers,
cursors, MG identities, and seat ids must not enter MG logs or MG's own
metric labels. See
[`SPEC-guardian-telemetry-proxy`](crates/mg/specs/SPEC-guardian-telemetry-proxy.md).

Safe-event journals are a separate local channel from raw guardian metrics and
ordinary stderr logs. The tracing layer accepts only the event-local typed
boolean `safe_to_share = true`, never span fields or rendered child output.
One-shot `fman-cli` processes initialize only ordinary stderr
tracing; they neither open a safe-event journal nor route unmarked operator
result warnings into one.
Records use `tracing_subscriber`'s standard JSON formatter with current-span
and span-list output disabled.
MG and each child exclusively own separate directories with 0700 directory
and 0600 file permissions; a lifetime-held nonblocking writer lock prevents
cross-process append and rotation races. After bounded formatting, event
emitters use nonblocking sends into a fixed 128-record queue; a dedicated OS
thread owns the appender and all filesystem I/O. A full or disconnected queue,
oversized event, or retention/write failure drops diagnostics rather than
blocking guardian operation or growing without bound. Each journal is capped
at two 2.5 MiB segments (5 MiB of record data); startup removes legacy segments
over the current limit and continues the newest segment, terminating an
incomplete crash tail with a newline rather than truncating it. Seat journals live
outside the restart-wiped fedimintd data directory and remain retained across `RestartDKG`
and terminal decommission. The marker remains an audited assertion, not a
sanitizer: changes to marked events or formatted values require the
safe-to-share tracing audit.

Each journal directory also contains a canonical UUIDv7 incarnation file. A
synced pending file is published without replacement by a same-directory hard
link and the directory is synced before pending cleanup. Existing directories
receive one identity without rewriting records. A valid unpublished pending
identity is completed; a malformed unpublished pending file is discarded, while
a malformed published identity fails closed and is never silently regenerated.
List and fetch initialize legacy retained journals under a separate metadata
lock. Fetch compares both request and cursor incarnations before segment
discovery and returns a sanitized typed discontinuity with no journal bytes on
mismatch. Incarnations and coordinates remain forbidden in diagnostics.

The supported storage envelope is a local filesystem where file sync orders
data and inode state before linking, hard links publish atomically without
replacement, and directory sync commits same-directory create, link, rename,
and unlink operations. Advisory locks must cover every official journal
process. One no-follow directory descriptor anchors all metadata and segment
operations; regular entries with unexpected types or link counts fail closed.
Deployment must provide these local-filesystem semantics. Syscall errors fail
journal initialization, but the process cannot detect a network/FUSE filesystem
that returns success without honoring them; behavior outside this envelope is
not detectably safe. Older segments become read-only at reopen, and the writer
continues the newest segment. Written bytes are never rewritten or truncated, so
a served cursor keeps naming the same bytes; the one exception is power loss
between a write and its sync, which can drop a record a reader already saw and
let later records reuse its offsets.

Supported MG restore excludes these journals, or creates new incarnations
before telemetry resumes. A complete persistent-volume snapshot rollback can
restore both records and in-volume identities consistently and is therefore
undetectable by the identity itself. Before starting MG from a stopped
whole-data-root restore, the operational restore procedure must remove the
global `safe-events/` directory and every `seats/*/safe-events/` directory.
Startup then creates fresh journal incarnations. This deliberately discards
restored telemetry journals; do not start the restored daemon before the reset.

Secure MG exposure is not cloud collection. The standalone collector described
by [`ARCH-cloud-mg-telemetry`](specs/ARCH-cloud-mg-telemetry.md) now owns
exact-body NIP-98, live Holder verification in badged mode, encrypted target admission,
leases, and revision fences. It directly polls the typed safe-journal list/fetch
API and the authenticated guardian metrics proxy, archives validated exact
JSONL, retains bounded latest metric snapshots, and exposes them only on its
private listener. Push-gateway's operator adapter is not a trust hop.

The public listener is plaintext HTTP behind deployment-owned TLS termination.
Operators must configure every immediate proxy CIDR the collector may trust and
must make those proxies overwrite `Forwarded`/`X-Forwarded-For`; untrusted peers'
forwarding headers are ignored. Admission applies a hard connection lifetime and
connection cap before body or cryptographic work, then bounded source-prefix,
request, replay, and, in badged mode, PeerBadge-verification admission. Every accepted connection
retains the exclusive data-root lock, and shutdown aborts and joins tracked
connections before the lock can be released.

The database, WAL, archives, keys, and backups are confidential. Startup
authenticates an AEAD key sentinel and the deployment environment and
refuses missing, mismatched, or unsupported-format metadata on populated state.
Each target ciphertext also authenticates its format, deployment profile, key
identifier, target identity, generation, and authorization time. Candidate
databases from an earlier unreleased format must be reset rather than migrated
silently. The data root must be an owned real 0700 directory and its database,
WAL, shared-memory, and lock files must remain 0600 regular files.

Each formed seat's `fedimintd` private config (`private.json`, its DKG key
shares) is plaintext under the data root, alongside the mnemonic that
derives every seat credential; the legacy `private.encrypt` layout locked
it with a password derived from that same mnemonic, so it added no boundary.
The data root's ownership, modes, and volume are the protection
(SPEC-nostr-backup-restore).

The commit-coupled SQLite database, WAL, and archive share one encrypted
persistent volume in the single-active deployment. That volume must provide
local block-filesystem semantics for SQLite WAL shared memory, advisory locks,
`fsync`/`fdatasync`, and durable directory-entry updates. Unsupported
NFS/network/FUSE semantics are outside the deployment contract; the process
checks types, ownership, and modes but cannot prove backend durability.
Expired or quarantined targets are excluded at collection start and again by
the archive/cursor commit transaction. Key delivery and backup placement remain
separate configurable security decisions.

The collector may attach only the private inventory's bounded, authenticated
`fman_id`, display-only `fman_name`, `guardian_seat_id`, and `federation_id`
labels to collected guardian series. The collector derives `federation_id` from
the invite asserted for that exact seat by the authenticated MG. This is
operational attribution, not independent guardian-membership or child-config
attestation, and is insufficient for authorization, billing, or disputes.
`fman_id`, not the collision-prone name, preserves MG identity.
Capabilities, Holder envelopes, endpoints, full invite codes or data, journal selectors,
incarnations, cursors, raw unverified identifiers, and caller-controlled or
unbounded values remain forbidden in labels, logs, traces, and errors.
Seat invites are stored AEAD-encrypted beside their snapshot and leave the
process only through the private listener's federation export.
The collector's stderr formatter accepts only its exact crate-target namespace
before applying `RUST_LOG`; operator directives cannot enable events or spans
under nonmatching dependency targets that may format held endpoint or capability
material. Add bounded, categorized collector diagnostics in that namespace
instead of enabling dependency targets in this process.

Collected metric timestamps are the actual 15- or 30-minute observation times.
Repeated exposition must preserve them; a collector must not make stale values
look fresh. Prometheus/Agent must set both `honor_timestamps: true` and
`track_timestamps_staleness: true` and own TSDB and remote-write semantics.
Remote target failure is exported as stale snapshot metadata and does not make
the process readiness route fail. Per-seat freshness derives only from snapshots
that passed persisted-row revalidation in the same exposition view, never from a
raw stored timestamp. Readiness covers the local database and
ability to serve. Quarantined/expired targets are suppressed immediately and
their latest metric snapshots are deleted rather than reappearing after renewal.

Metrics persistence is capped globally at 128 MiB and 400,000 samples. A
commit stores the snapshots that fit, refreshing already stored seats first,
and leaves the other seats on their previous, aging snapshot. One
immutable exposition generation may be live at a time; concurrent scrapes
share it, while a changed revision gets HTTP 429 until slow readers release the
old backing. Per-seat admitted text is capped at 2 MiB so JSON serialization stays
within the 4 MiB durable row bound. A policy fingerprint covers the inventory
revision and unconditional static method allowlist. MG, Fedimint, and build
release metadata do not authorize targets or enable metric families; a
non-allowlisted method taints only its own family. A fingerprint change atomically
discards snapshots and poll deadlines; Prometheus owns history.
Shutdown and worker-failure paths stop new metrics work but join any cadence
reservation or snapshot commit already in its durability segment. As with
safe-journal commits, storage-device completion retains the operating system
and hardware contract described by the collector testing guide.

For safe journals, a changed persisted source incarnation is a continuity gap,
not an order comparison or cursor continuation. A source-reported retention or
cursor gap under the same incarnation is also durable continuity metadata. The
source may preserve an incarnation only while it durably reserves monotone,
non-reused segment numbers and never rewrites or truncates written bytes: a
reopen continues the newest segment, and a crash tail is terminated with a
newline, not removed. Every journal operation must
stay relative to one safely anchored directory descriptor, reject symbolic and
multiply linked entries, and validate entry types. A supported restore excludes
journals or forces new incarnations. An in-volume
incarnation cannot detect rollback of the entire volume to a self-consistent
snapshot; the operational restore procedure must force new incarnations before
telemetry resumes.

Each exact JSONL fetch batch is one independent zstd frame in its UTC
reception-day stream. The collector must durably create a new daily file's
directory entry, then `fdatasync` each frame before atomically advancing the
SQLite incarnation/cursor and archive offset/hash. Recovery may duplicate a fetch
but must never advance past bytes that were not made durable.
Collection defaults to a separate five-minute log cadence, four concurrent MG
polls, 30 reception days, and 10 GiB of compressed archive data; deployments may
tighten these bounds. A local archive or SQLite durability failure stops the
service rather than retrying across an indeterminate append/commit boundary.

The standalone collector durably admits at most 4,096 MG identities. Expired
and quarantined registration history continues to consume this bound; a new
identity is refused at saturation rather than starving an already admitted target.
Each target durably owns at most 32 typed journal selectors, matching the source
list bound and the archive traversal calculation. Rotating selectors cannot grow
SQLite or filesystem state beyond that limit and is refused without advancing a
cursor. Revisit these coupled target, selector, traversal, quota, and retention
bounds before increasing any one of them or introducing registration deletion.

The push gateway's database-backed hook and durable delivery-outbox state is
currently scoped to exactly one active gateway process, including exactly one
active outbox worker, per configured database. PostgreSQL is the
production-oriented storage backend, but choosing PostgreSQL does not provide a
multi-replica production deployment policy or HA design. Do not run multiple
active gateway processes/workers without an explicit database coordination
design and tests. Outbox rows include push-token snapshots and serialized
notification content and must be protected as sensitive data. Backups and
restored copies of the configured database have the same sensitivity as the live
database and should be encrypted and access-controlled.

Push-gateway public hook invocation currently enforces per-hook fixed-window
rate limits in the configured database together with TTL, revocation, max-use,
body-size, and payload-field checks. New hooks default to 6 accepted invocations
per hour; any higher configured limit should be an explicit test/dev setting or
reviewed production exception. The gateway also has in-memory single-process
abuse and backlog guardrails (source-prefix, per-hook, hook creation,
registration writes, active resource caps, and outbox backlog caps). These
counters reset on restart and are not distributed. Source-prefix limits use the
direct socket peer unless that peer is in configured trusted-proxy CIDRs; trusted
proxies must strip/overwrite the forwarding headers they write
(`X-Forwarded-For` and/or RFC `Forwarded`); a trusted-proxy request whose two
headers name different clients is refused.
These controls are not a substitute for a distributed rate-limit/replay backend,
deployment hardening, or multi-replica worker coordination before public
production exposure. Management and registration endpoints use Nostr/NIP-98
signed requests: the authenticated recipient is the signer’s canonical lowercase
hex public key, the signed event must bind the exact method and
`PUSH_GATEWAY_PUBLIC_BASE_URL` plus request path/query, body methods must bind
the raw-body SHA-256 `payload` tag, timestamps must be fresh, and exact event-id
replay is rejected by the single-process replay cache. Legacy
`PUSH_GATEWAY_APP_ID` and
`PUSH_GATEWAY_UNSAFE_ALLOW_ANY_APP_ID_FOR_TESTS=true` knobs are compatibility
no-ops for endpoint auth and must not be treated as production authorization.

## FA formation inputs

FA formation timing options cross a consumer/CLI input boundary. Keep invalid
timing unconstructible and reject it before durable-state, wallet, lease, or
network work. [`crates/fa-client/SECURITY.md`](crates/fa-client/SECURITY.md)
owns the exact shared native/WASM timer domain and runtime deadline contract.


## MG/FLIP/guardian-telemetry trust material

On Linux, one process-lifetime OS thread creates every supervised `fedimintd`,
so `PR_SET_PDEATHSIG` follows the MG daemon lifetime rather than an ordinary
Tokio worker's lifetime. Seat tasks still own wait, stop, and respawn. An
unexpected exit of the spawner thread is fleet-wide and requires daemon
restart: existing children receive their parent-death signal and the closed
static request channel makes later spawns fail closed. Re-check the
worker-retirement regression and daemon hard-exit contract before changing the
spawner, Tokio runtime, subprocess boundary, or parent-death behavior.

FLIP applies the invite-endpoint boundary above before preview, target-client
join, and gateway attach. Keep all three paths aligned when changing connector
policy. Review the concrete Iroh destination boundary whenever the
Fedimint/Iroh pin, discovery configuration, or connector overrides change.

LNv2 gateway registration transports only the shared canonical
`GatewayApiUrl`: public HTTPS or an identity-shaped Iroh endpoint, with no
credentials, query, fragment, private/loopback host, or unsupported scheme.
MG stores the FA-signed URL through its local admin-authenticated LNv2 API but
does not fetch it; making guardians probe requester-carried URLs would create an
SSRF boundary and turn transient gateway availability into authorization
policy. FLIP sources the URL from gatewayd's own public registrations, never
its credentialed admin URL. FA requires threshold guardian acknowledgements
and fresh aggregate readback before durably binding verification to that exact
URL. Recovery consumes already-signed durable completion evidence before FLIP
rediscovery, so provider disappearance cannot strand federation attachment.
The aggregate reader ignores unrelated entries outside `GatewayApiUrl` policy
individually; such an entry cannot hide a valid exact target.

Production-capable FA, MG, FLIP, push-gateway telemetry, and cloud MG
telemetry collector processes must
select their Manifold environment explicitly. The shared environment profile
provides typed public issuer identities, their signed public authorities, the
minimum accepted PeerBadge trust level, the setup-payment publisher key, and
Nostr relay routing;
MG resolves its relay and publisher from that profile with no CLI override.
Development-only environment-variable overrides are resolved inside the
`manifold-environment` crate and refused outside the Development profile, so
staging and production wiring cannot be silently redirected. MG also binds
each data-root database to its first selected environment before onboarding and
refuses every later cross-environment open before exposing admin or network
services. This prevents policy authenticated under Development from surviving
a restart as Staging or Production. The binding and durable DKG completion
callback storage rewrite the pre-deployment initial migration; preceding
experimental data roots intentionally fail migration checksum validation and
must be recreated rather than being silently assigned an environment or partly
upgraded for callbacks. Identical relay URLs do not give every consumer
identical relay semantics: canonical PeerBadge authorities are pinned from the
profile and their signed locations govern fresh revocation reads, while MG
uses the profile relays for active publication and operator-triggered
Holder-authorization enrollment.
Enrolled complete authorization events are retained in the MG database and
reverified at startup; failed or empty relay answers never empty the cached set. This cache
is carriage, not credential validity: relying FAs still apply current issuer
policy and revocation checks.
Development and staging issuer identities are known-secret placeholders and
must never secure real trust decisions. Production carries only non-placeholder
issuer identity roots, each a personal key held individually by its custodian.
The profile pins one identity-signed public authority per root, fixing its
issuance key and revocation locations for that release. Compromise of a pinned
issuance key permits arbitrary PeerBadge issuance until an authority-changing
release reaches every relying consumer. Compromise of an identity root
also permits forged revocations and requires removing that root.

Adding a production root or replacing its authority requires out-of-band
authorization and possession verification plus an internal custodian record;
names and private operational records do not belong in this public repository.
Every such change ships in a coordinated release to every relying
consumer. Replacing an issuance key makes badges signed by the old key
unverifiable; restore the complete old issuer secret when possible, otherwise
coordinate reissuance. Loss, suspected identity compromise, or custodian
offboarding requires removing the public root through the same rollout. An
empty root set fails verifier construction. The canonical mapping and rollout
contract are defined by
[`SPEC-manifold-environment`](crates/manifold-environment/specs/SPEC-manifold-environment.md).
Production also pins its setup-payment publisher and Guardian Verification Fee
account in that profile.

The environment profile pins the Fedi support key that MG operators chat
with over NIP-17
([SPEC-mg-support-chat](crates/mg/specs/SPEC-mg-support-chat.md)).
Development and staging pin known-secret test keys, so anyone can write as
"Fedi support" there. Production pins a key that Fedi support holds. The
effective feature policy can name another support key, which then wins. The
feature publisher (or the legacy setup-payment publisher before the first
feature snapshot) can make MGs talk to a key of its choice. The MG shows
only messages sealed by that key or by itself, as plain text. Fedi support
sees the MG's service public key and the operator's words. Relays cannot
read messages, but they see each wrap's recipient key, its size, when it was
published, and the IP address that published or fetched it. The MG stores
the thread in plain text in its database. The development and staging
support secrets are public, so anyone can read and write those chats; use
them only for synthetic conversations.

Each relying path applies the same profile-owned minimum PeerBadge trust level
after complete authentication and schema parsing. A profile-policy change must
roll out across all of them as one coordinated deployment so mixed versions
cannot disagree about admission.

Treat FA-, app-, Nostr-, metadata-, and MG API-provided trust material as
untrusted input until the component that relies on it verifies it locally.
FA metadata maintenance rejects keys over 128 bytes and every unknown key
before probing fedimintd; refusal logs contain only the bounded reason and key
length, never attacker-controlled key bytes — the sanitization is structural,
in that the logging path is handed only the key length. Seat-binding validation
likewise reports a fixed reason for a non-canonical peer id rather than retaining
the rejected id for later formatting. Name, icon URL, terms URL, and
welcome message each have a 65,536-byte raw resource cap, followed by trimmed
semantic maxima of 30, 2,048, 2,048, and 500 bytes respectively; guardians submit the
accepted original string. Name and welcome message also reject bidirectional
control and zero-width characters; homoglyph spoofing within accepted scripts
remains possible. Icon and terms URLs must name a public host — loopback, link-local,
and RFC-1918 addresses, `localhost` names, and bare undotted hostnames are
refused — but DNS is not resolved, and consumers fetching these URLs still need
their own fetch-time policy. Fedi app settings have smaller per-key raw caps
(at most 16,384 bytes) and strict formats: flags, canonical msat amounts,
the app's own currency list, community invites that Fedi's parser accepts,
and Matrix room ids. V1 community invite metadata URLs follow the icon URL
rule: linked communities trigger automatic fetches from members' devices.
DNS and redirect checks remain
the fetching client's responsibility. The app settings' stored size stays under
a quarter of the object cap. Valid fields together can still exceed the cap
(padded display and terms fields alone can), and MG refuses such a target before
voting. Settings that steer payments (`vetted_gateways`,
`recurringd_api`, `fedi:fixed_exchange_rate`) or block the whole federation
(popup expiry) are not served. Amount limits may stop receives, never sends. The
seat-binding directory has a 65,536-byte raw and canonical cap, and each
guardian votes only for a directory whose entry for its own seat carries its
own attestation key, refusing when it cannot derive its own peer id: an
attacker-assembled directory verifies on every signature, so the self-seat
check is what keeps an authorized FA from having honest guardians vouch seats
to foreign keys. Tests pin rejection before child access, padded semantic
maxima, exact raw submission, and the self-seat refusal.

FA-signed envelope verification discards serde parse detail when typed payload
decoding fails. Its loggable authentication error retains only the fixed verb
label, so rejected field names and values cannot forge daemon log records.
Revisit these caps and the no-rate-limit boundary together before
adding metadata keys or increasing the transport frame. Both ordinary metadata
and guardian-fee proposals commit to the exact consensus base occurrence and
share one guarded whole-map merge path. The meta module has no atomic CAS, so
the FA must serialize these operations across verbs, reread threshold consensus
after each wave, and rebase/replay on staleness. Within one exact base and one
live FA invocation, it records
acknowledged rows and retries only unresolved guardians with capped exponential
backoff; a new base resets that set. Cancellation or FA restart performs safe
exact replay and may resubmit rows because acknowledgements are deliberately
not durable. The combination of bounded inputs and selective live-invocation
retry keeps an unavailable minority from amplifying near-transport-limit
payloads.
The complete raw consensus object has a separate inclusive 1,048,576-byte cap,
enforced by FA immediately after live reads before hash/parse/fan-out during
both seat-binding publication and later maintenance, and by MG before parsing
the current object or submitting the canonical target.
Metadata bases are bound to the meta module's monotone consensus revision, so
a base names one occurrence of the board state: a board that returns
byte-exactly to an old state does so under a fresh revision and a fresh base,
and nothing bound to the earlier occurrence — a signed request, a delayed
handler, an admission pin — can re-match it.
Each live seat loop also keeps one pin — the single whole-object target
admitted for the live occurrence: identical retries are allowed, but a
differently targeted Iroh
handler for the same live occurrence is refused with the distinct
`MetaTargetConflict`, not the retryable
stale-base answer, so the FA stops same-base retries against a pinned guardian
instead of treating the pin as transient. One pin is the complete state:
staleness is checked against a fresh consensus read before the pin, and a
superseded occurrence can never become current again, so its pin fences
nothing and is simply replaced — no history, cap, or eviction policy.
The target is pinned before entering the fallible child submit RPC, because an
error response cannot prove that the guardian did not accept the vote; an
ambiguous response therefore permits only exact replay for that occurrence.
A process restart clears the pin together with every
handler it fences. The residual wedge is same-revision equivocation, the
intended refusal: sub-threshold waves of two *different* targets on one live
occurrence can leave both unreachable until enough MG processes restart or
the base moves, and the fee verb shares the same pin, so fee and metadata
proposals cross-block on a shared occurrence. Ordinary do/undo/redo-differently
cannot compose into this, because the undo mints a fresh occurrence. A
durable signed mutation sequence can replace the restart-scoped pin if the
product later needs immediate supersession within one occurrence.
`fedi:fman_api_urls` consensus metadata is a public directory only; it is not
trust evidence. External verifiers may use that directory to query public MG
APIs; FA instead reconnects through its persisted formation locator for each
consensus-listed MG and verifies the signed `GetFmanTrustMaterial` response
against that identity. FLIP receives those responses with the request,
independently verifies and joins each one to the exact MG identity named by
the verified `fedi:fman_seat_bindings` directory, and then evaluates its current
credentials. Peer attestations come from consensus metadata, not the live
response.

`MgPeerAttestation` binds an MG service/ad key to a concrete federation peer
and that seat's public guardian-fee account
using the canonical payload `{ type: "fedi.fman.peer-attestation", version: 1,
attestation }` and signature domain `fedi-fman-peer-attestation/v1\0`. FLIP must
verify each attestation, match it to the invite-code-previewed federation config,
check holder authorizations and backing credentials, and perform required issuer
revocation lookups before accepting liquidity. Multiple peers operated by the
same MG are valid, but that MG counts once as a trusted identity for policy
thresholds. Identity equality and threshold counting must use canonical parsed
Nostr public keys, not raw strings or alternate encodings such as `npub`/NIP-21
URIs. Fee accounts in a verified directory must be unique single-signature
`BtcDepositor` accounts. FA formation checks each against the earlier signed
seat acceptance before publication, and every guardian-fee vote validates the
complete consensus directory so replacing a minority recipient cannot reach
threshold.

The current v1 MG enables the public trust-material API. The generic iroh RPC
adapter limits raw request frames to 1 MiB, 128 concurrent stream handlers, and
a 10-second initial-frame read. The version-only trust-material request rejects
unknown fields, and the handler reads no fleet, seat, child, or federation
state. It has no endpoint-specific rate limit, so deployment-level abuse
controls remain necessary. Relying verifiers must cap canonical response size,
public API URLs, holder authorizations, and credentials; reject responses outside
their own freshness and future-clock-skew policies; and fail closed when required issuer
revocation lookups are unavailable. The response signature and every holder
authorization must bind to the exact `material.fman_pubkey` selected from
consensus metadata; relayed material from another MG is rejected unless a
future protocol explicitly defines delegation.

FLIP and FA liquidity readers accept MG evidence up to seven days after its
signed issuance time and ignore the deprecated optional expiry hint. MGs
emit the legacy one-hour expiry hint for old readers, without lifetime
negotiation. This age limit does not prove availability: a stopped MG can remain
trusted within that window. Removing an authorization from newly issued MG
material does not revoke older signed evidence: it remains eligible within the
same window absent issuer revocation. Readers check credential admission and
revocation live.
Transfer and replacement readers retain their existing narrower verification
rules.

Each seat's fedimintd binds its p2p and api ports on all interfaces because
its iroh UDP sockets live at those addresses; ui and metrics stay loopback. In
iroh mode the p2p port has no TCP listener, but the api port also serves
fedimint's plaintext WebSocket JSON-RPC API: every public client endpoint is
reachable there without authentication, and only admin endpoints require the
seat's `api_auth`. This is the same logical API already reachable worldwide
over the seat's iroh API endpoint and is accepted; nothing MG-side requires
inbound reachability (relays remain the fallback). Deployments that cannot
firewall the seat grid expose plaintext HTTP/WS and QUIC pre-auth parsing
directly to their network. Containerized packages must publish the seat grid
as UDP only and leave the TCP listener unpublished. Re-check this boundary
whenever the fedimint pin changes what listens at `--bind-api`/`--bind-p2p`
or the API-secret/transport policy changes.


## FLIP backup archive integrity

A FLIP backup archive carries a SHA-256 digest per archived file and restore
verifies every one before the archive is applied. This detects corruption: a bad
sector, a truncated copy, an interrupted transfer.

It authenticates nothing. The digests are stored inside the archive they
describe, so anyone who can modify the archive can recompute them to match. A
restore that succeeds proves the archive is internally consistent, and does not
prove it is the archive FLIP wrote. Treat archive custody as the control that
matters: an archive holds identity secrets and possibly the local secret-store
key, so it is secret material, and its integrity currently rests on where it is
kept rather than on anything the format proves.

Authenticating an archive needs a signature or a MAC over a key the archive does
not carry. That work is open and is tracked in
[`docs/liquidity-manager/liquidity-manager-open-items.md`](./docs/liquidity-manager/liquidity-manager-open-items.md).


## FLIP Admin API credential rotation

Rotating the FLIP Admin API token supersedes the boot bootstrap token for every
request the running daemon serves. A daemon that cannot read its rotated token
locks the authenticated surface rather than falling back, so breaking the secret
store is not a way to re-enable a credential the operator retired.

That lock would also shut the operator out of the API they need in order to
diagnose the storage failure. The `allow_bootstrap_token_fallback` break-glass
argument reopens the fallback and accepts the bootstrap token again. It is
deliberate, and it defines the boundary rotation actually provides.

Rotation protects the token against an adversary who reaches the admin port. It
does not protect it against an adversary who can set process arguments and
restart the daemon: that adversary re-enables the bootstrap token by
configuration. Requiring a restart is the boundary, not an obstacle to overcome
— recovery is meant to need control of the deployment rather than reach to the
port.

Two consequences for operators. Keep the bootstrap token as a live secret for
the life of the deployment, with the same handling as the rotated one; a
rotation retires it from the request path and not from the deployment. And treat
the ability to restart a FLIP process with chosen arguments as equivalent to
holding the current admin token, when sizing who may operate the host.

The fallback is off by default, applies only while the rotated token cannot be
read at all, and logs a warning on every request it admits. Restore the storage
and restart without it.


## FLIP live-restore allocation authority

An accepted FLIP allocation is durable authority for later provider funding.
Live restore compares the running generation's accepted allocation identities
with the staged archive while new allocation commits are fenced. It refuses an
archive that omits or replaces an identity before tearing down the running
generation. One generation admits only one pending restore, so a concurrently
staged archive cannot be installed later after authority has advanced. Do not
bypass these refusals by deleting SQLite rows or using fresh-host restore mode
against the same active deployment: either action discards the only available
cross-generation authority and can repeat externally irreversible work.

Fresh-host disaster recovery cannot perform this comparison because no newer
generation is present. Before returning such a restore to service, the operator
must select the intended archive and reconcile its allocation and funding history
with the provider wallet, gateway, and target federation. The daemon does not
silently assert that an archive is the latest financial history.


## FLIP provider-wallet manual recovery

An externally accepted provider-wallet send can outlive loss of its response,
txid, and all promptly available chain or target-side evidence.
`in_doubt` and `manual_review_required` fence automatic resubmission, but an
authenticated `SafeToRetry` resolution is an operator assertion: it resets the
operation to `pending` and permits the allocation worker to submit it again.
Admin authentication proves authority to make that assertion, not that the
first send did not happen. Operators must reconcile the provider wallet and
external systems out of band before selecting `SafeToRetry`; otherwise the
accepted first send plus lost evidence plus a mistaken authenticated resolution
can duplicate the submission and payment.

[`gateway::tests::manual_safe_to_retry_resubmits_an_accepted_unknown_gateway_send`](./crates/liquidity-manager-daemon/src/gateway.rs)
reproduces this boundary deterministically. Re-check it whenever manual
resolution, wallet/chain/target evidence, or provider-wallet idempotency changes.


## MG key-locked ecash payments

The FA-facing RPC service currently has no rate limiting. Unsigned availability
and quote calls allocate no durable state, but they and invalid paid
presentations still consume bounded compute; deployment-level abuse controls
remain necessary for untrusted exposure.

Seat payments are Fedimint notes locked to quote-specific keys derived by the
MG. Spend keys and reconstructed bearer notes must never be logged, formatted
in `Debug` output, included in errors or metrics, or written to Nostr backups.
The signed quote binds the FA, payment federation, denominations, and blinded
nonces; `CreateSeat` persists payment evidence with the accepted seat before
handing it to fedimint's durable receive state machine. Aggregate blinded
signatures and operation ids are public; spend keys and reconstructed notes are
not.

Payment-federation invites reach the MG only through the authenticated
common setup-payment publication, whose admission rejects invites containing a
Fedimint API bearer secret before invoking Fedimint client code (the pinned
client logs complete invites at debug verbosity). The retained event and its
derived membership live in SQLite. Treat the MG SQLite database and WAL,
per-federation wallet databases, data-root copies, and all backups as sensitive
credential-bearing state. They must never appear in advertisements,
availability responses, logs, errors, or non-operator output. Encrypt and
access-control them accordingly; deleting an exported backup requires a
separate retention policy and does not follow from removing the live settings
row. Common-set removal never deletes the wallet: a removed member's wallet
database and balance stay in place. After restart the wallet lazily reopens the
retained client from its durable scope prefix when queried or swept. One process
attempts that reopen only once; cancellation or failure requires restart so a
dependency task left behind cannot race a second database opener. Do not destroy
the retained scope merely because its client is dormant. Treat an API secret used
with an older MG while debug or trace logging was enabled as exposed: rotate
or revoke it, restrict retained logs as credential material, and scrub or
destroy them under the deployment's log-retention policy.

MG's native payout boundary returns a v1/v2 operation id only after the pinned
client's local durable operation commit. Serialized starts reject a reused v1
invoice that already names a completed operation, rather than returning its old
success as a new payout. Exact-id status and await validate the
MG payout metadata in that wallet scope and do not request another invoice or
start another payment. A terminal Lightning rail result remains separate from
active mint change, input, or refund state machines, so destruction decisions
must continue to require both facts.

Operator payout requests carry a caller-generated request id. MG first commits
that id with its exact wallet scope and destination snapshot in SQLite, then
serializes lookup/start within the wallet scope. Native v1/v2 metadata carries
the same id and destination snapshot. A retry in another scope fails. A retry in
the original scope
returns the stored destination snapshot, so changing the configured destination
cannot retarget an existing job. Process death or a lost response
after the native commit therefore leaves an operation that `PayoutStatus`,
`AwaitPayout`, or the repeated sweep can discover without requesting another
invoice or starting another outgoing payment. Protect and back up the MG
SQLite database together with wallet databases at one quiesced/common restore
point: losing or restoring either side independently removes the cross-database
recovery argument. The destination binding in native metadata makes detectable
skew fail closed instead of correlating an old operation to a retargeted job.

Native await uses the terminal observed directly from the subscription; it does
not require the dependency's best-effort outcome-cache write to succeed. It
rereads the independent active-state-machine fact after terminal observation
and consults cached v1 state only for the refund distinction hidden by v1's
aggregate failure result.

## MG guardian-fee collection

Guardian-fee revenue lives in the same Fedimint clients used for payments, under the MG's one mnemonic-derived root
([REQ-guardian-fee-remittance](specs/REQ-guardian-fee-remittance.md)). Their
databases hold spendable ecash and the recipient account key, so they are
credential-bearing state under the same handling rules as the payment wallet's
databases above.

Fee value movement is deliberately a client capability, not a guardian one.
The vault receives the seat's public invite code, the committed recipient
account key, and ordinary client-scoping inputs; its transactions never carry
the child's admin password or invoke a guardian/admin mutation. Getting that
public invite may first probe the local child, including an authenticated
read-only phase check, and status presentation reads public config/consensus
state; report-triggered backup may also read existing guardian files. Those
discovery, presentation, and backup reads do not authorize the later client
transaction. Preserve the value-moving boundary — a guardian able to pay
itself through its own consensus authority would be a different and much worse
trust story.

Where the money is owed and how it is moved are separated by crate. The
recipient account and the fee policy a seat votes for are derived and validated
in `mg-core`, which hands the seat's account key to the collection
implementation on every call; an implementation therefore cannot choose an
account of its own. The key material crosses that boundary as a keypair with no
formatting or serialization, and its only constructor takes mnemonic-derived
bytes — review any new caller of `GuardianFeeAccountKey::keypair`.

The FA-facing fee proposal accepts at most the payer-compatible 210,000 ppm.
Every recipient crosses the protocol boundary as a complete single-signature
`BtcDepositor` account plus a repeated matching account id. MG validates the
version-1 weighted-recipient wire, positive non-overflowing weights, strict unique AccountId
order, its own mnemonic-derived guardian account, and the deployment-pinned
Guardian Verification Fee account before touching fedimintd. The fixed policy
gives FA four shares and every guardian one share; one additional share is the
Guardian Verification Fee. FA and MG identities are disjoint by construction,
so there is no combined FA-guardian entry; a colliding account is refused as a
duplicate. Development and staging use known-test Guardian Verification Fee
accounts from the environment profile. Never accept a caller-provided fallback
for the Guardian Verification Fee account.

Each remittance carries an accounting breakdown sealed to the recipient account
key. Decrypted breakdowns and ecash payout tokens are operator-only
output: bearer notes and their plaintext must never be logged, put in `Debug`
output, or persisted outside the client database. A remittance whose breakdown
fails to decrypt is reported with its amount and an error, never dropped —
suppressing it would hide received money.

An accepted FA-triggered claim currently uses the pinned client's generic
receive/reissue finalizer. Its built-in consolidation and denomination balancing
may select pre-existing ordinary wallet notes and charge their input/output fees
to the combined transaction. This is a known economic exposure, not a principal
isolation guarantee.

Refusals are separate: the MG builds and signs the exact payment-funded refund
transaction from that quote's locked notes and the FA's outputs. Submitting that
transaction does not invoke ordinary-wallet funding or consolidation, and its
fees never enter accepted-seat revenue accounting.

The seat row is the sole durable admission outcome. `CreateSeat` reads the
quote's seat row before the offer epoch in one snapshot and repeats both checks
in that order after acquiring SQLite's writer reservation. An existing seat
therefore dominates an epoch change: concurrent duplicates return the same
acceptance rather than one acceptance and one refund-bearing refusal. Every
quote-invalidating epoch change commits before a refusal can depend on it, and
the deterministic refund is instantiated only after admission returns that
refusal. The
`duplicate_snapshots_resolve_to_one_acceptance_without_a_refusal` regression
forces both duplicates to observe the formerly unsafe absent-seat/current-epoch
snapshot before they contend at the writer boundary. Re-check it whenever seat
replay authority, admission ordering, offer-epoch mutation, or refund emission
changes.

The MG's only payment-federation policy source is the authenticated
kind-37707 common set
([SPEC-locked-payment](crates/mg/specs/SPEC-locked-payment.md)):
there is no operator-curated list or admin acceptance verb. Quote acceptance,
paid availability, and wallet join reconciliation all read the retained
admitted membership, and any removal from the set draws a fresh offer epoch in
the same database transaction, refusing (and refunding) outstanding quotes
against removed members. The MG does not publish the membership in kind
37701, `GetAvailability`, or relay tags. FA paid selection independently
consumes the same authenticated common set. Fedi does not yet publish kind
37707, so production paid setup remains unavailable until the first
publication.

FA common-set policy is authorized only by a complete kind-37707 event from the
deployment-pinned Fedi publisher. Admission verifies the event ID and signature,
author, kind, exact `d` tag, 24-hour future timestamp bound, strict
bounded content, public Fedimint invite parsing, absence of API bearer secrets,
and unique derived federation IDs. Checking content without the signed event or
accepting a self-selected author would let an attacker choose payment policy.
Transport code must bound the complete event frame before this content-bounded
admission helper performs cryptography. FA relay and CLI inputs cap a complete
normalized event at 64 KiB; each common-set relay query observes at most 16 candidates and
retains at most 1 MiB.

FA must atomically retain the complete highest admitted event, statically
revalidate that trusted record after restart, and use its opaque admitted value
for NIP-01 rollback checks. Events do not expire: last-known-good policy remains
usable through publisher and relay outages, so an isolated FA may continue
using a federation Fedi has since removed. An accepted event up to 24 hours in
the future can block normally timestamped updates until time catches up.

The pinned Fedi publisher can select every payment federation, publish a stop
set, or direct consumers to attacker-controlled public endpoints. Key compromise
or damaging misconfiguration requires out-of-band key/configuration recovery;
the event format does not authorize its own replacement key. See
[SPEC-setup-payment-federations](specs/SPEC-setup-payment-federations.md) and the
[setup-payment publisher security notes](crates/setup-payment-publisher/SECURITY.md).
That production CLI must durably create a no-overwrite receipt, enforce current
addressable replacement order, publish the same signed event to every canonical
Production relay, and verify canonical readback before reporting success.

MG and FA take feature policy from a separate authenticated address when its
publisher is pinned and has published a feature snapshot. That key controls
release and readiness gates, resource limits, transfer and notification
switches, and the support-chat recipient. Compromise can disrupt new seats or expose support correspondence;
the key is not harmless. It cannot authorize payment membership, set the fee
floor, or change the telemetry registration URL. Only the original payment
publisher can do that. Keep the signing keys in distinct custody. Neither
publication can select its own or the other's trust root. Staging and production have no
feature key until a separately reviewed profile change.

## MG guardian link

The operator's linked phone
([SPEC-guardian-link](crates/mg/specs/SPEC-guardian-link.md)) holds guardian
authority over social recovery: over a connection from the Iroh endpoint it
linked from, it can read any member's recovery video and release the
decryption share of every seat this MG runs whose federation has `fedi-social`.
That is one guardian's share per federation, the same authority a guardian
password typed into the app's guardian mode gives, but the MG calls the
seat's `fedimintd` with the seat's own API password, which never leaves the
host. The device key is that endpoint's secret key, generated at random for
each link and kept in the app's local database with the link; whoever copies
it acts as the linked phone until the link ends. The link ends when the host
revokes it, links another phone, or the push gateway rejects the link's hook
for good: the MG then clears the device key with the hook. When the phone
switches to another MG, it deletes the old link's key as soon as the new link
commits and revokes the old hook at the gateway. The old MG holds the stale
endpoint until its next delivery attempt finds that hook gone, but no phone
holds its key any more. Only the one-time dashboard
secret, which the dashboard's authentication protects, links a phone. A link
made before this authority existed has no device key and grants nothing.

The same endpoint can also reach web UIs on the MG's host
([SPEC-guardian-link: Web UIs on the host](crates/mg/specs/SPEC-guardian-link.md#web-uis-on-the-host)),
on a separate ALPN, `fedi/fman/guardian-link-forward/1`. The MG serves it only
while both the `guardian_link` and `guardian_link_forward` policy flags are on
(the latter off by default in production) and only when the platform package
names forward targets (`FLEET_MANAGER_FORWARD_TARGETS`); with none it closes
every connection. The caller names one of the fixed targets and never an
address: the host's dashboard (`host-ui`), on umbrelOS the page that signs a
browser in to an app (`host-app-login`), and the MG dashboard through the
umbrelOS app proxy (`mg-dashboard`), never the MG's own listener. Each
stream becomes one TCP connection to that target, and bytes pass through
unchanged. The MG adds no authentication, rate limit or byte cap of its own
beyond 32 open streams: the host's own login is the only guard on the other
side, and behind it the host's admin tools (on umbrelOS, its terminal and file
manager). So whoever copies the device key can, until the link ends, reach
the host's login pages from anywhere through the relay and try the host
password there; with it, they hold the host. The forward checks the link on
every new connection and closes open ones when the phone is relinked or
revoked, its hook is rejected for good, or either flag turns off.

## Reporting

Do not open a public issue for a security-sensitive problem. Use GitHub's
private vulnerability reporting on this repository ("Report a vulnerability"
under the Security tab); the maintainer team triages those reports. If that
route is unavailable, contact the repository maintainers privately instead of
posting exploit details publicly.
