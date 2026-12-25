// UI vocabulary derived from crates/mg/core/src/admin.rs
// (+ crates/mg/core/src/seat.rs, crates/mg/core/src/guardian_fee.rs,
// crates/service-manifold-guardian/src/types.rs).
//
// The request side is no longer written here at all: AdminRequest comes from
// ./generated/adminRequest.ts, which crates/mg/core emits from the Rust enum.
//
// The response side is still hand-maintained, but not unchecked: crates/mg/core
// generates a fixture per response shape into ../fixtures/mg_*.json, and
// __tests__/contractFixtures.test.ts mirrors each of them as a typed literal. A
// rename on either side fails `tsc` or the Rust freshness test rather than
// reaching a screen. Generating the responses too is blocked on admin.rs
// building all 23 of them with `json!` rather than as serde structs.
//
// AdminRequest, Plan, PaymentClaimStatus, SeatPhase, and SeatReport are externally
// tagged (no #[serde(tag = ...)] anywhere in the Rust): a unit variant serializes as
// a bare JSON string ("ShowPlans"), a struct variant as a single-key object
// ({ "SeatStatus": { "seat_id": "..." } }). PaymentClaimStatus/SeatPhase/SeatReport
// carry no serde derive at all in Rust — admin.rs hand-encodes their JSON, so the
// shapes below are the literal, load-bearing wire contract, not a derived guess.

import type { FederationId } from './funds';
import type { AdminRequest as GeneratedAdminRequest } from './generated/adminRequest';
import type { ReadinessReport } from './generated/seatReadiness';

// Federation invite code (serde(transparent) string).
type InviteCode = string;

export type SeatId = string;
export type FaId = string;

export type SeatHealth = 'healthy' | 'unavailable' | 'failed';

// service-manifold-guardian's Plan enum. `SubscriptionBased` is post-MVP wire
// vocabulary the v1 daemon refuses to offer — kept here because ShowPlans's type
// is still Vec<Plan>. There is no free variant: free is a zero price
// (crates/mg/core/src/db.rs::plans maps the stored price to one plan, and no
// stored price to an empty list).
export type Plan =
  | { InfiniteBestEffort: { price_msats: number } }
  | {
      SubscriptionBased: {
        initial_price_msats: number;
        renewal_price_msats: number;
        period: string;
      };
    };

export type PaymentClaimStatus =
  | { state: 'not_paid' }
  | { state: 'pending' }
  | { state: 'success'; at_ms: number }
  | { state: 'already_spent'; at_ms: number };

export type CompletionCallbackReason =
  | 'gateway_origin_missing'
  | 'gateway_origin_mismatch'
  | 'http_client_unavailable'
  | 'network'
  | 'gateway_unavailable'
  | 'target_inactive'
  | 'rate_limited'
  | 'hook_not_found'
  | 'hook_expired_or_revoked'
  | 'max_uses_exceeded'
  | 'policy_rejected'
  | 'decommissioned'
  | 'superseded';

export type CompletionCallbackStatus =
  | { state: 'not_configured' }
  | {
      state: 'pending';
      attempts: number;
      next_attempt_at_ms: number;
      last_reason: CompletionCallbackReason | null;
    }
  | {
      state: 'operator_blocked';
      attempts: number;
      reason: CompletionCallbackReason;
    }
  | { state: 'delivered'; attempts: number; at_ms: number }
  | {
      state: 'terminal';
      attempts: number;
      at_ms: number;
      reason: CompletionCallbackReason;
    };

// The transfer phases are ServiceStatus variants (service-manifold-guardian's
// status.rs) that admin.rs passes through serde unchanged, so they keep their
// Rust variant names rather than the snake_case of the phases above. The daemon
// reports every one of them as `unavailable`.
//   AwaitingTransfer — this host is pulling the guardian in from another host.
//   Transferred — the guardian moved to another host; this seat is stopped for
//     good and still holds its data.
//   Removed — a transferred seat whose guardian data and backup were deleted.
export type SeatTransferPhase = 'AwaitingTransfer' | 'Transferred' | 'Removed';

export type SeatPhase =
  | { phase: 'created' }
  | { phase: 'dkg_in_progress' }
  | { phase: 'data_loss'; invite_code: InviteCode }
  | { phase: 'running'; invite_code: InviteCode }
  | { phase: SeatTransferPhase };

