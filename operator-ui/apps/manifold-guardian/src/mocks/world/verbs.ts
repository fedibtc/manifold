import type {
  AdminError,
  AdminErrorKind,
  AdminRequestName,
  AdminRequestPayload,
  AdminResponseByName,
  AdminResult,
  EcashPayoutJob,
  EcashPayoutStatus,
  LightningPayoutJob,
  LightningPayoutStatus,
  MonthlyDataBudget,
  PayoutJob,
  PayoutJobStatusResponse,
  PayoutScope,
  Plan,
  SeatGrantEntry
} from '@operator-ui/types';
import { mockEcashToken } from '@/mocks/ecash-token';
import { mockGuardianLinkOffer, mockSeatGrantUri } from '@/mocks/scenarios';
import { getState, type MockSeat, RESTORE_COUNTS } from '@/mocks/state';
import { walletStatus } from '@/mocks/wallet-status';
import { MOCK_HOLDER_PUBKEY } from '@/mocks/world/keys';

/** One verb, standing in for the daemon: it takes the payload the Rust enum
 *  declares for that name and answers the response type declared beside it. The
 *  mock is what every unit and e2e run reads, so it is held to the contract it
 *  is impersonating rather than to `unknown`. */
export type Verb<N extends AdminRequestName> = (
  payload: AdminRequestPayload<N>
) => AdminResponseByName[N];

/** Every verb the daemon declares, each at its own name. A verb added in Rust
 *  fails to compile here until it is answered. */
type VerbTable<N extends AdminRequestName> = { [K in N]: Verb<K> };

type OnboardingVerbName = 'OnboardAsNew' | 'OnboardFromBackup';

// A refusal that carries the daemon's discriminant. A verb that throws a plain
// Error still works and reports as `other`, which is what the daemon does with
// a failure it has no distinct action for.
class RefusalWithReason extends Error {
  readonly reason: AdminErrorKind;
  constructor(reason: AdminErrorKind, message: string) {
    super(message);
    this.reason = reason;
  }
}

const asAdminError = (error: unknown): AdminError => ({
  kind: error instanceof RefusalWithReason ? error.reason : 'other',
  message: error instanceof Error ? error.message : String(error)
});

const seatById = (seat_id: string): MockSeat => {
  const seat = getState().seats.find((candidate) => candidate.seat_id === seat_id);
  if (!seat) throw new Error('unknown seat');
  return seat;
};

const feeLedger = (seat: MockSeat) => {
  if (!seat.fees) throw new Error('seat has no federation yet');
  return seat.fees;
};

const listSeats: Verb<'ListSeats'> = () => ({
  seats: getState().seats.map(
    ({ report: _report, guardian_fee: _guardianFee, fees: _fees, ...summary }) => summary
  ),
  // `null` is what the daemon answers before the first backup scan finishes, or
  // with no relay configured (`Fleet::backup_scan`). This world runs no backup
  // worker, so it has no completed scan — reporting one would be a timestamp the
  // mock invented. Put it on mock state when a screen reads it.
  backup_scan: null
});

// SeatStatus is the only verb carrying health, phase and the fee summary — the
// list deliberately does not.
const seatStatus: Verb<'SeatStatus'> = ({ seat_id }) => {
  const { fees: _fees, ...seat } = seatById(seat_id);
  return seat;
};

const decommissionSeat: Verb<'DecommissionSeat'> = ({ seat_id }) => {
  const seat = seatById(seat_id);
  if (seat.decommissioned) {
    return { decommissioned: true, already_decommissioned: true };
  }
  seat.decommissioned = true;
  seat.report = { state: 'decommissioned', at_ms: Date.now() };
  return { decommissioned: true, already_decommissioned: false };
};

// One stored price is the whole offer: no price is an empty plan list, and a
// price of zero is a free — but still advertised — seat.
const plansForPrice = (price: number | null): Plan[] =>
  price === null ? [] : [{ InfiniteBestEffort: { price_msats: price } }];

const showPlans: Verb<'ShowPlans'> = () => ({ plans: plansForPrice(getState().price) });

// The daemon stores the stated price rounded up to a multiple of 128 msat, the
// finest price a mint-v2 payer can fund (`payable_price_msats`), and echoes the
// rounded value. The mock does the same, so the dashboard is shown the prices a
// real daemon reports rather than only whole sats.
const MIN_ECONOMICAL_MINT_V2_NOTE_MSATS = 128;
const payablePrice = (price: number | null): number | null =>
  price === null
    ? null
    : Math.ceil(price / MIN_ECONOMICAL_MINT_V2_NOTE_MSATS) * MIN_ECONOMICAL_MINT_V2_NOTE_MSATS;

const setPrice: Verb<'SetPrice'> = ({ price_msats }) => {
  if (price_msats !== null && (!Number.isInteger(price_msats) || price_msats < 0)) {
    throw new Error('price must be a whole number of millisatoshis');
  }
  const price = payablePrice(price_msats);
  getState().price = price;
  return { plans: plansForPrice(price) };
};

const listPaymentFederations: Verb<'ListPaymentFederations'> = () => ({
  federations: getState().paymentFederations
});

