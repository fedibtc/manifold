import type { GuardianFeesResponse, SeatSummary } from '@operator-ui/types';
import { walletStatus } from '@/mocks/wallet-status';
import { deriveEarnings } from '../deriveEarnings';

const DAY_ONE = Date.UTC(2026, 7, 3, 12);
const DAY_TWO = Date.UTC(2026, 7, 4, 9);

const seat = (overrides: Partial<SeatSummary> & Pick<SeatSummary, 'seat_id'>): SeatSummary => ({
  fi_id: 'fa_1',
  plan: { InfiniteBestEffort: { price_msats: 50_000_000 } },
  created_at_ms: DAY_ONE,
  payment_claim: { state: 'success', at_ms: DAY_ONE },
  completion_callback: { state: 'not_configured' },
  decommissioned: false,
  backup: null,
  seat_grant: null,
  ...overrides
});

const windowSum = (remittances: GuardianFeesResponse['remittances']): number =>
  remittances.reduce((total, one) => total + one.amount_msat, 0);

// `lifetimeRemittedMsat` defaults to the window's own sum, which is what a seat
// young enough to fit inside the display window reports. Pass it explicitly to
// build the seat this module got wrong: one that has outgrown the window, whose
// lifetime figure is therefore larger than anything the list can show.
const fees = (
  seat_id: string,
  remittances: GuardianFeesResponse['remittances'],
  lifetimeRemittedMsat: number = windowSum(remittances),
  overrides: Partial<GuardianFeesResponse> = {}
): GuardianFeesResponse => ({
  seat_id,
  federation_id: 'fed1abc',
  federation_name: null,
  remittance_account: '{}',
  lifetime_remitted_msat: lifetimeRemittedMsat,
  collectable_msat: 0,
  staged_msat: 0,
  locked_msat: 0,
  idle_msat: 0,
  wallet: walletStatus(0),
  policy: {
    configured: true,
    send_ppm: 1_000,
    recipients: null,
    share_matches_policy: true,
    our_weight: 1,
    total_weight: 4
  },
  remittances,
  ...overrides
});

it('should report zero across the board with no seats and no fees', () => {
  expect(deriveEarnings({})).toEqual({
    totalMsat: 0,
    seatSalesMsat: 0,
    guardianFeesNotPaidOutMsat: 0,
    guardianFeesMsat: 0,
    days: []
  });
});

it('should count a seat sale once its payment claim succeeded or was already spent', () => {
  const model = deriveEarnings({
    seats: [
      seat({ seat_id: 'sold' }),
      seat({ seat_id: 'pending', payment_claim: { state: 'pending' } }),
      seat({ seat_id: 'not-paid', payment_claim: { state: 'not_paid' } }),
      seat({
        seat_id: 'restored',
        plan: { InfiniteBestEffort: { price_msats: 2_000_000 } },
        payment_claim: { state: 'already_spent', at_ms: DAY_ONE }
      })
    ]
  });

  expect(model.seatSalesMsat).toBe(52_000_000);
});

// A restored host re-claims every sale and finds it already spent, at the
// moment of the restore; the sale itself happened when the seat was created.
it('should date an already-spent seat sale by the seat, not by the restore', () => {
  const model = deriveEarnings({
    seats: [
      seat({
        seat_id: 'restored',
        created_at_ms: DAY_ONE,
        payment_claim: { state: 'already_spent', at_ms: DAY_TWO }
      })
    ]
  });

  expect(model.days.map((day) => day.day)).toEqual([new Date(DAY_ONE).toISOString().slice(0, 10)]);
});

it('should price a seat sale from the plan the seat was sold under', () => {
  const model = deriveEarnings({
    seats: [seat({ seat_id: 'cheap', plan: { InfiniteBestEffort: { price_msats: 1_000 } } })]
  });

  expect(model.seatSalesMsat).toBe(1_000);
});