export type SeatReport =
  | { state: 'decommissioned'; at_ms: number }
  | ({ state: 'active'; health: SeatHealth } & SeatPhase);

export interface SeatSummary {
  seat_id: SeatId;
  fi_id: FaId;
  plan: Plan;
  created_at_ms: number;
  payment_claim: PaymentClaimStatus;
  completion_callback: CompletionCallbackStatus;
  decommissioned: boolean;
  // Last relay-confirmed publication of the seat's recovery document; null
  // means the relay holds nothing current for this seat.
  backup: SeatBackupStatus | null;
  // The guardian code (SeatGrant) the seat was redeemed from: a seat the
  // operator gave away, free whatever the public price. Null for a seat taken
  // through the public offer.
  seat_grant: SeatGrantRef | null;
}

// admin.rs::summary_json — the grant a seat came from.
export interface SeatGrantRef {
  grant_nonce: string;
  label: string | null;
}

export interface SeatBackupStatus {
  published_at_ms: number;
  // The published document names a guardian archive whose chunks are
  // confirmed on the relay. A formed seat showing false is backed up in name
  // only.
  archive_confirmed: boolean;
}

// admin.rs::seat_guardian_fee_json — reported with the seat so an operator does
// not need a second verb to notice being cut out of the fee split. Reading it is
// best-effort, and the two failures are distinct: `error` means no account could
// be derived at all, `policy_error` means the account exists but the federation
// metadata could not be read (there is no federation before DKG).
export type SeatGuardianFee =
  | { error: string }
  | { remittance_account: string; policy_error: string }
  | {
      remittance_account: string;
      // True when the federation's recipient list still gives this MG the
      // weight the policy expects. Named for what admin.rs emits — the
      // `pays_us` this once declared exists nowhere in the daemon.
      share_matches_policy: boolean;
      send_ppm: number | null;
      our_weight: number | null;
      total_weight: number | null;
      // Absent from daemons that predate it; see FeePolicy.
      fedi_min_fee_ppm?: number | null;
    };

export interface PaymentFederation {
  federation_id: FederationId;
  // Whether this federation is in the accepted common setup-payment set.
  // A false value is a wallet-only leftover of a removed member.
  accepted: boolean;
  receivable: boolean;
  wallet: WalletDrainStatus;
}

export type WalletDrainQuery =
  | 'available_ecash'
  | 'economically_sweepable'
  | 'outgoing_operations'
  | 'inconsistent_snapshot';

export type WalletDrainState = 'drained' | 'sweepable' | 'pending_wallet_work' | 'unknown';

export interface WalletOutgoingOperation {
  operation_id: string;
  rail: 'lnv1' | 'lnv2';
  state: 'pending' | 'succeeded' | 'failed_or_refunded' | 'unknown';
  recipient_amount_msat: number;
  contract_amount_msat: number;
  encumbered_msat: number | null;
  has_active_state_machines: boolean;
}

export interface WalletDrainStatus {
  available_ecash_msat: number | null;
  economically_sweepable_recipient_msat: number | null;
  encumbered_outgoing_msat: number | null;
  outgoing: WalletOutgoingOperation[] | null;
  active_operation_count: number;
  query_errors: WalletDrainQuery[];
  drain_state: WalletDrainState;
  // Unreadable because the wallet's recovery scan is still running.
  recovering: boolean;
}

// --- guardian fees (crates/mg/core/src/guardian_fee.rs) ---

export interface FeePolicy {
  // Both keys present, so payers will charge and remit.
  configured: boolean;
  send_ppm: number | null;
  // The raw recipient value, kept so an operator can see what the federation
  // carries even when this MG cannot make sense of it.
  recipients: string | null;
  // FeePolicy::share_matches_policy() in crates/mg/core/src/guardian_fee.rs.
  share_matches_policy: boolean;
  // Null when the recipient list does not provably name this MG.
  our_weight: number | null;
  total_weight: number | null;
  // Fedi's recorded minimum, taken before the weights split the rest. Absent
  // from daemons that predate it.
  fedi_min_fee_ppm?: number | null;
}

export type FeePolicyRead = FeePolicy | { policy_error: string };

export interface RemittanceBreakdownItem {
  module: string;
  direction: string;
  amount_msat: number;
}

