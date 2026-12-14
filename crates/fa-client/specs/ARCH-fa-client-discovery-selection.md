# ARCH-fa-client-discovery-selection: MG discovery and selection

`fa-client` turns an open-write Nostr advertisement enumeration into a
statically admitted candidate set, then into a trusted MG seat set. Discovery
does cheap local admission and selection performs only the relay-backed
verification and MG contact needed to fill the requested set. The event schema
is governed by [SPEC-mg-nostr-events](../../nostr/specs/SPEC-mg-nostr-events.md)
and the badge chain by
[SPEC-peer-badge-verifier](../../peer-badge-verifier/specs/SPEC-peer-badge-verifier.md).

## Discovery

`discover_mg_candidates` does not write durable state, take a driver lease, or
change formation status. It makes one `FaNostrClient::fetch_mg_advertisements`
call and splits the result by kind. The client queries kind 37701 and kind
37709 separately, each with its own candidate and byte bounds
([ARCH-nostr-clients](../../nostr-clients/specs/ARCH-nostr-clients.md)).
Discovery fails when the kind-37701 query fails. Every MG publishes kind 37701,
so that query alone decides completeness. A failed kind-37709 query only leaves
every candidate on its legacy advertisement, without uptime, so discovery
continues. The kind-37709 query may use at most half of the run's remaining
budget, so a stalled answer still leaves time to admit the legacy results. A v2
event must be fresh before the
newest-per-author reduction, so an author's newest fresh v2 advertisement wins. For
each event it checks the event role and signature, the payload proof (for v2,
the exact-payload envelope signature and payload parse), the signer equal to the
event author, and the newest event per author and format (with the NIP-01
lowest-id tie break). Per author it uses the fresh v2 advertisement when one
exists and otherwise the legacy one, which has no uptime report, and never
merges fields across formats. It then checks freshness and caller eligibility.
It returns typed rejection reasons as well as candidates, so consumers can
report the observed and eligible counts.

An advertisement is fresh at `now` only when `expires_at > now`,
`issued_at <= now`, and `now - issued_at <= 2h`
(`MG_ADVERTISEMENT_MAX_AGE`). The maximum age bounds replay of a
publisher-chosen expiry; it does not establish that advertisement contents are
currently true. Selection checks live availability and quoting checks it again
before a durable effect. The age limit and the MG publication cadence are
coupled and must be revised together.

A fresh, authenticated advertisement is eligible only when it:

- advertises the requested federation size and a typed scalar `fedimintd`
  version inside the FA's allowed range whose SemVer build metadata is exactly
  `fedi`;
- contains an `InfiniteBestEffort` plan, whose numeric millisatoshi price is the
  advertised estimate; unknown plan families do not prevent use of a supported
  plan;
- contains at least one Holder authorization, since selection reads the claimed
  issuer from the first one; and
- has a parseable x-only `service_pubkey` and at least one parseable
  `iroh://<endpoint-id>` endpoint. These failures are respectively
  `MalformedServicePubkey` and `NoDialableEndpoint`.

Discovery caps the enumeration at 2,048 retained candidates
(`MG_ADVERTISEMENTS_CANDIDATE_LIMIT`), 16 MiB retained bytes
(`MG_ADVERTISEMENTS_RETAINED_MAX_BYTES`), and the shared 64 KiB per-event
cap (`ROLE_FETCHED_EVENT_MAX_BYTES`). Reaching either retained-prefix bound
returns that prefix rather than letting an open-write publisher turn volume into
a discovery failure. Consequently, discovery is not complete: a later honest
advertisement can be omitted. [CLAIM-fa-client-bounded-discovery-complete](./CLAIM-fa-client-bounded-discovery-complete.md)
records that falsification.

The 16 MiB bound is deliberately lower than the candidate ceiling multiplied by
the per-event cap. The measured worst-case legitimate advertisement event is
7,299 bytes, so 2,048 such events fit within it. A relay response that ends,
closes, or times out before EOSE without reaching a local bound is instead a
typed incomplete query error.

Candidates are shuffled on every discovery run. Advertisements have no capacity
signal, and a stable ordering would concentrate consumers on the same MG.
Consumers that add their own ranking retain this order as their tie-break.

Discovery constructs a `Locator` from the self-attested commitment-signing
`service_pubkey` and the first usable Iroh endpoint. The Nostr identity and
commitment key use distinct derivations. Path, query, and fragment components
after an endpoint id are ignored; malformed endpoint entries are skipped.
Discovery locators are endpoint-id-only, so network-isolated tests need a
discovery fixture.

## Selection

