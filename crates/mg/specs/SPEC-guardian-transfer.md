# SPEC-guardian-transfer: Cooperative guardian transfer between Manifold Guardians

## Status

`crates/service-manifold-guardian` defines the grant, the four verbs, the
transfer's seat statuses, the grant's validity rule, and `rebind_transferred_seat`.
`fa-client` drives the FA side of every step. Manifold Guardian builds implement
the four verbs and resume durable transfers after restart. Whether an MG
starts a new transfer is decided by the signed feature policy it
holds, with a per-environment default when the policy does not say (see
[Enabling transfer](#enabling-transfer)). A production release therefore
ships this code with transfer off, and Fedi turns it on by republishing the
policy. Recovery assumes the latest published
backup is returned and stale local snapshots are never restarted, as specified
below; this implementation does not establish freshness against hostile rollback.
A source seat that came from a SeatGrant admits the destination the FA names
without a PeerBadge or a holder-authorization proof, from MG API version 3.
`fa-client` moves such a seat onto a seat from another SeatGrant
([ARCH-fa-client](../../fa-client/specs/ARCH-fa-client.md#replacement-from-a-guardian-code));
the Fedi app does not drive it yet.

## Record justification

The transfer contract spans the FA's grant and driver, the destination MG's
pull, the source MG's stop and hand-over, and every guardian's directory
vote, so no single implementation artifact can own it coherently.


## Enabling transfer

The feature policy
([SPEC-setup-payment-federations](../../../specs/SPEC-setup-payment-federations.md))
carries an optional `guardian_transfer_v2` flag. An MG may start a new transfer
only while transfer is on: the latest policy it admitted sets the flag to
`true`, or, without an admitted policy or a flag in it, its Manifold
environment's default is on. Development and staging default to on and
production to off
([SPEC-manifold-environment](../../manifold-environment/specs/SPEC-manifold-environment.md)),
so test deployments need no publication and production waits for Fedi to
publish `true`. A published `false` turns transfer off in any environment.
The MG reads the flag from the policy it holds when a request arrives; it
keeps no copy. The FA resolves the same flag the same way before it buys a
destination seat.

The retired `guardian_transfer` field must never be set to `true` in
production. MG 0.1.9 shipped transfer RPCs using that flag, with transfers
off by default in production; the FA client at that release did not drive
transfers.
Those MGs use the old, proofless `TransferSeat` shape. They ignore the new
flag and stay off in production when the retired field is absent. The new
flag is the compatibility boundary for starting direct-proof transfers,
not a wire-compatibility fallback.

Before production activation, upgrade both source and destination MGs to
support the new shape. A policy enabling the new flag must also set
`min_mg_version` to the first release with that shape. MGs that understand
this minimum stop advertising new seats when below it; older readers may
still advertise. The minimum does not replace endpoint upgrades or establish
transfer RPC compatibility.
To recover an existing mixed-version transfer, upgrade both endpoints;
changing flags or the minimum version alone does not recover a previously
retired source/destination pair.

The policy says whether transfer is on; it cannot say whether the MGs a
transfer needs speak this shape. Each MG reports its API version through
`GetVersion` ([SPEC-fa-rpc](./SPEC-fa-rpc.md)), and also in its v2
advertisement ([SPEC-mg-nostr-events](../../nostr/specs/SPEC-mg-nostr-events.md));
this shape is in API version 1 and later. An MG from before `GetVersion` is below it, and that includes
every release with the old shape. The FA therefore buys a destination seat only from an MG
at that API version or later: the destination preview skips MGs whose
advertisement reports an older version, asks the rest live, and before it
pays the FA asks the destination, the source, and every staying guardian's MG
again, each probe capped at the selection probe timeout:

- The destination must answer at that API version.
- The source must not answer below it. A source probe that fails
  any other way (unreachable, timed out, another error, or a malformed
  response) does not block, since a guardian usually needs a new host
  because its MG is down.
- Staying guardians only vote `ReplaceSeatBinding`, which takes effect at the
  federation's consensus threshold. The voters are the destination, in the
  source's place, and the staying guardians. The FA counts the destination
  and each staying guardian that answers at that API version; an old or
  unanswering staying guardian counts as no. The start needs at least the
  threshold.

Otherwise the FA refuses with a typed error that names the old MGs and the
voter count, and buys nothing.

A seat that came from a SeatGrant moves to a seat from another SeatGrant
(see [Contract](#contract)). Its destination needs API version 3, the first
at which an MG without a badge pulls without an admission proof, so the FA
asks the destination for version 3 rather than 1. The source and voter rules
stay: every release that can host a seat from a SeatGrant is at version 3.

The flag gates only the start of a transfer. A transfer that an MG already
stored always runs to completion or recovery, so a policy change never
leaves a guardian half moved:

- `PullSeat` to a seat that stores no transfer starts one, and is answered
  `UnsupportedVerb` while transfer is off. A seat that stores a transfer answers
  it as usual, which is a replay of the same move or a refusal of another.
- `TransferSeat` to a source seat that has not stopped for a transfer starts
  one, and is answered `UnsupportedVerb` while transfer is off. A source that
  already stopped for a transfer hands over the stopped guardian whatever
  the flag says. A source whose guardian was asked to stop but has not yet
  reached the session boundary still stops there, and then answers.
- `ReplaceSeatBinding` is not gated. It votes for a guardian that the
  destination MG already runs, so it starts nothing, and the voting MGs store
  no transfer to tell an old move from a new one.
- `RemoveSeat` is not gated. It only removes a seat that already stopped for
  a stored transfer.
- The transfer worker always starts, and resumes every stored incoming
  transfer at startup and on every seat transition.

## Contract

An FA moves one formed guardian seat from a source MG to a `New` seat it
bought on a destination MG. In a code-based federation the destination seat
comes from a SeatGrant the destination's operator shared: the FA quotes and
creates it as for formation, free and once per grant
([SPEC-seat-grant](./SPEC-seat-grant.md#redeeming)), and the seat keeps the
grant, so a later move of the same guardian is again a move of a code seat. The move is cooperative: the source must come
online once. The FA does not have to be online at the same time.

1. The FA signs a `SeatTransferGrant` naming the federation, the source
   locator and seat, and the destination service key and seat. A grant has
   no expiry. The FA sends it to the destination seat with `PullSeat`.
2. The destination persists the grant, reports `AwaitingTransfer`, and
   presents the grant to the source with `TransferSeat` until the source
   answers. The seat stays bound to this move: it treats any grant for the
   same move, also one the FA signed again, as a replay, and refuses a grant
   for another move. The source may already have answered, so the FA never
   treats the seat as a free spare.
3. The destination signs `TransferSeat` with the service key the grant names
   as its destination. The source checks that signature, the FA signature,
   that the FA owns the source seat, and that the grant names this seat and
   its federation. It also independently verifies a destination-bound
   PeerBadge against its own environment's issuer roots and minimum trust
   level, including fresh revocation checks. A source seat that came from a
   SeatGrant skips this badge check and admits the destination the FA's grant
   names, because its operator delegated replacement to the FA
   ([REQ-bring-your-own-guardians](../../../specs/REQ-bring-your-own-guardians.md),
   [SPEC-seat-grant](./SPEC-seat-grant.md)). The source fails closed if it
   cannot verify that trust, before stopping the guardian or releasing its
   package. The source bounds concurrent admissions and rejects excess requests
   without waiting, so slow revocation queries cannot occupy all shared RPC handlers.
   It rejects subject mismatches and invalid issuance offline, before revocation
   queries. On each admitted call, the source performs a bounded trust lookup, then
   answers from durable state without waiting for a session boundary or backup;
   the destination retries until it gets the guardian, with a capped
   backoff. A development destination instead asks again about once a
   second while the source answers `AwaitingSessionEnd` or `AwaitingBackup`:
   - While the guardian runs, the source asks it to stop between consensus
     sessions, never inside one (see *Session boundary*), and answers
     `AwaitingSessionEnd`. The stop durably records `Transferred`, and a
     `Transferred` seat never starts again.
   - Until the relays confirm a seat backup that records `Transferred`, it
     wakes the backup worker and answers `AwaitingBackup`. A restore from
     the relays therefore never starts the moved guardian again.
   - Then it returns the guardian's three config files and its two Iroh
     secrets in plain form; the Iroh connection between the two MGs keeps
     them confidential. It answers every later valid grant for the seat with
     the same guardian only if the destination passes a fresh admission check.

   Unless the source seat came from a SeatGrant, destinations must also co-sign
   the exact service-signed request and their current holder-authorization
   envelope with the badge subject's Nostr key.
   This proof travels outside the unchanged signed request payload.
   The source verifies the request-bound subject signature,
   issuance, and authorization, applies its own issuer/minimum-trust policy,
   and checks fresh revocation without discovering advertisements. The source
   rejects missing, null, invalid, unsupported or oversized proofs without
    discovery fallback. The proof shares the request's one-hour freshness
    window: whole-request replay inside that window still
   requires fresh admission on every attempt. For a source seat that came from
   a SeatGrant, admission is the FA-signed grant and the destination's
   service-key signature alone: no holder-authorization proof is required, so a
   destination without a badge can take the seat. The source reads whether a
   seat came from a grant from the grant redemption it recorded when it
   created the seat, which a restore keeps
   ([SPEC-seat-grant](./SPEC-seat-grant.md)); nothing in the call claims it.
   A destination with a badge attaches its proof to every call, and one
   without a badge leaves the proof out. A call without a proof needs MG API
   version 3 at the source: earlier sources refuse it at the decoder, and
   none of them hosts a seat from a SeatGrant.

   Admission does not depend on advertisement discovery or spare capacity.
    Rejection after a successful stop request cannot cancel that stop or
    restart a retired source; the source must
   be able to verify a valid destination again for the pull to continue.
4. The destination validates the guardian against the grant, durably
   stores it, and starts it. From then on the seat is a formed seat that
   reports `Running`: its backup follows asynchronously as for a natively
   formed seat, and it accepts a grant for the same move as a replay. It
   refuses a grant for a federation it already hosts, but its own pending
   import does not count. It then invokes the `PullSeat` completion callback. `Running` ends the
   destination's part of the transfer.
5. The FA sends `ReplaceSeatBinding` with the destination's attestation to
   every seat except the stopped source. Each MG derives its vote from
   the consensus values in `expected_base` with `rebind_transferred_seat`:
   the moved peer's directory entry becomes the new attestation, and the
   peer's fee recipient share moves to the new account. Nothing else
   changes. The FA confirms by readback that consensus holds exactly those
   values.
   Before it submits its vote, each MG resets the moved peer's availability
   observations in its own guardian. It resets only when the moved peer's
   `mg_pubkey` differs from the one in the current directory, so a rebind
   that keeps the host votes without wiping history. A retried vote resets
   again; that only drops observations of the new host made since the
   previous attempt, which is harmless. A failed reset fails the vote, and
   the FA retries it. The reset happens at vote time, not when consensus
   adopts the new directory: a transfer that then fails still leaves the
   moved peer's history cleared, which is accepted. An MG that misses the
   vote keeps the old host's history; the FA's availability merge takes the
   `f + 1`-th lowest report, so up to `f` such guardians do not affect the
   merged score.
6. The FA sends `RemoveSeat` to the source. The source deletes the seat's
   guardian data at once and reports `Removed`; its next backup publication
   drops the archive and keeps the tombstone. A failed removal leaves the
   seat `Transferred`, and the FA retries. It keeps the seat row and
   fee-wallet data.

## Invariants

- The source stops before it hands the guardian over, and the destination
  cannot start without it. At most one host runs the guardian unless the FA
  grants the same seat to two destinations.
- The source hands over only a guardian that exited at a session boundary, so
  the moved key never signs units in a session that the source has already
  signed units in.
- Only the session-boundary exit code retires a seat, and only
  `TransferSeat` asks for it. A guardian that stops in any other way,
  including a shutdown an operator schedules through the older `shutdown`
  endpoint, restarts and keeps its seat.
- The grant authorizes the move but cannot bypass destination PeerBadge
  admission, except for a source seat that came from a SeatGrant (step 3).
  Possession of a grant gives no access to the guardian, because the source answers only the destination the grant
  names, authenticated by its service-key signature.
- The moved guardian keeps its peer id, consensus keys, and Iroh node ids.
  Network checks cannot tell the two hosts apart.
- A restore never starts a `Transferred` guardian: the source's backup
  records `Transferred` before any package exists.
- The destination backs the guardian up like any formed seat. Until that
  backup confirms, the source's stopped copy is the only other one; an FA
  that wants two copies before `RemoveSeat` waits for the destination's
  backup.
- No step undoes a transfer once the source has answered. A source that
  answered never runs the guardian again, so the only way forward is the
  destination.

## Session boundary

The destination starts the guardian with an empty database. It downloads the
signed outcomes of finished sessions and joins the federation's current
session at round 0 with the moved key. If the source had already signed
consensus units in that session, peers would see two different units from
one key, mark the guardian a forker for the rest of the session, and keep
that evidence across restarts. Each such guardian consumes one unit of the
federation's fault budget, so a few transfers in one session can halt the
federation. The source therefore hands over only a guardian that stopped
between sessions:

- On every `TransferSeat` it asks its running fedimintd, through the bundled
  fedimintd's `shutdown_after_current_session` admin endpoint, to exit once
  the session it is running completes, without starting another. The
  request is idempotent, and it lives only in the fedimintd process.
- fedimintd exits with a dedicated session-boundary exit code only on that
  path: its last session completed and no later one began. A shutdown
  scheduled for a given session through fedimintd's older `shutdown`
  endpoint exits with its ordinary code. On the session-boundary exit the
  source records `Transferred`, which also keeps the supervisor from ever
  starting the guardian again.
- Only the source MG, on `TransferSeat`, calls
  `shutdown_after_current_session`, so the exit code is the handover. This
  is an accepted risk: anyone holding the guardian's admin password can call
  that endpoint by hand, and the source then retires the seat as if it had
  been transferred. The same password can already stop the guardian.
- Any other exit is a crash, including a session timeout, a panic, and a
  kill by the watchdog or the operator. The guardian restarts from its own
  database, which continues its session rather than forking it, and the
  destination's next `TransferSeat` asks the new process.

The wait costs up to one session plus the minute fedimintd waits after its
last session for peers to finish it. With slow idle rounds an idle session
lasts the session's rounds times the idle round delay, since a round needs
units from 2f+1 guardians. A guardian with a shutdown due therefore asks its
peers every 5 seconds to drain the session, and a peer on the pinned
fedimintd returns to the normal pace for it; on devimint an idle session
then ended about 3 minutes after the request. In Fedimint's test environment, where
sessions last seconds, the patched fedimintd waits 5s instead. A source whose guardian is down when
`TransferSeat` arrives asks nothing; the guardian restarts as usual and a
later retry asks it. While the federation cannot end the session, for
example with too many peers offline, the guardian keeps running and the
source keeps answering `AwaitingSessionEnd`. It never falls back to a
mid-session stop.

## Backup and restore

The moved guardian's config and its two Iroh secrets do not derive from the
destination's mnemonic. The destination's seat backup
([SPEC-nostr-backup-restore](./SPEC-nostr-backup-restore.md)) therefore
carries the Iroh secrets once the guardian is accepted, beside the archive it
carries for every formed seat. Every document carrying transfer facts is
sealed under an envelope version that builds from before guardian transfer
refuse, so they never restore a stopped source or an imported identity as an
ordinary seat. The guardian's admin password is not moved:
each MG runs the child under its own derived `api_auth`. It does not carry the grant: a
restored seat that was `AwaitingTransfer` comes back as `New`, and the FA
sends the move again with `PullSeat`.

The source records the move as a tombstone in its seat backup, not as a
deletion: relays may keep a deleted event. A restored `Transferred` seat
stays stopped, and `RemoveSeat` still applies to it. A confirmed publish does
not stop a relay from serving the older running-seat event instead. Safe recovery
therefore assumes the configured backup relay returns the latest published seat
state, including retirement/removal tombstones, and operators do not restart
stale local snapshots. Under this premise,
[CLAIM-manifold-guardian-restore-adopts-authentic-consistent-state](./CLAIM-manifold-guardian-restore-adopts-authentic-consistent-state.md)
states the authenticity and consistency obligation. It remains unverified.
There is no independent freshness checkpoint: violating the latest-backup
premise can resurrect the source alongside the destination. The source's
mandatory retirement publication is retained, but does not solve hostile
rollback.

## Custody

The FA chooses the destination. Before it signs a grant, it refuses a
destination whose MG or verified badge holder hosts, or ever hosted, a peer of
the federation. A past host may still
hold its old key share, and no credential proves that it deleted it. The FA
keeps past hosts in its own backup for this check. An MG without a badge has no
holder to compare, so in a code-based federation the check covers only the MG
identity; that is within what the operators delegated to the FA.
Independently of the FA, except for a source seat that came from a SeatGrant,
the source verifies the destination's PeerBadge on every `TransferSeat`,
including retries after retirement or a prior package release, using the
complete shared verifier and its own canonical environment profile. Direct
admission binds the badge's MG Nostr subject to the exact service-signed
request and credential envelope. The subject approves the grant's distinct
RPC commitment key, seats and federation, not just a reusable identity
document. Honest destinations regenerate the proof from current local
enrollment on every attempt; missing local material fails closed, including
while startup has not yet bound the signing capability.

Except for a source seat that came from a SeatGrant, the source rejects
requests without proof; advertisements cannot substitute for the subject's
approval. Direct admission does not promise global
latest-credential selection: a subject can approve an older still-authorized,
still-valid credential until the issuer revokes it. The subject could already
republish such a credential in a new advertisement. Direct admission does not
introduce holder revocation or one-time request authentication.
An FA signature alone cannot authorize an unverified destination.
The FA retains responsibility for custody-history and holder-diversity checks.
