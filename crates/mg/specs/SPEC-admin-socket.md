# SPEC-admin-socket: Local operator administration

## Status

Payment-federation acceptance is the authenticated common setup-payment set; the
admin surface only observes it. Removed payment scopes stay durable and lazily
reopen on the first wallet query or payout after restart. Production refuses
the `holder_authorization` skip unless Fedi's published feature policy sets
the `badgeless_mg` flag, except for an MG restored with seats from guardian
codes.

## Record justification

No single artifact can own the operator contract because the CLI wire shape, daemon socket lifecycle and dispatch, wallet effects, and persisted fleet settings must change coherently across separate modules and binaries.

The running daemon exposes its operator control plane as newline-delimited JSON
on `admin.sock` in the fleet data root. Each connection serves exactly one
request: one non-empty input line as a serialized `AdminRequest`, one output
line as a serialized `Result<JSON value, AdminError>`, then the daemon is done
with the connection. Malformed requests and operation failures are returned on
the error side. One request per connection matches the CLI, which opens one
connection per verb.

`AdminError` is `{ kind, message }`. The message is the operator's sentence and
is the only thing the CLI prints. It is prose, and it may be reworded. `kind` is
a closed set of discriminants (`AdminErrorKind`) and is what a program branches
on: the browser setup wizard has to pick a recovery action from a failed
restore, and matching prose to do that made rewording an error a breaking
change. A refusal with no distinct operator action reports `other`, so a new
discriminant means a new action rather than a new sentence. The set is mirrored
in `operator-ui/packages/types/src/fleet.ts` and gated by the committed
`mg_admin_error_kinds` fixture, which is generated from an exhaustive walk
over the enum.

This is a machine-local ownership boundary, not a remotely authenticated
protocol. The optional browser surface reuses the same in-process operation
dispatcher but has its own authentication boundary
([SPEC-operator-http](./SPEC-operator-http.md)). The Unix socket is created with mode `0600` under the data root, which
also contains the root identity database. Anyone able to access that data already
controls the fleet identity, so an additional application credential would not
create a meaningful stronger boundary. One data root belongs to at most one
running daemon: a second instance fails fast at startup instead of waiting or
sharing, so exactly one fleet instance owns and replaces the socket. This is the reduced
operator surface.

## Onboarding is the first thing this socket serves

A daemon whose durable onboarding stage is not `complete` has no open fleet and
serves only the operations belonging to its current stage. The stages are
`identity`, `holder_authorization`, `initial_offer`, and `complete`; each
successful transition and the facts it establishes commit in one SQLite writer
transaction. This makes setup resumable after process or browser restart.

At `identity` it answers two choosing verbs:

- `OnboardAsNew` generates the root mnemonic and starts a Manifold Guardian that
  has never existed before.
- `OnboardFromBackup` adopts a supplied mnemonic and rebuilds that Fleet
  Manager's seats from its encrypted backup documents
  ([SPEC-nostr-backup-restore](./SPEC-nostr-backup-restore.md)).

At `holder_authorization`, `RefreshHolderAuthorizations` performs and awaits one
bounded Nostr fetch. The stage advances once at least one structurally
verified, subject-bound complete event is durably retained, or when the
operator explicitly skips it with `SkipHolderAuthorization` to run without a
badge ([REQ-bring-your-own-guardians](../../../specs/REQ-bring-your-own-guardians.md)).
The skip records nothing beyond the stage: an MG is badgeless exactly while it
retains no authorization. It is allowed where the network offers
bring-your-own guardians: the published `badgeless_mg` feature-policy flag,
or without one the Manifold environment's default
(`ManifoldEnvironment::badgeless_mg`). It is also allowed, whatever the flag,
where a restored seat record carries a `seat_grant`: a recovered MG keeps
serving the seats its guardian codes created, from the backup it already
has. That exception issues nothing new. It is refused otherwise.
Before a fleet exists the daemon reads
that policy once per start from the profile relays, over the policy it
retained, and retains nothing; a policy it cannot read leaves the default.
`Onboarding` reports the flag as `badgeless_mg` and, at this stage only, the
skip decision as `holder_authorization_skippable`, so consumers offer the
skip exactly where it can succeed. A running fleet reports the flag from its
live policy. The dashboard offers new guardian codes only where it is on,
for a badged MG and an MG without a badge alike; with it off, the Guardian
codes page and its nav item stay while unused codes remain, to view and
revoke them. That gating is the dashboard's: the grant verbs never consult
the flag.
An MG without a badge publishes no advertisement and takes seats only through
SeatGrants ([SPEC-seat-grant](./SPEC-seat-grant.md)); a later enrolled
authorization makes it discoverable. An empty or failed fetch without a skip
leaves it at this stage. Issuer trust, credential proof,
revocation, and relying-party policy remain consumer responsibilities.