`preview_mg_selection` groups eligible candidates by the DKG compatibility
identity Fedimint itself uses: major/minor plus exact vendor, ignoring patch and
prerelease differences. FA admits only the `fedi` vendor. It runs selection
independently for every compatible minor line that can fill the federation,
chooses the lowest advertised total, and prefers the newer line when totals
tie. Each cohort draws independently.

Within a cohort the walk fills seats by random draws under a price budget and
a per-issuer cap, so federations formed close together receive different
guardians instead of the same cheapest ones. For `k` seats to fill in a
federation of `n` (`n` for a new federation, the replaced rows for a
replacement, one for a transfer destination):

- A candidate whose claimed issuer is not one of the verifier's trusted issuer
  roots can never verify, so it is rejected as `UntrustedClaimedIssuer`
  before the walk, without verifier work, and counts toward neither the cap
  nor the budget.

- One untrusted claimed issuer may hold at most `max(1, (n - 1) / 3)` seats,
  the number of faulty guardians the federation tolerates, counting the seats
  a replacement or transfer keeps. The cap rises by one only while the filled
  seats and the candidates not yet drawn have too few claimed issuers to fill
  `k` seats under it. Price never loosens it.
- The seats may cost at most 1.5 times the round-robin set: the `k` seats the
  former walk would pick from the filled seats and the candidates not yet
  drawn, bucketed by claimed issuer in issuer-key order, each bucket cheapest
  first, one seat per bucket per pass. Before this set sets the budget, the
  walk verifies the badges of its unverified members; one that fails is
  rejected and leaves the pool, and the set is recomputed. Verified facts are
  kept, so a member drawn later is not verified again; its duplicate and probe
  checks still run when it is drawn. The budget only rises. If the filled
  seats plus their cheapest completion under the cap would exceed it, the
  next draw uses that sum instead, so price never stops the walk while the
  pool can fill the seats under the cap. That completion may hold candidates
  not yet verified, so it does not raise the budget for later draws: a dear
  candidate that fails its badge leaves no trace in the budget.
- A drawn candidate fits only through the cheapest completion of the other
  seats, so before seating it the walk also verifies that completion's
  members, rejecting failures and those whose service key or holder a filled
  seat already holds. A verified member leaves the pool unchanged, so the walk
  keeps its draw; it draws again only after a rejection. An advertisement
  that never verifies therefore cannot make a dearer candidate fit, and
  verifying a completion does not favour candidates whose completion was
  verified earlier.
- When a seat is filled, every verified candidate whose service key or badge
  holder that seat now holds is rejected at once, so it can neither set the
  budget nor complete a set it can never join.

Another advertisement only adds room under the cap, so it cannot loosen it.
The round-robin set is not monotone: an extra advertisement in a bucket that
would otherwise run out takes that bucket's next turn, however dear. Verifying
the set's and the completions' members first means only advertisements with
valid, bound badges can set the budget or make a candidate fit, at the cost of
verifying candidates that are never seated, within the same deadline. With
only badge failures among the rejections, the seats cost at most 1.5 times
the round-robin set of the badge-valid candidates. Candidates with valid
badges that later fail the probe, or share a holder or service key with each
other, can still leave a seated candidate without a cheap completion; the
budget then rises as above rather than fail, so the total can exceed 1.5
times. Nor does the walk search over such overlaps: when MGs share a holder
with one MG and a service key with another, seating one can block two that
another order would both seat, so the walk can fill fewer seats than an
exhaustive search of the pool.

Each draw is uniform among the candidates under the cap whose seat, with the
filled seats and the cheapest completion of the rest from the remaining pool
under the cap, fits the budget. The cheapest completion under a per-issuer cap
is a partition matroid, so taking the cheapest candidates while respecting the
cap is exact. When the pool is smaller than the seats left, every candidate
fits, so the shortfall still reports how many seats verified. A replacement or
transfer reads each kept seat's claimed issuer from that MG's own advertisement
in the same discovery run; a kept MG without a current eligible advertisement
counts toward no issuer. A transfer counts every current seat, since the
guardian that moves is chosen after its destination.
The preview rejection summary combines static non-admissions from the complete
enumeration with badge, key, and live failures encountered while producing the
chosen cohort. Failures from incomplete or more expensive cohorts are omitted;
they neither explain nor affect the displayed selection.

