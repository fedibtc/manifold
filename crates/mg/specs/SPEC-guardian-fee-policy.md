# SPEC-guardian-fee-policy: Formation fixes recipients; the FA controls the rate

## Record justification

The contract spans formation transcripts, FA maintenance RPCs, guardian metadata votes, payer parsing, and status reporting, so no single implementation artifact can own it coherently.

The two guardian-fee metadata keys jointly decide how much the federation
charges and who gets paid. The recipient policy is fixed in Manifold code; the
FA controls only the rate within the payer's supported range and published
minimum.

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

The split follows from the rate `r`, the guardian count `n`, and Fedi's
published minimum share `F` (`min_fedi_fee_ppm`,
[SPEC-setup-payment-federations](../../../specs/SPEC-setup-payment-federations.md)).
All three are in ppm, except `n`:

- **Share split**, when `r >= F * (n + 5)`: the FA gets weight four, every
  guardian weight one, and the Guardian Verification Fee weight one, for a
  total weight of `n + 5`. At these rates one share is at least `F`.
- **Minimum-share split**, when `F < r < F * (n + 5)`: the Guardian
  Verification Fee gets weight `F * (n + 4)`, the FA `4 * (r - F)`, and every
  guardian `r - F`. The total is `r * (n + 4)`, so the Guardian Verification
  Fee is paid exactly `F` and the FA and guardians split the rest 4:1 each.
- **Fedi only**, when `r = F`: the Guardian Verification Fee is the single
  recipient, at weight one.

Every list divides its weights by their greatest common divisor, so each
`(r, n, F)` has exactly one canonical list and every MG derives the same
bytes. The two splits agree at `r = F * (n + 5)`, so the payout does not
jump. One rule applies to every federation. A Fedi-verified federation
reaches the minimum-share split only with more than 10 guardians near its
higher rate floor ([Rate floors](#rate-floors)).

The weights of a minimum-share split hold for one rate only. A rate change
that leaves the share split therefore rewrites the recipient list in the same
vote ([Rate changes rewrite a rate-derived list](#rate-changes-rewrite-a-rate-derived-list)).

Entries are keyed and canonically ordered by destination account. Accounts are
single-signature `BtcDepositor` accounts and must be unique across FA, the
Guardian Verification Fee account, and every guardian.
The FA account comes from the consumer's formed-federation account provider,
guardian accounts from signed seat acceptances and attestations, and the
Guardian Verification Fee account from the Manifold environment profile. The
canonical directory remains the authoritative source of each guardian account.
The initial rate is the greater of the 5,000-ppm Manifold default and the
federation's rate floor. With `F` at 100 ppm, every federation size up to 20
guardians therefore starts on the share split.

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

## Rate floors

A federation's kind is fixed at formation: a code-based federation commits
Fedi's `fedi-social` module, and a Fedi-verified one never does
([SPEC-seat-grant](./SPEC-seat-grant.md#modules)). Each MG reads the kind
from the federation config. The floor for a new rate is:

- code-based: `F`;
- Fedi-verified: the greater of `F` and the published `min_fee_ppm`.

`min_fee_ppm` keeps its meaning and its 1,500-ppm default, so MGs that predate
`F` keep refusing a Fedi-verified rate under 0.15%. A raised `F` applies only
to rates proposed after an MG admits it. A list already in consensus is
carried forward unchanged, because Fedi does not change an FA's fee for them.

## Ordinary later maintenance changes only the rate

After formation, `propose_guardian_fees` is a rate-change operation. When the
current rate and the new rate both give the share split, it submits only
`fedi:guardian_fee_send_ppm` through `SetMetaField`. The generic validator
enforces the raw/value bounds and the federation's rate floor before child
access. The formation-owned directory and recipient-list keys are absent from
the generic registry and are rejected if requested directly.

## Rate changes rewrite a rate-derived list

Any other rate change uses `ProposeGuardianFeeRate`, which carries only the
new rate and the exact `MetaConsensusBase`. Each MG reads the federation's
kind, its consensus directory, the Guardian Verification Fee account from the
environment profile, and its admitted `F`. From these it derives the canonical
list for the new rate, and it keeps the FA entry already in consensus as the
FA account. It then submits the rate and that list as one guarded
whole-object target. The FA cannot supply recipients. An MG refuses a
`SetMetaField` rate write that would leave the recipient list stale, so an
FA client that predates this operation gets a refusal and never a stale list.

The FA learns the result by exact consensus readback of both keys. MGs
that admit different values of `F` derive different lists, so the vote can
miss threshold until they converge. The FA reports this as not yet adopted
and retries against the new consensus base.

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
rate, and a recipient list that is the canonical list for the current
rate, so it needs no formation-only account provider.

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