it('should add guardian-fee remittances to the total', () => {
  const model = deriveEarnings({
    seats: [seat({ seat_id: 'sold' })],
    guardianFees: [
      fees('sold', [
        { amount_msat: 4_000_000, txid: 'tx1', remitted_at_unix: Math.floor(DAY_TWO / 1000) }
      ])
    ]
  });

  expect(model.guardianFeesMsat).toBe(4_000_000);
  expect(model.totalMsat).toBe(54_000_000);
});

// The fault this replaces: the total was the sum of `remittances`, and the
// daemon caps that list at 20 entries per seat. A seat past its 21st payment
// reported a lifetime figure short by everything the window dropped — here,
// 16,000,000 msat shown against 41,500,000 msat actually remitted. The window
// and the lifetime figure are deliberately different numbers below; a total
// taken from the list cannot pass by accident.
it('should total guardian fees from the lifetime figure, not the returned window', () => {
  const at = Math.floor(DAY_TWO / 1000);
  const model = deriveEarnings({
    guardianFees: [
      fees(
        'outgrown',
        [
          { amount_msat: 6_000_000, txid: 'tx-newest', remitted_at_unix: at },
          { amount_msat: 4_000_000, txid: 'tx-middle', remitted_at_unix: at - 60 },
          { amount_msat: 6_000_000, txid: 'tx-oldest-shown', remitted_at_unix: at - 120 }
        ],
        41_500_000
      )
    ]
  });

  expect(model.guardianFeesMsat).toBe(41_500_000);
  expect(model.totalMsat).toBe(41_500_000);
  // The window is what the timeline shows, and it is smaller. Asserting it here
  // keeps the two figures pinned apart.
  expect(model.days).toHaveLength(1);
  expect(model.days[0].totalMsat).toBe(16_000_000);
});

it('should add each seat lifetime figure across the fleet', () => {
  const at = Math.floor(DAY_TWO / 1000);
  const model = deriveEarnings({
    guardianFees: [
      fees(
        'outgrown',
        [{ amount_msat: 6_000_000, txid: 'tx-a', remitted_at_unix: at }],
        41_500_000
      ),
      fees('young', [{ amount_msat: 2_500_000, txid: 'tx-b', remitted_at_unix: at }], 2_500_000)
    ]
  });

  expect(model.guardianFeesMsat).toBe(44_000_000);
});

it('should bucket events by day, newest first', () => {
  const model = deriveEarnings({
    seats: [seat({ seat_id: 'sold', payment_claim: { state: 'success', at_ms: DAY_ONE } })],
    guardianFees: [
      fees('sold', [
        { amount_msat: 4_000_000, txid: 'tx1', remitted_at_unix: Math.floor(DAY_TWO / 1000) }
      ])
    ]
  });

  expect(model.days.map((bucket) => bucket.day)).toEqual(['2026-08-04', '2026-08-03']);
  expect(model.days[0].totalMsat).toBe(4_000_000);
  expect(model.days[1].totalMsat).toBe(50_000_000);
});

it('should keep an undated remittance in the total and sort its bucket last', () => {
  const model = deriveEarnings({
    seats: [seat({ seat_id: 'sold' })],
    guardianFees: [
      fees('sold', [{ amount_msat: 7_000, txid: 'tx-sealed', breakdown_error: 'unreadable' }])
    ]
  });

  expect(model.guardianFeesMsat).toBe(7_000);
  expect(model.days.at(-1)?.day).toBe(null);
  expect(model.days.at(-1)?.totalMsat).toBe(7_000);
});

it('should sum several remittances on the same day into one bucket', () => {
  const at = Math.floor(DAY_TWO / 1000);
  const model = deriveEarnings({
    guardianFees: [
      fees('sold', [
        { amount_msat: 1_000, txid: 'tx1', remitted_at_unix: at },
        { amount_msat: 2_000, txid: 'tx2', remitted_at_unix: at + 60 }
      ])
    ]
  });

  expect(model.days).toHaveLength(1);
  expect(model.days[0].totalMsat).toBe(3_000);
  expect(model.days[0].events).toHaveLength(2);
});

