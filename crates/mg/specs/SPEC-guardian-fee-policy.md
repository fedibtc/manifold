# SPEC-guardian-fee-policy: Formation fixes recipients; the FA controls the rate

## Record justification

The contract spans formation transcripts, FA maintenance RPCs, guardian metadata votes, payer parsing, and status reporting, so no single implementation artifact can own it coherently.

The two guardian-fee metadata keys jointly decide how much the federation
charges and who gets paid. The recipient policy is fixed in Manifold code; the
FA controls only the rate within the payer's supported range and published
minimum. A third key records Fedi's minimum fee, which the FA can bring up to
date but not choose.

## Formation owns the recipient mapping

Each seat's single-signature SPv2 `BtcDepositor` account derives from the MG
mnemonic and seat id and is returned in the signed seat acceptance. After DKG,
the MG repeats it in its signed peer attestation. `fa-client` rejects any
mismatch before proposing formation metadata.

`GetPeerAttestation` also returns a `SeatEndpointProof`: an Ed25519 signature by
the seat endpoint key over the domain `fedi-fman-seat-endpoint-proof/v1\0`
followed by the attestation statement digest. The FA carries structural entries
pairing every attestation with exactly one proof in `ProposeFormationMeta`.
Each MG constructs and bounds the canonical directory from those attestations,
validates it against the final federation config, verifies every paired proof
with that peer's configured API endpoint key,
and requires its own peer entry to name its own MG identity. Endpoint proof
validation happens while admitting formation or a dedicated transferred-seat
replacement; proofs are not
stored in consensus metadata.

The same typed proposal installs, as one guarded whole-object target:

- `fedi:fman_seat_bindings`;
- `fedi:guardian_fee_remittance_account`; and
- `fedi:guardian_fee_send_ppm`.

The fixed split gives FA weight four, every guardian weight one, and the
Guardian Verification Fee weight one, for total weight `guardian_count + 5`.
Entries are keyed and canonically ordered by destination account. Accounts are
single-signature `BtcDepositor` accounts and must be unique across FA, the
Guardian Verification Fee account, and every guardian.
The FA account comes from the consumer's formed-federation account provider,
guardian accounts from signed seat acceptances and attestations, and the
Guardian Verification Fee account from the Manifold environment profile. The
canonical directory remains the authoritative source of each guardian account.
The initial rate is the greater of the 5,000-ppm Manifold default and the
admitted published minimum.

`ProposeFormationMeta` carries the paired attestation/proof entries, FA and
Guardian Verification Fee accounts, rate, FA and seat identities, timestamp,
and exact `MetaConsensusBase`. Each MG
derives the complete recipient list itself. It refuses a rate below its current
published floor before child access, refuses a federation that already has a
consensus directory with the distinct `FormationMetaAlreadyPublished` result,
and otherwise enters the same occurrence-bound guarded metadata submission
primitive as maintenance. Success means one guardian vote was submitted;
`fa-client` waits for exact consensus readback of all three fields.

There is no `ProposeGuardianFees` compatibility RPC and no DKG-transcript
fee-account envelope.
Formation endpoint proofs bind the directory directly to the final configured
seat endpoint keys, avoiding a second identity/account transcript in
`StartDkg` and `RestartDkg`.

## Ordinary later maintenance changes only the rate

