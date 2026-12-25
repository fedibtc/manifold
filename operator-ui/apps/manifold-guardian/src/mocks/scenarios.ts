import type { ScenarioNote } from '@operator-ui/mock-devtools';
import type {
  EcashPayoutState,
  EcashPayoutStatus,
  HostPressure,
  LightningPayoutStatus,
  MgVersionReport,
  PayoutScope,
  SeatGrantEntry
} from '@operator-ui/types';
import { mockEcashToken } from '@/mocks/ecash-token';
import type { MockGuardianFees, MockSeat, MockState } from '@/mocks/state';
import { walletStatus } from '@/mocks/wallet-status';
import { MOCK_HOLDER_PUBKEY, MOCK_SERVICE_NOSTR_PUBKEY } from '@/mocks/world/keys';

const SEAT_PRICE_MSAT = 50_000_000;

const FEDERATION_A = 'fed1aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa';
const FEDERATION_B = 'fed1bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb';
const FEDERATION_EMPTY = 'fed1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq';

const DAY_MS = 86_400_000;
// Fixed clock so seat-sale day buckets and remittance timestamps are stable
// across runs — the Overview groups by day, and a moving "today" makes an
// e2e assertion on a bucket label flaky.
const NOW_MS = 1_753_600_000_000;

// `current` is the workspace version the daemon reports from CARGO_PKG_VERSION.
// The default is the healthy case: a publication has been admitted and names the
// running release.
const version = (overrides: Partial<MgVersionReport> = {}): MgVersionReport => ({
  current: '0.1.0',
  latest: '0.1.0',
  update_required: false,
  security_update: false,
  ...overrides
});

// A fixed instant, so a scenario renders the same "last read" line on every run.
// Kept plausibly recent: a mock dashboard showing a check from last year reads as
// a bug to whoever is reviewing the screen.
const LAST_READ_AT = 1_786_000_000;

// The daemon read the relay and found nothing: the ordinary state of a fleet
// waiting for a holder to sign.
const notObserved: MockState['onboarding']['nostr'] = {
  state: 'not_observed',
  checked_at: LAST_READ_AT
};

const authorizationObserved: MockState['onboarding']['nostr'] = {
  state: 'authorization_observed',
  authorizations: 1,
  holders: [MOCK_HOLDER_PUBKEY],
  checked_at: LAST_READ_AT
};

const onboarding = (
  nostr: MockState['onboarding']['nostr'] = notObserved,
  fman_version: MgVersionReport = version()
): MockState['onboarding'] => ({
  stage: 'complete',
  runtime: 'ready',
  // fman_name and service_pubkey are the values the retired express scenario
  // carried, so the two mock surfaces do not disagree across the migration. The
  // nostr key is not: the express fixture held an npub, which no daemon response
  // can produce.
  fman_name: 'mutual-hamster',
  service_pubkey: '02a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f9',
  service_nostr_pubkey: MOCK_SERVICE_NOSTR_PUBKEY,
  nostr,
  // As in development and staging; the '-production' scenarios turn it off.
  badgeless_mg: true,
  fman_version
});

const authorized = onboarding(authorizationObserved);

// The setup-payment policy's default maximums.
const DEFAULT_MAX_PRESSURE: HostPressure = {
  cpu: { '6h': 150, '3.5d': 100 },
  io: { '6h': 250, '3.5d': 150 },
  memory: { '6h': 700, '3.5d': 700 }
};

// `checked_at_ms` is restamped on every read by the ShowSeatReadiness verb.
// What other guardians ask: 25,000 sats a seat, the median of seven.
const GOING_SEAT_PRICE: MockState['goingSeatPrice'] = {
  price_msats: 25_000_000,
  guardians: 7
};

const READY: MockState['seatReadiness'] = {
  checked_at_ms: LAST_READ_AT * 1000,
  relay: 'pass',
  discovery: 'pass',
  bitcoin: 'pass',
  version: 'pass',
  pressure: 'pass',
  host_pressure: {
    cpu: { '6h': 41, '3.5d': 52 },
    io: { '6h': 14, '3.5d': 11 },
    memory: { '6h': 63, '3.5d': 47 }
  },
  max_host_pressure: DEFAULT_MAX_PRESSURE,
  ordering_latency: 'pass',
  ordering_latency_6h_ms: 1400,
  max_ordering_latency_6h_ms: 5000,
  uptime: 'pass',
  uptime_comparison: {
    scores: { '1d': 1000, '7d': 998, '30d': 991 },
    minimums: { '1d': 700, '7d': 900, '30d': 930 },
    wait_secs: { '1d': 0, '7d': 0, '30d': 0 }
  },
  uptime_history_wait_secs: 0
};

const fees = (overrides: Partial<MockGuardianFees> = {}): MockGuardianFees => ({
  federation_id: FEDERATION_A,
  federation_name: 'Riverside Savings Circle',
  remittance_account: '{"id":"acct1mockguardianfeeaccount"}',
  staged_msat: 0,
  locked_msat: 0,
  idle_msat: 0,
  collected_ecash_msat: 0,
  lifetime_remitted_msat: 0,
  policy: {
    configured: true,
    send_ppm: 1_000,
    recipients: '{"v":1,"recipients":[{"account":"acct1mockguardianfeeaccount","weight":1}]}',
    share_matches_policy: true,
    our_weight: 1,
    total_weight: 4
  },
  remittances: [],
  ...overrides
});

const remittance = (amount_msat: number, daysAgo: number, txid: string) => ({
  amount_msat,
  txid,
  remitted_at_unix: Math.floor((NOW_MS - daysAgo * DAY_MS) / 1000),
  total_msat: amount_msat * 4,
  breakdown: [
    { module: 'ln', direction: 'incoming', amount_msat: Math.floor(amount_msat * 0.7) },
    { module: 'wallet', direction: 'outgoing', amount_msat: Math.ceil(amount_msat * 0.3) }
  ]
});

const seat = (overrides: Partial<MockSeat> & Pick<MockSeat, 'seat_id' | 'report'>): MockSeat => ({
  fi_id: 'fi_02aa11bb22cc33dd44ee55ff66aa77bb88cc99dd00ee11ff22aa33bb44cc55dd',
  plan: { InfiniteBestEffort: { price_msats: SEAT_PRICE_MSAT } },
  created_at_ms: NOW_MS - 3 * DAY_MS,
  payment_claim: { state: 'success', at_ms: NOW_MS - 3 * DAY_MS },
  completion_callback: { state: 'not_configured' },
  decommissioned: false,
  backup: { published_at_ms: NOW_MS - DAY_MS, archive_confirmed: true },
  seat_grant: null,
  guardian_fee: {
    remittance_account: '{"id":"acct1mockguardianfeeaccount"}',
    share_matches_policy: true,
    send_ppm: 1_000,
    our_weight: 1,
    total_weight: 4
  },
  fees: fees(),
  ...overrides
});