// `remittances` is a display window; `lifetime_remitted_msat` is the only figure
// here that spans time, so it is stored rather than summed off the window.
const guardianFees: Verb<'GuardianFees'> = ({ seat_id, limit }) => {
  const seat = seatById(seat_id);
  const ledger = feeLedger(seat);
  return {
    seat_id,
    federation_id: ledger.federation_id,
    federation_name: ledger.federation_name,
    remittance_account: ledger.remittance_account,
    collectable_msat: ledger.staged_msat + ledger.locked_msat + ledger.idle_msat,
    staged_msat: ledger.staged_msat,
    locked_msat: ledger.locked_msat,
    idle_msat: ledger.idle_msat,
    wallet: walletStatus(ledger.collected_ecash_msat),
    lifetime_remitted_msat: ledger.lifetime_remitted_msat,
    policy: ledger.policy,
    remittances: ledger.remittances.slice(0, limit ?? 20)
  };
};

// Locked deposits leave the pool only at the next cycle turnover, so a
// collection reports what it could take rather than emptying the account.
const collectGuardianFees: Verb<'CollectGuardianFees'> = ({ seat_id }) => {
  const ledger = feeLedger(seatById(seat_id));
  const claimed = ledger.staged_msat + ledger.idle_msat;
  ledger.staged_msat = 0;
  ledger.idle_msat = 0;
  ledger.collected_ecash_msat += claimed;
  return { claimed_msat: claimed, awaiting_cycle_msat: ledger.locked_msat };
};

// Every revenue sweep leaves through the one configured Lightning destination,
// so a fleet without one refuses rather than inventing a payee.
const payoutDestination: Verb<'PayoutDestination'> = () => ({
  destination: getState().payoutDestination
});

const setPayoutDestination: Verb<'SetPayoutDestination'> = ({ destination }) => {
  getState().payoutDestination = destination;
  return { destination };
};

const requirePayoutDestination = (): string => {
  const { payoutDestination } = getState();
  if (!payoutDestination) throw new Error('no payout destination configured');
  return payoutDestination;
};

const findPayout = (request_id: string): PayoutJobStatusResponse | undefined =>
  getState().payouts.find((payout) => payout.job.request_id === request_id);

const ecashPayout = (request_id: string): EcashPayoutStatus | undefined => {
  const payout = findPayout(request_id);
  return payout && 'ecash' in payout ? payout : undefined;
};

const lightningPayout = (request_id: string): LightningPayoutStatus | undefined => {
  const payout = findPayout(request_id);
  return payout && 'payout' in payout ? payout : undefined;
};

// A request id names one payout for good: the daemon refuses to reuse it for
// another scope or another method rather than start a second payout.
const sameScope = (left: PayoutScope, right: PayoutScope) =>
  left.kind === right.kind &&
  left.federation_id === right.federation_id &&
  (left.kind !== 'guardian_fee' || right.kind !== 'guardian_fee' || left.seat_id === right.seat_id);

const refuseOtherMethod = (request_id: string, method: 'lightning' | 'ecash') => {
  const taken = findPayout(request_id);
  if (taken && taken.job.method !== method) {
    throw new Error('payout request id is already bound to a different payout method');
  }
};

/** The fee a mock Lightning payment pays: what `walletStatus` keeps back from
 *  the economically sweepable amount. */
const sentOverLightning = (balanceMsat: number) =>
  walletStatus(balanceMsat).economically_sweepable_recipient_msat as number;

const startLightningPayout = (
  request_id: string,
  scope: PayoutScope,
  takeBalance: () => number
): LightningPayoutJob => {
  refuseOtherMethod(request_id, 'lightning');
  const existing = lightningPayout(request_id);
  if (existing) {
    if (!sameScope(existing.job.scope, scope)) {
      throw new Error('payout request id is already bound to a different scope');
    }
    return existing.job;
  }
  const destination = requirePayoutDestination();
  const balance = takeBalance();
  const sent = sentOverLightning(balance);
  const now = Date.now();
  const operationId = `op_lnpay_${request_id.slice(0, 8)}_${sent}`;
  const job: LightningPayoutJob = {
    request_id,
    scope,
    method: 'lightning',
    destination,
    operation: {
      operation_id: operationId,
      amount_msat: sent,
      capped: null,
      committed_at_ms: now,
      confirmed_at_ms: null
    },
    created_at_ms: now
  };
  getState().payouts.push({
    job,
    payout: {
      operation_id: operationId,
      rail: 'lnv2',
      state: 'succeeded',
      recipient_amount_msat: sent,
      contract_amount_msat: balance,
      encumbered_msat: 0,
      has_active_state_machines: false
    }
  });
  return job;
};

// A sweep without a method is a Lightning sweep, as the daemon reads it.
const startPayout = (
  method: PayoutJob['method'] = 'lightning',
  request_id: string,
  scope: PayoutScope,
  takeBalance: () => number
): PayoutJob => {
  if (method !== 'ecash') return startLightningPayout(request_id, scope, takeBalance);
  // The daemon refuses before it reads the ledger, retries included.
  if (getState().ecashPayouts === 'disabled') {
    throw new Error('ecash payouts are turned off for now; withdraw over Lightning instead');
  }
  return issueEcashPayout(request_id, scope, takeBalance);
};

