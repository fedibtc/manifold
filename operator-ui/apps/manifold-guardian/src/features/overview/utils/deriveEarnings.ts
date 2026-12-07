import type { GuardianFeesResponse, SeatSummary } from '@operator-ui/types';

/** Where the money came from: the seat that was sold, or the federation whose
 *  members paid the fee. */
export type EarningSource =
  | { kind: 'seat-sale'; seatId: string }
  | {
      kind: 'guardian-fee';
      federationId: string;
      /** Null when the federation's metadata names none, or could not be read. */
      federationName: string | null;
    };

export type EarningEvent = EarningSource & {
  key: string;
  amountMsat: number;
  /** Null for a remittance whose sealed breakdown would not open: the money is
   *  still ours, but the payer's timestamp came with the paperwork. */
  atMs: number | null;
};

export interface EarningsDay {
  /** ISO date, or null for the undated bucket. */
  day: string | null;
  totalMsat: number;
  events: EarningEvent[];
}

export interface EarningsModel {
  totalMsat: number;
  seatSalesMsat: number;
  /** Guardian fees remitted to the seats and not paid out yet: what is still in
   *  each seat's fee pool plus what was collected into its ecash wallet — the
   *  two amounts the Payouts guardian-fee table shows per seat. Null when a
   *  seat's wallet could not be read, rather than a total that leaves it out. */
  guardianFeesNotPaidOutMsat: number | null;
  /** The daemon's own lifetime scalar per seat, added up across the fleet's
   *  seats. Never the sum of `days` — see `lifetimeRemitted` below. */
  guardianFeesMsat: number;
  /** Recent activity, for the timeline. Its fee half is the display window the
   *  daemon returned, so these buckets do not add up to `guardianFeesMsat` on a
   *  seat that has outgrown the window. */
  days: EarningsDay[];
}

export interface EarningsInputs {
  seats?: SeatSummary[];
  guardianFees?: GuardianFeesResponse[];
}

const planPriceMsat = (plan: SeatSummary['plan']): number =>
  'InfiniteBestEffort' in plan ? plan.InfiniteBestEffort.price_msats : 0;

const dayOf = (atMs: number | null): string | null =>
  atMs === null ? null : new Date(atMs).toISOString().slice(0, 10);

// A seat counts as sold once its locked payment has been claimed. `success` is
// fedimint's terminal receive result (crates/mg/core/src/wallet.rs).
// `already_spent` counts too: the notes are spendable only by this host's
// mnemonic, so their inputs being spent means this identity already claimed
// them — after a restore, every sale the original host claimed reports this.
// Its outcome time is when the restored host retried, so the sale is dated by
// the seat's creation, which is when the payment was accepted.
const seatSales = (seats: SeatSummary[]): EarningEvent[] =>
  seats.flatMap((seat) => {
    const claim = seat.payment_claim;
    if (claim.state !== 'success' && claim.state !== 'already_spent') return [];
    return [
      {
        key: `seat-sale:${seat.seat_id}`,
        kind: 'seat-sale' as const,
        seatId: seat.seat_id,
        amountMsat: planPriceMsat(seat.plan),
        atMs: claim.state === 'success' ? claim.at_ms : seat.created_at_ms
      }
    ];
  });

// `remittances` is a display window: the daemon caps it (`limit.unwrap_or(20)`),
// so this is the seat's recent fee activity and nothing older. It feeds the
// timeline only — a money total taken from it is short by everything the window
// dropped, which is the whole of `lifetimeRemitted` below.
const feeRemittances = (guardianFees: GuardianFeesResponse[]): EarningEvent[] =>
  guardianFees.flatMap((fees) =>
    fees.remittances.map((remittance) => ({
      key: `guardian-fee:${remittance.txid}`,
      kind: 'guardian-fee' as const,
      federationId: fees.federation_id,
      federationName: fees.federation_name,
      amountMsat: remittance.amount_msat,
      atMs: remittance.remitted_at_unix === undefined ? null : remittance.remitted_at_unix * 1000
    }))
  );

// Everything ever remitted to each seat, swept funds included. The daemon walks
// the seat's full account history for this (`mg_core::guardian_fee::
// total_remitted`) and reports it as a scalar, so a lifetime figure never
// depends on how many entries a page happened to carry. Adding across seats is
// not the same shape: `ListSeats` is the whole fleet, unpaginated.
const lifetimeRemitted = (guardianFees: GuardianFeesResponse[]): number =>
  guardianFees.reduce((total, fees) => total + fees.lifetime_remitted_msat, 0);

// The two places a seat's fee money waits for a payout. A withdrawal from the
// Payouts page collects the pool into the wallet and sends the wallet's ecash.
const notPaidOut = (guardianFees: GuardianFeesResponse[]): number | null =>
  guardianFees.some((fees) => fees.wallet.available_ecash_msat === null)
    ? null
    : guardianFees.reduce(
        (total, fees) => total + fees.collectable_msat + (fees.wallet.available_ecash_msat ?? 0),
        0
      );

const sumMsat = (events: EarningEvent[]): number =>
  events.reduce((total, event) => total + event.amountMsat, 0);

// Newest day first; the undated bucket sorts last, since it cannot claim a place
// in the timeline.
const byDayDescending = (left: EarningsDay, right: EarningsDay): number => {
  if (left.day === null) return 1;
  if (right.day === null) return -1;
  return right.day.localeCompare(left.day);
};

const bucketByDay = (events: EarningEvent[]): EarningsDay[] => {
  const buckets = new Map<string | null, EarningEvent[]>();
  for (const event of events) {
    const day = dayOf(event.atMs);
    const bucket = buckets.get(day);
    if (bucket) bucket.push(event);
    else buckets.set(day, [event]);
  }

  return [...buckets.entries()]
    .map(([day, dayEvents]) => ({
      day,
      totalMsat: sumMsat(dayEvents),
      events: [...dayEvents].sort((left, right) => (right.atMs ?? 0) - (left.atMs ?? 0))
    }))
    .sort(byDayDescending);
};

/**
 * Both revenue streams on one timeline: seats sold, and guardian fees remitted
 * by the federations this fleet guards. Every figure is gross — the daemon
 * reports what it was paid, before network fees.
 *
 * The two money totals come from unwindowed sources, deliberately: seat sales
 * from the whole seat list, guardian fees from the daemon's lifetime scalar.
 * Neither is a sum of a paginated collection.
 */
export const deriveEarnings = ({
  seats = [],
  guardianFees = []
}: EarningsInputs): EarningsModel => {
  const sales = seatSales(seats);
  const recentFees = feeRemittances(guardianFees);
  const seatSalesMsat = sumMsat(sales);
  const guardianFeesMsat = lifetimeRemitted(guardianFees);

  return {
    totalMsat: seatSalesMsat + guardianFeesMsat,
    seatSalesMsat,
    guardianFeesNotPaidOutMsat: notPaidOut(guardianFees),
    guardianFeesMsat,
    days: bucketByDay([...sales, ...recentFees])
  };
};
