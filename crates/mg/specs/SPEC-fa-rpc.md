# SPEC-fa-rpc: Federation Ambassador RPC boundary

## Status

Paid quoting checks the authenticated common setup-payment membership and quotes a configured gross price; minimum-net-revenue pricing remains unimplemented.
Quoting from a SeatGrant is implemented on the MG; no FA presents one yet.

The guardian transfer verbs `PullSeat`, `TransferSeat`, `ReplaceSeatBinding`,
and `RemoveSeat` are implemented in normal daemon builds. The effective feature policy's `guardian_transfer_v2` flag controls whether an MG starts new
transfers. Without the flag, the MG uses the environment default (off only
in production). While transfer is off, an MG answers a `PullSeat` or
`TransferSeat` that would start a transfer with `UnsupportedVerb`;
it continues stored transfers. Recovery assumes
latest published backups and excludes stale local snapshots
([SPEC-guardian-transfer](./SPEC-guardian-transfer.md)).
The retired `guardian_transfer` field must never be set to `true` in production:
MGs that read it use the old `TransferSeat` shape. Production activation
requires upgrading both transfer endpoints and setting `min_mg_version`
to the first release with the new shape. MGs that understand this minimum
stop advertising new seats when below it; older readers may still advertise,
so endpoint upgrades remain required. See
[Enabling transfer](./SPEC-guardian-transfer.md#enabling-transfer).

## Record justification

The FA RPC contract spans service wire types, daemon handlers, wallet payment flows, and FA consumers, so no single implementation artifact can own it coherently.

The Manifold Guardian exposes the FA control plane over the service protocol's
Iroh ALPN. Its advertised or out-of-band locator supplies the endpoint and
the commitment-verification key. The payment mechanism is
[SPEC-locked-payment](./SPEC-locked-payment.md); the byte-level
authentication mechanism is
[SPEC-signed-envelopes](../../service-manifold-guardian/specs/SPEC-signed-envelopes.md).
There are no **MG seat or capacity reservations**: unsigned quotes allocate
nothing, and a seat is created only after payment verification. Before any
ecash output is authorized, however, the FA's own payer wallet durably holds
the exact aggregate quote set, fee-aware held debit allocations, and required balance
floor. That local crash-recovery journal is the payer reservation described in
[SPEC-locked-payment](./SPEC-locked-payment.md); it grants no MG capacity.

## Verbs and authentication

`GetAvailability`, `GetVersion`, and `GetQuote` are unsigned; all are
advisory reads that allocate nothing.
`GetVersion` reports the MG release and the MG API version, an integer
that goes up by one each time the MG API changes, like Fedimint's API minor
version. A client checks a feature with `FEATURE_ADDED_IN <= api_version`.
Each verb records the API version that added it in its current shape, and
the MG serves the newest one. Version 1, with `GetVersion`, is the first and
covers every current verb, including the guardian transfer whose
`TransferSeat` carries the destination's admission proof. Releases before
it changed verb shapes without a version, so an MG from before `GetVersion`
promises no current shape. A change to a verb's wire shape or a new verb
takes the next version. Version 2 added `GetFedimintStats`. Version 3 lets
`TransferSeat` leave out the admission proof, which a source seat that came
from a SeatGrant does not need, so an MG without a badge can take such a
seat ([SPEC-guardian-transfer](./SPEC-guardian-transfer.md)). The answer is a
constant of the build and reads no state; it describes the build, not
whether the policy lets the MG start a transfer. A reader ignores fields it
does not know. An MG from before `GetVersion` answers with the RPC layer's
unknown-method error, which the generated client reads as `UnsupportedVerb`:
such an MG is below every API version.
`GetAvailability` reports whether the MG is accepting
seats, the release-pinned fedimintd version and federation sizes, and current plans using the same projection whose boolean result gates advertising.
It is a boolean and not a count because the verb is unsigned and
unauthenticated, so any dialer could otherwise poll an operator's occupancy.
Each call independently snapshots settings and later reads live state, so
separate calls may observe different epochs or a different answer.
These sizes are release capabilities rather than the FA product's accepted
intent range. The FA admits sizes 7 through 20 inclusive, then requires every selected
MG to advertise the requested size before requesting a quote from that MG.
Concurrent siblings may already have supplied quotes when another fails this
check, but formation cannot proceed. MG 0.1 advertises every size from 7
through 20 inclusive; 7, 10, and 13 are consumer presets rather than server
capability limits.
It reports no payment-federation list. `GetQuote` refuses when no slot is
available and reads capacity, the durable offer epoch, plans, and its
local payment-federation policy in one database read transaction.
Capacity is stored with the offer, not supplied at daemon start. The operator
cannot lower it below active non-decommissioned seats; a real capacity change
rotates the epoch and a no-op preserves it. It names a
plan and, for a paid plan, the FA's chosen payment federation. The FA selects
that federation from the common set in
[SPEC-locked-payment](./SPEC-locked-payment.md).
The signed quote carries price and — for a paid plan — the payment terms
(the chosen payment federation and the issuance set;
per note: denomination, blinded nonce, and for mintv2 the public
random tweak). The quote also binds that offer epoch. Nothing else travels: the MG re-derives every payment
secret from its wallet root at redemption
([SPEC-locked-payment](./SPEC-locked-payment.md)). The mint generation
is not on the wire: the payment federation's modules decide it (mintv2
if present), and the FA reads the choice off the payment-terms
variant. The quote binds the requesting `fi_id`; the MG stores
nothing. The quote's identity is the SHA-256 of the signed response
payload — the FA presents those exact bytes back in `CreateSeat`, so
both sides hash the same bytes without any canonical form.

