# Deploy the cloud MG telemetry collector

This is the secure-deployment entry point for the cloud MG telemetry
collector. The collector runs as one active process over one encrypted
persistent volume.

The software production-readiness assessment assumes the controls below; it
does **not** verify a particular cluster, registry, secret manager, storage
system, Prometheus backend, backup system, or operator procedure. Satisfying
this guide's controls is necessary, but not by itself sufficient, for a
deployment to fall inside that assessment. A deployment that does not satisfy
them is outside the collector's supported production envelope, even if the
process starts.

## Secure-deployment contract and checklist

Before an operator calls a deployment production, it should record evidence for
every item. The startup gates only the items explicitly called out below; a
checked box is an operator assertion, not evidence supplied by this repository.

- [ ] **Artifact correspondence:** select the collector by immutable registry
  digest, establish that its manifest, configuration, and layer blobs are the
  exact checked Nix OCI archive from the reviewed source revision, and prohibit
  entrypoint overrides, injected executables/libraries, or other
  code-affecting runtime substitutions.
- [ ] **Single-active coupled storage:** run exactly one active collector with
  exclusive access to one volume that contains its SQLite database, WAL/SHM,
  and `logs/`. Use neither a remote database, shared filesystem, object-store
  archive, rolling overlap, nor multi-active replicas.
- [ ] **Encrypted, qualified storage:** use an encrypted persistent volume and
  encrypted backups. Qualify the storage stack's destructive and failure
  behavior for this workload; the application key does not encrypt the archive.
- [ ] **Data-root provisioning:** provision the empty mount as
  `10001:10001`, mode `0700`, and verify that UID 10001 can create and fsync a
  file before registration ingress is enabled.
- [ ] **Secret and data custody:** deliver the 32-byte key read-only, outside
  the image and environment; limit live data and key access to the runtime
  service plus explicitly trusted provisioning/backup identities, and limit
  backup copies to explicitly trusted backup identities. Treat any identity
  that copies the source key or prepares an existing data volume as a key and
  data custodian.
- [ ] **Public registration boundary:** terminate TLS before the collector and
  forward only `/v1/telemetry/registrations` to port 8175. Keep
  `PUBLIC_BASE_URL` equal to that externally visible HTTPS origin, without a
  path or trailing slash.
- [ ] **Private-listener isolation:** never expose port 8176 through public
  ingress. Bind it to loopback or enforce a telemetry-network firewall or
  NetworkPolicy that admits only the Prometheus scraper, the authorized probe
  source and the consumers of the private exports (federation and seat
  report exports); prove the policy with negative reachability tests. Setting
  `PRIVATE_BIND_ISOLATED=true` asserts this control but does not provide it.
- [ ] **Protocol compatibility:** deploy a collector that supports the MG
  telemetry ALPN `fedi/fman/guardian-telemetry/1`. Do not configure a MG or
  Fedimint release allowlist: the collector retains every independently valid
  family from compatible targets and continues journal polling when metrics are
  absent or invalid.
- [ ] **Telemetry backend:** configure the Prometheus-compatible backend with
  `honor_timestamps: true` and `track_timestamps_staleness: true`; assign TSDB,
  WAL, staleness, remote-write, and Grafana-query ownership to that backend.
  Grafana must query the backend, never the collector's private endpoint.
- [ ] **Coupled recovery:** stop the collector; take SQLite, WAL/SHM, `logs/`,
  and the matching key/key ID from one recovery point; restore them together
  to a private empty volume; and admit traffic only after startup recovery and
  `/ready` succeed.
- [ ] **Capacity and response:** reserve filesystem headroom beyond the archive
  quota for SQLite and WAL, monitor free space and admission-discard/rejection
  signals, and use the documented poison/capacity recovery procedure. Do not
  treat a retention reduction as immediate free space.
- [ ] **Traffic and shutdown:** use `/health` for liveness and `/ready` for
  readiness, keep unready instances out of traffic, send SIGTERM, and configure
  at least a 75-second termination grace period.