const sweepPaymentFees: Verb<'SweepPaymentFees'> = ({ federation_id, request_id, method }) =>
  startPayout(method, request_id, { kind: 'payment_federation', federation_id }, () => {
    const federation = paymentFederation(federation_id);
    const swept = federation.wallet.available_ecash_msat ?? 0;
    if (swept === 0) throw new Error('nothing to sweep');
    federation.wallet = walletStatus(0);
    return swept;
  });

const sweepGuardianFees: Verb<'SweepGuardianFees'> = ({ seat_id, request_id, method }) => {
  const ledger = feeLedger(seatById(seat_id));
  return startPayout(method, request_id, guardianScope(seat_id, ledger.federation_id), () => {
    const swept = ledger.collected_ecash_msat;
    if (swept === 0) throw new Error('nothing to sweep');
    ledger.collected_ecash_msat = 0;
    return swept;
  });
};

const guardianScope = (seat_id: string, federation_id: string): PayoutScope => ({
  kind: 'guardian_fee',
  federation_id,
  seat_id,
  invite_code: `mock-invite-${federation_id}`
});

const payoutStatus: Verb<'PayoutStatus'> = ({ request_id }) => {
  const payout = findPayout(request_id);
  if (!payout) throw new Error('unknown payout request id');
  return payout;
};

const awaitPayout: Verb<'AwaitPayout'> = payoutStatus;

// The whole balance leaves as one bearer token, which `PayoutStatus` hands to
// the operator. No destination is involved, so none is required.
const issueEcashPayout = (
  request_id: string,
  scope: PayoutScope,
  takeBalance: () => number
): EcashPayoutJob => {
  refuseOtherMethod(request_id, 'ecash');
  const existing = ecashPayout(request_id);
  if (existing) {
    if (!sameScope(existing.job.scope, scope)) {
      throw new Error('payout request id is already bound to a different scope');
    }
    return existing.job;
  }
  const amount = takeBalance();
  const now = Date.now();
  const payout: EcashPayoutStatus = {
    job: {
      request_id,
      scope,
      method: 'ecash',
      operation: {
        operation_id: `op_ecash_${request_id.slice(0, 8)}_${amount}`,
        amount_msat: amount,
        capped: null,
        committed_at_ms: now,
        confirmed_at_ms: null
      },
      created_at_ms: now
    },
    ecash: { state: 'issued', token: mockEcashToken(request_id) }
  };
  getState().payouts.push(payout);
  return payout.job;
};

const paymentFederation = (federation_id: string) => {
  const federation = getState().paymentFederations.find(
    (candidate) => candidate.federation_id === federation_id
  );
  if (!federation) throw new Error('unknown federation');
  return federation;
};

/** The list item the daemon answers: a polled list never carries a token. */
const listed = (payout: PayoutJobStatusResponse): PayoutJobStatusResponse =>
  'ecash' in payout && payout.ecash && 'token' in payout.ecash
    ? { job: payout.job, ecash: { ...payout.ecash, token: null } }
    : payout;

/** How many of the newest payouts the daemon lists. */
const RECENT_PAYOUTS = 20;

// The daemon keeps an older ecash payout listed while its notes are not
// settled and the operator has not marked it redeemed.
const isOpenEcash = (payout: PayoutJobStatusResponse) =>
  'ecash' in payout &&
  payout.job.operation?.confirmed_at_ms === null &&
  (payout.ecash?.state === 'issued' || payout.ecash?.state === 'reclaiming');

const newestFirst = (left: PayoutJobStatusResponse, right: PayoutJobStatusResponse) =>
  right.job.created_at_ms - left.job.created_at_ms ||
  right.job.request_id.localeCompare(left.job.request_id);

// The newest payouts, plus every older ecash payout still open, as the daemon
// answers: newer payouts never push an issued token out of the list.
const listPayouts: Verb<'ListPayouts'> = () => {
  const all = [...getState().payouts].sort(newestFirst);
  const recent = all.slice(0, RECENT_PAYOUTS);
  const olderOpen = all.slice(RECENT_PAYOUTS).filter(isOpenEcash);
  return {
    ecash_payouts: getState().ecashPayouts,
    payouts: [...recent, ...olderOpen].sort(newestFirst).map(listed)
  };
};

const requireEcashPayout = (request_id: string) => {
  const payout = ecashPayout(request_id);
  if (payout) return payout;
  if (findPayout(request_id)) {
    throw new Error('payout request id is bound to a different payout method');
  }
  throw new Error('unknown payout request id');
};

// The operator's word, set once and nothing else: the notes' state is the
// wallet's, and a cancel is still accepted afterwards.
const confirmEcashPayout: Verb<'ConfirmEcashPayout'> = ({ request_id }) => {
  const { job } = requireEcashPayout(request_id);
  if (!job.operation) throw new Error('ecash payout has no issued token to confirm');
  job.operation.confirmed_at_ms ??= Date.now();
  return job;
};