The pending pricing contract is
settings provide `minimum_net_revenue`, and the signed paid quote binds
that value, the smallest representable `gross_price` satisfying its
settlement policy, and the policy version. The issuance total equals
`gross_price`. The current wire and implementation still carry only a
configured gross price; this explicit divergence remains until the
settings, quote type, and planner are updated together.

`CreateSeat` is FA-signed and is the only allocating verb. It presents a quote
plus the aggregated blinded signatures paying for it — empty for a free quote,
which priced nothing. The mint protocol is read from the quote's signed payment
terms rather than restated by the presentation. Refund issuance and its
FA-chosen derivation nonce are in the signed quote request. It returns a signed commitment: either an accepted
seat — minting the seat id used by every later verb and committing the MG's
full single-signature `BtcDepositor` guardian-fee account in that same signed
acceptance — or a refusal
carrying the signed refund transaction. Free-plan quotes present no payment and their
refusals carry no refund. `CreateSeat` is idempotent on the quote: replays
re-sign the same acceptance and refusals are recomputed from the quote offer
epoch, so neither commitment nor refusal is durable state. Idempotency is
semantic, not byte-level — the payload repeats, the signature does not — so an
FA verifies a replayed commitment instead of comparing it to the first. It
persists the seat id and guardian-fee account atomically before DKG; those
signed accepted-seat facts are the fee producer's guardian-recipient source.

All seat-scoped requests after `CreateSeat` are FA-signed. The formation
surface is `GetDkgCode`, `StartDkg`, `RestartDkg`, `GetStatus`, and
`GetInviteCode` ([SPEC-seat-lifecycle](./SPEC-seat-lifecycle.md)).

`GetDkgCode` accepts only an optional leader federation name. Guardian display
names and leader-info/module-config structures are absent; the guardian name is
`fm-` followed by the first eight hexadecimal characters of the seat id. The
response is deterministic from the request and seat-derived public material
and causes no database or child mutation.

`StartDkg` supplies the complete guardian-code set and an optional completion
callback. Unknown fields are rejected. Validation, including byte-for-byte
recomputation of this seat's code, precedes the child request. Success means the
wire `DkgStarted` event was observed. The validated set is retained and
replayed after child or daemon death; DKG progress is not persisted by MG.