After formation, `propose_guardian_fees` is a rate-change operation. It submits
only `fedi:guardian_fee_send_ppm` through `SetMetaField`, preceded when needed
by [Fedi's minimum fee](#fedis-minimum-fee). The generic validator
enforces the raw/value bounds before child access, and refuses a rate below
Fedi's published minimum there too, since no federation may go lower. The
formation-owned directory and recipient-list keys are absent from the generic
registry and are rejected if requested directly.

Cooperative transfer has a separate, narrow exception:
`ReplaceSeatBinding` authenticates the destination's attestation and proof using
the unchanged native guardian endpoint identity, replaces only the moved peer's
directory entry and corresponding recipient, and preserves all existing
weights, rate, FA/verification recipients, and unrelated metadata. It does not
reapply the initial split or authorize generic recipient editing
([SPEC-guardian-transfer](./SPEC-guardian-transfer.md)).

An explicit rate write is a new policy proposal even when its numeric value
already equals consensus, so it must satisfy the currently published floor.
Copying an older sub-floor rate unchanged while writing another key is not a
rate proposal and remains valid carry-forward behavior.

`SetMetaField` is implemented as a whole-object read-modify-write, but its
authority is field-local: it validates the requested key and value and carries
all other fields from the exact observed consensus occurrence unchanged. It
does not treat an unrelated write as authority to re-adjudicate, repair, or
historically authenticate formation-owned fields.

That boundary leaves a precise residual collusion model. A threshold of hostile
guardians already controls federation consensus and can adopt hostile metadata.
They can also admit a formation directory that misattributes an excluded,
non-colluding guardian by supplying threshold-valid endpoint evidence for the
seats they control. They cannot forge the excluded guardian's endpoint proof,
so including that honest endpoint under a false MG identity is rejected.
Misattributing a guardian that joins the hostile threshold adds no independent
funds-control power: that threshold already controls the federation. An
observed post-formation change to the directory or recipients outside that
authorized transfer is a seat
integrity failure whose eventual response is to stop that guardian and require
operator remediation. Detection and automatic shutdown are not implemented by
metadata maintenance and remain outside this specification's current behavior.

## Fedi's minimum fee

Fedi, through the Guardian Verification Fee account, receives at least the
published `min_fedi_fee_ppm` of payment volume, written `F` here
([SPEC-setup-payment-federations](../../../specs/SPEC-setup-payment-federations.md)).
The recipient list and its weights never change for this. Metadata records the
minimum in `fedi:fedi_min_fee`, whose value is the canonical JSON string
`{"account_id":…,"min_ppm":F,"version":1}`.

For a rate `r`, a Fedi weight `w` and a total weight `W`, a payer that knows
the key charges `r` and gives Fedi:

- its weighted share, when `r·w ≥ F·W`;
- otherwise `F`, and splits `r − F` between the other recipients by weight;
- the whole fee, when `r ≤ F`. A recorded minimum above the rate is valid.

With the fixed split the first case starts at `F·(guardian_count + 5)` ppm:
0.09% for four guardians, 0.15% for ten and 0.18% for thirteen at the default
0.01%.

An MG decides a change against the consensus read its vote is built on, after
that read matched the request's base:

- it votes for `fedi:fedi_min_fee` only when `min_ppm` equals its current `F`
  and `account_id` is both its configured Guardian Verification Fee account and
  a live recipient. A higher amount is refused because it would let the FA take
  the guardians' income away;
- it votes for a rate only at or above the floor: `F` for a federation with BYO
  guardians, and the greater of `min_fee_ppm` and `F` otherwise. The
  `fedi-social` module, which DKG fixes, tells the two apart
  ([SPEC-seat-grant](./SPEC-seat-grant.md#modules)); and
- when `r·w < F·W`, it also requires a recorded minimum of at least `F` for
  that account.

A federation whose recipient list does not pay the configured account cannot
record a minimum. It keeps the higher floor whatever its guardians.

`fa-client` therefore makes two ordinary writes, the minimum and then the rate,
and confirms each in consensus. It skips the first when the rate does not need
it and none is recorded, or when the recorded value is current. An interruption
between the two leaves a valid policy, and a retry finishes it. MGs that predate
the key refuse the first write with `MetaKeyRefused`, so the rate stays as it
was until enough guardians update. An FA client that predates the key can still
set any rate that needs no recorded minimum.

Formation records no minimum. Its initial rate of at least 5,000 ppm gives Fedi
its weighted share for every allowed size while `F` is at most 200 ppm. Raising
`F` further needs `fa-client` to record it after formation as well.

A published change reaches a federation only when its FA next sets the rate.

## Whole-object safety and recovery

Both formation and maintenance commit to an occurrence-bound
`MetaConsensusBase`, covering the meta revision and exact raw bytes. A stale
base yields `MetaConsensusChanged`. One process-local target pin prevents two
different whole-object targets from being admitted for the same occurrence and
yields `MetaTargetConflict` for the loser. The FA serializes writers, rereads
consensus, and rebases exact replay after staleness. A fresh read proving the
target reached consensus takes precedence over late stale responses.

Before its first formation proposal, the FA durably records the complete target:
its canonical-directory readback prediction, paired attestation/proof entries,
FA account, derived recipient list, and initial rate. An interrupted formation replays those values exactly instead of
refetching capabilities or re-evaluating a changed default. Exact consensus
readback checkpoints the target as confirmed. Later formed-state reconciliation
still requires the immutable directory and recipients, but accepts an updated
rate and therefore needs no formation-only account provider.

The complete raw metadata object is capped at 1,048,576 bytes before parse or
fan-out on both sides. MG preserves unrelated fields, canonicalizes the target,
and submits with the seat's guardian authentication. The upstream meta module
is the only source; config metadata is never used for guardian fees.

## Reporting

MG stores no separate fee agreement. `SeatStatus` and `GuardianFees` derive
the current rate, expected account, share, and structural policy match from live
consensus metadata. A structurally matching report is not historical proof that
the values equal the formation proposal. An unset policy, malformed policy, and
policy excluding this guardian remain distinct observations. Revenue
disagreement is reported for an operator decision rather than causing
automatic shutdown.
