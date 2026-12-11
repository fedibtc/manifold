import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { render, screen } from '@testing-library/react';
import { MemoryRouter } from 'react-router-dom';
import { afterEach, expect, it, vi } from 'vitest';
import { MOCK_SERVICE_NOSTR_PUBKEY } from '@/mocks/world/keys';
import * as adminCallModule from '@/shared/api/adminCall';
import { GetVerifiedPage } from '../GetVerifiedPage';

const renderPage = () =>
  render(
    <QueryClientProvider
      client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}
    >
      <MemoryRouter>
        <GetVerifiedPage />
      </MemoryRouter>
    </QueryClientProvider>
  );

const mockBadgelessHost = (availableSlots: number) =>
  vi.spyOn(adminCallModule, 'adminCall').mockImplementation((request) => {
    if (request === 'ShowCapacity') return Promise.resolve({ available_slots: availableSlots });
    if (request === 'ShowGoingSeatPrice') {
      return Promise.resolve({
        going_seat_price: { price_msats: 2_000_000, guardians: 4, checked_at: 1_760_000_000 }
      });
    }
    return Promise.resolve({
      stage: 'complete',
      fman_name: 'blissful-chiffchaff',
      service_pubkey: 'abc',
      service_nostr_pubkey: MOCK_SERVICE_NOSTR_PUBKEY,
      nostr: { state: 'not_observed', checked_at: 1_760_000_000 },
      badgeless_mg: true
    });
  });

afterEach(() => {
  vi.restoreAllMocks();
});

it('should link to the request form with nothing about this host in the address', async () => {
  mockBadgelessHost(3);
  renderPage();

  const link = screen.getByRole('link', { name: 'Request verification' });
  expect(link.getAttribute('href')).toBe('https://manifold.fedi.xyz/peerbadge-request.html');
  expect(link.getAttribute('target')).toBe('_blank');
  expect(
    await screen.findByText(
      "Estimate: your 3 open seats could earn about 6,000 sats at today's going price."
    )
  ).toBeTruthy();
});

it('should offer approved operators the badge step', () => {
  mockBadgelessHost(0);
  renderPage();

  expect(screen.getByRole('link', { name: 'Add your badge' }).getAttribute('href')).toBe(
    '/authorization'
  );
});