At `initial_offer`, `ConfigureInitialOffer` atomically records the first price,
maximum seat count and the operator's monthly data answer, rotates the offer
epoch, and advances to `complete`. The answer is required, with the values
`SetDataBudget` takes.
The publisher gate applied to later price changes also applies here. Every
unrelated verb is refused with `not_onboarded`, because the browser setup wizard
branches on that discriminant rather than error prose.

When configured, the browser listener serves the same phase and implementation
([SPEC-operator-http](./SPEC-operator-http.md)). Whichever transport commits a
transition, the other observes the new durable stage.

`OnboardAsNew` carries `if_needed`, which says whether an identity choice that
was already made is an acceptable answer. An orchestrator may set it true when
restarting an unknown data root; this does not skip the later stages.
`OnboardFromBackup` has no such flag: restoring into a host with an identity is
never what was meant.

Nothing mints a mnemonic implicitly. A daemon that generated one for itself on
first start would leave an operator who meant to recover holding a phrase
nobody asked for. The identity row records that first decision, but does not by
itself mean setup is complete. The daemon opens its wallet, workers, restored
guardian children, and RPC only after the durable stage is `complete`.

Onboarding is a phase of a start, not a separate program: the same process
continues into the fleet, with no restart and nothing to re-read. It holds the
same single-instance data-root lock a running fleet does, binds the socket once,
and answers on the same one-request-per-connection protocol throughout. Each
connection samples the shared operator phase; after `ConfigureInitialOffer`
commits, status reports `runtime: starting`, and the phase switches in place to
the full dispatcher (`runtime: ready`) only after the fleet has actually
opened. Every start passes through this same sequence: a daemon that onboarded
in an earlier life binds its operator surfaces first, observes the durable
`complete` stage, and reports `runtime: starting` until its fleet reopens —
the operator can ask how startup is going on the same socket that will serve
the fleet.

## Operations