// A remittance whose sealed breakdown does not open is still money we were paid,
// so the amount is always present and the failure surfaces as `breakdown_error`.
export interface Remittance {
  amount_msat: number;
  txid: string;
  remitted_at_unix?: number;
  total_msat?: number;
  breakdown?: RemittanceBreakdownItem[];
  breakdown_error?: string;
}

// `authorizations` is a count, not a list: crates/mg/core/src/directory.rs
// declares it `usize`. There is no `disabled` state — the daemon always has a
// directory presence.
//
// Four states, because "we have not looked yet" and "we looked and found
// nothing" are different facts and the operator needs different sentences for
// them. `authorization_observed` outranks the other three: retained
// authorizations are durable and re-verified before reuse, so a failed or empty
// read never demotes a fleet that has one.
//
// `checked_at` is seconds since the epoch, and is absent exactly where no read
// has produced one — so a consumer can say "not checked yet" rather than
// reading a zero as a timestamp.
export type OnboardingNostrStatus =
  | { state: 'checking' }
  | { state: 'not_observed'; checked_at: number }
  | {
      state: 'authorization_observed';
      authorizations: number;
      holders: string[];
      // Null when the authorizations came from the retained store and no read
      // has succeeded since this daemon started.
      checked_at: number | null;
    }
  // The daemon could not read the relay, and has nothing retained to fall back
  // on. `error` is for the operator to read, not for the UI to match on.
  | { state: 'relay_error'; error: string };

// The running package version beside the one the authenticated setup-payment
// publication names as latest (admin.rs::AdminRequest::Onboarding). `latest` is
// null until a publication has been admitted, which is the ordinary state of a
// daemon that has not reached the relay yet — not an error. `update_required` is
// the daemon's own SemVer comparison over the two; a consumer displays it rather
// than re-deriving it, because string ordering is not SemVer ordering.
export interface MgVersionReport {
  current: string;
  latest: string | null;
  update_required: boolean;
  // Below the security release the feature policy names: the update is urgent.
  security_update: boolean;
}

export interface OnboardingResponse {
  stage: 'holder_authorization' | 'initial_offer' | 'complete';
  runtime: 'starting' | 'ready';
  minimum_max_seats?: number;
  fman_name: string;
  service_pubkey: string;
  service_nostr_pubkey: string;
  nostr: OnboardingNostrStatus;
  // Whether this network offers bring-your-own guardians: the published
  // feature-policy flag, or the environment default (on in development and
  // staging, off in production). It decides whether setup offers the skip and
  // whether a badged host gets guardian codes; a host already running without
  // a badge keeps them either way.
  badgeless_mg: boolean;
  // At the holder_authorization stage only: whether the daemon accepts the
  // skip, because `badgeless_mg` is on or a restored seat came from a guardian
  // code. The setup wizard offers the skip exactly when this is true.
  holder_authorization_skippable?: boolean;
  fman_version: MgVersionReport;
}

// --- requests ---
//
// The daemon's verbs are generated from the Rust enum, not transcribed beside
// it: ./generated/adminRequest.ts is written by
// crates/mg/core/src/bin/gen_mg_admin_request_ts.rs and kept honest by
// crates/mg/core/tests/admin_request_ts.rs. Add a verb in Rust and it appears
// here; reshape one and this file changes with it.
//
// There is no hand-written member: a verb the daemon does not declare cannot be
// spelled here, so a client that calls one fails to compile rather than 422ing
// against a running fleet.
export type AdminRequest = GeneratedAdminRequest;

// The externally-tagged name of each request: the bare string for a unit
// variant, the single object key for a struct variant. Derived rather than
// listed, so it cannot fall behind AdminRequest.
type RequestName<R> = R extends string ? R : keyof R;
export type AdminRequestName = RequestName<AdminRequest>;

// --- responses, one per AdminRequest variant ---
export interface ShowPlansResponse {
  plans: Plan[];
}
// SetPrice answers with the offer it just stored, in the same shape ShowPlans
// reads it back — so a write needs no follow-up read.
export type SetPriceResponse = ShowPlansResponse;
/** The operator's answer about monthly data, as the daemon's
 *  `MonthlyDataBudget` token: `not_set` before the operator answers (an MG
 *  set up before the question), `unlimited` for an internet plan without a
 *  monthly data cap, or the GB this guardian may use as a decimal string. */
