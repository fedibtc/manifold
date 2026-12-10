import { render, screen, within } from '@testing-library/react';
import { MemoryRouter } from 'react-router-dom';
import { describe, expect, it } from 'vitest';
import { NotPaidOut } from '../NotPaidOut';

const renderCard = (props: Parameters<typeof NotPaidOut>[0]) =>
  render(
    <MemoryRouter>
      <NotPaidOut {...props} />
    </MemoryRouter>
  );

const rowOf = (name: string) => screen.getByText(name).closest('div')?.parentElement as HTMLElement;

describe('NotPaidOut', () => {
  // The two amounts wait in different wallets. Swapping them, or folding one
  // into the other, is the mistake that let a new guardian fee leave the old
  // single figure unchanged.
  it('should show each amount on its own row', () => {
    renderCard({ seatSalesMsat: 150_000_000, guardianFeesMsat: 24_000_000 });

    expect(within(rowOf('Seat sales')).getByText('150,000 sats')).toBeTruthy();
    expect(within(rowOf('Guardian fees')).getByText('24,000 sats')).toBeTruthy();
  });

  it('should send both withdrawals to the Payouts page', () => {
    renderCard({ seatSalesMsat: 0, guardianFeesMsat: 0 });

    expect(screen.getByRole('link', { name: 'Withdraw seat sales' }).getAttribute('href')).toBe(
      '/payouts'
    );
    expect(screen.getByRole('link', { name: 'Withdraw guardian fees' }).getAttribute('href')).toBe(
      '/payouts'
    );
  });

  it('should show an unknown amount as a dash, not zero', () => {
    renderCard({ seatSalesMsat: 5_000, guardianFeesMsat: null });

    expect(within(rowOf('Guardian fees')).getByText('—')).toBeTruthy();
    expect(screen.queryByText('0 sats')).toBeNull();
  });

  it('should explain an unknown seat-sale balance while a wallet recovers', () => {
    renderCard({
      seatSalesMsat: null,
      guardianFeesMsat: 0,
      seatSalesNote: 'Wallet recovering; balance temporarily unavailable.'
    });

    expect(
      within(rowOf('Seat sales')).getByText('Wallet recovering; balance temporarily unavailable.')
    ).toBeTruthy();
  });
});