The rest of this guide explains and operationalizes this contract. It does not
create a second deployment guide.

## Image and process contract

Build or load the image on Linux:

```console
nix build .#cloud-fman-telemetry-oci-image
nix run .#cloud-fman-telemetry-container-load
```

The image runs as numeric UID/GID `10001:10001`, exposes public registration on
8175 and private observability on 8176, and owns
`/var/lib/cloud-fman-telemetry`. Mount one encrypted persistent volume there.
Mount the 32-byte application key read-only at
`/run/secrets/cloud-fman-telemetry-key`; do not put it in an environment
variable or image layer. The runtime file must be readable only by the service
identity. If the platform cannot project that ownership directly, a separately
trusted provisioning identity may read the source secret only to create the
UID-10001 runtime copy. Restrict that identity and its immutable image as key
custodians; this source-secret boundary is not enforced by the collector. If
that identity also prepares an existing data volume, it can read the collector
state and archive and is a trusted data custodian too.

The image-layer directory is mode 0700 and owned by 10001, which also gives a
new Docker named volume that ownership. Kubernetes, host-path, and already
existing volumes replace the image inode. Provision the empty mount with exact
mode 0700 and ownership `10001:10001`; Kubernetes requires a privileged init
step or equivalent storage provisioning because `fsGroup` alone does not set
the directory owner or exact mode. Run the service with `runAsUser: 10001` and
`runAsGroup: 10001`, then verify both ownership/mode and that UID 10001 can
create and fsync a file there before enabling registration ingress. The daemon
intentionally does not start as root to repair volume ownership.

Use exactly one active container for a volume. Do not use a remote SQLite
database, shared filesystem, object-store archive, rolling overlap, or
multi-active replica set. Those arrangements break the archive-before-cursor
commit invariant.

Copy [`config.example.env`](../../packages/cloud-fman-telemetry/config.example.env)
and replace every placeholder. `cloud-fman-telemetry --help` is the
authoritative CLI and environment-variable schema. In particular:

- `PUBLIC_BASE_URL` is the externally visible HTTPS origin, with no path or
  trailing slash. Terminate TLS before the collector and forward only
  `/v1/telemetry/registrations` to port 8175.
- A non-loopback `PRIVATE_BIND` requires `PRIVATE_BIND_ISOLATED=true`. This is an
  explicit operator assertion, not an application check of NetworkPolicy.
- `ENVIRONMENT` selects credential verification policy; it does not select an
  MG or Fedimint version. The telemetry ALPN is the wire-compatibility
  boundary. A future incompatible protocol needs a new negotiated ALPN/version,
  not a release-version setting.
- metrics cadence is exactly 900 or 1800 seconds. Production should begin at
  1800 seconds. Safe-journal cadence is independent and defaults to 300 seconds.
- the archive quota is compressed bytes and hard-fails new appends at the
  configured bound. Retention is by UTC reception day, not event timestamp.

The container healthcheck calls `GET /health`. Configure orchestration liveness
to the same path and readiness to `GET /ready` on port 8176. Both return 204
when healthy. Readiness reports local store and serving health; one unreachable
MG does not make the service unready. Send SIGTERM and use a 75-second
orchestrator termination grace period to leave margin for listener drain, the current
60-second metrics target budget and final bounded durability work.

## Private Prometheus boundary

Port 8176 has no application-layer authentication. Bind it to loopback or an
access-controlled telemetry network. Network policy must admit only the
Prometheus scraper, the health-probe source and the consumers of the private
exports below; never route it through public ingress. Stable MG and seat identities appear in its vetted metrics. The
collector refuses a non-loopback bind without the explicit isolation assertion,
but it cannot prove that the asserted deployment policy exists or works.

### Federation export