export type MonthlyDataBudget = 'not_set' | 'unlimited' | `${number}`;
/** Admission sells up to the lowest of the operator's limit, the runtime
 *  limits, and the data limit. `max_seats` is null when automatic: no
 *  operator cap. `cpu_max_seats` is null while the setup-payment policy sets
 *  no per-seat CPU budget, and `disk_max_seats` while the daemon has not
 *  measured its data filesystem (local end-to-end tests, or a failed
 *  measurement). `unlock_max_seats` is the seats the daemon has unlocked so
 *  far: new hosts unlock seats week by week. `cpu_benchmark` is the host's CPU capacity,
 *  measured at start; null only where the daemon skips the benchmark (local
 *  end-to-end tests). `data_max_seats` is the GB of `monthly_data_budget`
 *  divided by `seat_monthly_data_gb` (the publication's, or its default of
 *  65), rounded down; null without a GB budget. */
export interface CapacityResponse {
  max_seats: number | null;
  memory_max_seats: number;
  policy_max_seats: number;
  cpu_max_seats: number | null;
  cpu_benchmark: CpuBenchmark | null;
  disk_max_seats: number | null;
  unlock_max_seats: number;
  monthly_data_budget: MonthlyDataBudget;
  seat_monthly_data_gb: number;
  data_max_seats: number | null;
  available_slots: number;
}
/** The MG CPU benchmark's result: iterations per second summed over one
 *  worker per CPU, and the rate of one worker alone. */
export interface CpuBenchmark {
  cpu_count: number;
  iterations_per_sec: number;
  single_core_iterations_per_sec: number;
}
export type ShowCapacityResponse = CapacityResponse;

/** The durable verdict that gates new seats, and the latest run behind it;
 *  `report` is null until a run completes after the daemon starts. */
export interface ShowSeatReadinessResponse {
  ready_for_new_seats: boolean;
  report: ReadinessReport | null;
}
/** What other guardians currently ask for a seat: the lower median of the
 *  seat prices advertised by guardians whose badge verifies, one per badge
 *  holder. Null while the daemon has no read that stands, while fewer than
 *  three guardians advertise, and on a host with a badge, which does not read
 *  it. */
export interface GoingSeatPrice {
  price_msats: number;
  /** How many guardians' prices the median is taken over. */
  guardians: number;
  /** Unix seconds of the read behind it. */
  checked_at: number;
}
export interface ShowGoingSeatPriceResponse {
  going_seat_price: GoingSeatPrice | null;
}
export type SetCapacityResponse = CapacityResponse;
export type SetDataBudgetResponse = CapacityResponse;
export interface ConfigureInitialOfferResponse extends ShowPlansResponse {
  onboarding: 'complete';
  max_seats: number | null;
  monthly_data_budget: MonthlyDataBudget;
}
export interface ListPaymentFederationsResponse {
  federations: PaymentFederation[];
}
// PayoutDestination and SetPayoutDestination answer the same view, so a write
// needs no follow-up read. Null means no destination is configured.
export interface PayoutDestinationResponse {
  destination: string | null;
}
export type SetPayoutDestinationResponse = PayoutDestinationResponse;
export type PayoutScope =
  | { kind: 'payment_federation'; federation_id: FederationId }
  | {
      kind: 'guardian_fee';
      federation_id: FederationId;
      seat_id: SeatId;
      invite_code: string;
    };
export interface DestinationCap {
  maximum_msat: number;
  remaining_msat: number;
}
export interface PayoutJobOperation {
  operation_id: string;
  amount_msat: number;
  capped: DestinationCap | null;
  committed_at_ms: number;
  // When the operator marked an ecash payout's token redeemed: their word, not
  // the federation's. Always null for Lightning.
  confirmed_at_ms: number | null;
}
interface PayoutJobBase {
  request_id: string;
  scope: PayoutScope;
  operation: PayoutJobOperation | null;
  created_at_ms: number;
}
// How a payout leaves: through the Lightning destination it was requested
// with, or as one bearer ecash token handed to the operator.
export interface LightningPayoutJob extends PayoutJobBase {
  method: 'lightning';
  destination: string;
}
export interface EcashPayoutJob extends PayoutJobBase {
  method: 'ecash';
}
export type PayoutJob = LightningPayoutJob | EcashPayoutJob;
// Where an ecash payout's notes are, as the wallet reads them. `issued`
// carries the bearer token in a single-payout answer, and `token: null` in a
// list, so a polled list never holds it. `reclaiming` is a cancel the
// federation has not settled yet; `already_spent` is a cancel that lost to a
// redemption, and carries the token as `issued` does. The operator's "redeemed" mark is not a state: it is
// `confirmed_at_ms` on the job's operation.
export type EcashPayoutState =
  | { state: 'issued'; token: string | null }
  | { state: 'reclaiming' }
  | { state: 'reclaimed' }
  | { state: 'already_spent'; token: string | null };