- `ShowPlans` returns the current complete plan list.
- `ShowCapacity` returns the durable maximum and currently available slots.
- `ShowSeatReadiness` returns `{ ready_for_new_seats, report }`: the durable
  verdict that gates admission, and the latest run since the daemon started
  with a fixed outcome code per check, or a null report before one completes ([SPEC-advertisement](SPEC-advertisement.md#readiness-gate)).
  The report's `uptime_comparison` carries the three uptime scores and the
  minimums they were held to, in tenths of a percent (the precision the gate
  compares at, keyed `1d`/`7d`/`30d`), or null when the run could not read the
  recorded scores. It also carries, per window, the
  seconds of unbroken up slots until the gate passes that window (zero when it
  passes), computed by the daemon from the same moving averages so the UI
  holds no copy of the formula. `uptime_history_wait_secs` is the time a
  required uptime history still has to run, zero when none is required or it
  is long enough.
- `ShowGoingSeatPrice` returns `{ going_seat_price }`: what other guardians
  ask for a seat, as `{ price_msats, guardians, checked_at }`, or null. The
  price is the lower median of the `InfiniteBestEffort` prices in the
  advertisements an FA could select beside this host (the smallest
  Fedi-verified federation size, this release's Fedimint minor line), each with
  a badge that verifies, counting a badge holder once at their lowest price
  and never this MG ([ARCH-fa-client-discovery-selection](../../fa-client/specs/ARCH-fa-client-discovery-selection.md#advertised-prices)).
  Sale prices are not public, so advertised prices are the evidence. It is null
  below three guardians, before a read completes, and once the read behind it
  is more than two hours old, the longest an advertisement stays fresh. Only an
  MG without a Holder authorization reads it, hourly and in memory, over its
  own relay connections so the burst of advertisements cannot crowd the
  support inbox: the dashboard shows it only there, and a badged fleet would
  otherwise verify every other guardian's badge every hour. A badged MG
  answers null from the moment its authorization is observed.
- `SetCapacity` replaces the durable maximum. It is refused below the number
  of active (not decommissioned) seats. `null` is automatic: the runtime
  limits of [REQ-seat-capacity-default](REQ-seat-capacity-default.md) decide.
  `ShowCapacity` also returns the runtime limits, the CPU benchmark
  measurement (`cpu_benchmark`: `cpu_count`, `iterations_per_sec`,
  `single_core_iterations_per_sec`, or `null` before one), the monthly data
  budget (`"not_set"`, `"unlimited"`, or the GB as a decimal string such as
  `"500"`), the data per seat (the publication's or its default), and the
  data limit they make (`null` without a GB budget). `cpu_max_seats` is
  `null` while the policy sets no per-seat CPU budget, and `disk_max_seats`
  while the MG has not measured its data filesystem. `unlock_max_seats` is
  the seats the MG has unlocked so far. A real change rotates the offer epoch,
  invalidating outstanding quotes; a no-op does not.
- `SetDataBudget` replaces the operator's monthly data answer: `"unlimited"`
  for an internet plan without a monthly data cap, or the GB this guardian
  may use a month as a decimal string. `"not_set"` is refused: it is the
  state of an MG whose operator has not answered. A budget only limits new
  sales, so unlike `SetCapacity` it may fall below what the active seats
  need. It rotates the offer epoch only when it changes how many seats the
  answer covers: `"not_set"` to `"unlimited"`, or 130 to 140 GB at 65 GB a
  seat, keeps open quotes valid.
- `SetPrice` atomically replaces the offer with a price in millisatoshis, or
  with no price — the offer of a fleet that sells nothing, and the state a
  fresh or restored MG starts in. It returns the plan list the new offer
  advertises, the same view `ShowPlans` serves. A nonzero price is refused in
  an environment whose profile carries no setup-payment publisher: such an
  MG could never be paid.

  An offer is a price the whole way: the operator states one, the database
  stores one, and beyond the publisher gate nothing rejects it on the way
  in. The stored price is the payable price: the stated price rounded up to
  a multiple of 128 msat, the smallest economical mint-v2 denomination
  (`locked_payments::denominations::payable_price_msats`), because a mint-v2
  payer can fund nothing finer. `SetPrice` and `ConfigureInitialOffer` store
  it, and their replies echo the rounded value; migration 0011 rounded prices
  stored before this rule. Only the advertisement states the offer as a plan
  list, because the plan vocabulary may grow — `InfiniteBestEffort` at the
  stored price, or no plan at all.
- `ListPaymentFederations` is read-only: acceptance is the authenticated
  common setup-payment set
  ([SPEC-setup-payment-federations](../../../specs/SPEC-setup-payment-federations.md)),
  not an operator choice. It returns every accepted member plus wallet-only
  durable leftovers of removed members, each with an `accepted` flag, its
  current receivable flag, and a `wallet` projection. Querying a retained scope
  lazily reopens its wallet from the durable prefix rather than hiding it.
  While another task is opening that wallet, which can be a recovery scan
  with no time bound, the query reports the wallet unreadable instead of
  waiting; so do the guardian-fee reads behind `GuardianFees`. When the
  stored client is a recovery the MG has not marked ready, that unreadable
  `wallet` carries `recovering: true`, so the dashboard can say the balance
  returns when the recovery finishes; otherwise `recovering` is `false`.

  The wallet projection keeps monetary meanings separate:
  `available_ecash_msat` is only notes currently available to a new
  transaction; `economically_sweepable_recipient_msat` is a point-in-time
  fee-aware maximum for one currently usable gateway, floored to whole
  satoshis because a sweep sends a whole-satoshi amount;
  `encumbered_outgoing_msat` is payout contract or refund value known not
  currently available as ecash (null when cached state cannot establish that
  amount); and `outgoing` contains the native operation id, rail,
  recipient and contract amounts, cached terminal classification, and whether
  state machines remain active. None of these values is added to another.
  Query failure yields a null affected value and a closed `query_errors`
  entry, never zero. The wallet observations are repeated around the
  affordability query; any balance, operation-log, outcome, or active-set
  change makes the whole projection unknown rather than combining snapshots.
  A nonzero residue becomes known uneconomical only when typed gateway bounds
  prove that it cannot fund even the minimum contract. The pinned fee-quote API
  does not distinguish every other unaffordable denomination/fee shape from an
  internal query failure, so those cases remain unknown rather than being
  guessed to zero.

  `drain_state` is `drained` only when every required query succeeded, no
  operation is active or has an unresolved outcome, and the known
  fee-aware recipient amount is zero. It is otherwise `sweepable`,
  `pending_wallet_work`, or `unknown`. A cached Lightning success does not
  override active mint change/refund state machines. An ecash payout of the
  wallet that is `issued` and not marked redeemed, or `reclaiming`, makes a
  wallet that would read `drained` or `sweepable` read `pending_wallet_work`:
  its token exists only in this wallet's database.
- `PayoutDestination` returns the one LNURL-pay or Lightning Address used for
  all payment and guardian-fee sweeps, or null when none is configured.
  `SetPayoutDestination` replaces or clears it.
- `SweepPaymentFees` requires a caller-generated `request_id`, and a Lightning
  sweep also a configured payout destination. A Lightning sweep uses the
  Fedimint client's native, persisted Lightning
  operation to send as much of that federation's balance as can economically
  fund the recipient amount, gateway fee, federation Lightning output fee,
  and mint input fees. It accepts no amount: uneconomical notes, sub-satoshi
  residue, and rounding residue remain rather than making a best-effort
  sweep fail. The amount sent is floored to whole satoshis, because an
  LNURL service backed by a whole-satoshi ledger refuses anything else and
  a sub-satoshi remainder is not enforceable on chain. Gateway
  selection is automatic: Lightning v2's own selection supplies its vetted
  route; when v2 is unavailable the v1 path prefers the federation metadata's
  eligible `vetted_gateways` and falls back to another eligible
  gateway only when none of those are usable. Legacy candidates must have
  sufficient announcement lifetime, satisfy the existing Lightning send
  fee-schedule limits, and support native fee arithmetic at the current balance.
  Payouts and drain estimates use the same selection rules. When no eligible route
  exists, selection returns an unavailable result, not a drained wallet.
  The response is a durable job carrying the request, its immutable
  payment-federation scope, `method: "lightning"` with the destination
  snapshot, and the committed native operation id and recipient amount, not
  bearer ecash.

  Before native start, MG inserts the job keyed by `request_id`. Reusing that
  id with another scope fails. Reusing it in the same scope returns the same job
  and never creates another native operation; it retains the original destination
  snapshot even when the global destination setting has since changed. The
  ledger names each job's native operation before starting it, so recovery
  looks up one operation by id and never scans the wallet. An ecash job's
  operation id derives from its `request_id`, and the pinned client refuses a
  spend under an id that already exists in the transaction that takes the
  notes. A Lightning job first records an attempt: the rail and the LNURL
  invoice sized to the spendable balance, whose operation id the rail derives
  from the invoice. Then it pays that invoice. An invoice that already names an
  operation in the wallet is refused before it is recorded. A retry that finds
  no operation for the recorded attempt has paid nothing, so it replaces the
  attempt with a new one. Start returns the native operation id and recipient
  amount only after the pinned Fedimint client has committed the operation log
  entry, transaction submission and state machines in its local database.
  Within each wallet scope, the lookup and possible start share one
  process-lifetime fence. Status and await accept that exact id,
  verify from durable metadata that it is an MG payout in the selected wallet
  scope, and never request an invoice or submit another payment. Their common
  projection keeps the Lightning rail state (`pending`, `succeeded`,
  `failed_or_refunded`, or `unknown`) separate from whether any state machine
  for that operation remains active. In particular, rail success does not imply
  that mint change has finished, and rail failure/refund does not imply that
  mint input or refund work has finished. Await waits only for the rail's
  terminal outcome and then reports both facts. Await does not require the
  best-effort terminal-outcome cache write to succeed: directly observed success
  determines success, active state machines are reread independently, and cached
  v1 state remains only an input to the refund distinction hidden by v1's
  aggregate failure result.

  Process death after the native commit but before the SQLite job link leaves a
  pending job whose named operation exists. Repeating the sweep or reading
  `PayoutStatus` looks that operation up and links it to the job before doing
  anything else. `PayoutStatus` never starts work; it reports a pending job when
  no native commit exists. `AwaitPayout` also links, then requires and
  awaits the exact committed operation. Fedimint caches a payment's outcome
  only when something drains its updates, so `PayoutStatus` and `ListPayouts`
  drain them, for at most 10 seconds, for a Lightning payout whose state
  machines have stopped with no cached outcome; a payout nobody awaited
  otherwise reads `unknown` forever. A cached outcome that reads `unknown` (an
  unexpected error) is final and is not replayed. Both verbs use `request_id`, so a lost
  response is recovered without another invoice or outgoing payment. A job left
  started but unlinked by a release before ledger-named operation ids is
  treated as never started: if its payment did happen, a retry under that
  request id pays what is left again, and the first payment is not in the
  ledger. This is an approved exception to GATE-production-compatibility
  (maintainer approval on 2026-11-30, recorded in fedibtc/manifold#398).
- `ListSeats` returns durable summary facts for every accepted seat, including
  decommissioned records, sorted by creation time. Expired or otherwise
  refused quotes never create seats. Each summary carries a sanitized
  `completion_callback` projection with one exact key set:
  `{state:not_configured}`;
  `{state:pending, attempts, next_attempt_at_ms, last_reason}`;
  `{state:operator_blocked, attempts, reason}`;
  `{state:delivered, attempts, at_ms}`; or
  `{state:terminal, attempts, at_ms, reason}`.
  Reasons come only from the closed sanitized reason vocabulary.
  The callback URL, hook bearer, and idempotency key never appear in `ListSeats`
  or `SeatStatus`. A seat created from a SeatGrant carries
  `seat_grant: {grant_nonce, label}`; every other seat carries `null`.
- `SeatStatus` validates the textual seat id and returns its summary plus a live
  report. The report distinguishes active and decommissioned seats; active
  seats include health and their created, DKG-in-progress, running, or data-loss
  phase, with the formed invite where applicable. It also carries
  `guardian_fee`: the seat's remittance account, and — once it has a federation
  — whether that federation still pays this MG, at what rate and share.
  The seat reads consensus metadata through its own `fedimintd`, without
  joining a wallet client. Reading it is best-effort and reports `policy_error`
  rather than failing the status, because a seat before DKG and a seat whose
  metadata is unreadable are both distinct from a seat that has been cut out.
  The daemon never acts on this; it is the input to the operator's own decision
  to keep hosting or to decommission
  ([REQ-guardian-fee-remittance](../../../specs/REQ-guardian-fee-remittance.md)).
- `DecommissionSeat` validates and finds the seat, durably marks decommissioning
  as terminal, stops its child, and frees capacity while retaining its lifetime
  port allocation. Repeating the operation succeeds and reports
  `already_decommissioned: true`.
- `ListSeatGrants`, `CreateSeatGrant` and `RevokeSeatGrant` serve the
  operator's guardian codes ([SPEC-seat-grant](./SPEC-seat-grant.md)). Each
  answers in one grant shape, `{grant_nonce, label, issued_at, status}`, with
  `status` one of `{state:unused, uri}`, `{state:used, seat_id}` or
  `{state:revoked}`: only an unused grant has a code to share. `issued_at` is
  the signed issue time in Unix seconds. `ListSeatGrants` returns
  `{grants: [...]}` in issue order. `CreateSeatGrant` takes an optional label,
  refused when empty or over 32 characters, and returns the new grant.
  `RevokeSeatGrant` takes the hex `grant_nonce` and returns the grant as
  revoked; repeating it succeeds, while an unknown or used grant is refused. Grants are available
  in every environment: a badged MG may give seats away too.
- `ReenrollTelemetry` durably advances the one MG-wide telemetry capability
  generation and immediately schedules verified registration of the replacement.
  It returns no bearer. The previous capability stops authorizing discovery,
  metrics, and journals before the command returns.
- `GuardianFees` validates the seat id, resolves the federation it guards from
  its running invite code, and returns that seat's remittance account, its
  stability-pool balances (staged, locked, idle, and their sum as
  `collectable_msat`), and the most recent remittances with each payer's
  breakdown opened. A remittance whose sealed breakdown does not decrypt is
  still reported, with `breakdown_error` in place of `breakdown`: the amount is
  real money regardless of whether its paperwork is readable. The remittance
  account is derived from the mnemonic and the seat id, so it is answerable for
  a seat with no federation yet; the balances and remittances are not, and the
  verb fails until the seat has one.
  It also projects the federation's current guardian-fee metadata as `policy`:
  `configured`, `send_ppm`, the raw `recipients` value, and this MG's own
  entry in it as `our_weight` out of `total_weight`. `fedi_min_fee_ppm` is
  Fedi's recorded minimum, or `null` if there is none: payers take it before splitting the rest
  by weight, so at a rate at or below it this MG earns nothing.
  `share_matches_policy` summarizes policy integrity: an unset policy is
  acceptable because guardian fees are optional, but a configured policy must
  have the complete canonical split implied by the live directory and include
  this MG at exactly the compiled guardian weight. Malformed fee metadata is
  reported as `policy.policy_error` without failing the verb; an omission or
  wrong weight reports `false`.
  The share is read through the seat's `fedimintd` from the meta module's
  consensus value only; config metadata is never consulted. A recipient list
  the payer refuses (an unknown version, a zero or overflowing weight, or more
  recipients than it honours) yields no share here either, rather than promising
  money that will never be sent. Because that metadata is mutable,
  `share_matches_policy: false` is how an operator sees an attempted omission or
  change to this guardian's fixed weight, distinct from an optional unset policy.
  From the same metadata read it reports `federation_name`, so the operator
  dashboard can name the federation a fee came from rather than show an id. The
  consensus value wins; only when it is absent does the name fall back to the
  one written into the client config at DKG, as members' clients do. It is
  `null` when neither gives a non-blank string, or when the metadata could not
  be read, in which case `policy.policy_error` says why.
- `CollectGuardianFees` moves what was remitted into that seat's account out of
  the pool: idle balance is claimed directly and staged plus locked deposits go
  through an unlock, because neither module operation subsumes the other. It
  reports a complete outcome only after every required operation reaches terminal
  success and the resulting balance read succeeds. The complete JSON shape remains
  `claimed_msat` (now ordinary ecash) plus `awaiting_cycle_msat` (still locked,
  collectable after the next cycle turnover).
  Once any collection operation has a durable operation ID, a later failure is a
  successful structured incomplete response rather than an Admin error, even when
  no amount has reached terminal success. In that response `claimed_msat` counts
  only the exact amount confirmed by terminal success, `awaiting_cycle_msat` is
  the optional result of a post-failure balance read, and `incomplete` gives the
  failed phase, whether that phase itself produced a durable operation ID, and an
  operator-safe error. A failure remains an Admin error only when no durable
  operation exists and no earlier progress was confirmed.
- `SweepGuardianFees` requires a caller-generated `request_id` and takes the
  same `method`. A Lightning sweep sends as much
  already-collected ecash as is economically
  sweepable to the same global payout destination, using the same automatic
  gateway selection as `SweepPaymentFees`. Collection remains a separate explicit
  operation: a sweep never unlocks or claims stability-pool funds. Like the
  payment-wallet sweep, its durable record is the native Fedimint Lightning
  operation and the response carries the same durable job shape as
  `SweepPaymentFees`, with a guardian scope containing both federation and seat.
  `GuardianFees.wallet` exposes the same drain projection for that seat's
  separate guardian-client scope; stability-pool staged, locked, and idle
  balances remain separate fields and are not ordinary ecash.
- Both sweeps take an optional `method`: `lightning`, the default and what a
  request without the field means, or `ecash`. A daemon from before ecash
  payouts ignores the field and pays over Lightning, so the CLI sends
  `ListPayouts` before an ecash sweep and refuses the sweep when the daemon
  answers `unparsable_request`. An ecash sweep needs no payout
  destination and spends every note the scope's wallet holds into one bearer
  ecash token with the federation invite, through the pinned client's own
  out-of-band spend (mint v1 or mint v2, whichever is the wallet's primary
  module). It shares the Lightning sweep's `payout_jobs` ledger, request-id
  identity, wallet-scope fence, and crash recovery: a `request_id` stays
  bound to its first scope and its first method, and reusing it with the
  other method fails rather than starting a second payout. Its response is
  the job, as for a Lightning sweep, carrying `method: "ecash"` and no
  destination; the token is read with `PayoutStatus`. While the feature
  policy's `ecash_payouts_disabled` switch is on
  ([SPEC-setup-payment-federations](../../../specs/SPEC-setup-payment-federations.md)),
  both sweeps refuse `method: "ecash"` before touching the ledger or a
  wallet, with the message `ecash payouts are turned off for now; withdraw
  over Lightning instead`; a retry of a request id that already issued a
  token is refused too, and the token stays readable through `PayoutStatus`.
  The switch gates nothing else: Lightning sweeps, `PayoutStatus`,
  `AwaitPayout`, `ListPayouts`, `ConfirmEcashPayout` and `CancelEcashPayout`
  work as before, so an issued token can always be reclaimed. The token is never in
  SQLite: the metadata of the spend operation the job names, in the protected
  Fedimint database, holds it, and every ecash answer rereads it from there.
  The answers to `PayoutStatus` and `AwaitPayout` for an ecash job are
  `{job, ecash}`: `ecash` is null before the
  spend commits, then the wallet's state of the notes: `issued` with the
  token, `reclaiming`, `reclaimed`, or `already_spent` with the token. A
  refused reclaim almost always means the token was redeemed, but the token
  stays readable in case the refusal had another cause, such as a partly
  redeemed token, and left notes only the token reaches. The admin socket is
  the only place the token leaves the wallet.
  `ListPayouts` takes no arguments and answers `{ecash_payouts, payouts}`.
  `ecash_payouts` is `enabled` or `disabled`: whether a new ecash sweep would
  start now, so the dashboard offers it only when it would. `payouts` holds
  jobs of both methods, newest first, in the `PayoutStatus` shape: the 20 newest jobs (a daemon constant,
  because every listed job opens its wallet to read its state; a read that
  does not await refuses a wallet another task is still opening and never
  joins a guardian-fee wallet, so one such job is left out rather than holding
  up the list) plus every
  older unmarked ecash job whose state is `issued` or `reclaiming`, so newer
  payouts never push an issued token out of the list. A job is listed only
  once it has a native operation, after the same lookup
  `PayoutStatus` does: a start the wallet refused (no gateway, an LNURL error)
  leaves a ledger row but never a payout. List items never carry the token:
  an `issued` or `already_spent` item has `"token": null`, and
  `PayoutStatus` returns the token when the operator opens the payout.
  `ConfirmEcashPayout` records the operator's word
  that the token was redeemed as `confirmed_at_ms` on the job's operation and
  answers the job. It is one ledger write, set once, that reads no wallet and
  is not a state: the payout stays `issued` until a cancel, and an issued
  payout without the mark is the one still waiting for the operator.
  Confirming a payout a cancel already settled changes nothing the wallet
  reports. `CancelEcashPayout` reissues the token's notes back into the same
  wallet under a reclaim operation id the dependency derives from the notes,
  so a repeated cancel continues the same reclaim; it waits for the outcome
  and answers `reclaimed` once the reissued notes are spendable in the
  balance, or `already_spent` when the operator's redemption won. Until then
  the payout reads `reclaiming`. It is accepted after `ConfirmEcashPayout` too, because the operator's
  word that a token arrived can be wrong and the reclaim itself finds out
  whether the notes were spent. A cancel is serialized with starts by the
  wallet-scope fence.
- `Onboarding` returns `service_pubkey`, the commitment-signing public key,
  `fman_name`, the deterministic two-word presentation name derived from the
  public MG identity
  ([ARCH-service-manifold-guardian](../../service-manifold-guardian/specs/ARCH-service-manifold-guardian.md)),
  and projects `mg-nostr`'s `service_nostr_pubkey` and durably enrolled
  Holder-authorization status (the Nostr boundary is always constructed from
  the environment profile). The operator uses the configured identity when
  arranging a Holder authorization. It also returns `fman_version`: the
  running package version, the latest version from the effective feature policy
  (kind 37710 when admitted, otherwise the legacy kind 37707 projection) (or null before one is admitted), and whether
  SemVer ordering requires an update. Consumers decide how to present that
  information; the daemon does not stop its guardian children.
- `RefreshHolderAuthorizations` is available during the onboarding
  Holder-authorization stage and after the fleet opens. It awaits one bounded Nostr reconciliation and
  returns the resulting onboarding projection. Verified events merge into
  durable enrollment state; failures and empty answers retain the last accepted
  state. Post-fleet refreshes update the live trust material and wake advertisement
  publication only after durable merge and revalidation. A failed post-fleet
  refresh returns an operation error without clearing the current authorization.
  A concurrent refresh is refused rather than queued; relay work has a total
  deadline below the browser request timeout. Request cancellation does not interrupt
  durable merge through live publication. Ordinary status reads do not fetch relays.
- `SupportChat`, `SendSupportMessage`, and `MarkSupportRead` are available
  after the fleet opens and serve the operator's chat with Fedi support
  ([SPEC-mg-support-chat](SPEC-mg-support-chat.md)). `SupportChat`
  returns `{available, messages, unread}` from the database without a relay
  read. `SendSupportMessage` publishes before it answers `{message}` and
  returns an operation error when no relay accepts the message or the
  effective feature policy and environment supply no Fedi support key. Each message
  carries `unread`, true for a Fedi message not yet marked read.
  `MarkSupportRead` takes the rumor ids of the messages the operator saw as
  `ids`, marks those Fedi messages read, and returns `{unread}`.
- `ShowMnemonic` returns the root mnemonic phrase as `mnemonic`, for the
  operator's recovery material (the full backup also requires the MG
  database and each running seat's non-derivable fedimintd state,
  [ARCH-manifold-guardian-identity](./ARCH-manifold-guardian-identity.md)). It exists only
  in the response to the connected operator: the daemon never logs the phrase — generation included,
  because logs outlive the data root's permissions; this verb is its retrieval path.

The `fman-cli --data-dir <path> <verb>` commands are a thin client of this
same socket.
They reserve stdout for the successful structured JSON response and initialize
ordinary filtered tracing on stderr for human-facing warnings. The one-shot CLI
does not initialize the daemon's separate explicitly shareable event journal.
The daemon removes a stale socket path before binding. Socket accept failures
are logged; per-connection transport failures are not — the connected CLI
surfaces its own transport errors. Operation errors are returned to the
requesting local operator.