// The mock has no redeeming wallet, so a cancel always wins and the amount
// goes back to the balance it left, whether or not the operator marked it
// redeemed first.
const cancelEcashPayout: Verb<'CancelEcashPayout'> = ({ request_id }) => {
  const payout = requireEcashPayout(request_id);
  if (payout.ecash?.state !== 'issued') return payout;
  const amount = payout.job.operation?.amount_msat ?? 0;
  const { scope } = payout.job;
  if (scope.kind === 'payment_federation') {
    const federation = paymentFederation(scope.federation_id);
    federation.wallet = walletStatus((federation.wallet.available_ecash_msat ?? 0) + amount);
  } else {
    feeLedger(seatById(scope.seat_id)).collected_ecash_msat += amount;
  }
  payout.ecash = { state: 'reclaimed' };
  return payout;
};

/** Seats the capacity ceiling must stay above. The daemon counts its seats
 *  table, which a restore repopulates; the mock world does not materialize
 *  restored seats, so the durable `minimum_max_seats` floor stands in for
 *  them beside the live list. */
const activeSeatCount = (): number => {
  const state = getState();
  const live = state.seats.filter((seat) => !seat.decommissioned).length;
  return Math.max(live, state.onboarding.minimum_max_seats ?? 0);
};

const onboarding: Verb<'Onboarding'> = () => {
  const state = getState();
  // Completion leaves `runtime: starting` until the "fleet opens": a counted
  // number of status reads, so tests observe starting before ready exactly as
  // an operator watching a real daemon does.
  if (state.onboarding.stage === 'complete' && state.onboarding.runtime === 'starting') {
    if (state.fleetOpensAfterReads > 0) {
      state.fleetOpensAfterReads -= 1;
    } else {
      state.onboarding = { ...state.onboarding, runtime: 'ready' };
    }
  }
  return state.onboarding.stage === 'holder_authorization'
    ? { ...state.onboarding, holder_authorization_skippable: holderAuthorizationSkippable() }
    : state.onboarding;
};

/** The daemon also allows the skip for a restored seat from a guardian code;
 *  the mock restores none, so the flag alone decides. */
const holderAuthorizationSkippable = (): boolean => getState().onboarding.badgeless_mg;

// A fixed instant for the "last read" line the refresh stamps, for the same
// reason the scenarios pin theirs: a moving clock makes screen assertions flaky.
const REFRESH_READ_AT = 1_786_000_000;

/** One bounded relay read, as the daemon performs it: what the relay holds is
 *  retained, and retaining at least one authorization advances the wizard
 *  stage past `holder_authorization`, as the operator's skip also does. */
const refreshHolderAuthorizations: Verb<'RefreshHolderAuthorizations'> = () => {
  const state = getState();
  if (state.relayAuthorization === 'present') {
    state.onboarding = {
      ...state.onboarding,
      stage:
        state.onboarding.stage === 'holder_authorization'
          ? 'initial_offer'
          : state.onboarding.stage,
      nostr: {
        state: 'authorization_observed',
        authorizations: 1,
        holders: [MOCK_HOLDER_PUBKEY],
        checked_at: REFRESH_READ_AT
      }
    };
  } else {
    state.onboarding = {
      ...state.onboarding,
      // A relay that is down stays down across reads; the scenario says so.
      nostr:
        state.onboarding.nostr.state === 'relay_error' ||
        state.onboarding.nostr.state === 'authorization_observed'
          ? state.onboarding.nostr
          : { state: 'not_observed', checked_at: REFRESH_READ_AT }
    };
  }
  return state.onboarding;
};

// The runtime limits the daemon writes: from sampled host memory, from the
// setup-payment publication (default 12), and from the measured CPU capacity
// (the scenario's, none while the publication sets no per-seat CPU budget).
// The dashboard does not show the benchmark itself.
const MOCK_MEMORY_MAX_SEATS = 9;
const MOCK_POLICY_MAX_SEATS = 12;
const MOCK_CPU_BENCHMARK = {
  cpu_count: 16,
  iterations_per_sec: 12_600,
  single_core_iterations_per_sec: 810
};

// The daemon's SeatLimits::data_max_seats: whole seats a GB budget covers.
const dataMaxSeats = (budget: MonthlyDataBudget, perSeat: number): number | null =>
  budget === 'not_set' || budget === 'unlimited' ? null : Math.floor(Number(budget) / perSeat);

const capacity = () => {
  const {
    maxSeats,
    cpuMaxSeats,
    diskMaxSeats,
    unlockMaxSeats,
    monthlyDataBudget,
    seatMonthlyDataGb
  } = getState();
  const dataLimit = dataMaxSeats(monthlyDataBudget, seatMonthlyDataGb);
  const limit = Math.min(
    maxSeats ?? Infinity,
    MOCK_MEMORY_MAX_SEATS,
    MOCK_POLICY_MAX_SEATS,
    cpuMaxSeats ?? Infinity,
    diskMaxSeats ?? Infinity,
    unlockMaxSeats,
    dataLimit ?? Infinity
  );
  return {
    max_seats: maxSeats,
    memory_max_seats: MOCK_MEMORY_MAX_SEATS,
    policy_max_seats: MOCK_POLICY_MAX_SEATS,
    cpu_max_seats: cpuMaxSeats,
    cpu_benchmark: MOCK_CPU_BENCHMARK,
    disk_max_seats: diskMaxSeats,
    unlock_max_seats: unlockMaxSeats,
    monthly_data_budget: monthlyDataBudget,
    seat_monthly_data_gb: seatMonthlyDataGb,
    data_max_seats: dataLimit,
    available_slots: Math.max(0, limit - activeSeatCount())
  };
};