/** A seat that has no federation yet: both fee surfaces report why rather than
 *  inventing a zero. Mirrors admin.rs::seat_guardian_fee_json before DKG. */
const preFormationSeat = (
  overrides: Partial<MockSeat> & Pick<MockSeat, 'seat_id' | 'report'>
): MockSeat =>
  seat({
    guardian_fee: {
      remittance_account: '{"id":"acct1mockguardianfeeaccount"}',
      policy_error: 'seat has no federation yet'
    },
    fees: undefined,
    ...overrides
  });

const runningSeat = (seat_id: string, invite: string) =>
  seat({
    seat_id,
    report: { state: 'active', health: 'healthy', phase: 'running', invite_code: invite }
  });

// Guardian codes (SPEC-seat-grant). The URI has the shape the MG shares; its
// key, payload and signature are placeholders that no FA would accept.
export const mockSeatGrantUri = (grantNonce: string) =>
  `manifold:seat-grant?v=1&env=development&node=mocknode7f3c19e4b6d02581cae37b90f4d6152ce8b41a09d7e3f26b5c08d419e2a6f3b&key=02a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f9&grant=${grantNonce}&sig=mock`;

const grant = (
  grant_nonce: string,
  label: string | null,
  issuedDaysAgo: number,
  status: SeatGrantEntry['status']
): SeatGrantEntry => ({
  grant_nonce,
  label,
  // Relative to the real clock, like a code the operator just made.
  issued_at: Math.floor((Date.now() - issuedDaysAgo * DAY_MS) / 1000),
  status
});

const GRANT_SEAT_ID = 'seat-code-cedar-01';
const LISBON_NONCE = 'a9c42e7d0b1f5836c4a2e9d70b1f58364a2e9d70b1f58364c4a2e9d70b1f5836';
const UNLABELLED_NONCE = '5e81d03c7a9f2b64e81d03c7a9f2b645e81d03c7a9f2b64e81d03c7a9f2b6401';
const CEDAR_NONCE = 'c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2';
const REVOKED_NONCE = '0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0';

// Oldest first, as the MG lists them: one revoked, one used for a running
// seat, two waiting.
const issuedGrants = (): SeatGrantEntry[] => [
  grant(REVOKED_NONCE, 'Test with Bob', 12, { state: 'revoked' }),
  grant(CEDAR_NONCE, 'Cedar family federation', 6, { state: 'used', seat_id: GRANT_SEAT_ID }),
  grant(UNLABELLED_NONCE, null, 2, { state: 'unused', uri: mockSeatGrantUri(UNLABELLED_NONCE) }),
  grant(LISBON_NONCE, 'Lisbon meetup', 0, { state: 'unused', uri: mockSeatGrantUri(LISBON_NONCE) })
];

// A seat a guardian code created: free whatever the public price, and never
// paid, so it is no sale.
const grantSeat = () =>
  seat({
    seat_id: GRANT_SEAT_ID,
    plan: { InfiniteBestEffort: { price_msats: 0 } },
    payment_claim: { state: 'not_paid' },
    seat_grant: { grant_nonce: CEDAR_NONCE, label: 'Cedar family federation' },
    report: {
      state: 'active',
      health: 'healthy',
      phase: 'running',
      invite_code: 'fed1cedar00000000000000000000000000000000000000000000000000000000'
    }
  });

const noAuthorization: MockState['onboarding']['nostr'] = { state: 'checking' };

const base = (): Pick<
  MockState,
  | 'onboarded'
  | 'authMode'
  | 'sessionActive'
  | 'password'
  | 'latencyMs'
  | 'forcedErrors'
  | 'restoreResult'
  | 'restoreTransport'
  | 'restoreSession'
  | 'onboardingTransport'
  | 'payoutDestination'
  | 'payouts'
  | 'ecashPayouts'
  | 'relayAuthorization'
  | 'maxSeats'
  | 'cpuMaxSeats'
  | 'diskMaxSeats'
  | 'unlockMaxSeats'
  | 'monthlyDataBudget'
  | 'seatMonthlyDataGb'
  | 'readyForNewSeats'
  | 'seatReadiness'
  | 'goingSeatPrice'
  | 'guardianLink'
  | 'supportAvailable'
  | 'supportMessages'
  | 'supportReadIds'
  | 'fleetOpensAfterReads'
  | 'seatGrants'
> => ({
  onboarded: true,
  maxSeats: 3,
  // The setup-payment policy sets no per-seat CPU budget, so CPU sets no limit.
  cpuMaxSeats: null,
  // As in local end-to-end tests, which do not measure the data filesystem.
  diskMaxSeats: null,
  // A host that has run long enough to unlock more seats than any other
  // limit allows.
  unlockMaxSeats: 12,
  // An MG set up before the question, as every upgrade from 0.1.15 is.
  monthlyDataBudget: 'not_set',
  // The built-in default while the publication states no figure.
  seatMonthlyDataGb: 65,
  readyForNewSeats: true,
  seatReadiness: READY,
  // A host with a badge does not read it.
  goingSeatPrice: null,
  guardianLink: { availability: 'ready', link: null, offer: null },
  supportAvailable: true,
  supportMessages: [],
  supportReadIds: [],
  seatGrants: [],
  fleetOpensAfterReads: 0,
  relayAuthorization: 'present',
  payoutDestination: 'operator@example.com',
  payouts: [],
  ecashPayouts: 'enabled',
  authMode: 'password',
  sessionActive: false,
  password: 'test-password',
  latencyMs: 0,
  forcedErrors: {},
  restoreResult: 'two-seats-one-formed',
  restoreTransport: 'normal',
  restoreSession: 'active',
  onboardingTransport: 'normal'
});

const fediAppWorld = (guardianLink: MockState['guardianLink']): MockState => ({
  ...base(),
  seats: [],
  paymentFederations: [],
  price: null,
  onboarding: authorized,
  guardianLink
});

// A phone that asks the MG for alerts itself, as every new link does.
const mockPhone = (): NonNullable<MockState['guardianLink']['link']> => {
  const now = Math.floor(Date.now() / 1000);
  return {
    device_label: 'iPhone 15',
    linked_at: now - 86_400,
    last_notified_at: null,
    last_checked_at: now - 1_800,
    notified_reasons: ['uptime_check_failed', 'support_message'],
    delivery: { state: 'pull', reason: null }
  };
};