export interface LightningPayoutStatus {
  job: LightningPayoutJob;
  payout: WalletOutgoingOperation | null;
}
// `ecash` is null while the job has no committed spend.
export interface EcashPayoutStatus {
  job: EcashPayoutJob;
  ecash: EcashPayoutState | null;
}
export type PayoutJobStatusResponse = LightningPayoutStatus | EcashPayoutStatus;
// A sweep answers the job of either method; an ecash token comes from
// `PayoutStatus`.
export type SweepPaymentFeesResponse = PayoutJob;
export type SweepGuardianFeesResponse = PayoutJob;
export type PayoutStatusResponse = PayoutJobStatusResponse;
export type AwaitPayoutResponse = PayoutJobStatusResponse;
// Whether this MG starts new ecash payouts now. Fedi's feature policy can turn
// them off (`ecash_payouts_disabled`); payouts already issued stay listed and
// reclaimable either way.
export type EcashPayoutsAvailability = 'enabled' | 'disabled';
// Payouts of both methods, newest first: the 20 newest, plus every older ecash
// payout still in progress. No item carries a token.
export interface ListPayoutsResponse {
  ecash_payouts: EcashPayoutsAvailability;
  payouts: PayoutJobStatusResponse[];
}
export type ConfirmEcashPayoutResponse = EcashPayoutJob;
export type CancelEcashPayoutResponse = EcashPayoutStatus;
export interface ListSeatsResponse {
  seats: SeatSummary[];
  // The backup worker's last completed reconciliation pass; null before the
  // first scan finishes or when no relay is configured. A completed_at_ms
  // far older than the scan cadence means the worker is wedged.
  backup_scan: BackupScanStatus | null;
}
export interface BackupScanStatus {
  completed_at_ms: number;
  pending_seats: number;
}
export interface SeatStatusResponse extends SeatSummary {
  report: SeatReport;
  guardian_fee: SeatGuardianFee;
}
export interface DecommissionSeatResponse {
  decommissioned: true;
  already_decommissioned: boolean;
}
// The rotated capability is deliberately absent from the response.
export interface ReenrollTelemetryResponse {
  telemetry_reenrollment: 'scheduled';
}
// admin.rs::seat_grant_json — one guardian code this MG issued
// (SPEC-seat-grant). The list grants nothing: authority comes from the
// signature, refusal from the used and revoked nonces. Only an unused code
// carries its shareable `manifold:seat-grant` URI.
export type SeatGrantStatus =
  | { state: 'unused'; uri: string }
  | { state: 'used'; seat_id: SeatId }
  | { state: 'revoked' };
