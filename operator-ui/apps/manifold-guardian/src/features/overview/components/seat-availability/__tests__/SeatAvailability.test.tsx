import { render, screen } from '@testing-library/react';
import { MemoryRouter } from 'react-router-dom';
import { describe, expect, it } from 'vitest';
import { SeatAvailability } from '../SeatAvailability';

const renderCard = (props: Parameters<typeof SeatAvailability>[0]) =>
  render(
    <MemoryRouter>
      <SeatAvailability {...props} />
    </MemoryRouter>
  );

const rowNames = () =>
  ['Fedi-verified selection', 'Guardian codes'].sort((a, b) =>
    screen.getAllByText(a)[0].compareDocumentPosition(screen.getAllByText(b)[0]) &
    Node.DOCUMENT_POSITION_FOLLOWING
      ? -1
      : 1
  );

describe('SeatAvailability', () => {
  it('should lead with the priced, Fedi-verified path on a badged host', () => {
    renderCard({
      priceMsat: 50_000_000,
      guardianCodes: true,
      canCreate: true,
      badgeless: false,
      unusedCodes: undefined,
      estimate: null
    });

    expect(rowNames()).toEqual(['Fedi-verified selection', 'Guardian codes']);
    expect(screen.getByText('50,000 sats per seat')).toBeTruthy();
    expect(screen.getByRole('link', { name: 'Change price and seats' })).toBeTruthy();
  });

  // Without a badge there is no price: codes lead, and selection is off.
  it('should lead with guardian codes and show no price without a badge', () => {
    renderCard({
      priceMsat: null,
      guardianCodes: true,
      canCreate: true,
      badgeless: true,
      unusedCodes: undefined,
      estimate: null
    });

    expect(rowNames()).toEqual(['Guardian codes', 'Fedi-verified selection']);
    expect(screen.getByText('Off')).toBeTruthy();
    // The benefit leads; the badge it needs follows.
    const benefit = screen.getByText('Get found by new federations and earn from seats.');
    const needs = screen.getByText('Needs a Trusted badge from a Fedi signer.');
    expect(benefit.compareDocumentPosition(needs) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(screen.queryByRole('link', { name: 'Change price and seats' })).toBeNull();
    expect(screen.getByRole('link', { name: 'Add a badge' }).getAttribute('href')).toBe(
      '/authorization'
    );
    expect(screen.getByText('Free setup')).toBeTruthy();
  });

  // Badge connected where the flag is off: the host offers no guardian codes,
  // so the card must not claim them just because the host has a badge.
  it('should not mention guardian codes where the network does not offer them', () => {
    renderCard({
      priceMsat: 50_000_000,
      guardianCodes: false,
      canCreate: false,
      badgeless: false,
      unusedCodes: undefined,
      estimate: null
    });

    expect(screen.getByText('Fedi-verified selection')).toBeTruthy();
    expect(screen.getByText('50,000 sats per seat')).toBeTruthy();
    expect(screen.queryByText('Guardian codes')).toBeNull();
    expect(screen.queryByText('Free setup')).toBeNull();
  });

  // Without codes the priced path stays, whatever the authorization says.
  it('should keep the priced path for an unapproved host where codes are unavailable', () => {
    renderCard({
      priceMsat: 50_000_000,
      guardianCodes: false,
      canCreate: false,
      badgeless: false,
      unusedCodes: undefined,
      estimate: null
    });

    expect(screen.getByRole('link', { name: 'Change price and seats' })).toBeTruthy();
    expect(screen.queryByText('Off')).toBeNull();
    expect(screen.queryByText('Guardian codes')).toBeNull();
  });

  it('should count unused codes and invite a first one when there are none', () => {
    const { unmount } = renderCard({
      priceMsat: null,
      guardianCodes: true,
      canCreate: true,
      badgeless: true,
      unusedCodes: 1,
      estimate: null
    });
    expect(screen.getByText('Free setup · 1 unused code')).toBeTruthy();
    expect(screen.getByRole('link', { name: 'Manage guardian codes' }).getAttribute('href')).toBe(
      '/guardian-codes'
    );
    unmount();

    renderCard({
      priceMsat: 50_000_000,
      guardianCodes: true,
      canCreate: true,
      badgeless: false,
      unusedCodes: 0,
      estimate: null
    });
    expect(screen.getByText('Free setup · 0 unused codes')).toBeTruthy();
    expect(screen.getByRole('link', { name: 'Create a guardian code' }).getAttribute('href')).toBe(
      '/guardian-codes'
    );
  });

  // Flag off with codes left: the row stays so they can be managed, but it
  // never invites a new one.
  it('should offer management, not creation, where new codes are not offered', () => {
    renderCard({
      priceMsat: 50_000_000,
      guardianCodes: true,
      canCreate: false,
      badgeless: false,
      unusedCodes: 1,
      estimate: null
    });
    expect(screen.getByText('Guardian codes')).toBeTruthy();
    expect(screen.getByRole('link', { name: 'Manage guardian codes' })).toBeTruthy();
    expect(screen.queryByRole('link', { name: 'Create a guardian code' })).toBeNull();
  });

  it('should show what the open seats could earn at the going price, with its basis', () => {
    renderCard({
      priceMsat: null,
      guardianCodes: true,
      canCreate: true,
      badgeless: true,
      unusedCodes: 0,
      estimate: { totalMsat: 75_000_000, openSeats: 3, priceMsat: 25_000_000, guardians: 7 }
    });

    expect(
      screen.getByText('Your 3 open seats could earn about 75,000 sats at the going price.')
    ).toBeTruthy();
    expect(
      screen.getByText(
        'Going price: 25,000 sats a seat, the median of what 7 Fedi-verified guardians ask.'
      )
    ).toBeTruthy();
    expect(screen.getByText('Needs a Trusted badge from a Fedi signer.')).toBeTruthy();
  });

  it('should show no estimate without one', () => {
    renderCard({
      priceMsat: null,
      guardianCodes: true,
      canCreate: true,
      badgeless: true,
      unusedCodes: 0,
      estimate: null
    });

    expect(screen.queryByText(/going price/i)).toBeNull();
  });
});
