# SPEC-seat-grant: Operator-issued seat grants

## Status

The wire format and the MG side apply: the MG issues, lists and revokes
grants over its admin socket
([SPEC-admin-socket](./SPEC-admin-socket.md#operations)) and redeems them at
`GetQuote` and `CreateSeat`, also for a transfer destination. As a transfer
source it admits the destination of a seat from a grant without a badge. The
MG dashboard creates codes only where the network offers bring-your-own
guardians (`badgeless_mg`), so in production only while Fedi's published
feature policy sets that flag; with the flag off its Guardian codes page stays while unused codes
remain, to list and revoke them. The issuing verbs themselves do not consult
the flag.
`fa-client` previews
grants, forms a federation from them
([ARCH-fa-client](../../fa-client/specs/ARCH-fa-client.md#formation-from-seatgrants))
and replaces its guardians with seats from them; the Fedi app uses both behind
its `wallet_service_guardian_codes` remote flag.

## Record justification

The grant contract spans operator issuance on the MG's admin and browser
surfaces, the MG's `GetQuote` and `CreateSeat` handling and seat backup, the
shared wire types in `service-manifold-guardian`, and the code that
`fa-client` and the Fedi app parse and redeem, so no single implementation
artifact can own it coherently.

A SeatGrant lets an MG operator give one seat on their MG to whichever FA
redeems the grant, for a code-based federation
([REQ-bring-your-own-guardians](../../../specs/REQ-bring-your-own-guardians.md)).
The Fedi app calls it a "guardian code". It is unrelated to Fedimint's DKG
setup code (`GuardianCode`) and to the transfer grant of
[SPEC-guardian-transfer](./SPEC-guardian-transfer.md).

## The grant

A grant is a payload that the MG signs with its commitment-signing key, using
the manager response signature with its own `seat_grant` label
([SPEC-signed-envelopes](../../service-manifold-guardian/specs/SPEC-signed-envelopes.md)).
The payload holds a random 32-byte `grant_nonce`, the issuing install's
32-byte `installation` (see below), `issued_at`, and an optional non-empty
operator label of at most 32 characters. A grant carries no FA identity,
federation size or expiry: all of those are delegated to whoever redeems it.

The shared form is one URI:

`manifold:seat-grant?v=1&env=<manifold environment>&node=<iroh endpoint id>&key=<commitment-signing key>&grant=<payload>&sig=<signature>`

`node` and `key` together are the MG's `Locator`. The binding between them is
trusted because the operator's own dashboard produced the code, the same way a
locator is trusted out of band. `grant` is the exact signed payload bytes in
unpadded base64url, and `sig` is the signature in hex. The redeemer verifies
against those exact bytes. An FA refuses a grant whose `env` is not its own
environment.

## Issuing and revoking

The operator creates grants on the MG dashboard. Issuing a grant makes no
decision about who redeems it. The MG keeps a list of issued grants (nonce,
label, issue time, and whether each is unused, used or revoked) so the
operator can see them and revoke one individually. That list grants nothing:
authority comes from the signature, and refusal from the used and revoked
nonces. The list keeps each grant's exact signed bytes, so an unused grant's
code is shown again exactly as issued: the signature is randomized, and
re-signing would show a different code each time. Only an unused grant can be
revoked; revoking it again succeeds. `issued_at` is in Unix seconds.

A restore must not make a used or revoked grant usable again, and must not
leave an unused grant redeemable that the operator can no longer list or
revoke. So no grant survives a restore. Each install draws a random
`installation` when its database is created and never backs it up, as with
the offer generation. Every grant it issues names it, and an MG refuses a
grant naming any other install. A restored MG is a new install: it starts with
an empty list, and every code from before the restore is refused, whether it
was unused, used or revoked. The operator issues new codes. Another host
running the same mnemonic is another install too, and redeems only its own
codes. Grant state therefore needs no backup
([SPEC-nostr-backup-restore](./SPEC-nostr-backup-restore.md)). A seat created
from a grant still carries the grant's nonce and label in its seat document,
so a restored seat shows which code it came from and is still a grant seat
([Modules](#modules)).

## Redeeming

`GetQuoteRequest` takes an optional grant. With a grant, the MG:

- verifies its own signature over the grant and refuses a grant of another
  install or a nonce that is already used or revoked, with one error code for
  all of them (see below);
- requires the free `InfiniteBestEffort` plan and no payment fields, and quotes
  it free whatever price the MG offers publicly;
- applies its usual seat capacity, the release's fedimintd version, and the
  offer epoch;
- does not apply the readiness gate
  ([SPEC-advertisement](./SPEC-advertisement.md#readiness-gate)): its uptime,
  pressure, connectivity and Bitcoin checks decide fitness for public
  selling. An MG with a connectivity or Bitcoin problem can still take the
  seat, and the problem delays the DKG, which `RestartDkg` reruns once the MG
  is healthy;
- skips the advertised federation-size list and setup-payment membership.
  The size must still be 4 through 20.

A grant this MG did not sign is refused with `Unauthorized`.

It returns an ordinary signed free quote bound to the FA, size, fedimintd
version and current offer epoch. The quote's terms echo the request, so they
carry the signed grant, and with it the `grant_nonce` and label, with no
separate copy to keep in agreement.
`GetQuote` still writes nothing, so the FA uses it as the preview of a code as
often as it likes.

`CreateSeat` is unchanged for the FA. For a quote that carries a grant,
the MG verifies the grant's signature again rather than trust that quoting
did. Inside the transaction that admits the seat, it refuses a grant of
another install or a revoked nonce, and records the nonce as used. Replaying
the same quote returns the same seat, even after a restore. Any other quote
for a used nonce is refused.

That a grant means the free plan is a rule of the quote terms themselves
([SPEC-locked-payment](./SPEC-locked-payment.md#quote)): terms that carry a
grant are coherent only as `InfiniteBestEffort` at price 0 with no payment.
Both sides check coherence, so an FA never pays against a grant quote, and a
signed grant quote with any other terms is refused at `CreateSeat`.

A used grant, a revoked grant and a grant of another install are refused with
the same error code, `SeatGrantUnusable`, at `GetQuote` and at `CreateSeat`.
Telling them apart helps only someone who holds a leaked code: it reveals
whether the operator revoked it, another FA redeemed it first, or the MG was
restored. Either way the FA does the same thing: it asks the operator for a new
code. The operator sees each grant's state in its own list. The seat records
that it came from a grant, and its label, in its backup.

A seat from a grant can also be the destination of a guardian transfer in a
code-based federation, quoted and created the same way. A guardian on a seat
that came from a grant moves to the destination its FA names without a
PeerBadge check, because the operator delegated later replacements with the
code ([SPEC-guardian-transfer](./SPEC-guardian-transfer.md#contract)).

An FA previews every code before it creates any seat, and creates seats only
once the set of codes is final, because each seat is bound to its federation
size. It rejects two codes for the same MG key. On `OfferChanged`, it quotes
again with the same grant and retries.

## Modules

A code-based federation includes Fedi's `fedi-social` module, so its members
can set up social backup
([REQ-bring-your-own-guardians](../../../specs/REQ-bring-your-own-guardians.md)).
A federation's modules are fixed at DKG by the one setup code that names the
federation. A grant seat's code names the Manifold set
([ARCH-manifold-guardian-seat-processes](./ARCH-manifold-guardian-seat-processes.md#child-environment))
and `fedi-social`; a seat taken through the public offer names the Manifold set
alone. Every seat of a code-based federation is a grant seat and no seat of a
Fedi-verified one is, so whichever seat the FA asks to name the federation,
only code-based federations commit `fedi-social`. A restored grant seat is
still a grant seat, so a seat restored before its DKG names the same modules.

DKG needs every guardian's fedimintd to know every named module: a guardian
that lacks one generates different module configs and DKG fails. So every
guardian of a code-based federation must run a release that bundles
`fedi-social`, and it does:

- Only a release that redeems grants issues them, and every such release
  bundles `fedi-social`. Every later release must keep bundling it.
- A grant redeems only on the install that issued it, and an earlier release
  refuses to start on that install's database, whose schema it does not know.
  An MG cannot be moved back to a release from before grants while one of its
  codes is outstanding.
- An FA uses a quote only when its terms echo the request it sent, grant
  included. A release from before the grant field drops the grant from the
  terms. The one release that carries the field without redeeming grants
  quotes only its public offer and already bundles `fedi-social`.

A guardian moved to another MG keeps the federation's modules, so the
destination must bundle `fedi-social` too. In a code-based federation it comes
from a grant as well.