`RestartDkg` is the explicitly destructive retry verb. It validates and
persists the replacement code set, stops and reaps the current child, starts its
replacement, and reads the replacement's `Hello`. A `NeedsParams` replacement
replays the retained set and starts a fresh ceremony; `AlreadyConfigured`
records the invite and returns `Running` without starting another ceremony. Its response exposes that completion race
so the FA can decommission and replace the seat. Restart has no callback field:
the first `StartDkg` choice remains fixed for the formation. It accepts
`New` and `DkgInProcess`, while `StartDkg` continues to refuse an
in-flight ceremony.

Restart discards only the replaced child's staging state and never removes the
final data directory. Running, `DataLoss`, and
decommissioned seats refuse it. Standalone cancellation is deliberately absent;
operator `Decommission` is the only release path in production. Development and
staging additionally accept an FA-signed `DecommissionSeat`, which resolves the
seat through the same ownership-checked path as every other seat-scoped verb and
then performs exactly the operator decommission. It is terminal and idempotent,
reporting whether the seat was already decommissioned, and is refused as
`UnsupportedVerb` in any other environment. It exists only to churn test
federations
([ARCH-manifold-guardian-product-boundary](./ARCH-manifold-guardian-product-boundary.md)). The lifecycle status set is
`New`, `DkgInProcess`, `Running` (with the durable invite), `DataLoss`,
and `Decommissioned`. `GetStatus` reads a watchdog-maintained health
snapshot plus an inline final-directory stat and never contacts the child.
`GetInviteCode` reads only the durable formed record and therefore also works
while the child is unavailable. A formed child's `Hello` is the sole repair
path for a missing record; no FA read fetches or records an invite.

When its Manifold environment names a push gateway origin, MG accepts
`DkgCompletionCallback` only when its bearer URL is an exact
`/hooks/{hook_id}/{hook_secret}` path under that origin. It atomically installs
an accepted callback in the dedicated `completion_callbacks` row only after the
seat has proved its existing child is an idle `NeedsParams` child, and before
the child request. The first accepted `StartDkg` callback is retained for the
formation; `RestartDkg` carries no callback and leaves it unchanged. The
idempotency key is stable for formation. Without an origin, MG
discards the callback and records the formation as callback-free rather than
refusing it. Delivery begins only after the formed record exists. Existing bounded
retry, operator-blocked, terminalization, idempotency, and bearer-clearing
semantics are unchanged. Delivery is owned by one fleet-wide relational worker:
it selects only callback rows with a formed row and no decommission row. The
FA's shared formation idempotency key deduplicates retries and other guardians
addressing the same hook. Delivery does not depend on a live ceremony, seat
process, or FA polling.

`GetPeerAttestation`, `ProposeFormationMeta`, `SetMetaField`, and
`RegisterGateway` are FA-signed and seat-scoped. All require a formed record
and a healthy watchdog snapshot, then make only the substantive API call the
verb needs; they never issue a request-scoped liveness probe. A stale
unavailable snapshot can refuse a recovered child for at most the watchdog's
five-second retry cadence. Conversely, if a healthy child fails after the
snapshot, the substantive call surfaces the normal child-unavailable error.
The first two contracts are
[SPEC-federation-trust-directory](../../domain/specs/SPEC-federation-trust-directory.md).

`GetPeerAttestation` returns a `MgPeerAttestation` signed by the MG's
service Nostr key — the same identity that authors its kind-37701
advertisement, because verifiers resolve an MG's live trust by looking the
advertisement up by that key. The peer id it binds comes from the invite code
the seat's own `fedimintd` issues, which names that guardian's peer; the
federation id, config hash, and guardian identity are the shared `domain`
derivations over the config, never re-derived here. The statement also commits
to the mnemonic/seat-derived guardian-fee account returned in the earlier
signed acceptance; the FA must compare the two before publication. It stays a
diagnostic/recovery read for the FA: it is not FLIP's trust source, which
reads the directory from consensus metadata.