export interface SeatGrantEntry {
  grant_nonce: string;
  label: string | null;
  // Unix seconds.
  issued_at: number;
  status: SeatGrantStatus;
}
// Oldest first; empty after a restore, which does not back up unused codes.
export interface ListSeatGrantsResponse {
  grants: SeatGrantEntry[];
}
export type CreateSeatGrantResponse = SeatGrantEntry;
export type RevokeSeatGrantResponse = SeatGrantEntry;
export type RefreshHolderAuthorizationsResponse = OnboardingResponse;
// The onboarding projection after the skip, at the `initial_offer` stage.
export type SkipHolderAuthorizationResponse = OnboardingResponse;
// The operator's NIP-17 chat with Fedi support (SPEC-mg-support-chat).
export type SupportAuthor = 'operator' | 'fedi';
export interface SupportMessage {
  // The rumor id, shared by every copy of the message.
  id: string;
  author: SupportAuthor;
  body: string;
  // Unix seconds, as the author stated it.
  created_at: number;
  // A Fedi message the operator has not read.
  unread: boolean;
}
export interface SupportChatResponse {
  // False while the deployment has no Fedi support identity.
  available: boolean;
  // Oldest first.
  messages: SupportMessage[];
  unread: number;
}
// Guardian-link timestamps are Unix seconds. The offer URI contains a one-time secret.
export interface GuardianLinkResponse {
  // `disabled`: the setup-payment policy keeps mobile notifications off; the dashboard hides it.
  availability: 'disabled' | 'ready';
  link: {
    device_label: string;
    linked_at: number;
    // When the MG last pushed to a phone that linked with a hook.
    last_notified_at: number | null;
    // When the phone last asked the MG for alerts; null until it first does.
    last_checked_at: number | null;
    notified_reasons: (
      | 'relay_check_failed'
      | 'discovery_check_failed'
      | 'bitcoin_check_failed'
      | 'version_check_failed'
      | 'uptime_check_failed'
      | 'update_recommended'
      | 'support_message'
      | 'security_update'
    )[];
    // `pull`: the phone asks the MG itself. The others are a phone pushed to
    // through a hook, from an app that predates asking, until it first asks.
    delivery: { state: 'active' | 'inactive' | 'terminal' | 'pull'; reason: string | null };
  } | null;
  offer: { uri: string; expires_at: number } | null;
}
// Only for a phone linked by an app that predates asking; the dashboard no
// longer sends it.
export interface GuardianLinkTestResponse {
  outcome: 'delivered' | 'retryable' | 'terminal';
  reason: string | null;
}
export interface SendSupportMessageResponse {
  message: SupportMessage;
}
export interface MarkSupportReadResponse {
  unread: number;
}
export interface GuardianFeesResponse {
  seat_id: SeatId;
  federation_id: FederationId;
  // The name the federation's metadata gives itself. Null when it gives none,
  // or when the metadata could not be read — `policy.policy_error` then says why.
  federation_name: string | null;
  remittance_account: string;
  // What a collection would take now; the staged/locked/idle split is where it sits.
  collectable_msat: number;
  staged_msat: number;
  locked_msat: number;
  idle_msat: number;
  wallet: WalletDrainStatus;
  // Everything payers have ever remitted to this seat, swept funds included.
  // The only figure here that spans time — every other amount is a current
  // balance, and `remittances` is a display window with a limit. Read this for
  // "earned, all time"; totalling `remittances` gives the newest `limit`
  // entries and nothing older.
  lifetime_remitted_msat: number;
  policy: FeePolicyRead;
  remittances: Remittance[];
}
export interface CompleteGuardianFeeCollection {
  claimed_msat: number;
  // Locked deposits leave only at the next cycle turnover, so a collection
  // reports what it could take rather than promising an empty account.
  awaiting_cycle_msat: number;
  incomplete?: never;
}
export interface IncompleteGuardianFeeCollection {
  // Only value confirmed by a terminal operation success is counted.
  claimed_msat: number;
  // A post-failure read may itself fail, in which case the current balance is unknown.
  awaiting_cycle_msat: number | null;
  incomplete: {
    phase: 'idle_claim' | 'unlock' | 'balance_refresh';
    operation_submitted: boolean;
    error: string;
  };
}
export type CollectGuardianFeesResponse =
  | CompleteGuardianFeeCollection
  | IncompleteGuardianFeeCollection;
export interface ShowMnemonicResponse {
  mnemonic: string;
}
// Answered only by a daemon that has not been onboarded (crates/mg/core/src/
// onboarding.rs), except for `OnboardAsNew { if_needed: true }`, which a running
// fleet answers with "already".
export type OnboardAsNewResponse = { onboarded: 'new'; seats: number } | { onboarded: 'already' };
export interface OnboardFromBackupResponse {
  onboarded: 'restored';
  seats: number;
  formed: number;
}

// --- the verb table: every name to its declared payload and its declared answer ---
//
// Both halves of a verb are declared above — the request in ./generated/
// adminRequest.ts, the response beside it here — but nothing joined the two, so a
// stand-in for the daemon could take any payload and answer any shape. The mock
// did exactly that (`(payload: unknown) => unknown` plus eleven hand-casts), and
// a `GuardianFees` answer missing the required `lifetime_remitted_msat` passed
// `tsc`. These two lookups are the join, so a stand-in is checked against the
// same declarations a caller reads.

// A unit variant is a bare string and carries nothing; a struct variant carries
// its payload under its own name.
type UnitRequest = Extract<AdminRequest, string>;

/** The payload declared for one verb — `undefined` where the variant is a unit. */
export type AdminRequestPayload<N extends AdminRequestName> = N extends UnitRequest
  ? undefined
  : Extract<AdminRequest, Record<N, unknown>> extends Record<N, infer Payload>
    ? Payload
    : never;