const showCapacity: Verb<'ShowCapacity'> = capacity;

// The daemon reruns its checks on its own clock, so a report the mock serves is
// always recent: stamped two minutes before the read.
const showSeatReadiness: Verb<'ShowSeatReadiness'> = () => {
  const report = getState().seatReadiness;
  return {
    ready_for_new_seats: getState().readyForNewSeats,
    report: report && { ...report, checked_at_ms: Date.now() - 2 * 60_000 }
  };
};

// The daemon reads it hourly, so a price the mock serves was read ten
// minutes before.
const showGoingSeatPrice: Verb<'ShowGoingSeatPrice'> = () => {
  const price = getState().goingSeatPrice;
  return {
    going_seat_price: price && {
      ...price,
      checked_at: Math.floor(Date.now() / 1000) - 10 * 60
    }
  };
};

// The durable ceiling never moves below seats that are still active,
// mirroring Db::set_max_seats and its error text.
const setCapacity: Verb<'SetCapacity'> = ({ max_seats }) => {
  const active = activeSeatCount();
  if (max_seats !== null && max_seats < active) {
    throw new Error(`cannot set max seats to ${max_seats}; ${active} seats are active`);
  }
  getState().maxSeats = max_seats;
  return capacity();
};

// The tokens MonthlyDataBudget::from_str admits: only the canonical decimal
// of a GB budget from 1 to u32::MAX, so 0, "012", "1.5" and 2^32 fail to parse.
const isToken = (budget: string): boolean => {
  if (budget === 'not_set' || budget === 'unlimited') return true;
  return /^[1-9][0-9]*$/.test(budget) && Number(budget) <= 4_294_967_295;
};

// `not_set` is no answer, as admin::answered_data_budget refuses it.
const answered = (budget: MonthlyDataBudget): MonthlyDataBudget => {
  if (!isToken(budget)) {
    throw new Error(
      'a monthly data budget is `not_set`, `unlimited`, or a whole number of GB from 1'
    );
  }
  if (budget === 'not_set') {
    throw new Error(
      "say whether this host's internet has a monthly data cap: `unlimited`, or the GB this guardian may use a month"
    );
  }
  return budget;
};

// Unlike the seat limit, the budget may fall below what running seats use: it
// only stops new sales.
const setDataBudget: Verb<'SetDataBudget'> = ({ monthly_data_budget }) => {
  getState().monthlyDataBudget = answered(monthly_data_budget);
  return capacity();
};

const configureInitialOffer: Verb<'ConfigureInitialOffer'> = ({
  max_seats,
  price_msats,
  monthly_data_budget
}) => {
  const state = getState();
  const budget = answered(monthly_data_budget);
  // The same floor Db::configure_initial_offer holds: a restore's recovered
  // seats are already active, and the initial ceiling may not undercut them.
  const active = activeSeatCount();
  if (max_seats !== null && max_seats < active) {
    throw new Error(`cannot set max seats to ${max_seats}; ${active} seats are active`);
  }
  const price = payablePrice(price_msats);
  state.price = price;
  state.maxSeats = max_seats;
  state.monthlyDataBudget = budget;
  // The final stage is durable, but the daemon reports `starting` until its
  // fleet opens; arm one more `starting` status read before `ready`.
  state.onboarding = { ...state.onboarding, stage: 'complete', runtime: 'starting' };
  state.fleetOpensAfterReads = 1;
  return {
    onboarding: 'complete',
    max_seats,
    monthly_data_budget: budget,
    plans: plansForPrice(price)
  };
};

const reenrollTelemetry: Verb<'ReenrollTelemetry'> = () => ({
  telemetry_reenrollment: 'scheduled'
});

// The daemon fills the thread from relays; the mock world holds it.
const MAX_SUPPORT_MESSAGE_CHARS = 4000;

const supportMessages = () => {
  const state = getState();
  return state.supportMessages.map((message) => ({
    ...message,
    unread: message.author === 'fedi' && !state.supportReadIds.includes(message.id)
  }));
};

const supportUnread = () => supportMessages().filter((message) => message.unread).length;

const supportChat: Verb<'SupportChat'> = () => ({
  available: getState().supportAvailable,
  messages: supportMessages(),
  unread: supportUnread()
});

const sendSupportMessage: Verb<'SendSupportMessage'> = ({ body }) => {
  const text = body.trim();
  if (text.length === 0) throw new Error('Write a message first.');
  if ([...text].length > MAX_SUPPORT_MESSAGE_CHARS) {
    throw new Error(`A message can have at most ${MAX_SUPPORT_MESSAGE_CHARS} characters.`);
  }
  const state = getState();
  const message = {
    id: (state.supportMessages.length + 1).toString(16).padStart(64, '0'),
    author: 'operator' as const,
    body: text,
    created_at: Math.floor(Date.now() / 1000)
  };
  state.supportMessages.push(message);
  return { message: { ...message, unread: false } };
};