Port 8176 also serves `GET /v1/federations`. It returns
`{"version":1,"federations":[{"federation_id","invite_code","seats","last_seen_ms"}]}`
for the current seats of active targets. The route has no application-layer
authentication, like the rest of this listener, and the response holds full
invite codes, so network policy for port 8176 admits only the Prometheus
scraper, the health-probe source, and the consumers of the private exports.
Each admitted caller can read every exported invite, and so can
any process sharing the collector's loopback network namespace.

### Seat report exports

Port 8176 also serves `GET /v1/seat-capacity` and `GET /v1/seat-readiness`.
Each returns `{"schema_version":1,"generated_at","reports":[...]}`, with one
entry per active, unexpired MG that has a stored report:

- `/v1/seat-capacity`: `mg_pubkey`, `observed_at`, `available_seats`,
  `accepting_seats`, `max_seats`, `memory_max_seats`, `policy_max_seats`,
  `cpu_max_seats`, `cpu_count`, `cpu_iterations_per_sec`,
  `cpu_single_core_iterations_per_sec`, `disk_max_seats`, `unlock_max_seats`,
  `monthly_data_budget` (`"not_set"`,
  `"unlimited"`, or the operator's GB as a decimal string; `null` before
  0.1.16 or for a token the collector does not know) and `mg_version`.
- `/v1/seat-readiness`: `mg_pubkey`, `observed_at`, `ready`, `relay`,
  `discovery`, `bitcoin`, `version`, `pressure`, `cpu_pressure_6h_pct`,
  `cpu_pressure_3_5d_pct`, `io_pressure_6h_pct`, `io_pressure_3_5d_pct`,
  `max_cpu_pressure_6h_pct`, `max_cpu_pressure_3_5d_pct`,
  `max_io_pressure_6h_pct`, `max_io_pressure_3_5d_pct`,
  `memory_pressure_6h_pct`, `memory_pressure_3_5d_pct`,
  `max_memory_pressure_6h_pct`, `max_memory_pressure_3_5d_pct`,
  `ordering_latency`, `ordering_latency_6h_ms`, `max_ordering_latency_6h_ms`,
  `uptime`, `uptime_1d_pct`, `uptime_7d_pct`,
  `uptime_30d_pct`, `min_uptime_1d_pct`, `min_uptime_7d_pct` and
  `min_uptime_30d_pct`.

Times are RFC 3339 UTC. A field that the MG's release does not journal is
`null`: releases before 0.1.4 journal only `available_seats`,
`accepting_seats` and `max_seats`, and no readiness uptime fields, and
releases before 0.1.9 no readiness `version`, and releases before 0.1.16 no
`pressure` or pressure fields and no CPU fields, and releases before 0.1.17
no `disk_max_seats`, and releases before 0.1.23 no `unlock_max_seats`. A pressure average is also `null` where the MG
cannot read its counters or has not yet sampled half its window, and the
thresholds without a policy limit. Releases without the ordering latency
check journal none of its fields; `ordering_latency_6h_ms` (the 6-hour
average of the median running seat's consensus ordering latency, in
milliseconds) is also `null` until the MG has measured an interval, and both
figures are `null` while it runs no seat.
`max_seats` is also `null` while the operator limit is automatic, and
`cpu_max_seats` while the setup-payment policy sets no per-seat CPU budget,
and `disk_max_seats` while the MG does not measure its data filesystem (local
E2E, or a failed measurement).
`cpu_iterations_per_sec` is the MG's measured CPU capacity, the score of
its CPU benchmark summed over `cpu_count` workers, and
`cpu_single_core_iterations_per_sec` the score of one worker; all three are
`null` before the MG's first measurement, after a failed one and in local
E2E. A store
failure answers 503. Only `policy_max_seats` is capped, at the setup-payment
maximum of 256 seats per MG; before 0.1.4 the operator limit is the only one
and has no upper bound. The values are MG-asserted and checked
only for bounds and agreement; `ARCH-cloud-mg-telemetry` lists the rules. A
consumer of these routes needs network admission to port 8176, and with it
reads `/metrics` and every invite in `/v1/federations` as well.

