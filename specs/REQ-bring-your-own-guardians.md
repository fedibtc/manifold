# REQ-bring-your-own-guardians: Federations formed from guardians the FA brings

Source: Fedi product decision, the approved first-iteration scope for
bring-your-own guardians, and a later product request for social backup in
code-based federations.

## Status

Partly implemented. `fa-client` forms a federation from SeatGrants
([ARCH-fa-client](../crates/fa-client/specs/ARCH-fa-client.md#formation-from-seatgrants))
and replaces its guardians from SeatGrants
([ARCH-fa-client](../crates/fa-client/specs/ARCH-fa-client.md#replacement-from-a-guardian-code)),
which `fa-cli create-from-codes` and `transfer replace-from-code` drive in
tests. The Fedi app forms from guardian codes and replaces a guardian of a
code-based federation from one, behind its `wallet_service_guardian_codes`
remote flag. An MG in development or staging can be set up without a Holder
authorization and then publishes no advertisement; it takes seats through
SeatGrants, which the operator issues from the MG dashboard. Production offers it while Fedi's published feature policy sets the
`badgeless_mg` flag, without a release
([SPEC-manifold-environment](../crates/manifold-environment/specs/SPEC-manifold-environment.md)). The records
linked below carry their own `## Status` for the parts that do not apply yet.
An MG operator approves a member's social recovery from the operator's
linked Fedi app over the guardian link
([SPEC-guardian-link](../crates/mg/specs/SPEC-guardian-link.md#contract)), with
the MG calling its own guardian's recovery endpoints so the guardian password
never leaves it. That takes the guardian link to be on, and every approving
operator to have linked a Fedi app.

## Requirement

An FA must be able to form and maintain a Manifold federation with guardians
the FA knows personally, without Fedi verification of those guardians. This
is a second formation path beside the Fedi-verified path, which stays
unchanged.

- **Code-based path.** The FA supplies every seat through a guardian code
  that the MG operator generates and shares privately (by QR code or text).
  The protocol object is a SeatGrant
  ([SPEC-seat-grant](../crates/mg/specs/SPEC-seat-grant.md)). There is no
  discovery, no automatic selection, and no mixing of code-supplied and
  selected seats in one federation.
- **Delegation.** Sharing a code delegates to the receiving FA every decision
  an FA makes about that seat: the other guardians, the federation size, later
  replacements (including moving that seat to another MG), and gateway
  attachment. Within that delegation the operator needs no further protection
  from the FA. Leaked codes behave the same way and need no protection beyond
  revocation by the operator.
- **Free.** Code-based setup and replacement carry no seat price and need no
  setup-payment federation.
- **Size.** A code-based federation has 4 through 20 guardians. The Fedi-verified
  path keeps its range. Operators get no new control over permitted sizes.
- **Social backup.** A code-based federation includes Fedi's `fedi-social`
  module, so its members can set up Fedi's social backup
  ([SPEC-seat-grant](../crates/mg/specs/SPEC-seat-grant.md#modules)). A
  Fedi-verified federation does not include it. A federation's modules are
  fixed when it forms, so a federation never gains the module later.
- **Operators without a badge.** An MG can be set up and operated with no badge
  and no Holder authorization. Such an MG is not publicly discoverable. One MG
  may serve code-based seats, Fedi-verified seats, or both, and advertises at
  most one public badge. A badged MG that serves a code-based federation
  reveals its badge to that federation's members. That is accepted.
- **Fees and telemetry.** Fedi's guardian-fee share and the existing telemetry
  apply to code-based federations as well. The fee is explained as supporting
  privacy-preserving diagnostics, access to the Fedi-verified guardian pool
  when used, and protocol improvements, bug fixes and security maintenance.
  Once Fedi publishes its minimum fee (0.01% of payment volume), a code-based
  federation may set any rate down to it, where Fedi is the only recipient. A
  Fedi-verified federation keeps its 0.15% minimum, which protects the income
  of the guardians that Fedi verifies.
  Telemetry from MGs without a badge must not be able to degrade telemetry
  from badged MGs
  ([ARCH-cloud-mg-telemetry](./ARCH-cloud-mg-telemetry.md)).
- **Lightning.** The FA can register a custom gateway that a provider runs
  and funds separately, by entering its URL; a guide stays available as help.
  A Fedi-verified formation keeps its FLIP liquidity step, with "Skip for now",
  and FLIP stays the primary source: the FA can later add a custom gateway
  from the federation's settings, beside FLIP liquidity or without it, and is
  not prompted to. After a code-based formation, the FA is offered only a
  custom gateway, and can defer it and return later. A federation may have
  both: LNv2 clients spread payments over every registered gateway and skip
  one that does not answer, so the two do not conflict, and a FLIP request
  that the app reported as failed but that completes later simply adds its
  gateway. The cost is that a custom gateway that answers but lacks liquidity
  fails the payments routed to it. The gateway is checked to answer and to
  serve the federation before it is registered. In v1 a registered gateway is
  final: there is no switching or removal
  ([SPEC-fa-post-formation-liquidity](../crates/fa-client/specs/SPEC-fa-post-formation-liquidity.md)).
  FLIP itself serves any federation whose operators are distinct trusted badge
  holders, however it was formed
  ([SPEC-flip-federation-trust](../crates/liquidity-manager-daemon/specs/SPEC-flip-federation-trust.md)).

## Outside this requirement

Custom signers or trust thresholds; multiple public badges per MG; a second
MG identity for code-based seats; mixed code-based and selected groups;
federation-specific telemetry controls; new replacement mechanics; manual
federation funding in FLIP.
