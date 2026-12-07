import { render, screen } from '@testing-library/react';
import { describe, expect, it } from 'vitest';
import type { EarningEvent } from '@/features/overview/utils/deriveEarnings';
import { EarningsRow } from '../EarningsRow';

const SEAT_ID = '9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08';
const FEDERATION_ID = '2c26b46b68ffc68ff99b453c1d30413413422d706483bfa0f98a5e886266e7ae';

const sale: EarningEvent = {
  key: `seat-sale:${SEAT_ID}`,
  kind: 'seat-sale',
  seatId: SEAT_ID,
  amountMsat: 50_000_000,
  atMs: 1_753_000_000_000
};

const fee = (federationName: string | null): EarningEvent => ({
  key: 'guardian-fee:tx1',
  kind: 'guardian-fee',
  federationId: FEDERATION_ID,
  federationName,
  amountMsat: 4_000_000,
  atMs: 1_753_000_000_000
});

describe('EarningsRow', () => {
  it('should label a seat sale with its seat and amount in sats', () => {
    render(<EarningsRow event={sale} />);

    expect(screen.getByText('Seat sold')).toBeTruthy();
    expect(screen.getByText('Seat 9f86d081…b0f00a08')).toBeTruthy();
    expect(screen.getByText('50,000 sats')).toBeTruthy();
  });

  // The detail line once showed the bare seat id, which reads as a federation
  // id. A fee row names the federation whose members paid it instead.
  it('should name the federation a guardian fee came from', () => {
    render(<EarningsRow event={fee('Riverside Savings Circle')} />);

    expect(screen.getByText('Guardian fee')).toBeTruthy();
    expect(screen.getByText('Paid by members of Riverside Savings Circle')).toBeTruthy();
    expect(screen.getByText('4,000 sats')).toBeTruthy();
  });

  it('should fall back to the labelled federation id when the federation has no name', () => {
    render(<EarningsRow event={fee(null)} />);

    expect(screen.getByText('Paid by members of federation 2c26b46b…6266e7ae')).toBeTruthy();
  });
});