// A guardian code gives its seat away: the MG never takes a payment for it, so
// it is no sale, not a "Seat sold · 0 sats" row (SPEC-seat-grant).
it('should not count a seat from a guardian code as a sale', () => {
  const model = deriveEarnings({
    seats: [
      seat({ seat_id: 'sold' }),
      seat({
        seat_id: 'from-code',
        plan: { InfiniteBestEffort: { price_msats: 0 } },
        payment_claim: { state: 'not_paid' },
        seat_grant: { grant_nonce: 'ab'.repeat(32), label: 'Lisbon meetup' }
      })
    ]
  });

  expect(model.seatSalesMsat).toBe(50_000_000);
  expect(model.days.flatMap((day) => day.events.map((event) => event.key))).toEqual([
    'seat-sale:sold'
  ]);
});

// Two seats in two federations. The old detail line was the seat id, so a test
// keyed on seat ids could not tell a row's federation from its seat; here the
// seat ids and federation ids differ, and each row must carry its own pair.
it('should attribute each guardian fee to the federation of the seat it was paid to', () => {
  const at = Math.floor(DAY_TWO / 1000);
  const model = deriveEarnings({
    guardianFees: [
      fees('seat-a', [{ amount_msat: 6_000_000, txid: 'tx-a', remitted_at_unix: at }], 6_000_000, {
        federation_id: 'fed-river',
        federation_name: 'Riverside Savings Circle'
      }),
      fees(
        'seat-b',
        [{ amount_msat: 2_500_000, txid: 'tx-b', remitted_at_unix: at - 60 }],
        2_500_000,
        { federation_id: 'fed-hill', federation_name: null }
      )
    ]
  });

  expect(model.days[0].events).toEqual([
    {
      key: 'guardian-fee:tx-a',
      kind: 'guardian-fee',
      federationId: 'fed-river',
      federationName: 'Riverside Savings Circle',
      amountMsat: 6_000_000,
      atMs: at * 1000
    },
    {
      key: 'guardian-fee:tx-b',
      kind: 'guardian-fee',
      federationId: 'fed-hill',
      federationName: null,
      amountMsat: 2_500_000,
      atMs: (at - 60) * 1000
    }
  ]);
});

// A new fee lands in the seat's fee pool, never in a payment federation, so a
// figure read off the payment wallets stays put when one arrives. The amount
// waiting to be paid out must count the pool and the collected ecash of every
// seat — and nothing from the remittance window or the lifetime figure, which
// include money already swept out.
it('should count guardian fees not paid out from each seat pool and collected ecash', () => {
  const model = deriveEarnings({
    guardianFees: [
      fees('seat-a', [{ amount_msat: 6_000_000, txid: 'tx-a' }], 41_500_000, {
        collectable_msat: 16_000_000,
        wallet: walletStatus(8_000_000)
      }),
      fees('seat-b', [], 2_500_000, { collectable_msat: 2_500_000, wallet: walletStatus(0) })
    ]
  });

  expect(model.guardianFeesNotPaidOutMsat).toBe(26_500_000);
});

it('should move the not-paid-out figure when a fee arrives in the pool', () => {
  const before = deriveEarnings({
    guardianFees: [fees('seat-a', [], 0, { collectable_msat: 1_000_000 })]
  });
  const after = deriveEarnings({
    guardianFees: [
      fees('seat-a', [{ amount_msat: 4_000_000, txid: 'tx-new' }], 4_000_000, {
        collectable_msat: 5_000_000
      })
    ]
  });

  expect(before.guardianFeesNotPaidOutMsat).toBe(1_000_000);
  expect(after.guardianFeesNotPaidOutMsat).toBe(5_000_000);
});

it('should leave guardian fees not paid out unknown when a seat wallet is unreadable', () => {
  const model = deriveEarnings({
    guardianFees: [
      fees('seat-a', [], 0, { collectable_msat: 1_000_000 }),
      fees('seat-b', [], 0, { collectable_msat: 2_000_000, wallet: walletStatus(null) })
    ]
  });

  expect(model.guardianFeesNotPaidOutMsat).toBeNull();
});