const markSupportRead: Verb<'MarkSupportRead'> = ({ ids }) => {
  const state = getState();
  for (const message of state.supportMessages) {
    if (
      message.author === 'fedi' &&
      ids.includes(message.id) &&
      !state.supportReadIds.includes(message.id)
    ) {
      state.supportReadIds.push(message.id);
    }
  }
  return { unread: supportUnread() };
};

const guardianLink: Verb<'GuardianLink'> = () => {
  const status = getState().guardianLink;
  return {
    ...status,
    offer:
      status.offer && status.offer.expires_at >= Math.floor(Date.now() / 1000) ? status.offer : null
  };
};

const createGuardianLinkOffer: Verb<'CreateGuardianLinkOffer'> = () => {
  const status = getState().guardianLink;
  if (status.availability === 'disabled') throw new Error('mobile notifications are not enabled');
  status.offer = mockGuardianLinkOffer();
  return guardianLink(undefined);
};

const revokeGuardianLink: Verb<'RevokeGuardianLink'> = () => {
  const status = getState().guardianLink;
  status.link = null;
  status.offer = null;
  return guardianLink(undefined);
};

// Only a dashboard that predates asking sends this; a phone that asks has no
// hook to test, as on the daemon.
const testGuardianLinkNotification: Verb<'TestGuardianLinkNotification'> = () => {
  const link = getState().guardianLink.link;
  if (!link) throw new Error('no phone is linked');
  if (link.delivery.state === 'pull') {
    throw new Error('the linked phone checks for alerts itself; there is no notification to test');
  }
  if (link.delivery.state === 'terminal') {
    return { outcome: 'terminal', reason: link.delivery.reason };
  }
  if (link.delivery.state === 'inactive') {
    return { outcome: 'retryable', reason: 'target_inactive' };
  }
  link.last_notified_at = Math.floor(Date.now() / 1000);
  return { outcome: 'delivered', reason: null };
};

const showMnemonic: Verb<'ShowMnemonic'> = () => ({
  mnemonic:
    'abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about'
});

// The two onboarding verbs are the only ones an un-onboarded host answers, and
// a running fleet refuses them — except `if_needed`, whose want is "ensure
// onboarded" and for which an already-onboarded host is the answer.
const onboardAsNew: Verb<'OnboardAsNew'> = ({ if_needed }) => {
  const state = getState();
  if (state.onboarded) {
    if (if_needed) return { onboarded: 'already' };
    throw new RefusalWithReason(
      'already_onboarded',
      'this Manifold Fedimint Guardian has already been set up; a host is set up once'
    );
  }
  state.onboarded = true;
  // The identity is only the first stage; the durable cursor now waits at the
  // authorization step, and the runtime is not `ready` until setup completes.
  // The wizard's capacity field seeds from the recommendation, so the status
  // the wizard reads must carry one, as the daemon's does.
  state.onboarding = {
    ...state.onboarding,
    stage: 'holder_authorization',
    runtime: 'starting',
    minimum_max_seats: 0
  };
  return { onboarded: 'new', seats: 0 };
};

const onboardFromBackup: Verb<'OnboardFromBackup'> = ({
  mnemonic,
  acknowledge_original_host_is_gone
}) => {
  if (getState().onboarded) {
    throw new RefusalWithReason(
      'already_onboarded',
      'this Manifold Fedimint Guardian has already been set up; a host is set up once'
    );
  }
  if (!acknowledge_original_host_is_gone) {
    throw new RefusalWithReason(
      'restore_not_acknowledged',
      'restore requires acknowledging that the original guardians are permanently offline'
    );
  }
  if (mnemonic.trim().split(/\s+/).length !== 12) {
    throw new RefusalWithReason('invalid_mnemonic', 'that is not a valid mnemonic phrase');
  }
  const state = getState();
  state.onboarded = true;
  // The daemon's counts come from the relay records behind the phrase, so they vary.
  // A fixed 2 / 1 could never produce the zero-seat screen a tester has to review.
  const { seats, formed } = RESTORE_COUNTS[state.restoreResult];
  // A restore recovers the fleet but not the offer, so it re-enters the wizard
  // at the authorization stage, exactly as install_restored_fleet records it.
  // Recovered seats floor the capacity the wizard may configure.
  state.onboarding = {
    ...state.onboarding,
    stage: 'holder_authorization',
    runtime: 'starting',
    minimum_max_seats: seats
  };
  return { onboarded: 'restored', seats, formed };
};

/** The operator runs this host without a badge. Nothing is retained, so the
 *  host stays unauthorized; a repeat at `initial_offer` finds the stage settled,
 *  as the daemon's does. */
const skipHolderAuthorization: Verb<'SkipHolderAuthorization'> = () => {
  const state = getState();
  if (!holderAuthorizationSkippable()) {
    throw new Error(
      'this network does not support setting up a Manifold Fedimint Guardian without a badge yet'
    );
  }
  if (state.onboarding.stage === 'holder_authorization') {
    state.onboarding = { ...state.onboarding, stage: 'initial_offer' };
  }
  return state.onboarding;
};

