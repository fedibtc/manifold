import type {
  EcashPayoutsAvailability,
  FederationId,
  FeePolicy,
  GoingSeatPrice,
  GuardianLinkResponse,
  MonthlyDataBudget,
  OnboardingResponse,
  PaymentFederation,
  PayoutJobStatusResponse,
  ReadinessReport,
  Remittance,
  SeatGrantEntry,
  SeatGuardianFee,
  SeatReport,
  SeatSummary,
  SupportMessage
} from '@operator-ui/types';
import { mockStore } from '@/mocks/store';

/** The mutable fee ledger behind `GuardianFees`, `CollectGuardianFees` and
 *  `SweepGuardianFees` for one seat. `collectable_msat` is derived
 *  (staged + locked + idle), so it is not stored. */
export interface MockGuardianFees {
  federation_id: FederationId;
  /** Null for a federation whose metadata names none. */
  federation_name: string | null;
  remittance_account: string;
  staged_msat: number;
  locked_msat: number;
  idle_msat: number;
  collected_ecash_msat: number;
  /** Everything ever remitted to this seat, swept funds included. Stored rather
   *  than summed off `remittances`, because that list is a display window with a
   *  limit — the same reason the daemon carries it as its own scalar. */
  lifetime_remitted_msat: number;
  policy: FeePolicy;
  remittances: Remittance[];
}

export interface MockSeat extends SeatSummary {
  report: SeatReport;
  guardian_fee: SeatGuardianFee;
  /** Absent for a seat with no federation yet — `GuardianFees` errors on it,
   *  exactly as the daemon does before DKG. */
  fees?: MockGuardianFees;
}

/** What `OnboardFromBackup` reports having recovered. The daemon's own counts vary
 *  with the relay records behind the phrase; a fixed 2 / 1 could never produce the
 *  zero-seat screen. */
export type RestoreResultChoice = 'two-seats-one-formed' | 'two-seats-no-formed' | 'no-seats';

export const RESTORE_COUNTS: Record<RestoreResultChoice, { seats: number; formed: number }> = {
  'two-seats-one-formed': { seats: 2, formed: 1 },
  'two-seats-no-formed': { seats: 2, formed: 0 },
  'no-seats': { seats: 0, formed: 0 }
};

/** Where a recovery attempt loses its answer. Both failures happen at the HTTP
 *  boundary, never inside a verb: a lost response is not a daemon `{ Err }`, and
 *  the UI must be able to tell them apart. */
export type RestoreTransport = 'normal' | 'fail-before-dispatch' | 'fail-after-commit';

/** `expire-on-submit` applies to the NEXT OnboardFromBackup call only. Changing the
 *  control does not expire the session now, so the recovery form stays open until
 *  the tester submits it. */
export type RestoreSession = 'active' | 'expire-on-submit';

/** Fails the status check the unknown-result screen makes. Not a daemon `{ Err }`. */
export type OnboardingTransport = 'normal' | 'network-failure';