`GetPeerAttestation` pairs the MG-signed attestation with an Ed25519
`SeatEndpointProof` made by this seat's configured API endpoint key over the
attestation statement digest. `ProposeFormationMeta` carries the complete
structural set of attestations paired with their endpoint proofs; each MG
constructs the bounded canonical directory and verifies one paired proof per
final-config peer endpoint before voting. Guardian codes themselves are bare
upstream setup codes: the DKG peer handshake authenticates peer endpoint keys,
while `SeatEndpointProof` independently binds each post-DKG account attestation
to the final config. No DKG transcript is carried by `SetMetaField`.

`SetMetaField` relays a metadata proposal only for a key in a compiled,
typed validator set; an unregistered key is refused as `MetaKeyRefused`
without reaching `fedimintd`, and a registered key whose raw value exceeds its
per-key cap is likewise refused before any child probe. A bounded value that
fails its semantic validator is `MetaValueInvalid`. The set contains the guardian-fee rate, the validated
FA maintenance keys, and the Fedi app settings documented in
[SPEC-fa-metadata-maintenance](./SPEC-fa-metadata-maintenance.md). The formation-owned trust-directory and fee-recipient keys are refused by this
generic verb.

`SetMetaField` for the rate may carry `min_fedi_fee_ppm`, the published Fedi
minimum to record with it, or zero when none is published. An MG that has read
another value, or that is asked for another key with it, answers
`MetaValueInvalid` before it touches the child or pins the base. Without the
field, from an older FA, the recorded minimum stays as it is, and a rate that
it would split otherwise than the published one is refused
([SPEC-guardian-fee-policy](./SPEC-guardian-fee-policy.md#fedis-minimum-fee)).
MGs that predate the field ignore it. `GetStatus` reports the value an MG has
read in its own `min_fedi_fee_ppm`; its absence identifies those older MGs.

The request commits to the exact consensus merge occurrence (`Absent`, or a
domain-separated SHA-256 over the meta module's monotone consensus revision
and the raw value from the same read — so byte-identical content readopted
later is a different base). The MG reads its own current object and returns
the retryable
`MetaConsensusChanged` without submitting when the base is stale. A base this
process already admitted for a different whole-object target returns the
distinct `MetaTargetConflict` instead: rereading cannot clear it, and the
caller must wait for consensus to move or the process to restart
([SPEC-fa-metadata-maintenance](./SPEC-fa-metadata-maintenance.md)).
Otherwise it
replaces exactly the validated string field, preserves all other fields,
canonicalizes the whole object, and submits it with the seat's admin auth.
**Success means submitted, not live:** the module promotes a value only once
threshold guardians submit byte-identical bytes, so the FA serializes
all whole-object operations—including guardian-fee proposals—and confirms each
write by reading consensus back, never from this response.

`ProposeFormationMeta` is the only verb that can install the trust directory
and guardian-fee recipient list. Its FA signature covers the exact merge base,
paired attestation/proof entries, FA fee account, initial rate,
timestamp, FA id, and seat id. MG checks the rate floor before child access,
refuses an already-consensus directory as `FormationMetaAlreadyPublished`,
verifies the constructed directory and paired proofs against the final config,
and checks its own seat identity. It then derives the fixed recipient list—FA
at weight four, every guardian at weight one, and the Guardian Verification Fee
at weight one—and submits all three formation fields as one guarded target.
Success means submitted, not live.

After formation, `SetMetaField` may change only the guardian-fee rate among the
fee-policy fields. The directory and recipient list are absent from the generic
field registry. A generic write carries all non-target fields from the exact
observed consensus occurrence unchanged; detecting a threshold replacement of
formation-owned values and stopping the guardian is a separate, currently
unimplemented lifecycle response.

`RegisterGateway` carries the shared canonical `GatewayApiUrl` returned in
signed FLIP completion evidence. The type accepts only public HTTPS or
identity-shaped Iroh endpoints and rejects credentials, query strings,
fragments, private/loopback hosts, and unsupported transports before a request
can be signed or decoded. After the normal envelope and seat-owner checks, MG
requires the guardian to be consensus-running and calls its admin-authenticated
LNv2 `add_gateway` endpoint. It stores the URL; it does not probe it or claim
independent reachability/trust validation. The boolean response distinguishes a
new insertion from an idempotent replay.

The unsigned `GetFmanTrustMaterial` serves this MG's signed current trust
material: the Holder authorizations durably enrolled through the operator flow
and its current `iroh://` endpoint, signed by the service Nostr key that also
signs the kind-37701 advertisement and every peer attestation. Federation seat
membership comes only from the consensus `fedi:fman_seat_bindings` directory;
the live response does not repeat it. The verb is unauthenticated because the
material is what any verifier holding an invite code is meant to be able to
fetch, so there is no requester, federation, or seat to authorize. Its response
carries a signed issuance timestamp; readers choose the maximum age they accept.
The optional `expires_at` field is deprecated. MGs emit its legacy one-hour
value to preserve compatibility with old readers and signed bytes, without
negotiation. MGs must keep emitting that value while old readers are supported.
Liquidity readers ignore it and enforce a seven-day age limit.
Transfer and replacement readers retain their existing narrower checks. The
relying verifier also performs fresh issuer-policy and revocation checks over
every retained envelope. Before a Nostr relay is
configured the MG cannot enroll a Holder authorization, so the verb
answers `UnsupportedVerb` rather than an empty document, which would let a
verifier read "not participating" as "participating but untrusted".

`GetFedimintStats` (added in MG API version 2) is a read-only projection of
the authorized seat's own guardian. It reports custodied value (the walletv2
audit), wallets that uploaded a backup in the last 30 days, and Lightning plus
on-chain volume over the 1008 and 4320 module consensus blocks before the
current 144-block bucket (about 7 and 30 days; flows appear once their bucket
ends). Each windowed figure says whether this guardian observed the whole
window: volume windows are complete once the module's counters started before
the window's first bucket, and the backup window is
complete when the seat was formed with the federation or has held the seat
for 30 days, because client backups are guardian-local and do not move with a
seat. The MG keeps the first successful backup-count observation for each UTC
date in that seat's local database, even if the FA never queries it. No
individual backup IDs enter the sample. Current and historical wallet counts
come from those same daily readings. The comparison baseline is exactly 30 UTC
dates earlier; a missed day or a move does not produce a zero or a backfill.
Custody and payment volume are not sampled by this mechanism.

The verb answers `WrongState` before the seat is formed and after
decommission, and `SeatUnavailable` while its `fedimintd` cannot answer. An MG reports only its own view; the FA combines guardians'
answers, so no single MG's figures are federation truth.

For each signed seat-scoped verb the daemon first verifies the envelope and
checks seat ownership; a missing or wrong-owner seat therefore remains
`UnknownSeat`. Unsupported operations do not create an authentication
bypass, signature oracle, or seat-existence oracle.

The signed commitment response roster is `GetQuote` and `CreateSeat`.

## Boundary validation and policy

An incoming signed envelope carries its FA key and signature as parsed
types (a malformed key or signature fails envelope deserialization and
never constructs). Verification then proceeds: verify the signature over
the exact received payload bytes, parse the typed payload, require its
inner `fi_id` to equal the envelope `fi_id`, then require its timestamp
to be within one hour of the daemon clock. Only a validated request
reaches fleet behavior. There is no nonce or replay table; within-window
duplicates rely on verb idempotency and state checks.

The implementation keeps that ordering easy to verify.
`SignedRequest::verify` is the sole constructor of `VerifiedFaRequest<T>`, so
no handler runs on an unauthenticated payload. Request types that target an
existing seat implement `SeatScopedFaRequest`, and `Fleet::authorize` — the
fleet's only crate-visible seat-selection path — takes such a verified
request and returns the seat only after the ownership comparison. Every
existing-seat verb calls it as its first fleet call, and no FA verb calls an
operator verb (listing, decommission, shutdown); the service module is the
entire FA surface and is kept small and scannable for those two facts.
Adding a wire verb without a trait method fails compilation.

`GetQuote` applies release policy before quoting: the requested
fedimintd version must equal the release's sole supported version, the
federation size must be between 7 and 20 inclusive, and the selected plan must
exactly match a currently offered plan. A request that presents a SeatGrant
instead allows 4 through 20 guardians and always quotes the free plan, whatever
price the MG offers publicly
([SPEC-seat-grant](./SPEC-seat-grant.md)). For a paid plan, the named payment
federation must be a member of the accepted common setup-payment set — read
from the same database snapshot as the offer epoch, so a quote can never
outlive a removal without an epoch change — and its wallet must already be
joined. A federation outside the accepted set fails with
`PaymentFederationNotAccepted`; an accepted federation whose local client is
still joining or unavailable fails with the retryable
`PaymentFederationUnavailable`.

`CreateSeat` verifies the echoed manager signature, re-checks quote coherence,
and verifies payment offline (including distinct finalized note nonces), then
reads the accepted quote index and epoch from one SQLite snapshot. An existing
seat or already-stale absent quote completes from that snapshot. An absent,
current candidate asks one immediate transaction to recheck both facts before
accepting, so a committed acceptance always wins over a later settings change.
A current live quote is asserted to have capacity; the seat insert and
last-slot epoch replacement commit atomically
([SPEC-locked-payment](./SPEC-locked-payment.md)). The current offer is
not consulted separately: equality of the epoch proves the quote settings
are unchanged. A quote binds the `fi_id` it was issued to; presented
under any other signer it fails as `InvalidPayment` — the quote is
simply not valid payment material for that identity.

Before any seat-specific policy result or fleet DKG behavior, lookup enforces
the seat identity rule: the signed request's `fi_id` must equal the identity
that created the seat. Both a missing seat and an identity mismatch appear as
`UnknownSeat`, avoiding an ownership oracle. Only the successful comparison
inside `Fleet::authorize` yields the seat; handlers have no other
seat-selection path. After the ownership check, federation display names must be 1..=128
UTF-8 bytes, contain at least one non-whitespace character, and contain no
Unicode control characters; invalid names return `InvalidDkgInput` before
storage or child calls. The raw wire wrappers remain unvalidated so a malformed
authenticated request receives that typed policy error rather than failing
transport decoding. The live/decommissioned-state gate follows policy
validation, preserving policy errors for an owned seat without exposing them to
another FA.

## Errors and information disclosure

Expected policy and lifecycle failures retain typed wire errors,
including `UnsupportedVersion`, `UnsupportedFederationSize`,
`PlanNotOffered`, `PaymentFederationNotAccepted` (both at `GetQuote` only),
and retryable `PaymentFederationUnavailable`,
`InvalidPayment`, `UnknownSeat`, `WrongState`,
`SeatUnavailable`, `InvalidDkgInput`, `FederationIsRunning`, and
`SeatGrantUnusable` (a used, revoked or other-install SeatGrant, at `GetQuote` and
`CreateSeat`; [SPEC-seat-grant](./SPEC-seat-grant.md)). An old FA never
presents a grant, so it never receives the last.
A refusal of a paid presentation is not an error: it is a signed `CreateSeat`
refusal carrying the refund transaction, and `OfferChanged` — a quote presented
under a superseded offer epoch — is the only reason one is issued.

Every envelope failure is logged with its internal authentication reason
but is returned only as `Unauthorized`. Unexpected fleet, database,
signing, or child errors are logged with their cause chain but returned
only as `Other("internal error")`. Callers must not receive sensitive
internal detail. `InvalidDkgInput` carries locally-authored text plus,
when fedimintd rejects a peer setup code, fedimintd's rejection detail —
the FA supplied the rejected input and fedimintd response text carries no
daemon secret content under the `fedimintd` content-discretion assumption in
[CLAIM-manifold-guardian-confines-secret-dependent-content](CLAIM-manifold-guardian-confines-secret-dependent-content.md).

Client-side RPC transport failures are not Manifold Guardian errors and have no
serialized wire variant. A consumer that needs to distinguish definite local
stream failure from a remote service response retains the generated client's
outer RPC result in its connector adapter. In particular, FA retry and
reselection policy must never be triggered by an MG-authored service error.