// A phone linked by an app from before asking: the MG pushes to its hook.
const mockPushedPhone = (): NonNullable<MockState['guardianLink']['link']> => {
  const now = Math.floor(Date.now() / 1000);
  return {
    device_label: 'Pixel 8',
    linked_at: now - 86_400,
    last_notified_at: now - 600,
    last_checked_at: null,
    notified_reasons: ['uptime_check_failed', 'support_message'],
    delivery: { state: 'active', reason: null }
  };
};

// Deliberately not a real offer or secret; only the mock phone can consume it.
export const mockGuardianLinkOffer = () => ({
  uri: 'manifold:guardian-link?v=1&fman=mock-fman&node=mock-node&env=development&secret=mock-only',
  expires_at: Math.floor(Date.now() / 1000) + 600
});

const HOUR_MS = 3_600_000;
const FEDERATION_C = 'fed1cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc';

const paymentScope = (federation_id: string): PayoutScope => ({
  kind: 'payment_federation',
  federation_id
});

const EARNING_SEAT_SCOPE: PayoutScope = {
  kind: 'guardian_fee',
  federation_id: FEDERATION_A,
  seat_id: 'seat-earning-01',
  invite_code: 'fed1earning0000000000000000000000000000000000000000000000000000'
};

/** A Lightning payout of `balanceMsat`, started `agoMs` before now. */
const lightningPayout = (
  request_id: string,
  scope: PayoutScope,
  balanceMsat: number,
  state: 'succeeded' | 'failed_or_refunded' | 'unknown',
  agoMs: number
): LightningPayoutStatus => {
  const sent = walletStatus(balanceMsat).economically_sweepable_recipient_msat ?? 0;
  const operation_id = `op_lnpay_${request_id}`;
  return {
    job: {
      request_id,
      scope,
      method: 'lightning',
      destination: 'operator@example.com',
      operation: {
        operation_id,
        amount_msat: sent,
        capped: null,
        committed_at_ms: NOW_MS - agoMs,
        confirmed_at_ms: null
      },
      created_at_ms: NOW_MS - agoMs
    },
    payout: {
      operation_id,
      rail: 'lnv2',
      state,
      recipient_amount_msat: sent,
      contract_amount_msat: balanceMsat,
      encumbered_msat: 0,
      has_active_state_machines: false
    }
  };
};

/** An ecash payout of `amountMsat` in `ecash`, issued `agoMs` before now and
 *  marked redeemed at `confirmedAtMs`. */
const ecashPayout = (
  request_id: string,
  scope: PayoutScope,
  amountMsat: number,
  ecash: EcashPayoutState,
  agoMs: number,
  confirmedAtMs: number | null = null
): EcashPayoutStatus => ({
  job: {
    request_id,
    scope,
    method: 'ecash',
    operation: {
      operation_id: `op_ecash_${request_id}`,
      amount_msat: amountMsat,
      capped: null,
      committed_at_ms: NOW_MS - agoMs,
      confirmed_at_ms: confirmedAtMs
    },
    created_at_ms: NOW_MS - agoMs
  },
  ecash
});

// `satisfies` keeps the keys literal, so notes must cover exactly this set.
const earningsWorld = (): MockState => ({
  ...base(),
  seats: [
    seat({
      seat_id: 'seat-earning-01',
      created_at_ms: NOW_MS - 5 * DAY_MS,
      payment_claim: { state: 'success', at_ms: NOW_MS - 5 * DAY_MS },
      report: {
        state: 'active',
        health: 'healthy',
        phase: 'running',
        invite_code: 'fed1earning0000000000000000000000000000000000000000000000000000'
      },
      fees: fees({
        staged_msat: 12_000_000,
        locked_msat: 3_000_000,
        idle_msat: 1_000_000,
        collected_ecash_msat: 8_000_000,
        // More than the three remittances below add up to, and more than the
        // pool holds: earlier money has already been swept out. A total read
        // off the window would be short by the difference.
        lifetime_remitted_msat: 41_500_000,
        remittances: [
          remittance(6_000_000, 0, 'txid-earning-today'),
          remittance(4_000_000, 1, 'txid-earning-yesterday'),
          remittance(6_000_000, 4, 'txid-earning-older')
        ]
      })
    }),
    seat({
      seat_id: 'seat-earning-02',
      created_at_ms: NOW_MS - DAY_MS,
      payment_claim: { state: 'success', at_ms: NOW_MS - DAY_MS },
      report: {
        state: 'active',
        health: 'healthy',
        phase: 'running',
        invite_code: 'fed1earning1111111111111111111111111111111111111111111111111111'
      },
      fees: fees({
        federation_id: FEDERATION_B,
        // A federation whose metadata gives no name: its fee rows fall back to
        // the federation id.
        federation_name: null,
        staged_msat: 2_000_000,
        idle_msat: 500_000,
        collected_ecash_msat: 0,
        lifetime_remitted_msat: 2_500_000,
        remittances: [remittance(2_500_000, 0, 'txid-earning-second')]
      })
    }),
    seat({
      seat_id: 'seat-unpaid-01',
      created_at_ms: NOW_MS - 2 * DAY_MS,
      payment_claim: { state: 'already_spent', at_ms: NOW_MS - 2 * DAY_MS },
      report: { state: 'active', health: 'healthy', phase: 'dkg_in_progress' }
    })
  ],
  paymentFederations: [
    {
      federation_id: FEDERATION_A,
      accepted: true,
      receivable: true,
      wallet: walletStatus(150_000_000)
    },
    {
      federation_id: FEDERATION_B,
      accepted: false,
      receivable: false,
      wallet: walletStatus(12_000_000)
    }
  ],
  price: SEAT_PRICE_MSAT,
  onboarding: authorized
});