An MG whose release journals neither event never appears in these exports, not
even with `null` fields. Absence means that the collector has no report from
the MG, not that the MG is offline, so the reports are not the list of MGs.

These routes come with migration `0006`, which adds the `mg_reports` table. An
older collector image does not start on a database that holds a migration it
does not know. To roll back, restore the coupled backup taken before the
upgrade, or stop the collector, drop `mg_reports` and delete the version 6 row
from `_sqlx_migrations`.

Prometheus must preserve the collector's observation timestamps:

```yaml
scrape_configs:
  - job_name: cloud-fman-telemetry
    scheme: http
    static_configs:
      - targets: ["cloud-fman-telemetry.telemetry.svc:8176"]
    metrics_path: /metrics
    scrape_interval: 30s
    honor_timestamps: true
    track_timestamps_staleness: true
```

The collector makes a deliberate observation at its configured 15- or
30-minute cadence and repeats its original timestamp between observations. A
30-second Prometheus scrape does not turn it into 30-second source data. Alert
on the exported stale/fresh metadata using the documented two-cadence
threshold. Grafana queries Prometheus (or its remote-write backend), never this
`/metrics` endpoint.

The collector exports
`cloud_fman_telemetry_metrics_admission_total{event=...}` with exactly six
events: `admitted`, `known_deny_discarded`, `unknown_discarded`,
`invalid_admitted_discarded`, `rejected`, and `invalid_federation_invite`. The
last one counts a running seat that the collector skipped because its invite
does not parse. The collector scrapes only seats the MG lists as `running`. A
seat in any other state has nothing to collect: the collector skips it without
counting it, the poll still completes, and its `seat_fresh` stays 0. Discard events mean the collector
kept independently valid allowlisted families while omitting the affected
family; they do not expose the discarded family's name, labels, or values.
`target_fresh=1` therefore means the target completed a bounded safe projection,
not that every desired family was present or valid.
`cloud_fman_telemetry_seat_fresh{fman_id,fman_name,guardian_seat_id,state}`
reports each seat of the MG's latest successful seat listing. `state` is the
lifecycle state the MG stated for the seat, one of `forming`,
`transferring_in`, `running`, `data_loss`, `transferred`, `removed`,
`decommissioned`, and `unknown`. `unknown` is a seat that an MG release before
seat states listed without an invite, or a listing stored before the collector
recorded states. A `running` seat at 0 is a seat that keeps `target_fresh` at
0, including one that never served an observation. A seat in any other state,
such as `transferred` for a seat whose guardian moved to another MG, is
expected at 0 and does not keep `target_fresh` at 0, so alert on
`seat_fresh{state="running"} == 0`, not on every seat at 0. A seat that
changes state starts a new series. A collector built before seat states
cannot read the listing of an MG that states them and counts every poll of
that MG as a `list` failure, so upgrade the collector before MGs. Upgrading
the collector alone does not clear a target held at `target_fresh` 0 by a seat
whose guardian moved away in a transfer: an MG release before seat states
(0.1.21 and older) still lists that seat with its formed invite, which the
collector reads as `running` and keeps scraping. That target becomes fresh
only once its MG runs a release that states seat states. Alert on increases in
`unknown_discarded`, `invalid_admitted_discarded`, or `rejected` and investigate
before changing the inventory. The collector also emits at most one fixed,
`safe_to_share` projection-degradation warning per five minutes; it never puts
the target, family, response, label, value, endpoint, or dependency error in that
diagnostic.

It also exports
`cloud_fman_telemetry_metrics_collection_failures_total{stage=...}` with exactly
five stages: `connect` (no connection to the MG), `list` (the seat listing
failed or was malformed), `scrape` (one seat's scrape failed or returned an
unusable response), `deadline` (the target's poll budget ran out, counted
at most once per target poll), and `saturated` (the persisted-state cap left
at least one seat snapshot unstored, counted at most once per target poll).
A steadily increasing `saturated` count means the fleet has outgrown the cap. A
failure that happens after the budget ran out counts as `deadline`, including a
policy admission that ran out of the budget. Invite and policy failures are not
counted here; they
have their own admission events. When target snapshots stop advancing, the
stage that increased shows where polls fail.