/** The response declared for each verb. Kept exhaustive by
 *  `AdminResponsesCoverEveryVerb` below, so a verb added in Rust cannot arrive
 *  here without an answer type. */
export interface AdminResponseByName {
  ShowPlans: ShowPlansResponse;
  SetPrice: SetPriceResponse;
  ShowCapacity: ShowCapacityResponse;
  ShowSeatReadiness: ShowSeatReadinessResponse;
  ShowGoingSeatPrice: ShowGoingSeatPriceResponse;
  SetCapacity: SetCapacityResponse;
  SetDataBudget: SetDataBudgetResponse;
  ListPaymentFederations: ListPaymentFederationsResponse;
  PayoutDestination: PayoutDestinationResponse;
  SetPayoutDestination: SetPayoutDestinationResponse;
  SweepPaymentFees: SweepPaymentFeesResponse;
  PayoutStatus: PayoutStatusResponse;
  AwaitPayout: AwaitPayoutResponse;
  ListPayouts: ListPayoutsResponse;
  ConfirmEcashPayout: ConfirmEcashPayoutResponse;
  CancelEcashPayout: CancelEcashPayoutResponse;
  ListSeats: ListSeatsResponse;
  SeatStatus: SeatStatusResponse;
  DecommissionSeat: DecommissionSeatResponse;
  ListSeatGrants: ListSeatGrantsResponse;
  CreateSeatGrant: CreateSeatGrantResponse;
  RevokeSeatGrant: RevokeSeatGrantResponse;
  ReenrollTelemetry: ReenrollTelemetryResponse;
  GuardianLink: GuardianLinkResponse;
  CreateGuardianLinkOffer: GuardianLinkResponse;
  RevokeGuardianLink: GuardianLinkResponse;
  TestGuardianLinkNotification: GuardianLinkTestResponse;
  SupportChat: SupportChatResponse;
  SendSupportMessage: SendSupportMessageResponse;
  MarkSupportRead: MarkSupportReadResponse;
  GuardianFees: GuardianFeesResponse;
  CollectGuardianFees: CollectGuardianFeesResponse;
  SweepGuardianFees: SweepGuardianFeesResponse;
  Onboarding: OnboardingResponse;
  RefreshHolderAuthorizations: RefreshHolderAuthorizationsResponse;
  SkipHolderAuthorization: SkipHolderAuthorizationResponse;
  ConfigureInitialOffer: ConfigureInitialOfferResponse;
  ShowMnemonic: ShowMnemonicResponse;
  OnboardAsNew: OnboardAsNewResponse;
  OnboardFromBackup: OnboardFromBackupResponse;
}

type Assert<T extends true> = T;

// Tuple-wrapped so the two unions are compared whole rather than distributed:
// a name on either side that the other does not carry fails this line.
export type AdminResponsesCoverEveryVerb = Assert<
  [AdminRequestName] extends [keyof AdminResponseByName]
    ? [keyof AdminResponseByName] extends [AdminRequestName]
      ? true
      : false
    : false
>;

// --- transport envelope (crates/mg/core/src/admin.rs::answer_one and
// crates/mg/core/src/admin_http.rs both wrap the same Result<Value, AdminError>
// over their respective transports) ---

// Why the manifold guardian refused, as a value rather than as English. Mirrors
// `AdminErrorKind` in crates/mg/core/src/admin.rs, and is checked against the
// committed `mg_admin_error_kinds` fixture — which Rust generates from an
// exhaustive walk over the enum, so a kind cannot reach the wire without
// failing this mirror first.
//
// `other` is every refusal with no distinct operator action. Branch on the
// named kinds; read `other` as "show the message, offer nothing specific".
export type AdminErrorKind =
  | 'unparsable_request'
  | 'not_onboarded'
  | 'already_onboarded'
  | 'invalid_mnemonic'
  | 'restore_not_acknowledged'
  | 'unreadable_backup_document'
  | 'seat_directory_exists'
  | 'missing_guardian_archive'
  | 'other';

// `message` is the operator-facing sentence and is the only thing the CLI
// prints. It is not a stable identifier: reword it freely, and branch on `kind`.
export interface AdminError {
  kind: AdminErrorKind;
  message: string;
}

export type AdminResult<T> = { Ok: T } | { Err: AdminError };