const builders = {
  'fedi-app-disabled': () => fediAppWorld({ availability: 'disabled', link: null, offer: null }),
  'fedi-app-unlinked': () => fediAppWorld({ availability: 'ready', link: null, offer: null }),
  'fedi-app-offer': () =>
    fediAppWorld({ availability: 'ready', link: null, offer: mockGuardianLinkOffer() }),
  'fedi-app-active': () => fediAppWorld({ availability: 'ready', link: mockPhone(), offer: null }),
  'fedi-app-awaiting-check': () =>
    fediAppWorld({
      availability: 'ready',
      link: {
        ...mockPhone(),
        linked_at: Math.floor(Date.now() / 1000) - 60,
        last_checked_at: null,
        notified_reasons: []
      },
      offer: null
    }),
  'fedi-app-pushed': () =>
    fediAppWorld({ availability: 'ready', link: mockPushedPhone(), offer: null }),
  'fedi-app-inactive': () =>
    fediAppWorld({
      availability: 'ready',
      link: { ...mockPushedPhone(), delivery: { state: 'inactive', reason: null } },
      offer: null
    }),
  'fedi-app-terminal': () =>
    fediAppWorld({
      availability: 'ready',
      link: {
        ...mockPushedPhone(),
        delivery: { state: 'terminal', reason: 'hook_expired_or_revoked' }
      },
      offer: null
    }),
  'fedi-app-relinking': () =>
    fediAppWorld({
      availability: 'ready',
      link: {
        ...mockPushedPhone(),
        delivery: { state: 'terminal', reason: 'hook_expired_or_revoked' }
      },
      offer: mockGuardianLinkOffer()
    }),
  'fresh-fleet': () => ({
    ...base(),
    seats: [],
    paymentFederations: [],
    price: null,
    onboarding: authorized
  }),
  'not-onboarded': () => ({
    ...base(),
    onboarded: false,
    seats: [],
    paymentFederations: [],
    price: null,
    // A host that has never onboarded has admitted no setup-payment publication,
    // so there is no latest release to compare against yet.
    onboarding: onboarding({ state: 'checking' }, version({ latest: null }))
  }),
  // A completed relay read found no approval: the host runs without a badge.
  'awaiting-authorization': () => ({
    ...base(),
    relayAuthorization: 'absent',
    seats: [],
    paymentFederations: [],
    price: null,
    onboarding: onboarding()
  }),
  'setup-awaiting-authorization': () => ({
    ...base(),
    seats: [],
    paymentFederations: [],
    price: null,
    onboarding: {
      ...onboarding(),
      stage: 'holder_authorization',
      runtime: 'starting',
      minimum_max_seats: 0
    }
  }),
  // A network where the bring-your-own-guardians flag is off: no badgeless path.
  'setup-awaiting-authorization-production': () => ({
    ...base(),
    seats: [],
    paymentFederations: [],
    price: null,
    onboarding: {
      ...onboarding(),
      stage: 'holder_authorization',
      runtime: 'starting',
      minimum_max_seats: 0,
      badgeless_mg: false
    }
  }),
  'setup-initial-offer': () => ({
    ...base(),
    seats: [],
    paymentFederations: [],
    price: null,
    onboarding: {
      ...authorized,
      stage: 'initial_offer',
      runtime: 'starting',
      minimum_max_seats: 0
    }
  }),
  // No stored authorization and no relay read since startup: an operator who
  // has not asked for a read yet, so the host runs without a badge.
  'authorization-checking': () => ({
    ...base(),
    relayAuthorization: 'absent',
    seats: [],
    paymentFederations: [],
    price: null,
    onboarding: onboarding({ state: 'checking' })
  }),
  // The relay refused the read. Distinct from an absent authorization: the fleet
  // may or may not be authorized, and the operator is the one who can act.
  'authorization-relay-error': () => ({
    ...base(),
    relayAuthorization: 'absent',
    seats: [],
    paymentFederations: [],
    price: null,
    onboarding: onboarding({
      state: 'relay_error',
      error: 'connect to the configured nostr relay failed: connection refused'
    })
  }),
  'authorization-observed': () => ({
    ...base(),
    seats: [],
    paymentFederations: [],
    price: null,
    onboarding: authorized
  }),
  // A badged host where the bring-your-own-guardians flag is off: no guardian
  // codes.
  'authorization-observed-production': () => ({
    ...base(),
    seats: [],
    paymentFederations: [],
    price: null,
    onboarding: { ...authorized, badgeless_mg: false }
  }),
  'authorization-read-error': () => ({
    ...base(),
    seats: [],
    paymentFederations: [],
    price: null,
    onboarding: onboarding(),
    // The relay read failed. The screen must show the error rather than claim the
    // fleet is waiting — those are different facts, and BE-FMAN-AUTH-001 is what
    // would let the daemon distinguish them itself.
    forcedErrors: { Onboarding: 'relay query failed: connection reset' }
  }),
  'mg-update-required': () => ({
    ...base(),
    seats: [],
    paymentFederations: [],
    price: null,
    onboarding: onboarding(
      authorizationObserved,
      version({ latest: '0.2.0', update_required: true })
    )
  }),
  'guardian-codes-empty': () => ({
    ...base(),
    seats: [],
    paymentFederations: [],
    price: SEAT_PRICE_MSAT,
    onboarding: authorized
  }),
  // One sold seat beside the seat a code gave away: only the sold one earns.
  'guardian-codes-list': () => ({
    ...base(),
    seats: [
      runningSeat(
        'seat-running-01',
        'fed1running0000000000000000000000000000000000000000000000000000'
      ),
      grantSeat()
    ],
    paymentFederations: [
      {
        federation_id: FEDERATION_A,
        accepted: true,
        receivable: true,
        wallet: walletStatus(SEAT_PRICE_MSAT)
      }
    ],
    price: SEAT_PRICE_MSAT,
    onboarding: authorized,
    seatGrants: issuedGrants()
  }),
  // The same codes after the bring-your-own-guardians flag turned off: the
  // unused ones stay to view and revoke, and no new one can be created.
  'guardian-codes-list-production': () => ({
    ...base(),
    seats: [grantSeat()],
    paymentFederations: [],
    price: SEAT_PRICE_MSAT,
    onboarding: { ...authorized, badgeless_mg: false },
    seatGrants: issuedGrants()
  }),
  // Every seat this host can take is taken: a code still issues, but no FA can
  // use one until a seat frees up or the limit rises.
  'guardian-codes-no-free-seats': () => ({
    ...base(),
    seats: [grantSeat()],
    paymentFederations: [],
    price: SEAT_PRICE_MSAT,
    maxSeats: 1,
    onboarding: authorized,
    seatGrants: issuedGrants()
  }),
  // Set up without a badge: no stored authorization, no price, seats only
  // through guardian codes.
  'badgeless-ready': () => ({
    ...base(),
    relayAuthorization: 'absent',
    seats: [grantSeat()],
    paymentFederations: [],
    price: null,
    onboarding: onboarding(noAuthorization),
    seatGrants: issuedGrants(),
    goingSeatPrice: GOING_SEAT_PRICE
  }),
  // Fewer than three guardians advertise, so there is no going price.
  'badgeless-codes-empty': () => ({
    ...base(),
    relayAuthorization: 'absent',
    seats: [],
    paymentFederations: [],
    price: null,
    onboarding: onboarding(noAuthorization)
  }),
  'badgeless-no-free-seats': () => ({
    ...base(),
    relayAuthorization: 'absent',
    seats: [grantSeat()],
    paymentFederations: [],
    price: null,
    maxSeats: 1,
    onboarding: onboarding(noAuthorization),
    seatGrants: issuedGrants(),
    goingSeatPrice: GOING_SEAT_PRICE
  }),
  'seats-empty': () => ({
    ...base(),
    seats: [],
    paymentFederations: [
      {
        federation_id: FEDERATION_EMPTY,
        accepted: true,
        receivable: true,
        wallet: walletStatus(0)
      }
    ],
    price: SEAT_PRICE_MSAT,
    onboarding: authorized
  }),
  'seats-mixed': () => ({
    ...base(),
    seats: [
      runningSeat(
        'seat-running-01',
        'fed1running0000000000000000000000000000000000000000000000000000'
      ),
      preFormationSeat({
        seat_id: 'seat-dkg-01',
        payment_claim: { state: 'pending' },
        report: { state: 'active', health: 'healthy', phase: 'dkg_in_progress' }
      }),
      preFormationSeat({
        seat_id: 'seat-created-01',
        payment_claim: { state: 'success', at_ms: NOW_MS - 2 * DAY_MS },
        report: { state: 'active', health: 'unavailable', phase: 'created' }
      }),
      seat({
        seat_id: 'seat-decommissioned-01',
        decommissioned: true,
        report: { state: 'decommissioned', at_ms: NOW_MS - DAY_MS }
      })
    ],
    paymentFederations: [
      {
        federation_id: FEDERATION_A,
        accepted: true,
        receivable: true,
        wallet: walletStatus(250_000_000)
      }
    ],
    price: SEAT_PRICE_MSAT,
    onboarding: authorized
  }),
  'seat-unavailable': () => ({
    ...base(),
    seats: [
      seat({
        seat_id: 'seat-unavailable-01',
        report: {
          state: 'active',
          health: 'unavailable',
          phase: 'running',
          invite_code: 'fed1unavailable00000000000000000000000000000000000000000000000'
        }
      })
    ],
    paymentFederations: [
      {
        federation_id: FEDERATION_A,
        accepted: true,
        receivable: true,
        wallet: walletStatus(100_000_000)
      }
    ],
    price: SEAT_PRICE_MSAT,
    onboarding: authorized
  }),
  'seats-transferred': () => ({
    ...base(),
    seats: [
      runningSeat(
        'seat-running-01',
        'fed1running0000000000000000000000000000000000000000000000000000'
      ),
      runningSeat(
        'seat-running-02',
        'fed1running1111111111111111111111111111111111111111111111111111'
      ),
      seat({
        seat_id: 'seat-transferred-01',
        report: { state: 'active', health: 'unavailable', phase: 'Transferred' }
      }),
      seat({
        seat_id: 'seat-removed-01',
        backup: null,
        report: { state: 'active', health: 'unavailable', phase: 'Removed' }
      }),
      preFormationSeat({
        seat_id: 'seat-incoming-01',
        report: { state: 'active', health: 'unavailable', phase: 'AwaitingTransfer' }
      })
    ],
    paymentFederations: [
      {
        federation_id: FEDERATION_A,
        accepted: true,
        receivable: true,
        wallet: walletStatus(250_000_000)
      }
    ],
    price: SEAT_PRICE_MSAT,
    onboarding: authorized
  }),
  'wallet-not-receivable': () => ({
    ...base(),
    seats: [
      runningSeat(
        'seat-running-01',
        'fed1running0000000000000000000000000000000000000000000000000000'
      )
    ],
    paymentFederations: [
      {
        federation_id: FEDERATION_A,
        accepted: true,
        receivable: false,
        wallet: walletStatus(40_000_000)
      }
    ],
    price: SEAT_PRICE_MSAT,
    onboarding: authorized
  }),
  'wallet-recovering': () => ({
    ...base(),
    seats: [
      runningSeat(
        'seat-running-01',
        'fed1running0000000000000000000000000000000000000000000000000000'
      )
    ],
    paymentFederations: [
      {
        federation_id: FEDERATION_A,
        accepted: true,
        receivable: false,
        wallet: { ...walletStatus(null), recovering: true }
      }
    ],
    price: SEAT_PRICE_MSAT,
    onboarding: authorized
  }),
  'offer-without-payments': () => ({
    ...base(),
    seats: [],
    paymentFederations: [],
    price: SEAT_PRICE_MSAT,
    onboarding: authorized
  }),
  // Fedi wrote first after seeing an outage in telemetry; its latest reply is
  // unread, so the sidebar counts it.
  'support-conversation': () => ({
    ...base(),
    seats: [],
    paymentFederations: [],
    price: SEAT_PRICE_MSAT,
    onboarding: authorized,
    supportMessages: [
      {
        id: 'a'.repeat(64),
        author: 'fedi' as const,
        body: 'Hi, this is guardian support. Our telemetry shows one of your guardians has not answered for 20 minutes. Is the host online?',
        created_at: LAST_READ_AT - 7_200
      },
      {
        id: 'b'.repeat(64),
        author: 'operator' as const,
        body: 'The box rebooted after a power cut. It is back now, but the seat still shows as starting.',
        created_at: LAST_READ_AT - 3_600
      },
      {
        id: 'c'.repeat(64),
        author: 'fedi' as const,
        body: 'Thanks. Please restart the seat from the Seats page and tell us what it shows.',
        created_at: LAST_READ_AT - 600
      }
    ],
    supportReadIds: ['a'.repeat(64)]
  }),
  // This deployment has no Fedi support key.
  'support-unavailable': () => ({
    ...base(),
    seats: [],
    paymentFederations: [],
    price: SEAT_PRICE_MSAT,
    onboarding: authorized,
    supportAvailable: false
  }),
  'not-ready-for-seats': () => ({
    ...base(),
    seats: [],
    paymentFederations: [],
    price: null,
    onboarding: authorized,
    readyForNewSeats: false,
    seatReadiness: {
      ...READY,
      discovery: 'discovery_record_missing',
      bitcoin: 'bitcoin_syncing'
    }
  }),
  // The published policy requires a newer release than this host runs.
  'version-too-old': () => ({
    ...base(),
    seats: [],
    paymentFederations: [],
    price: SEAT_PRICE_MSAT,
    onboarding: authorized,
    readyForNewSeats: false,
    seatReadiness: {
      ...READY,
      version: 'mg_version_too_old'
    }
  }),
  // The host has been busy on CPU for days: its 6-hour average is within its
  // maximum, but the 3.5-day one is not.
  'host-pressure-high': () => ({
    ...base(),
    seats: [],
    paymentFederations: [],
    price: SEAT_PRICE_MSAT,
    onboarding: authorized,
    readyForNewSeats: false,
    seatReadiness: {
      ...READY,
      pressure: 'host_pressure_3_5d_high',
      host_pressure: {
        cpu: { '6h': 128, '3.5d': 117 },
        io: { '6h': 21, '3.5d': 18 },
        memory: { '6h': 63, '3.5d': 47 }
      }
    }
  }),
  // This host has been swapping for hours: its 6-hour memory average is over the maximum, while
  // CPU and disk are calm.
  'host-memory-pressure-high': () => ({
    ...base(),
    seats: [],
    paymentFederations: [],
    price: SEAT_PRICE_MSAT,
    onboarding: authorized,
    readyForNewSeats: false,
    seatReadiness: {
      ...READY,
      pressure: 'host_pressure_6h_high',
      host_pressure: {
        cpu: { '6h': 41, '3.5d': 52 },
        io: { '6h': 14, '3.5d': 11 },
        memory: { '6h': 742, '3.5d': 512 }
      }
    }
  }),
  // Other software on this host keeps its disk busy, so its guardians take 6.2 seconds on average
  // to get their own consensus items ordered, while the MG's own pressure looks calm.
  'ordering-latency-high': () => ({
    ...base(),
    seats: [
      runningSeat(
        'seat-running-01',
        'fed1running0000000000000000000000000000000000000000000000000000'
      )
    ],
    paymentFederations: [],
    price: SEAT_PRICE_MSAT,
    onboarding: authorized,
    readyForNewSeats: false,
    seatReadiness: {
      ...READY,
      ordering_latency: 'ordering_latency_high',
      ordering_latency_6h_ms: 6200
    }
  }),
  'cpu-limited': () => ({
    ...base(),
    maxSeats: null,
    seats: [],
    paymentFederations: [],
    price: SEAT_PRICE_MSAT,
    onboarding: authorized,
    cpuMaxSeats: 2
  }),
  'disk-limited': () => ({
    ...base(),
    maxSeats: null,
    seats: [],
    paymentFederations: [],
    price: SEAT_PRICE_MSAT,
    onboarding: authorized,
    diskMaxSeats: 6
  }),
  'unlock-limited': () => ({
    ...base(),
    maxSeats: null,
    seats: [],
    paymentFederations: [],
    price: SEAT_PRICE_MSAT,
    onboarding: authorized,
    unlockMaxSeats: 3
  }),
  'uptime-low': () => ({
    ...base(),
    seats: [],
    paymentFederations: [],
    price: null,
    onboarding: authorized,
    readyForNewSeats: false,
    seatReadiness: {
      ...READY,
      uptime: 'uptime_7d_low',
      uptime_comparison: {
        scores: { '1d': 887, '7d': 899, '30d': 935 },
        minimums: { '1d': 700, '7d': 900, '30d': 930 },
        wait_secs: { '1d': 0, '7d': 3000, '30d': 0 }
      }
    }
  }),
  'uptime-history-short': () => ({
    ...base(),
    seats: [],
    paymentFederations: [],
    price: null,
    onboarding: authorized,
    readyForNewSeats: false,
    seatReadiness: {
      ...READY,
      uptime: 'uptime_history_short',
      // Two days in, up the whole time: judged on its own slots.
      uptime_comparison: {
        scores: { '1d': 1000, '7d': 1000, '30d': 1000 },
        minimums: { '1d': 700, '7d': 900, '30d': 870 },
        wait_secs: { '1d': 0, '7d': 0, '30d': 0 }
      },
      uptime_history_wait_secs: 5 * 24 * 60 * 60
    }
  }),
  // The state a fleet is actually in before its first payout: revenue on both
  // sides and nowhere to send it. Every sweep refuses until a destination is
  // stored, which is the ordering the Payouts screen has to make visible.
  'payouts-unset': () => ({
    ...base(),
    payoutDestination: null,
    seats: [
      seat({
        seat_id: 'seat-earning-01',
        report: {
          state: 'active',
          health: 'healthy',
          phase: 'running',
          invite_code: 'fed1earning0000000000000000000000000000000000000000000000000000'
        },
        fees: fees({
          staged_msat: 12_000_000,
          locked_msat: 3_000_000,
          idle_msat: 1_000_000,
          collected_ecash_msat: 0,
          // Nothing has left yet, so the lifetime figure is exactly what the
          // pool still holds.
          lifetime_remitted_msat: 16_000_000
        })
      })
    ],
    paymentFederations: [
      {
        federation_id: FEDERATION_A,
        accepted: true,
        receivable: true,
        wallet: walletStatus(150_000_000)
      }
    ],
    price: SEAT_PRICE_MSAT,
    onboarding: authorized
  }),
  'fees-dust': () => ({
    ...base(),
    seats: [
      seat({
        seat_id: 'seat-earning-01',
        report: {
          state: 'active',
          health: 'healthy',
          phase: 'running',
          invite_code: 'fed1earning0000000000000000000000000000000000000000000000000000'
        },
        fees: fees({
          staged_msat: 60_000,
          locked_msat: 20_000,
          idle_msat: 13_000,
          collected_ecash_msat: 0,
          lifetime_remitted_msat: 93_000
        })
      })
    ],
    paymentFederations: [
      {
        federation_id: FEDERATION_A,
        accepted: true,
        receivable: true,
        wallet: walletStatus(150_000_000)
      }
    ],
    price: SEAT_PRICE_MSAT,
    onboarding: authorized
  }),
  earnings: earningsWorld,
  // One token waiting to be redeemed on top of the earnings world, and a
  // History of every closed outcome: sent, redeemed, returned, and failed.
  'ecash-payout-open': () => {
    const world = earningsWorld();
    return {
      ...world,
      paymentFederations: [
        ...world.paymentFederations,
        { federation_id: FEDERATION_C, accepted: true, receivable: true, wallet: walletStatus(0) }
      ],
      payouts: [
        lightningPayout(
          'mock-payout-failed',
          paymentScope(FEDERATION_A),
          60_000_000,
          'failed_or_refunded',
          13 * DAY_MS
        ),
        ecashPayout(
          'mock-payout-returned',
          paymentScope(FEDERATION_B),
          8_000_000,
          { state: 'reclaimed' },
          11 * DAY_MS
        ),
        ecashPayout(
          'mock-payout-redeemed',
          EARNING_SEAT_SCOPE,
          25_000_000,
          { state: 'issued', token: mockEcashToken('mock-payout-redeemed') },
          DAY_MS,
          NOW_MS - DAY_MS + 60_000
        ),
        lightningPayout(
          'mock-payout-sent',
          paymentScope(FEDERATION_A),
          150_000_000,
          'succeeded',
          3 * HOUR_MS
        ),
        ecashPayout(
          'mock-ecash-payout-open',
          paymentScope(FEDERATION_C),
          40_000_000,
          { state: 'issued', token: mockEcashToken('mock-ecash-payout-open') },
          2 * HOUR_MS
        )
      ]
    };
  },
  'lightning-payout-stopped': () => ({
    ...earningsWorld(),
    payouts: [
      lightningPayout(
        'mock-lightning-payout-stopped',
        paymentScope(FEDERATION_A),
        150_000_000,
        'unknown',
        HOUR_MS
      )
    ]
  }),
  'ecash-payouts-disabled': () => ({
    ...earningsWorld(),
    ecashPayouts: 'disabled',
    payouts: [
      ecashPayout(
        'mock-ecash-payout-open',
        EARNING_SEAT_SCOPE,
        40_000_000,
        { state: 'issued', token: mockEcashToken('mock-ecash-payout-open') },
        2 * HOUR_MS
      )
    ]
  })
} satisfies Record<string, () => MockState>;