Every selected seat must have a PeerBadge that verifies through a configured
trusted issuer root, meets the environment minimum trust level, binds its Holder
subject to the authenticated advertisement author, and has a verified issuer
equal to the untrusted claimed issuer the cap counts. The first verified author drawn owns
each commitment-signing `service_pubkey`; another author with that key is
rejected as `DuplicateServicePubkey`. Seats of a code-based federation are not
selected: they come from operator-issued SeatGrants
([SPEC-seat-grant](../../mg/specs/SPEC-seat-grant.md)), previewed and redeemed
without discovery or badge verification
([ARCH-fa-client](./ARCH-fa-client.md#formation-from-seatgrants)). There is no
FA-owned or other pinned exception.

Each verified badge holder may occupy only one seat, regardless of issuer or
MG service key. Later candidates sharing that holder are rejected as
`DuplicateBadgeHolder` before live probing. Only a seated candidate reserves
its holder. Approvals and saved seats retain the holder, and replacement walks
exclude holders belonging to retained seats. The replacement write also checks
holder uniqueness in its database transaction. Older saved seats without holder
identities remain usable but cannot provide this guarantee; FA does not fetch
their missing identities.

Badge verification is deferred from discovery to the walk. For each drawn
candidate it examines at most four
(`MG_ADVERTISEMENT_MAX_HOLDER_AUTHORIZATIONS`) envelopes and seats the first
one that passes all bindings. A failure or duplicate leaves the pool and the
walk draws again. This bounds normal work by the round-robin set and the drawn
candidates rather than the whole untrusted pool, but adversarial cheap
candidates claiming trusted issuers sit in the round-robin set, so the walk
verifies them first, and they can consume the complete deadline before an
honest candidate is verified. The resulting timeout, rather than a late pool
shortfall, is the property in
[CLAIM-fa-client-selection-deadline](./CLAIM-fa-client-selection-deadline.md).

After badge and key checks, a connector-equipped walk calls `GetAvailability`
and applies the same size, allowed range, selected major/minor/vendor identity,
accepting-seats, and plan-family predicate as quoting. Incompatible responses get typed `Live*` rejections; connection,
RPC, and per-candidate-budget failures get `ProbeFailed`. The probe is
price-blind: a live price change is resolved only by the signed quote. A
guardian transfer preview first drops, before any dial, each candidate whose
v2 advertisement reports an API version below
`GUARDIAN_TRANSFER_V2_API_VERSION` (`NoAdvertisedGuardianTransfer`); one that
reports none is unknown and left to the probe. It then
also calls `GetVersion` and rejects an MG
below `GUARDIAN_TRANSFER_V2_API_VERSION` as `LiveNoGuardianTransfer`. The
transport-less `MgSelectionQuery` intentionally uses advertised claims alone;
the full `FaClient` and replacement preview always probe.

One absolute deadline covers enumeration, admission, badge verification, and
live probes. Expiry wins simultaneous readiness, drops in-flight async work, and
returns `SelectionPreviewTimeout`; it cannot preempt synchronous verifier work
between yield points or executor starvation. Pool exhaustion before expiry is
the typed `InsufficientMgSeats` partial failure.

## Approval and replacement

The preview is read-only: it returns selected seats, their locators, advertised
prices, verified provenance, estimate, and seen/eligible/selected summary. Its
result is valid for five minutes and can become a non-serializable
`MgSelectionApproval` that seals the complete request, selected DKG identity,
verifier/environment provenance, locators, estimate, and user cap. Leaving the screen, restarting, or
re-entering obtains a new preview.

`pay_and_create` requests exact quotes only after the consumer supplies that
approval and an authenticated Ready payer. Bootstrap consumes the same approval,
allows a zero limit only for an all-zero estimate, and refuses a priced live
offer before requesting its quote. Pre-output expiry, unavailable selected seats,
quote drift or over-cap, and the wallet's proven pre-journal insufficient balance
return the selected formation to `Idle` with typed reauthorization. Binding,
storage, and ambiguous post-journal errors remain exact recovery.
The approval seals the FA range and selected major/minor/vendor DKG identity,
not one exact build. Quote-time availability must name a typed version inside
both; patch and prerelease changes are accepted, while a minor or vendor change
requires fresh selection before payment.

A terminal payment rejection or settled signed refund makes only that row a
replacement requirement. `preview_mg_replacements` excludes current MG
identities, treats retained siblings' service keys as occupied, verifies the
fresh subset under the current profile, and seals the row binding and renewed
cap. Applying it preserves the old terminal quote and locator until the new
effect is authorized. It releases an unstarted exact reservation before clearing
its durable id. Siblings that are accepted, paid, prepared, or ambiguous are
never reselected or repaid. A post-output replacement that exceeds its renewed
cap exposes exact `AuthorizePayments`; a pre-output cap failure instead returns
to `Idle`.
Replacement discovery keeps the original FA range but admits only the persisted
DKG identity. Recovery accepts stored or refreshed quotes only when their exact
build remains inside that range and major/minor/vendor identity.

## Alternatives

Filling seats cheapest first, round-robin across claimed-issuer buckets, made
the seat set a function of the price list: the discovery shuffle broke only
exact ties, so federations formed close together received nearly the same
guardians and shared their outages. Sampling uniformly over every valid seat
set would need enumerating them; the sequential draw needs no enumeration.
