# SPEC-setup-payment-federations: Payment and feature policy publications

## Status

The reference content parser and complete Nostr admission helper implement this
contract. FA consumes and durably retains the event for paid formation. MG
consumes it as its only payment-federation policy source: the
`mg-nostr` boundary authenticates and fetches publications, retains
the admitted event through a daemon-owned store that also derives the accepted
membership, and the daemon's quote acceptance, paid availability, and wallet
join reconciliation all read that membership
([SPEC-locked-payment](../crates/mg/specs/SPEC-locked-payment.md)).
There is no operator-curated acceptance list or admin acceptance verb. The
production environment profile pins its publisher identity, but Fedi does not
yet publish kind 37707, so production paid setup remains unavailable until the
first publication. Development and staging use their profile placeholder
publishers.

A removed member's MG wallet survives a daemon restart: policy no longer
joins it, but listing and sweep reopen its retained client on demand. A
mnemonic restore rejoins it from the backed-up claim evidence
([SPEC-nostr-backup-restore](../crates/mg/specs/SPEC-nostr-backup-restore.md)),
so it is listed and sweepable there too.

Deployment has two stages. First deploy readers that understand both addresses.
Continue to publish a compatible `37707` manifest: **keep `fman_version`** or
old readers reject even the payment fields. Preserve optional legacy settings
(including explicit false, zero, version bounds and legacy resource limits)
whenever omission would change an old reader's behavior. Old readers only see
this projection. Do not enable a feature requiring agreement from both sides
of a protocol until both have upgraded. Feature updates for upgraded readers
require neither a payment publication nor its key.

Then activate the feature address with a reviewed public key, provision its
separate signer out of band, and publish a complete initial snapshot based on
the effective legacy policy. Development can test this with an explicit
`MANIFOLD_DEV_FEATURE_CONFIG_PUBLISHER` pin distinct from its payment key.
Staging and Production reject that override and have no feature pin yet. The
payment publisher continues to emit compatible version 1. Removing its required
release or dropping still-effective optional settings is **not** part of this
rollout; doing so while old readers remain would need explicit approval under
[GATE-production-compatibility](GATE-production-compatibility.md).

## Record justification

This contract spans Fedi's publisher, the shared domain parser, Nostr event
admission, and durable FA and MG state. No one implementation area can define
the signed wire shape, semantic invite validation, and cross-restart replacement
ordering coherently.

Fedi publishes the common set chosen by
[SPEC-locked-payment](../crates/mg/specs/SPEC-locked-payment.md)
as one Nostr addressable event. FA and MG pin the dedicated Fedi publisher key
through deployment configuration.

## Event

The version-1 event has:

```json5
{
  kind: 37707,
  pubkey: "<deployment-pinned Fedi publisher key>",
  created_at: 1730000000,
  tags: [
    ["d", "setup-payment-federations"]
  ],
  content: "{\"version\":1,\"fman_version\":\"0.2.0\",\"federations\":[\"<public Fedimint invite>\"],\"telemetry_registration_url\":\"https://telemetry.example/v1/telemetry/registrations\",\"min_fee_ppm\":1500}"
}
```

Kind `37707` is provisional. The event has exactly one `d` tag, with exactly the
value shown. Other tags do not affect admission.

The Nostr event signature is the only publication signature. Consumers retain
the complete event when they need offline verification; there is no detached
inner signature or JSON canonicalization layer.

## Publisher tooling

The production publisher accepts the complete event content as one JSON file,
deserializes it directly as `SetupPaymentFederationsContent`, and delegates
serialization, semantic validation, kind, and `d`-tag construction to the
shared Nostr event builder. It does not mirror content fields as CLI flags.
Consequently a rebuilt publisher consumes additions to the shared wire type
without a second producer field list; its complete-policy serialization fixture
fails when a required field or serialized default changes. An older binary
rejects fields it does not understand rather than signing unknown policy.

Publishing requires an independently supplied expected public key and reads
the matching secret only from a file or non-terminal standard input. The
previous signed event is the publisher-side high-water mark. Custodians take it
from the Fedi-operated canonical relay rather than keeping a private copy,
because a publication completes only after every canonical relay has returned
it. They keep each new receipt until every relay has verified it.

An initial publication requires an explicit assertion that no prior publication
exists. An update requires and authenticates the latest prior receipt. Before
loading the secret, the tool completely queries the addressable author, kind,
and `d` selection on every Production-profile relay and refuses when that state
contradicts the asserted high-water mark. The new event's timestamp must
outrank the prior receipt under replacement ordering and remain within the
consumer future-time bound.