export type ScenarioName = keyof typeof builders;

// Keyed off `builders`, so adding a scenario without documenting it is a type
// error rather than a control panel that silently drifts out of date.
const notes: Record<ScenarioName, ScenarioNote> = {
  'fedi-app-disabled': {
    desc: 'The setup-payment policy keeps mobile notifications off; the nav item and page are hidden.',
    affects: ['mobile-notifications']
  },
  'fedi-app-unlinked': {
    desc: 'No linked phone or open offer.',
    affects: ['mobile-notifications']
  },
  'fedi-app-offer': {
    desc: 'An open, mock-only QR offer, expiring in ten minutes.',
    affects: ['mobile-notifications']
  },
  'fedi-app-active': {
    desc: 'A linked iPhone 15 that asks for alerts itself and last checked 30 minutes ago.',
    affects: ['mobile-notifications']
  },
  'fedi-app-awaiting-check': {
    desc: 'A phone linked a minute ago that has not checked for alerts yet.',
    affects: ['mobile-notifications']
  },
  'fedi-app-pushed': {
    desc: 'A Pixel 8 linked by an older Fedi app, which the MG pushes alerts to.',
    affects: ['mobile-notifications']
  },
  'fedi-app-inactive': {
    desc: 'The gateway holds the phone until the Fedi app is opened; alerts are retried.',
    affects: ['mobile-notifications']
  },
  'fedi-app-terminal': {
    desc: 'The gateway rejected the phone hook; linking again is required.',
    affects: ['mobile-notifications']
  },
  'fedi-app-relinking': {
    desc: 'A stopped link and an open replacement offer coexist.',
    affects: ['mobile-notifications']
  },
  'fresh-fleet': {
    desc: 'Default. Onboarded and authorized, but nothing sold yet: no seats, no payment federations, no price.',
    affects: ['overview', 'seats', 'offer']
  },
  'not-onboarded': {
    desc: 'Host has never been onboarded. Only the onboarding verbs answer; everything else refuses.',
    affects: ['setup']
  },
  'awaiting-authorization': {
    desc: 'Onboarded, and a relay read found no authorization: the host runs without a badge.',
    affects: ['setup', 'authorization', 'backup', 'overview']
  },
  'setup-awaiting-authorization': {
    desc: 'Onboarded and waiting in setup at the authorization step. Nothing is observed yet; the relay holds an authorization, so Check status approves the host.',
    affects: ['setup']
  },
  'setup-awaiting-authorization-production': {
    desc: 'Authorization step where the bring-your-own-guardians flag is off, as in production without a published flag. Setup offers no way to continue without a badge.',
    affects: ['setup']
  },
  'setup-initial-offer': {
    desc: 'Authorized and back in setup at the initial-offer stage. Setup reopens on the terms step.',
    affects: ['setup']
  },
  'authorization-checking': {
    desc: 'No stored authorization and no relay read since startup, as on a host set up without a badge.',
    affects: ['setup', 'authorization', 'overview']
  },
  'authorization-relay-error': {
    desc: 'The relay read failed and nothing is retained. The Overview raises a relay item, not a missing-authorization one.',
    affects: ['setup', 'authorization', 'overview']
  },
  'authorization-observed': {
    desc: 'A holder authorization is on the relay. The Authorization page lists the holder and the full service Nostr public key.',
    affects: ['setup', 'authorization', 'backup', 'overview']
  },
  'authorization-observed-production': {
    desc: 'Host approved where the bring-your-own-guardians flag is off. Nothing mentions guardian codes.',
    affects: ['authorization', 'overview']
  },
  'authorization-read-error': {
    desc: 'The Onboarding read fails. The authorization state is unknown, and the app shell stays available.',
    affects: ['setup', 'authorization', 'backup', 'overview']
  },
  'mg-update-required': {
    desc: 'The setup-payment publication names a newer MG release than the one running, so the daemon reports that an update is required. The dashboard takes the whole screen over once, until it is dismissed or the page is reloaded.',
    // Every route inside the shell, because the takeover is mounted in AppShell
    // rather than on a page. `setup` is deliberately absent: setup sits above
    // the shell, and this scenario is onboarded, so the wizard never renders.
    affects: [
      'overview',
      'authorization',
      'seats',
      'seat-detail',
      'payouts',
      'offer',
      'backup',
      'support'
    ]
  },
  'guardian-codes-empty': {
    desc: 'Badged host with a public price and no guardian codes issued yet.',
    affects: ['guardian-codes']
  },
  'guardian-codes-list': {
    desc: 'Badged host with one sold seat and four guardian codes: two unused, one used for a running seat, one revoked.',
    affects: ['guardian-codes', 'seats']
  },
  'guardian-codes-list-production': {
    desc: 'The guardian-codes-list codes after the bring-your-own-guardians flag turned off. Unused codes stay to view and revoke; Create is hidden.',
    affects: ['guardian-codes', 'overview']
  },
  'guardian-codes-no-free-seats': {
    desc: 'The guardian code list on a host whose seat limit is reached; a new code cannot be used until a seat frees up.',
    affects: ['guardian-codes']
  },
  'badgeless-ready': {
    desc: 'Set up without a badge: no authorization, no price, one seat from a guardian code.',
    affects: ['overview', 'authorization', 'guardian-codes']
  },
  'badgeless-codes-empty': {
    desc: 'Set up without a badge and no guardian codes issued yet. Too few guardians advertise for a going seat price.',
    affects: ['overview', 'authorization', 'guardian-codes']
  },
  'badgeless-no-free-seats': {
    desc: 'Set up without a badge, with a going seat price but no seat free under the limit: the earnings estimate stays hidden.',
    affects: ['overview']
  },
  'seats-empty': {
    desc: 'Still no seats, but one receivable federation at a zero balance and a price set.',
    affects: ['seats', 'payouts']
  },
  'seats-mixed': {
    desc: 'Four seats: running, DKG in progress, created, decommissioned. The two pre-formation seats have no fee account yet.',
    affects: ['seats', 'seat-detail', 'overview']
  },
  'seat-unavailable': {
    desc: 'One running seat reporting unavailable health.',
    affects: ['seats', 'overview']
  },
  'seats-transferred': {
    desc: 'Two healthy seats beside one whose guardian moved to another host, one moved with its data removed, and one taking a guardian in.',
    affects: ['seats', 'seat-detail']
  },
  'wallet-not-receivable': {
    desc: 'Payment federation cannot receive.',
    affects: ['payouts', 'overview']
  },
  'wallet-recovering': {
    desc: 'The payment wallet is still recovering, so its balance is unreadable.',
    affects: ['payouts', 'overview']
  },
  'offer-without-payments': {
    desc: 'A paid offer with no payment federation — nothing can ever be bought.',
    affects: ['offer', 'overview']
  },
  'support-conversation': {
    desc: 'Fedi started a support chat from telemetry; its latest reply is unread. The sidebar counts it on every page.',
    // Every route inside the shell, because the unread count is in the sidebar.
    affects: [
      'overview',
      'authorization',
      'seats',
      'seat-detail',
      'payouts',
      'offer',
      'backup',
      'support'
    ]
  },
  'support-unavailable': {
    desc: 'This deployment has no Fedi support key. The Support page says that chat is not available, and nothing is marked read.',
    affects: ['support']
  },
  'not-ready-for-seats': {
    desc: 'The last readiness run failed: no discovery record and Bitcoin still syncing. The daemon has stopped advertising and quoting new seats.',
    affects: ['overview', 'health']
  },
  'version-too-old': {
    desc: 'Every prerequisite passes, but the setup-payment policy requires a newer release than this host runs, so the daemon has stopped advertising and quoting new seats until it is updated. Uptime is not affected.',
    affects: ['overview', 'health']
  },
  'host-pressure-high': {
    desc: "Every prerequisite passes, but this host's 3.5-day CPU pressure average is above the setup-payment policy's maximum, so the daemon has stopped advertising and quoting new seats. Running seats and uptime are not affected.",
    affects: ['overview', 'health']
  },
  'host-memory-pressure-high': {
    desc: "Every prerequisite passes, but this host's 6-hour memory pressure average is above the setup-payment policy's maximum, so the daemon has stopped advertising and quoting new seats. Running seats and uptime are not affected.",
    affects: ['overview', 'health']
  },
  'cpu-limited': {
    desc: "The setup-payment policy sets a per-seat CPU budget that this host's CPU fills at 2 seats, below memory's 9. The operator limit is automatic.",
    affects: ['offer']
  },
  'disk-limited': {
    desc: "This host's data disk holds 6 seats at the setup-payment policy's disk per seat (a 512 GB drive at the default 80 GB), below memory's 9. The operator limit is automatic.",
    affects: ['offer']
  },
  'unlock-limited': {
    desc: "A new host that has unlocked 3 seats so far, below memory's 9; more unlock week by week. The operator limit is automatic.",
    affects: ['offer']
  },
  'ordering-latency-high': {
    desc: "Every prerequisite passes, but this host's guardians have taken 6.2 seconds on average over the last 6 hours to get their own consensus items ordered, above the 5-second maximum, so the daemon has stopped advertising and quoting new seats. Running seats and uptime are not affected.",
    affects: ['overview', 'health']
  },
  'uptime-low': {
    desc: 'Every prerequisite passes, but this host was online less than 90% of the past week (the 7-day uptime minimum), so the daemon has stopped advertising and quoting new seats.',
    affects: ['overview', 'health']
  },
  'uptime-history-short': {
    desc: 'A new host two days into a 7-day uptime history: every check passes, but the daemon offers no Fedi verified seats until the history is long enough. Guardian codes still work and nothing needs attention.',
    affects: ['overview', 'health']
  },
  'payouts-unset': {
    desc: 'Revenue on both sides and no payout destination stored: one federation holding a balance, one seat with fees in the pool and no collected ecash. Every sweep refuses until a destination is saved.',
    affects: ['payouts']
  },
  'fees-dust': {
    desc: 'One seat holding 93 sats in the pool. Below the threshold where the mint fee is a visible slice of a collection, so the withdraw dialog warns about it beside its Collect button.',
    affects: ['payouts']
  },
  'ecash-payout-open': {
    desc: 'The earnings world plus one ecash token waiting to be redeemed, and a History of closed payouts: one sent and one failed over Lightning, one ecash redeemed and one returned to its balance.',
    affects: ['payouts']
  },
  'lightning-payout-stopped': {
    desc: 'The earnings world plus one Lightning payout the client stopped without a readable result (unknown, no state machine left): it shows as needing attention, and its receipt asks the operator to check the destination before withdrawing again.',
    affects: ['payouts']
  },
  'ecash-payouts-disabled': {
    desc: "Fedi's feature policy turns ecash payouts off: the withdraw dialog offers Lightning only, and the sweep verbs refuse ecash. An ecash token issued before stays open and can still be cancelled back into its balance.",
    affects: ['payouts']
  },
  earnings: {
    desc: 'Two paid running seats with guardian-fee remittances across several days, one already-spent claim, and a wallet-only leftover federation.',
    affects: ['overview', 'seat-detail', 'payouts']
  }
};

export const scenarioNames = Object.keys(builders) as ScenarioName[];

/** Every scenario with its documentation, for the dev control panel. */
export const scenarioCatalog = scenarioNames.map((name) => ({
  name,
  ...notes[name]
}));

export const hasScenario = (name: string): name is ScenarioName => name in builders;

export const scenario = (name: string): MockState => {
  if (!hasScenario(name)) {
    throw new Error(`unknown scenario: ${name}`);
  }
  return builders[name]();
};