/** Guardian codes (SPEC-seat-grant). Issuing makes no decision about who
 *  redeems the code; the list records each one for display and revocation. */
const listSeatGrants: Verb<'ListSeatGrants'> = () => ({ grants: getState().seatGrants });

// Like the daemon: the label is taken as sent, 1 to 32 Unicode scalars.
const createSeatGrant: Verb<'CreateSeatGrant'> = ({ label }) => {
  if (label !== null) {
    const chars = [...label].length;
    if (chars === 0 || chars > 32) {
      throw new Error('a seat grant label is 1 to 32 characters');
    }
  }
  const state = getState();
  const grant_nonce = Array.from({ length: 64 }, () =>
    '0123456789abcdef'.charAt(Math.floor(Math.random() * 16))
  ).join('');
  const grant: SeatGrantEntry = {
    grant_nonce,
    label,
    issued_at: Math.floor(Date.now() / 1000),
    status: { state: 'unused', uri: mockSeatGrantUri(grant_nonce) }
  };
  state.seatGrants = [...state.seatGrants, grant];
  return grant;
};

/** Only an unused code can be revoked, and revoking a revoked one again
 *  succeeds: a used one already created its seat, which revoking would not
 *  remove. */
const revokeSeatGrant: Verb<'RevokeSeatGrant'> = ({ grant_nonce }) => {
  const state = getState();
  const grant = state.seatGrants.find((candidate) => candidate.grant_nonce === grant_nonce);
  if (!grant) throw new Error(`no seat grant ${grant_nonce}`);
  if (grant.status.state === 'used') {
    throw new Error('this seat grant is used; its seat stays until you decommission it');
  }
  const revoked: SeatGrantEntry = { ...grant, status: { state: 'revoked' } };
  state.seatGrants = state.seatGrants.map((candidate) =>
    candidate.grant_nonce === grant_nonce ? revoked : candidate
  );
  return revoked;
};

const onboardingHandlers: VerbTable<OnboardingVerbName> = {
  OnboardAsNew: onboardAsNew,
  OnboardFromBackup: onboardFromBackup
};

const fleetHandlers: VerbTable<Exclude<AdminRequestName, OnboardingVerbName>> = {
  ListSeats: listSeats,
  SeatStatus: seatStatus,
  DecommissionSeat: decommissionSeat,
  ListSeatGrants: listSeatGrants,
  CreateSeatGrant: createSeatGrant,
  RevokeSeatGrant: revokeSeatGrant,
  ReenrollTelemetry: reenrollTelemetry,
  GuardianLink: guardianLink,
  CreateGuardianLinkOffer: createGuardianLinkOffer,
  RevokeGuardianLink: revokeGuardianLink,
  TestGuardianLinkNotification: testGuardianLinkNotification,
  SupportChat: supportChat,
  SendSupportMessage: sendSupportMessage,
  MarkSupportRead: markSupportRead,
  ShowPlans: showPlans,
  SetPrice: setPrice,
  ShowCapacity: showCapacity,
  ShowSeatReadiness: showSeatReadiness,
  ShowGoingSeatPrice: showGoingSeatPrice,
  SetCapacity: setCapacity,
  SetDataBudget: setDataBudget,
  ListPaymentFederations: listPaymentFederations,
  PayoutDestination: payoutDestination,
  SetPayoutDestination: setPayoutDestination,
  SweepPaymentFees: sweepPaymentFees,
  PayoutStatus: payoutStatus,
  AwaitPayout: awaitPayout,
  ListPayouts: listPayouts,
  ConfirmEcashPayout: confirmEcashPayout,
  CancelEcashPayout: cancelEcashPayout,
  GuardianFees: guardianFees,
  CollectGuardianFees: collectGuardianFees,
  SweepGuardianFees: sweepGuardianFees,
  Onboarding: onboarding,
  RefreshHolderAuthorizations: refreshHolderAuthorizations,
  SkipHolderAuthorization: skipHolderAuthorization,
  ConfigureInitialOffer: configureInitialOffer,
  ShowMnemonic: showMnemonic
};

export const verbs: VerbTable<AdminRequestName> = { ...fleetHandlers, ...onboardingHandlers };

/** Verbs that change the world. The store persists only after these, so polling
 *  reads (SeatStatus, Onboarding) do not serialise the world on every tick. */
const mutatingVerbNames: readonly AdminRequestName[] = [
  'DecommissionSeat',
  'SetPrice',
  'SetPayoutDestination',
  'SweepPaymentFees',
  'CollectGuardianFees',
  'SweepGuardianFees',
  'ConfirmEcashPayout',
  'CancelEcashPayout',
  'OnboardAsNew',
  'OnboardFromBackup',
  'RefreshHolderAuthorizations',
  'SkipHolderAuthorization',
  'CreateSeatGrant',
  'RevokeSeatGrant',
  'ConfigureInitialOffer',
  'SetCapacity',
  'SetDataBudget',
  'SendSupportMessage',
  'MarkSupportRead',
  'CreateGuardianLinkOffer',
  'RevokeGuardianLink',
  'TestGuardianLinkNotification'
];