Publisher high-water selection authenticates the event ID/signature, author,
kind, and exact `d` tag, then treats content and timestamp as opaque. A newer
event remains the address high-water even when its schema is newer than the
running binary or its timestamp is temporarily beyond consumers' future skew
window. Full shared-schema semantic admission still applies to every new policy
before signing and to the supplied previous receipt.

The tool durably creates the new complete receipt without overwriting a file
before network access, publishes the same signed event to every relay in the
Production environment profile, reads that exact event back by ID, and also
requires it to be the current authenticated addressable selection. The saved
public receipt can be republished without the secret after a partial relay
failure, provided no higher publication has superseded it. An empty stop-set
requires a separate explicit acknowledgement.

Custody operations are serialized: exactly one publish or republish may run for
this key across all custodians and hosts. Relay preflight is not a distributed
lock. After each operation, the custodian retains the one receipt that wins
replacement ordering as the new shared high-water mark.

## Independent feature policy and rollout

Kind `37710`, identifier `manifold-feature-config`, carries a complete version-1
feature snapshot under a separate deployment-pinned Nostr author. Its content
contains `version: 1`, the required `fman_version`, and the optional feature
fields listed below for the legacy wire format. It has **no** payment fields.
Only the old address can authorize `federations`, `telemetry_registration_url`, or
`min_fee_ppm`. Additional fields in either snapshot never extend its authority.
For example, the feature key can stop MGs from taking new seats, but cannot lower
the fee floor or redirect telemetry enrollment.

Every feature flag and kill switch in this policy must take effect on running
MGs and their seats at the MG's next policy poll, without operator
involvement, since a switch that waits for an operator restart or update
cannot be relied on in an incident. A seat's fedimintd owns its switches: it
applies each one it receives live, and if a switch ever cannot be applied
live, fedimintd restarts itself. The MG never restarts a seat for a switch.

The feature event follows the same signature, exact identifier, future-skew and
NIP-01 replacement rules as the payment event, with its own 16 KiB content
limit and independent durable high-water mark. Once admitted, the complete
feature snapshot wins over *all* legacy feature values, regardless of relative
timestamps. Omitted optional features resolve to their documented defaults;
they do not inherit old settings. Failed queries, invalid signatures and older
snapshots do not reset feature policy. Without a feature snapshot, use the
legacy projection, then the existing defaults if there is no payment snapshot.

Select retained feature events by the configured publisher. A changed pin does
not use another signer's event; switching back restores that signer's floor.
An authentic but unsupported retained snapshot supplies no interpreted values
but still orders replacements. Failure to authenticate the selected record is
an integrity error, not an empty cache. Payment rotation is unchanged.

## Content and admission

`content` is strict JSON with these known fields:

- integer literal `version: 1`;
- `fman_version`, the latest supported Manifold Guardian release as a SemVer
  string;
- `federations`, an unordered array of public Fedimint invite strings;
- `telemetry_registration_url`, an absolute HTTPS URL with a host and no
  username, password, query, or fragment;