export interface MockState {
  /** Whether this host has been onboarded. A false value means only the
   *  onboarding verbs answer, mirroring crates/mg/core/src/onboarding.rs. */
  onboarded: boolean;
  seats: MockSeat[];
  paymentFederations: PaymentFederation[];
  /** The whole offer: millisatoshis per seat, or null for "not selling". */
  price: number | null;
  /** The one Lightning destination every revenue sweep leaves through. Null
   *  means the sweep verbs refuse rather than invent a payee. */
  payoutDestination: string | null;
  /** Every payout the fleet has made, of both methods, as `PayoutStatus`
   *  answers it. Kept in the world because an issued token is money the
   *  operator has not redeemed yet: it has to outlive a reload, as it outlives a
   *  daemon restart, and History lists the closed ones. */
  payouts: PayoutJobStatusResponse[];
  /** Whether new ecash payouts start, as Fedi's feature policy sets it. While
   *  `disabled` the sweep verbs refuse `method: "ecash"` as the daemon does;
   *  every other payout verb is unaffected. */
  ecashPayouts: EcashPayoutsAvailability;
  onboarding: OnboardingResponse;
  /** The operator's seat-admission ceiling (`offer_state.max_seats`), null
   *  when automatic: written by `ConfigureInitialOffer` and `SetCapacity`,
   *  read by `ShowCapacity`. */
  maxSeats: number | null;
  /** The CPU seat limit, null while the setup-payment policy sets no
   *  per-seat CPU budget. Read by `ShowCapacity`. */
  cpuMaxSeats: number | null;
  /** The disk seat limit, null while the daemon has not measured its data
   *  filesystem. Read by `ShowCapacity`. */
  diskMaxSeats: number | null;
  /** The seats the daemon has unlocked so far. Read by `ShowCapacity`. */
  unlockMaxSeats: number;
  /** The operator's monthly data answer (`offer_state.monthly_data_budget`):
   *  written by `ConfigureInitialOffer` and `SetDataBudget`, `not_set` on an
   *  MG set up before the question. */
  monthlyDataBudget: MonthlyDataBudget;
  /** The data per seat in GB a month: the publication's, or the default of 65. */
  seatMonthlyDataGb: number;
  /** The durable verdict that gates new seats, read by `ShowSeatReadiness`. */
  readyForNewSeats: boolean;
  /** The latest readiness run since the daemon started; null before one
   *  completes. */
  seatReadiness: ReadinessReport | null;
  /** What other guardians ask for a seat, read by `ShowGoingSeatPrice`. The
   *  daemon reads it only on a host without a badge, and answers null below
   *  three guardians. */
  goingSeatPrice: Omit<GoingSeatPrice, 'checked_at'> | null;
  /** Whether the deployment has a Fedi support key; false is production today. */
  supportAvailable: boolean;
  guardianLink: GuardianLinkResponse;
  /** The chat with Fedi support, oldest first, and the ids of the Fedi
   *  messages the operator has read. */
  supportMessages: Omit<SupportMessage, 'unread'>[];
  supportReadIds: string[];
  /** The guardian codes this MG issued, oldest first (SPEC-seat-grant). */
  seatGrants: SeatGrantEntry[];
  /** How many `Onboarding` status reads still answer `runtime: starting` after
   *  the final stage is durable. The daemon reports `starting` until its fleet
   *  opens; the mock has no fleet to open, so completion arms a fixed number of
   *  `starting` reads and the one after them answers `ready` — deterministic
   *  for tests, and the gate observes the same starting→ready order the daemon
   *  produces. */
  fleetOpensAfterReads: number;
  /** Whether the relay currently holds a holder authorization for this fleet.
   *  `RefreshHolderAuthorizations` reads it the way the daemon's fetch reads
   *  the relay: present is retained and advances the wizard stage, absent
   *  leaves the wizard waiting at the authorization step. */
  relayAuthorization: 'present' | 'absent';
  authMode: 'password' | 'trusted_proxy';
  /** Whether a password login has succeeded. Lives in state (not a module
   *  variable) so it persists with the world and a refresh does not bounce the
   *  operator back to the login screen. */
  sessionActive: boolean;
  password: string;
  latencyMs: number;
  forcedErrors: Partial<Record<string, string>>;
  restoreResult: RestoreResultChoice;
  restoreTransport: RestoreTransport;
  restoreSession: RestoreSession;
  onboardingTransport: OnboardingTransport;
}

export interface PatchInput {
  latencyMs?: number;
  authMode?: MockState['authMode'];
  path?: string;
  value?: unknown;
}

export const getState = (): MockState => mockStore.getWorld();

export const setState = (next: MockState): void => {
  Object.assign(mockStore.getWorld(), next);
  mockStore.persist();
  mockStore.notify();
};

const setByPath = (target: MockState, path: string, value: unknown): void => {
  const keys = path.split('.');
  const last = keys.pop();
  if (!last) return;
  let node: Record<string, unknown> = target as unknown as Record<string, unknown>;
  for (const key of keys) {
    const nextNode = node[key];
    if (typeof nextNode !== 'object' || nextNode === null) return;
    node = nextNode as Record<string, unknown>;
  }
  node[last] = value;
};

export const patchState = (patch: PatchInput): void => {
  const current = getState();
  if (patch.latencyMs !== undefined) current.latencyMs = patch.latencyMs;
  if (patch.authMode !== undefined) current.authMode = patch.authMode;
  if (patch.path !== undefined) setByPath(current, patch.path, patch.value);
  mockStore.persist();
  mockStore.notify();
};

/** Force a verb to answer `{ Err: message }`, or clear it with `null`. Shared by
 *  the dev panel and `window.__mockControl`, so both behave identically. */
export const setForcedError = (method: string, message: string | null): void => {
  const { forcedErrors } = getState();
  if (message === null) delete forcedErrors[method];
  else forcedErrors[method] = message;
  mockStore.persist();
  mockStore.notify();
};

export const resetState = (name?: string): void => {
  if (name === undefined) mockStore.reset();
  else mockStore.setScenario(name);
};