## Unbadged instance

MGs without a badge register with a second, separate collector deployment
([ARCH-cloud-mg-telemetry](../../specs/ARCH-cloud-mg-telemetry.md#unbadged-instance)).
It runs the same image with `CLOUD_FMAN_TELEMETRY_ADMISSION=unbadged` and
follows every control in this guide, with its own volume, its own 32-byte key
and key ID, and its own public HTTPS origin. Never point it at the badged
collector's volume or key: the store is bound to its admission mode and
refuses to open the other mode's database.

Unbadged mode requires four limits, and badged mode refuses them:

| Variable | Meaning | Starting value |
| --- | --- | --- |
| `CLOUD_FMAN_TELEMETRY_MAX_TARGETS` | Targets the store holds, 1 to 4,096. A target frees its slot once its lease has lapsed for more than `LOG_RETENTION_DAYS` and retention has emptied its archive. | `1024` |
| `CLOUD_FMAN_TELEMETRY_NEW_TARGETS_PER_HOUR` | Targets created in any trailing hour, across all sources. | `60` |
| `CLOUD_FMAN_TELEMETRY_SOURCE_NEW_TARGETS_PER_HOUR` | Targets one source `/24` or `/64` creates in any trailing hour. The store counts that source's committed creations in the admission transaction, so a registration it refuses or a renewal spends nothing, and a restart does not reset the count. | `4` |
| `CLOUD_FMAN_TELEMETRY_LOG_TARGET_QUOTA_BYTES` | Compressed archive bytes one target holds within retention, at most `LOG_QUOTA_BYTES`. A full target's journal collection waits for retention; nothing is evicted. | `8388608` |

Renewing an existing target counts against none of them. A refused creation
answers 503, and the MG retries at its next reconcile. The existing
per-minute `CLOUD_FMAN_TELEMETRY_SOURCE_BUDGET` applies in both modes and
counts renewals too.

To count creations, the store writes a `(prefix, created_at)` record in
each creation's transaction, with no target identifier, and every journal
poll cycle deletes the records older than one hour. The live store
therefore holds a client prefix for at most one hour plus one
`CLOUD_FMAN_TELEMETRY_LOG_POLL_SECONDS` cycle. A target outlives its record.
A backup taken within that time holds the records it copied, which last as
long as backup retention keeps that backup.

The unbadged build adds migration `0008`, which adds the `source_creations`
table; it runs on badged collectors too, where the table stays empty. An
older collector image does not start on a database that holds a migration it
does not know. To roll back, restore the coupled backup taken before the
upgrade, or stop the collector, drop `source_creations` and delete the
version 8 row from `_sqlx_migrations`.

Both source limits key on the client network prefix, so before opening the
instance, check through its intended ingress that registrations from distinct
client networks reach it as distinct prefixes. List every immediate proxy in
`CLOUD_FMAN_TELEMETRY_TRUSTED_PROXY`. Without that, every MG shares the
proxy's prefix and its budgets.

The unbadged collector has no direct UDP transport. It reaches MGs only
through the default n0 relays and resolves endpoints through n0 DNS and
pkarr, so allow egress to those. For now it does not serve
`GET /v1/federations`, so connect no invite consumer to it. It still stores
each seat's invite as the badged collector does, so an export can be added
later. Its metrics still cover federation-level guardian monitoring. Its MG
series carry `fman_verified="false"`. Scrape it as its own Prometheus job.

Its `GET /v1/seat-capacity` and `GET /v1/seat-readiness` keep the badged
response shape, but every entry comes from an unverified MG. Keep them away
from consumers that expect badged data.

Roll it out in this order:

1. Deploy the unbadged collector.
2. Upgrade the setup-payment publisher to a build that knows
   `unbadged_telemetry_registration_url`. The publisher refuses content
   fields it does not recognize, so an older one rejects the policy, even
   though older policy readers ignore the field.
3. Wait for an MG release that reads the field, planned as 0.1.21.
4. Publish its registration URL, `<origin>/v1/telemetry/registrations`, as
   `unbadged_telemetry_registration_url` in the setup-payment publication
   ([SPEC-setup-payment-federations](../../specs/SPEC-setup-payment-federations.md)).

## Read-only staging comparison

This comparison audits the `k8s-devops` staging manifests at Git revision
`4fa3648421be814d126ebab029f093beac5921e8`, not a running cluster. It is
included to show how the known staging shape compares with this contract. It is
not evidence that Argo applied those manifests, that the cluster enforces them,
or that staging qualifies as production.

| Contract item | Staging-manifest observation | Result |
| --- | --- | --- |
| Artifact correspondence | `overlays/us1/kustomization.yaml` pins the collector by digest. The manifest cannot establish that the registry blobs are the checked Nix archive, that the image came from this revision, or that the live runtime has no substitution. | Partial; correspondence remains unknown. |
| Single-active coupled storage | The Deployment requests one replica, `Recreate`, and a RWO PVC; its data directory holds the coupled state. Live controller and storage behavior remain unknown. | Declared match; not live-verified. |
| Encrypted, qualified storage | `patch-cloud-mg-telemetry-pvc.yaml` selects `us-east-1a-ebs-sc`; the adjacent staging documentation says it is unencrypted and accepts that only for Mutinynet test data. | **Intentional staging relaxation; not production-compatible.** |
| Data-root provisioning and custody | A digest-pinned UID-0 init container sets `10001:10001`/`0700`, verifies fsync as UID 10001, and copies a read-only projected key to memory. The init identity is consequently a source-key/data custodian. Secret-manager, RBAC, and actual access controls are unknown. | Declared match; custody enforcement unknown. |
| Public registration boundary | A TLS Ingress routes only the exact registration path to the public Service. Certificate validity and live routing are unknown. | Declared match; live behavior unknown. |
| Private-listener isolation | The private Service has no Ingress, but the staging documentation says these clusters do not enforce NetworkPolicy and any pod can reach TCP 8176. | **Intentional staging relaxation; not production-compatible.** |
| Telemetry protocol compatibility | The manifest selects the collector image but cannot establish which live MG releases support the collector's telemetry ALPN. Compatible targets are collected best-effort; an incompatible wire protocol cannot be inferred from release metadata. | Partial; live ALPN support unknown. |
| Prometheus backend | The ServiceMonitor preserves timestamps and staleness at 30 seconds. Backend WAL, remote write, Grafana query ownership, and actual scraping remain unknown. | Partial. |
| Coupled backup and restore | The staging collector README says to exercise coupled backup/restore before treating it as durable; the manifest audit found no evidence of a completed rehearsal or encrypted backup custody. | Unknown. |
| Capacity, traffic, and shutdown | The PVC requests 20 GiB for a 10 GiB archive quota; readiness/liveness use loopback and termination grace is 75 seconds. Free-space monitoring, capacity response, and live traffic gating remain unknown. | Declared partial match; operations unknown. |

The two intentional relaxations are acceptable only because this is staging
with Mutinynet test data. They must be removed and the unknowns evidenced
before a production deployment can rely on the production-readiness assessment.

## Archive inspection

Safe records live at:

```text
/var/lib/cloud-fman-telemetry/logs/<journal-stream>/<UTC-reception-day>.jsonl.zst
```

Each fetch is one independent zstd frame. A daily file is a valid concatenated
zstd stream. Decode all frames without rewriting the exact JSONL bytes, then
inspect the decoded copy separately:

```console
zstd -dc -- logs/STREAM/2026-08-23.jsonl.zst > archive.jsonl
jq -c . < archive.jsonl
```

Do not append, recompress, rename, or partially copy live files. Stream names
are opaque collector identifiers. Gap and source-incarnation metadata lives in
SQLite, not in fabricated JSONL records.

## Backup and restore

Treat `state.sqlite`, its WAL/SHM state, and `logs/` as one recovery unit.
Capabilities and registration material make the database and every backup
confidential.

1. Stop the single active collector and wait for clean exit.
2. Snapshot or copy the complete data directory from one recovery point.
3. Copy the application key and key identifier through the secret-management
   system, separately from the data backup.
4. Restore the complete directory and matching key to a private empty volume.
5. Start one collector with the same environment/profile and key identifier.
6. Require `/ready`, inspect startup logs for archive recovery failure, then
   re-enable registration ingress and Prometheus scraping.

Never restore SQLite without `logs/`, or `logs/` without SQLite. An
uncommitted archive tail is safe: startup verifies the final committed frame
hash and truncates later bytes. Missing or changed committed bytes are
indeterminate, and startup fails closed.

## Capacity, poison, and recovery

Monitor persistent-volume free space below the configured archive quota; SQLite
and WAL need additional headroom. Retention deletes complete UTC reception-day
files only after the ledger cutoff advances. Lowering retention does not make a
nearly full filesystem safe instantly.

Reaching the archive quota rejects each new nonempty journal batch before write
and leaves its source cursor unchanged for a later retry. The collector logs the
capacity refusal but stays ready and continues polling other targets. Because
the quota is shared, their nonempty journal batches are refused too until
retention deletes an older reception day or an operator increases capacity;
metrics collection and both HTTP listeners remain available.

An append or sync error poisons archive admission for the process because the
code cannot know how many bytes reached storage. Stop collection, diagnose the
volume, and restart from a coupled backup or from the unchanged volume. Startup
reconciles files against SQLite and clears poison only after recovery succeeds.
If it reports missing committed bytes or a committed-frame hash mismatch, do
not delete the row or file to force startup. Preserve both, isolate the volume,
restore the latest coupled backup, and re-register affected MGs if rollback
expired their leases.

## Registration rate and co-located fleets

The registration route admits a bounded number of requests per source network
prefix each minute, set by `CLOUD_FMAN_TELEMETRY_SOURCE_BUDGET` and defaulting
to `4`. Requests over the budget receive `503` and the MG retries at its next
reconcile.

The default assumes one MG per operator network, which is the deployment this
receiver is designed for. It does not fit a deployment that places several MGs
behind one egress address: the receiver sees one client, so the whole group
spends one budget. A reverse proxy in front of the collector changes which
address is counted — without `CLOUD_FMAN_TELEMETRY_TRUSTED_PROXY` the proxy's
own address is the source, and with it the forwarded address is. Neither can
separate MGs that share an egress.

Raise the budget where the deployment knowingly co-locates MGs, and size it
above the number of instances that share an address. Leave it at the default
otherwise: it is the only limit here bound to a scarce resource, and the
signature check in front of it does not stop an attacker who mints fresh keys.

## Capability and key rotation

A higher signed registration generation replaces the encrypted bearer
capability and fences in-flight work without resetting journal cursors. Never
edit capability ciphertext in SQLite. Ask the MG operator to use its
owner-only telemetry re-enrollment/rotation path, then confirm a newer
registration before retiring the old capability.

The current collector deliberately has no in-place application-key re-encryption
command. Rotate the storage/KMS wrapping key while keeping the mounted 32-byte
data key stable. To replace that data key, deploy a fresh empty coupled volume
with a new key identifier, retain the old encrypted backup through its policy,
and require every MG to register again. Do not start an existing database with
a different key or key identifier; startup rejects it. Archive bytes are not
encrypted by the application key, so encrypted-volume and backup encryption
remain mandatory.