- `unbadged_telemetry_registration_url`, a URL of the same form where MGs
  without a Holder authorization register, with the unbadged collector
  ([SPEC-guardian-telemetry-proxy](../crates/mg/specs/SPEC-guardian-telemetry-proxy.md),
  [ARCH-cloud-mg-telemetry](./ARCH-cloud-mg-telemetry.md#unbadged-instance)).
  Optional: absent means those MGs do not register. Only the payment
  publication carries it; the feature signer cannot redirect enrollment.
  The field is new in 0.1.21. Consumers that admit unknown fields but
  predate it, which includes every MG and FA release from 0.1.1 to 0.1.20,
  ignore it, so their MGs without a badge do not register. The publisher
  refuses content fields it does not know, so publishing it needs a
  publisher from 0.1.21 or later;
- `min_fee_ppm`, the smallest guardian fee rate an FA of a Fedi-verified
  federation may propose, in ppm. MGs that predate `min_fedi_fee_ppm` apply it
  to every federation. Optional: absent means 1,500 (0.15%). It bounds *new* proposals
  only — each MG refuses one below it, while a rate a federation already
  adopted stays valid to carry forward and still reports as configured
  ([REQ-guardian-fee-remittance](./REQ-guardian-fee-remittance.md));
- `min_fedi_fee_ppm`, Fedi's minimum fee as a share of payment volume, in ppm.
  Optional: absent means Fedi has no minimum, and `min_fee_ppm` is every
  federation's floor. Publishing it turns the minimum on, and also makes it the
  smallest rate an FA of a code-based federation may propose. It ranges from 1
  to `min_fee_ppm`. A published, changed or removed value applies to a federation
  when its FA next sets the rate
  ([SPEC-guardian-fee-policy](../crates/mg/specs/SPEC-guardian-fee-policy.md)).
  Consumers that predate it ignore it, so publish it only once the guardians in
  use have updated;
- `min_uptime_percent`, an object of uptime scores, each in percent from 0
  to 100, below which an MG stops accepting new seats: `1d`, `7d` and `30d`
  for the 1-, 7- and 30-day scores
  ([SPEC-advertisement](../crates/mg/specs/SPEC-advertisement.md#readiness-gate)).
  Optional as a whole and per window: an absent window means 70, 90 and 93
  respectively, and 0 turns a window off. Unknown windows are ignored.
  Consumers that admit unknown fields but predate this one ignore it and
  apply no uptime gate. Consumers older than unknown field admission reject
  a publication that sets it, so Fedi sets it only after those consumers have
  upgraded;
- `min_uptime_history_days`, a whole number of days from 0 to 30 that a new
  MG's uptime history must cover before it sells Fedi-verified seats, judged
  without the head start a new history gets
  ([SPEC-advertisement](../crates/mg/specs/SPEC-advertisement.md#readiness-gate)).
  Optional: absent or 0 requires no history. New in 0.1.26: older MGs ignore
  it and sell as before;
- `max_guardian_offline_secs`, a positive integer duration in seconds after
  which a guardian may qualify for replacement. Optional: absent means 86,400
  seconds (24 hours). FA replacement checks share this publication with the
  MG admission gate and reuse `min_uptime_percent.7d` and `.30d` for scores;
- `support_nostr_pubkey`, the Fedi support key MG operators chat with
  ([SPEC-mg-support-chat](../crates/mg/specs/SPEC-mg-support-chat.md)),
  as a Nostr public key. Optional: absent means the MG uses the key its
  environment profile pins. A present key overrides the profile key, so a
  newer publication with a different key rotates it. Consumers older than
  this field reject a publication that sets it, so Fedi sets it only after
  enough consumers have upgraded;
- `seat_memory_budget_mib_v3`, the RAM in MiB that each MG reserves per seat
  when it computes its memory seat limit, from 256 to 16,384. Optional:
  absent means 1,024 (1 GiB), whatever the older budget fields say. The
  field is new in 0.1.20. Consumers that admit unknown fields but predate
  it, which includes every MG and FA release from 0.1.1 to 0.1.19, ignore it;
- `seat_cpu_iterations_per_sec`, the CPU capacity, in iterations per second
  of version 1 of the MG CPU benchmark, that each MG reserves per seat when
  it computes its CPU seat limit, from 1 to 100,000
  ([REQ-seat-capacity-default](../crates/mg/specs/REQ-seat-capacity-default.md#cpu-capacity)).
  Optional, with no default: absent means no CPU seat limit. A later benchmark
  version gets its own field, because its iterations are other work. Consumers that
  admit unknown fields but predate this one, which includes every MG and FA
  release from 0.1.1 to 0.1.15, ignore it and apply no CPU limit;
- `seat_monthly_data_gb`, the network data one seat uses, in GB (10^9 bytes)
  per 30 days, from 1 to 10,000. An MG whose operator set a monthly data
  budget sells at most that budget divided by this figure. Optional: absent
  means 65. Fedi sets it from the fleet's guardian peer transport counters.
  The field is new in 0.1.16, so it has no `_v2` twin. Consumers that admit
  unknown fields but predate it, which includes every MG and FA release
  from 0.1.1 to 0.1.15, ignore it and apply no data limit;
- `seat_disk_gb`, the size of the data filesystem, in GB (10^9 bytes), that each
  MG reserves per seat when it computes its disk seat limit, from 1 to
  100,000
  ([REQ-seat-capacity-default](../crates/mg/specs/REQ-seat-capacity-default.md#disk)).
  Optional: absent means 80. The field is new in 0.1.17, so it has no `_v2`
  twin. Consumers that admit unknown fields but predate it, which includes
  every MG and FA release from 0.1.1 to 0.1.16, ignore it and apply no disk
  limit;
- `seat_disk_gb_btrfs`, the same figure for an MG whose data filesystem is
  btrfs, from 1 to 100,000. Optional: absent means 160, whatever
  `seat_disk_gb` says. The field is new in 0.1.20, so it has no `_v2` twin.
  Consumers that admit unknown fields but predate it, which includes every
  MG and FA release from 0.1.1 to 0.1.19, ignore it, and MGs from 0.1.17 to
  0.1.19 apply `seat_disk_gb` on btrfs too;
- `max_seats_per_mg_v2`, a limit on total seats for each MG, from 0 to 256.
  Optional: absent means 12;
- `seat_unlock_start_seats` and `seat_unlock_per_week`, how fast an MG
  unlocks seats: the seats it ran when its unlock clock started, plus the
  start figure, plus the rate for each whole week since
  ([REQ-seat-capacity-default](../crates/mg/specs/REQ-seat-capacity-default.md#unlock)).
  Each from 0 to 256, and each optional: absent means 3. 0 is a figure, not
  absence: a rate of 0 holds MGs at their start, and a start of 256 turns
  the ramp off. The fields are new in 0.1.23. Consumers that admit unknown
  fields but predate them, which includes every MG and FA release from 0.1.1
  to 0.1.22, ignore them and apply no unlock limit;
- `seat_memory_budget_mib` and `max_seats_per_mg`, the same two limits for
  MGs before 0.1.16, with the same ranges. Absent, those MGs use 1,229 MiB
  and 12 seats. MGs from 0.1.16 on ignore them and read only the newer
  fields, with no fallback, so Fedi can publish separate limits for releases
  that run the newer readiness checks. A publication that wants the same
  limit for every release sets every version of the field;
- `seat_memory_budget_mib_v2`, the per-seat memory budget for MGs from 0.1.16
  to 0.1.19, with the same range. Absent, those MGs use 1,229 MiB. MGs from
  0.1.20 on ignore it and read only `seat_memory_budget_mib_v3`, with no
  fallback, so Fedi can give MGs from 0.1.20 on a budget apart from older
  releases;
- `max_pressure_percent`, an object of CPU, IO and memory pressure averages,
  each in percent of wall time from 1 to 100, above which an MG stops
  accepting new seats: `{"cpu": {"6h": ..., "3.5d": ...}, "io": {...},
  "memory": {...}}` for the averages with 6-hour and 3.5-day time constants.
  Pressure is the share of time in which a task of the MG's cgroup stalled
  waiting for the resource (PSI `some`)
  ([SPEC-advertisement](../crates/mg/specs/SPEC-advertisement.md#readiness-gate)).
  Optional as a whole, per resource and per window: an absent window means
  CPU 15 and 10, IO 25 and 15, and memory 70 and 70 respectively. Unknown resources and windows
  are ignored. An MG whose pressure is over a maximum, or cannot be read,
  stops advertising and quoting new seats and keeps running its seats, and
  the check does not mark uptime down. Consumers that admit unknown fields
  but predate this one, which includes every MG and FA release from 0.1.1 to
  0.1.15, ignore it and apply no pressure gate;
- `min_mg_version`, the oldest Manifold Guardian release that may advertise
  new seats, as a SemVer string no newer than `fman_version` by SemVer
  precedence. Optional: absent or `null` means no minimum, so a later
  publication that omits it or sets `null` lifts an earlier minimum. An MG
  whose release has lower precedence fails its readiness version check
  ([SPEC-advertisement](../crates/mg/specs/SPEC-advertisement.md#readiness-gate)):
  it stops advertising and quoting new seats and keeps running its seats,
  and the check does not mark uptime down. A value that is neither `null` nor
  a SemVer string, or one newer than `fman_version`, rejects the publication like any
  other invalid field, so consumers keep the policy they hold; the publisher
  refuses to sign it. MG and FA releases from 0.1.1 on admit unknown fields
  and ignore it, so a 0.1.8 MG keeps advertising;
- `recommended_min_mg_version`, the oldest Manifold Guardian release Fedi
  recommends, as a SemVer string no newer than `fman_version` by SemVer
  precedence. Optional: absent or `null` means no recommendation. An MG whose
  release has lower precedence tells its operator once, through the linked
  phone ([SPEC-guardian-link](../crates/mg/specs/SPEC-guardian-link.md)), and
  otherwise runs and sells seats as before; `min_mg_version` is the field
  that stops new seats. A value that is neither `null` nor a SemVer string,
  or one newer than `fman_version`, rejects the publication like any other
  invalid field. MG and FA releases from 0.1.1 on admit unknown fields and
  ignore it;
- `security_min_mg_version`, the oldest Manifold Guardian release with every
  security fix operators must install, as a SemVer string no newer than
  `fman_version` by SemVer precedence. Optional: absent or `null` means no
  security update is due. An MG whose release has lower precedence tells its
  operator that a security update is due, on the linked phone and, if it is
  still due a day later, once more
  ([SPEC-guardian-link](../crates/mg/specs/SPEC-guardian-link.md)), and in
  the dashboard's update notice. It otherwise runs and sells seats as before.
  Set `recommended_min_mg_version` with it: MGs that predate this field
  ignore it and tell their operators of the recommended release only. A value
  that is neither `null` nor a SemVer string, or one newer than
  `fman_version`, rejects the publication like any other invalid field;
- `rollout`, an object of staged rollout schedules of MG features by feature
  name ([Staged rollouts](#staged-rollouts)). Optional: absent, or a feature
  absent from it, schedules nothing. MG and FA releases before 0.1.23 admit
  unknown fields and ignore it; later ones reject a publication with an
  invalid schedule like any other invalid field;
- `guardian_link`, a boolean that turns on the MG's guardian link (mobile notifications,
  recovery approval, and with `guardian_link_forward` the forward to web UIs
  on the host)
  ([SPEC-guardian-link](../crates/mg/specs/SPEC-guardian-link.md#enabling-mobile-notifications)).
  Optional: absent means the Manifold environment's default, on in
  development and staging and off in production. Older MGs and FAs that
  admit unknown fields ignore it;
- `guardian_link_forward`, a boolean that turns on the guardian link's forward
  to web UIs on the host, on top of `guardian_link`
  ([SPEC-guardian-link](../crates/mg/specs/SPEC-guardian-link.md#web-uis-on-the-host)).
  Off, it closes the forward and leaves notifications and recovery approval
  working. Optional: absent means the Manifold environment's default, on in
  development and staging and off in production. Older MGs and FAs that
  admit unknown fields ignore it, and MGs older than the forward serve none;
- `badgeless_mg`, a boolean that turns on bring-your-own guardians on MGs:
  setup without a badge, and creating guardian codes
  ([SPEC-admin-socket](../crates/mg/specs/SPEC-admin-socket.md#onboarding-is-the-first-thing-this-socket-serves),
  [REQ-bring-your-own-guardians](./REQ-bring-your-own-guardians.md)).
  Optional: absent means the Manifold environment's default, on in
  development and staging and off in production. When it turns off,
  MGs stop offering new codes, keep their unused ones listed to revoke, and
  an MG restored with seats from codes may still finish setup without a
  badge. MG releases
  that predate the flag ignore it and keep badgeless setup off in production,
  as do FAs. The publisher
  refuses content fields it does not know, so publishing it needs a
  publisher from the release that adds it;
- `aleph_idle_round_delay_ms`, the delay in milliseconds between the
  consensus units of an MG seat's fedimintd while it has nothing to order,
  from 1 to 900: a federation formed by MGs orders 3600 rounds per session,
  and fedimintd exits when a session lasts over an hour. Optional: absent
  means off, every unit at the normal pace, in every environment. MGs apply
  a change to their running seats without restarting them, so omitting it
  is the rollback. Older MGs and FAs that admit unknown fields ignore it;
- `iroh_legacy_timeouts` and `walletv2_legacy_vote_delay`, booleans that
  turn off a fedimint 0.13 behaviour in the MG's seats. Each restores what
  fedimint 0.12 did, so publishing `true` is the rollback of that behaviour.
  `iroh_legacy_timeouts` gives each seat's new iroh API and client
  connections 0.12's QUIC timeouts, 60 seconds idle and 30 seconds
  keep-alive instead of 5 and 1; connections already open keep theirs until
  they reconnect. The seats' guardian-to-guardian endpoint has 0.12's
  timeouts whatever the switch says, because 0.13's 5 seconds cut guardians
  off from peers that answer late.
  `walletv2_legacy_vote_delay` makes each seat vote the walletv2 block count
  one block further behind the chain tip, as 0.12 does. MGs apply a change
  of either to their running seats without restarting them. Guardians with a switch
  on and guardians with it off agree on every consensus outcome. Optional:
  absent means off in every environment. MGs before the 0.13 line run 0.12
  and ignore both, as do FAs that admit unknown fields;
- `p2p_sequential_frame_reads`, a boolean kill switch that makes each seat's
  fedimintd read one p2p message from a peer at a time on its consensus
  connections, as it did before it read them concurrently. Publishing `true`
  is the rollback of concurrent reads. MGs apply a change to their running
  seats without restarting them; open connections switch before the next
  message they accept. Either setting interoperates with every guardian.
  Optional: absent means off in every environment. MGs whose fedimintd reads
  one message at a time anyway ignore it, as do FAs that admit unknown
  fields;
- `seat_runtime`, how MGs run their seats' guardians
  ([ARCH-manifold-guardian-seat-processes](../crates/mg/specs/ARCH-manifold-guardian-seat-processes.md)):
  `per_process`, each seat's fedimintd as its own process;
  `single_process`, every seat in one seats-host process with its own
  database; or `single_process_shared_db`, every seat in one seats-host
  process with its database in a partition of the MG's one shared RocksDB
  ([ARCH-manifold-guardian-storage](../crates/mg/specs/ARCH-manifold-guardian-storage.md)).
  Under the other two runtimes, an MG moves every seat back to its own
  database, so publishing one of them is the rollback; MG 0.1.22 and
  earlier cannot start a seat still in the shared store, so an MG is
  downgraded only once its `seats/shared` directory is gone. An MG switches
  when it admits a policy that changes the runtime, without restarting
  itself: it stops every seat's guardian, moves the seats' databases, and
  starts the guardians again under the new runtime. It waits, retrying
  every minute, while a seat's DKG runs or a seat waits for a guardian
  that a transfer brings.
  Optional: absent means
  `per_process`. A value an MG does not know also means `per_process`, so a
  later runtime never makes an older MG refuse the policy; MGs before the
  setting and FAs ignore it;
- `ecash_payouts_disabled`, a boolean that stops MGs from starting new ecash
  payouts ([SPEC-admin-socket](../crates/mg/specs/SPEC-admin-socket.md)).
  Optional: absent, `null` or `false` means ecash payouts are on. A running
  MG applies it on every payout request from the policy it holds, so a change
  takes effect at its next policy poll without a restart. Lightning payouts,
  and the status, confirmation and reclaim of ecash payouts already issued,
  work either way, so no operator funds are left in an unreclaimable token.
  MGs before ecash payouts and FAs ignore it; and
- `guardian_transfer_v2`, a boolean that lets MGs start new direct-proof
  guardian transfers
  ([SPEC-guardian-transfer](../crates/mg/specs/SPEC-guardian-transfer.md#enabling-transfer)).
  Optional: absent means the Manifold environment's default, on in
  development and staging and off in production. MGs continue transfers they
  already stored regardless of the flag. Older MGs and FAs that admit unknown
  fields ignore it.
  The retired `guardian_transfer` field must never be set to `true` in
  production: MG 0.1.9 and older FA transfer readers use it to enable the old,
  incompatible `TransferSeat` shape. A production policy enabling the new
  flag must also set `min_mg_version` to the first release with the new shape.
  MGs that understand this minimum stop advertising new seats when below it;
  older readers may still advertise. Upgrade both transfer endpoints before
  activation; the minimum version is not a transfer protocol handshake or
  recovery mechanism for existing mixed-version transfers.

No seat field changes the operator's own maximum. Each MG sells up to
the lowest of the operator maximum and its runtime limits
([REQ-seat-capacity-default](../crates/mg/specs/REQ-seat-capacity-default.md)).
MG releases older than unknown-field tolerance reject a publication that sets
any of them, so Fedi sets them only after enough consumers have upgraded.

Consumers ignore unknown content fields so optional additions remain admissible
without a coordinated upgrade. A policy change that consumers must understand
uses a new `version`; consumers reject versions they do not support. Duplicate
known fields remain invalid.

The telemetry URL is required in version 1. It is a policy locator, not a
bearer capability. The event deliberately does not publish MG Iroh endpoint
ids, MG capabilities, invite codes, or collector locations. Each verified
MG supplies its own current locator and capability
to this URL under the separate authenticated registration contract. This keeps
global policy stable when an MG moves its endpoint and avoids making
sensitive MG access public Nostr data.

An empty array is valid and stops new paid setup. It does not itself erase
wallet state or invalidate already-issued payment or seat artifacts, whose
lifecycle remains governed by their own contracts.

Admission performs all of these checks before the set influences policy:

1. reject content larger than 128 KiB before event signature verification or
   JSON parsing;
2. verify the event ID and signature;
3. require the configured publisher key, kind `37707`, and exact `d` tag;
4. reject `created_at` more than 86,400 seconds ahead of the consumer clock;
5. reject malformed JSON, duplicate known object fields, schema versions
   other than 1, and an invalid `fman_version` SemVer;
6. reject more than 16 invites or an invite larger than 16 KiB;
7. parse every invite with the supported Fedimint parser and derive its
   canonical federation ID;
8. reject invites containing an API bearer secret;
9. reject multiple invites that derive the same federation ID.
10. reject a telemetry registration URL, badged or unbadged, that is not
    credential-free HTTPS or contains a query or fragment;
11. reject a `min_fee_ppm` above the payer's 210,000-ppm send-rate ceiling,
    which would leave no proposable rate;
12. reject a `seat_memory_budget_mib`, `seat_memory_budget_mib_v2` or
    `seat_memory_budget_mib_v3` outside 256 to 16,384, a
    `seat_cpu_iterations_per_sec` outside 1 to 100,000, a
    `seat_monthly_data_gb` outside 1 to 10,000, a `seat_disk_gb` or
    `seat_disk_gb_btrfs` outside 1 to 100,000, a `max_seats_per_mg` or
    `max_seats_per_mg_v2` above 256, a `seat_unlock_start_seats` or
    `seat_unlock_per_week` above 256, or a `max_pressure_percent` window
    outside 1 to 100, where 0 would close every MG and no share of time
    exceeds 100;
13. reject a `min_uptime_percent` window above 100, which no MG can reach,
    and a `min_uptime_history_days` above 30, longer than the longest window;
14. reject a `min_mg_version` that is neither `null` nor a SemVer string, or
    that has higher SemVer precedence than `fman_version`, which no MG could
    run; and the same for `recommended_min_mg_version` and
    `security_min_mg_version`;
15. reject a `rollout` that is not an object, has more than 32 features, a
    feature name outside `[a-z0-9_]{1,64}` or a repeated one, or a schedule
    that is not 1 to 16 `[unix_secs, percent]` points with strictly
    increasing times and integer percentages from 0 to 100.

Array position carries no preference or fallback meaning. A consumer uses the
derived federation ID as the member identity and the signed invite as its join
material.

MG compares its Cargo package version to `fman_version` using SemVer
ordering. Its operator API exposes the running version, the published version,
and whether the running version is lower. An equal or newer local version is
accepted, which permits staged rollouts and development builds ahead of the
publication. This is a cheap rollout signal for operator consumers, not a
daemon kill switch.

## Staged rollouts

`rollout` lets Fedi turn an MG feature on for a growing share of MGs
without a release per step. Each feature's schedule is a list of
`[unix_secs, percent]` points, for example
`{"seat_runtime": [[1795000000, 0], [1795086400, 10]]}`. Between two points
the percentage moves linearly with time; before the first point it is the
first point's and after the last point the last point's, so an MG whose
clock is off still sees a percentage the publication meant to hold.

The one feature MGs read is `seat_runtime`. Without its schedule, every MG
runs the published `seat_runtime`. With it, an MG runs that runtime while
the schedule selects it and `per_process` otherwise. Each MG evaluates the
schedule when it admits a publication and every 30 seconds, and switches
its seats live when the result changes
([ARCH-manifold-guardian-seat-processes](../crates/mg/specs/ARCH-manifold-guardian-seat-processes.md)).

Each MG stores one private seed of 32 random bytes, created at its first start
and never derived from the root mnemonic, so rollout state is outside
[CLAIM-manifold-guardian-confines-secret-dependent-content](../crates/mg/specs/CLAIM-manifold-guardian-confines-secret-dependent-content.md).
An MG's draw for a feature is the first four bytes, big-endian, of SHA-256
over `fedi-manifold-guardian/rollout-draw/v1`, the seed, the byte 2 (the
scope of the whole MG) and the feature name. An MG runs a feature while
`draw / 2^32 * 100` is below the schedule's percentage at the MG's wall
clock, computed exactly. Consequently:

- the MGs at a percentage are a subset of those at any higher percentage, so
  raising it only adds MGs and lowering it only removes them;
- draws are independent between features and MGs, and stable across
  restarts of one data root; a new data root, such as a restored MG on a new
  host, draws anew;
- the publication cannot target or exclude an MG, and Fedi does not learn
  which MGs a percentage selects except through their telemetry: an MG logs
  each seat runtime switch as a safe-to-share event with the runtimes before
  and after;
- an MG without any admitted publication runs every seat per process.

The publisher refuses a publication in which any feature's percentage at the
new event's `created_at` differs by more than one point from the previous
publication's at that time, unless the operator acknowledges the jump
explicitly. An unscheduled feature is at 0, except `seat_runtime`, which is
at 100 when the publication names a runtime other than `per_process` and at
0 when it does not. Every schedule change therefore starts from where the
previous schedule stands: pausing publishes one point at the current
percentage, and a rollback ramps down from it. An MG that loses its relays
keeps following the last schedule it admitted, so Fedi publishes ramps of
at most about a day and extends them with later publications.

## Replacement and durable state

Consumers use NIP-01 addressable-event replacement order:

- greater `created_at` replaces lower `created_at`;
- at equal `created_at`, the lower event ID wins.

Each consumer atomically and durably retains the complete highest admitted
event. After restart it statically revalidates that trusted stored event before
using it as the opaque high-water mark. An event below that mark cannot replace
it after restart or relay change. Re-admitting the identical event is idempotent
even if the local clock moved backwards.

A release retains content it does not interpret, so a stored event can still
authenticate but fail a later release's content admission, for example a
`min_mg_version` that is not SemVer, retained by a release that ignored the
field. MG then starts with no admitted policy, as before its first admission,
keeps the stored event as the high-water mark, and admits the next higher
event that passes. Only authentication failures stop startup (see rotation
below).

Events do not expire. The last admitted event remains authoritative until a
higher event is admitted. This keeps publisher, relay, network, or clock outages
from disabling setup merely because time passed; it also means an isolated
consumer can retain policy that Fedi has since replaced.

A valid event up to 24 hours in the future is admissible and can temporarily
prevent normally timestamped replacements. The bound limits that damage from a
publisher clock mistake. Publisher-key rotation and recovery are out-of-band
deployment operations in version 1; the environment profile carries the
canonical publisher, overridable only in the Development profile. Rotation
invalidates every consumer's retained event: post-restart revalidation
against the new publisher fails loudly (in the MG daemon, startup refuses
before spawning its RPC router) until the retained publication is cleared as
part of the rotation procedure — fail closed, never silently trusting a stored
event the current profile no longer authenticates. MG additionally binds a
data root to its first Manifold environment before onboarding and refuses a
cross-environment restart before reading environment-derived policy
([SPEC-manifold-environment](../crates/manifold-environment/specs/SPEC-manifold-environment.md)).

This helper bounds event content before signature verification. Relay and
transport code must also bound the complete incoming event frame,
including tags, before invoking admission. FA relay and CLI transports reject a
normalized complete event larger than 64 KiB. Relay lookup observes at most 16
candidates and retains at most 1 MiB per common-set query.

## Convergence boundary

Publication is one-way and eventually consistent. FA and MG can temporarily
hold different admitted events during an update; this contract does not claim
simultaneous activation or uninterrupted payability across a set change.
FA retains last-known-good policy through fetch failures, treats an empty set as
a stop for new paid formation, filters the authenticated set by wallet
capability, and submits the canonical selected federation ID to `GetQuote`.
MG-local rejection remains an actionable quote failure rather than a
discovery-policy input. Joining, MG reconciliation, and publisher deployment
belong to their consuming components, with one cross-component guarantee: MG
keeps retrying the join of an admitted member while it stays admitted, so a
member that was unreachable when admitted becomes quotable once it is
reachable, without an MG restart. Until then its quotes fail with the
retryable `PaymentFederationUnavailable`. Only a join that failed after the
wallet started opening its client waits for a restart.

MG couples replacement to its quote pricing: it retains the admitted event,
replaces its derived accepted membership, and — whenever any previously
accepted member is no longer in the set — draws a fresh offer epoch, all in
one database transaction. Every outstanding quote is thereby refused (with its
refund) rather than settled against a removed federation, and a crash can
never retain a replacement without that effect. The MG wallet never leaves
a removed federation: received balances stay sweepable, and in-flight
refund settlement against it keeps working.