// Exposed over `string` because the caller holds a name read off the wire.
export const MUTATING_VERBS: ReadonlySet<string> = new Set(mutatingVerbNames);

/**
 * Every dispatchable `AdminRequest` variant, derived from the verb map so the
 * dev control panel's error-injection list cannot drift from what is routed.
 *
 * The map itself is checked against the Rust request inventory
 * (`@operator-ui/types/fixtures/mg_admin_requests.json`) in
 * `src/mocks/__tests__/verb-catalogue.test.ts`, so the mock can neither miss a
 * verb the daemon added nor keep answering one it deleted.
 */
export const adminMethods = Object.keys(verbs);

// AdminRequest is externally tagged: a unit variant is a bare string ("ShowPlans"), a
// struct variant is a single-key object ({"SeatStatus":{"seat_id":"x"}}) — mirrors
// crates/mg/core/src/admin.rs's dispatch(), one POST /api/admin route, not a
// per-method URL path.
export const parseRequest = (body: unknown): { method: string; payload: unknown } => {
  if (typeof body === 'string') return { method: body, payload: undefined };
  const method = Object.keys(body as object)[0];
  return { method, payload: (body as Record<string, unknown>)[method] };
};

export const isOnboardingVerb = (method: string): boolean => method in onboardingHandlers;

const isAdminVerb = (method: string): method is AdminRequestName => method in verbs;

/** What each unfinished stage answers, mirroring `Onboarding::answer`'s
 *  per-stage match arms: the cursor decides which verbs exist, and everything
 *  else is refused rather than answered out of order. The daemon's initial-offer
 *  stage does not serve the refresh — the retained authorization is settled —
 *  and no stage before `complete` serves a fleet verb. */
const STAGE_VERBS: Record<'holder_authorization' | 'initial_offer', ReadonlySet<string>> = {
  holder_authorization: new Set([
    'Onboarding',
    'RefreshHolderAuthorizations',
    'SkipHolderAuthorization',
    'ShowMnemonic',
    'OnboardAsNew',
    'OnboardFromBackup'
  ]),
  initial_offer: new Set([
    'Onboarding',
    'SkipHolderAuthorization',
    'ShowMnemonic',
    'ConfigureInitialOffer',
    'OnboardAsNew',
    'OnboardFromBackup'
  ])
};

/** The refusal every stage gives a verb it does not serve
 *  (`mg_core::onboarding::NotOnboarded`). */
const notOnboardedRefusal = (): AdminResult<unknown> => ({
  Err: {
    kind: 'not_onboarded',
    message:
      'this Manifold Fedimint Guardian has not been set up yet: run `admin onboard new` or `admin onboard restore`'
  }
});

/** The window between the durable final stage and the open fleet
 *  (`onboarding.rs::already_completed`): onboarding questions are settled, the
 *  fleet cannot answer yet, and `not_onboarded` here would send a finished
 *  browser back to the wizard's first screen. */
const startingRefusal = (): AdminResult<unknown> => ({
  Err: {
    kind: 'other',
    message:
      'this Manifold Fedimint Guardian has completed setup and is starting; its guardians are not open yet'
  }
});

const stageRefusal = (method: AdminRequestName): AdminResult<unknown> | null => {
  const state = getState();
  if (!state.onboarded) {
    return isOnboardingVerb(method) ? null : notOnboardedRefusal();
  }
  const { stage, runtime } = state.onboarding;
  if (stage === 'holder_authorization' || stage === 'initial_offer') {
    return STAGE_VERBS[stage].has(method) ? null : notOnboardedRefusal();
  }
  if (runtime === 'starting' && method !== 'Onboarding' && !isOnboardingVerb(method)) {
    return startingRefusal();
  }
  // Initial offer setup is settled; authorization can be refreshed again.
  if (method === 'ConfigureInitialOffer' || method === 'SkipHolderAuthorization') {
    return {
      Err: {
        kind: 'already_onboarded',
        message: 'this Manifold Fedimint Guardian has already been set up; a host is set up once'
      }
    };
  }
  return null;
};

/** The one place a payload stops being wire JSON and becomes a declared type.
 *  The daemon has serde here; the mock has this line, and nothing else in the
 *  file guesses at a field name. */
const answer = (method: AdminRequestName, payload: unknown): unknown =>
  verbs[method](payload as never);

export const dispatch = (body: unknown): AdminResult<unknown> => {
  const { method, payload } = parseRequest(body);

  const forced = getState().forcedErrors[method];
  if (forced) return { Err: { kind: 'other', message: forced } };

  if (!isAdminVerb(method)) {
    return {
      Err: {
        kind: 'unparsable_request',
        message: `unparsable admin request: unknown variant ${method}`
      }
    };
  }

  // The durable stage decides which verbs exist right now
  // (crates/mg/core/src/onboarding.rs::answer); a host mid-wizard has no
  // fleet, so every other verb says so rather than inventing an empty one.
  const refusal = stageRefusal(method);
  if (refusal) return refusal;

  try {
    return { Ok: answer(method, payload) };
  } catch (error) {
    return { Err: asAdminError(error) };
  }
};
