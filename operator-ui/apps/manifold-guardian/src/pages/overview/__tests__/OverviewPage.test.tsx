import type { GuardianFeesResponse } from '@operator-ui/types';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { act, render, screen, waitFor, within } from '@testing-library/react';
import { MemoryRouter } from 'react-router-dom';
import { afterEach, vi } from 'vitest';
import { walletStatus } from '@/mocks/wallet-status';
import { MOCK_HOLDER_PUBKEY, MOCK_SERVICE_NOSTR_PUBKEY } from '@/mocks/world/keys';
import * as adminCallModule from '@/shared/api/adminCall';
import { AdminApiError } from '@/shared/api/errors';
import { OverviewPage } from '../OverviewPage';

// Every case that is not about the authorization signpost stubs an authorized
// fleet, so the only attention items on screen are the ones under test.
const AUTHORIZED_NOSTR = {
  state: 'authorization_observed' as const,
  authorizations: 1,
  holders: [MOCK_HOLDER_PUBKEY]
};

const WAITING_NOSTR = { state: 'not_observed' as const, checked_at: 1_760_000_000 };

const guardianFeesResponse = (
  overrides: Partial<GuardianFeesResponse> = {}
): GuardianFeesResponse => ({
  seat_id: 'seat1',
  federation_id: 'fed1',
  federation_name: null,
  remittance_account: '{}',
  collectable_msat: 0,
  staged_msat: 0,
  locked_msat: 0,
  idle_msat: 0,
  wallet: walletStatus(0),
  lifetime_remitted_msat: 0,
  policy: {
    configured: true,
    send_ppm: 1_000,
    recipients: null,
    share_matches_policy: true,
    our_weight: 1,
    total_weight: 4
  },
  remittances: [],
  ...overrides
});

const renderPage = (
  client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
) => {
  render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <OverviewPage />
      </MemoryRouter>
    </QueryClientProvider>
  );
  return client;
};

afterEach(() => {
  vi.restoreAllMocks();
});

it('should render the Overview heading', () => {
  vi.spyOn(adminCallModule, 'adminCall').mockResolvedValue({});
  renderPage();

  screen.getByRole('heading', { name: 'Overview' });
});

it('should show an all-clear banner when everything is receivable', async () => {
  vi.spyOn(adminCallModule, 'adminCall').mockImplementation((request) => {
    if (request === 'ListSeats') return Promise.resolve({ seats: [] });
    if (request === 'ListPaymentFederations') {
      return Promise.resolve({
        federations: [
          {
            federation_id: 'fed1',
            accepted: true,
            receivable: true,
            wallet: walletStatus(0)
          }
        ]
      });
    }
    if (request === 'ShowPlans') return Promise.resolve({ plans: [] });
    return Promise.resolve({
      fman_name: 'blissful-chiffchaff',
      service_pubkey: 'abc',
      service_nostr_pubkey: MOCK_SERVICE_NOSTR_PUBKEY,
      nostr: AUTHORIZED_NOSTR
    });
  });
  renderPage();

  await waitFor(() => screen.getByText('Advertised and healthy'));
});

it('should list a non-receivable federation as an attention item', async () => {
  vi.spyOn(adminCallModule, 'adminCall').mockImplementation((request) => {
    if (request === 'ListSeats') return Promise.resolve({ seats: [] });
    if (request === 'ListPaymentFederations') {
      return Promise.resolve({
        federations: [
          {
            federation_id: 'fed1',
            accepted: true,
            receivable: false,
            wallet: walletStatus(0)
          }
        ]
      });
    }
    if (request === 'ShowPlans') return Promise.resolve({ plans: [] });
    return Promise.resolve({
      fman_name: 'blissful-chiffchaff',
      service_pubkey: 'abc',
      service_nostr_pubkey: MOCK_SERVICE_NOSTR_PUBKEY,
      nostr: AUTHORIZED_NOSTR
    });
  });
  renderPage();

  await waitFor(() => screen.getByText('Payment federation not accepting payments'));
  screen.getByRole('link', { name: 'Review' });
});

it('should explain the missing balance while a wallet recovers', async () => {
  vi.spyOn(adminCallModule, 'adminCall').mockImplementation((request) => {
    if (request === 'ListSeats') return Promise.resolve({ seats: [] });
    if (request === 'ListPaymentFederations') {
      return Promise.resolve({
        federations: [
          {
            federation_id: 'fed1',
            accepted: true,
            receivable: false,
            wallet: { ...walletStatus(null), recovering: true }
          }
        ]
      });
    }
    if (request === 'ShowPlans') return Promise.resolve({ plans: [] });
    return Promise.resolve({
      fman_name: 'blissful-chiffchaff',
      service_pubkey: 'abc',
      service_nostr_pubkey: MOCK_SERVICE_NOSTR_PUBKEY,
      nostr: AUTHORIZED_NOSTR
    });
  });
  renderPage();

  await waitFor(() => screen.getByText('Wallet recovering; balance temporarily unavailable.'));
  screen.getByText('Wallet recovering; balance temporarily unavailable');
  expect(screen.queryByText('Payment federation not accepting payments')).toBeNull();
});

// No stored approval once set up is how a host set up without a badge runs: it
// takes seats through guardian codes and is not asked to get approved, even
// where the flag has since turned off.
it('should report a host with no stored approval as taking seats through guardian codes', async () => {
  vi.spyOn(adminCallModule, 'adminCall').mockImplementation((request) => {
    if (request === 'ListSeats') return Promise.resolve({ seats: [] });
    if (request === 'ListPaymentFederations') {
      return Promise.resolve({
        federations: [
          {
            federation_id: 'fed1',
            accepted: true,
            receivable: true,
            wallet: walletStatus(0)
          }
        ]
      });
    }
    if (request === 'ShowPlans') return Promise.resolve({ plans: [] });
    if (request === 'ListSeatGrants') return Promise.resolve({ grants: [] });
    return Promise.resolve({
      fman_name: 'blissful-chiffchaff',
      service_pubkey: 'abc',
      service_nostr_pubkey: MOCK_SERVICE_NOSTR_PUBKEY,
      nostr: WAITING_NOSTR,
      badgeless_mg: true
    });
  });
  renderPage();

  await screen.findByText('Healthy · taking seats through guardian codes');
  expect(screen.queryByText('This host is not approved yet')).toBeNull();
  expect(screen.getByText('Guardian codes')).toBeTruthy();
  expect(screen.getByRole('link', { name: 'Get verified' }).getAttribute('href')).toBe(
    '/get-verified'
  );
});

const mockBadgelessFleet = (availableSlots: number) =>
  vi.spyOn(adminCallModule, 'adminCall').mockImplementation((request) => {
    if (request === 'ListSeats') return Promise.resolve({ seats: [] });
    if (request === 'ListPaymentFederations') return Promise.resolve({ federations: [] });
    if (request === 'ShowPlans') return Promise.resolve({ plans: [] });
    if (request === 'ListSeatGrants') return Promise.resolve({ grants: [] });
    if (request === 'ShowCapacity') return Promise.resolve({ available_slots: availableSlots });
    if (request === 'ShowGoingSeatPrice') {
      return Promise.resolve({
        going_seat_price: { price_msats: 25_000_000, guardians: 7, checked_at: 1_760_000_000 }
      });
    }
    return Promise.resolve({
      fman_name: 'blissful-chiffchaff',
      service_pubkey: 'abc',
      service_nostr_pubkey: MOCK_SERVICE_NOSTR_PUBKEY,
      nostr: WAITING_NOSTR,
      badgeless_mg: true
    });
  });

it('should estimate what a host without a badge could earn from its open seats', async () => {
  mockBadgelessFleet(2);
  renderPage();

  expect(
    await screen.findByText(
      "Estimate: your 2 open seats could earn about 50,000 sats at today's going price."
    )
  ).toBeTruthy();
});

it('should not estimate earnings for a host without a badge and no open seat', async () => {
  const call = mockBadgelessFleet(0);
  renderPage();

  await screen.findByText('Get found by new federations and earn from seats.');
  await waitFor(() => expect(call).toHaveBeenCalledWith('ShowCapacity'));
  await waitFor(() => expect(call).toHaveBeenCalledWith('ShowGoingSeatPrice'));
  expect(screen.queryByText(/could earn/)).toBeNull();
});

const mockBadgedFleet = (badgelessMg: boolean, grants: unknown[] = []) =>
  vi.spyOn(adminCallModule, 'adminCall').mockImplementation((request) => {
    if (request === 'ListSeats') return Promise.resolve({ seats: [] });
    if (request === 'ListPaymentFederations') return Promise.resolve({ federations: [] });
    if (request === 'ShowPlans') return Promise.resolve({ plans: [] });
    if (request === 'ListSeatGrants') return Promise.resolve({ grants });
    return Promise.resolve({
      fman_name: 'blissful-chiffchaff',
      service_pubkey: 'abc',
      service_nostr_pubkey: MOCK_SERVICE_NOSTR_PUBKEY,
      nostr: AUTHORIZED_NOSTR,
      badgeless_mg: badgelessMg
    });
  });

// Where the flag is off, a badged host is not told it takes seats through
// guardian codes.
it('should not list guardian codes for a badged host where they are off', async () => {
  mockBadgedFleet(false);
  renderPage();

  await screen.findByText('Fedi-verified selection');
  expect(screen.queryByText('Guardian codes')).toBeNull();
  expect(screen.queryByText('Free setup')).toBeNull();
});

// Flag off with an unused code left: the row stays so it can be revoked, and
// invites no new one.
it('should keep unused guardian codes manageable where they are off', async () => {
  mockBadgedFleet(false, [
    { grant_nonce: 'n', label: null, issued_at: 0, status: { state: 'unused', uri: 'u' } }
  ]);
  renderPage();

  expect(await screen.findByText('Guardian codes')).toBeTruthy();
  expect(screen.getByRole('link', { name: 'Manage guardian codes' })).toBeTruthy();
  expect(screen.queryByRole('link', { name: 'Create a guardian code' })).toBeNull();
});

it('should list guardian codes beside selection for a badged host where they are on', async () => {
  const call = mockBadgedFleet(true);
  renderPage();

  await screen.findByText('Fedi-verified selection');
  // A badged host has its own price; it never asks for the going one.
  expect(call).not.toHaveBeenCalledWith('ShowGoingSeatPrice');
  expect(await screen.findByText('Guardian codes')).toBeTruthy();
  expect(screen.getByRole('link', { name: 'Change price and seats' })).toBeTruthy();
});

it('should show a loading state instead of zero totals while queries are in flight', () => {
  vi.spyOn(adminCallModule, 'adminCall').mockImplementation(() => new Promise(() => {}));
  renderPage();

  screen.getByText(/loading/i);
  expect(screen.queryByText('Advertised and healthy')).not.toBeInTheDocument();
  expect(screen.queryByText('0 sats')).not.toBeInTheDocument();
});

it('should show an error banner, never the healthy banner, when a query fails', async () => {
  vi.spyOn(adminCallModule, 'adminCall').mockImplementation((request) => {
    if (request === 'ListSeats') return Promise.reject(new AdminApiError('seats unavailable'));
    if (request === 'ListPaymentFederations') {
      return Promise.resolve({ federations: [] });
    }
    if (request === 'ShowPlans') return Promise.resolve({ plans: [] });
    return Promise.resolve({
      service_pubkey: 'abc',
      service_nostr_pubkey: MOCK_SERVICE_NOSTR_PUBKEY,
      nostr: AUTHORIZED_NOSTR
    });
  });
  renderPage();

  await waitFor(() => screen.getByText('seats unavailable'));
  expect(screen.queryByText('Advertised and healthy')).not.toBeInTheDocument();
  expect(screen.queryByText('0 sats')).not.toBeInTheDocument();
  screen.getByRole('button', { name: 'Try again' });
});

// W2.2. The page used to render a banner INSTEAD of its content on any error,
// and query-core clears `error` only when `data === undefined` — so once the
// page had flipped it stayed blank through every later retry, for the whole
// outage rather than one render. Four failed attempts get there, which is one
// refresh under react-query's default `retry: 3`, which a daemon restart
// supplies comfortably.
it('should keep the earnings figures under a staleness marker for a whole outage', async () => {
  let isDaemonDown = false;
  let failedBalanceReads = 0;
  vi.spyOn(adminCallModule, 'adminCall').mockImplementation((request) => {
    if (isDaemonDown) {
      if (request === 'ListPaymentFederations') failedBalanceReads += 1;
      return Promise.reject(new AdminApiError('daemon restarting'));
    }
    if (request === 'ListSeats') return Promise.resolve({ seats: [] });
    if (request === 'ListPaymentFederations') {
      return Promise.resolve({
        federations: [
          {
            federation_id: 'fed1',
            accepted: true,
            receivable: true,
            wallet: walletStatus(12_000)
          }
        ]
      });
    }
    if (request === 'ShowPlans') return Promise.resolve({ plans: [] });
    return Promise.resolve({
      fman_name: 'blissful-chiffchaff',
      service_pubkey: 'abc',
      service_nostr_pubkey: MOCK_SERVICE_NOSTR_PUBKEY,
      nostr: AUTHORIZED_NOSTR
    });
  });
  const client = renderPage(
    new QueryClient({ defaultOptions: { queries: { retry: 3, retryDelay: 0 } } })
  );

  await waitFor(() => screen.getByText('12 sats'));

  isDaemonDown = true;
  await act(async () => {
    await client.refetchQueries();
  });

  expect(failedBalanceReads).toBe(4);
  await waitFor(() => screen.getByText('Showing last-known data'));
  screen.getByText('12 sats');
  screen.getByText('Readiness unavailable');
  expect(screen.queryByRole('button', { name: 'Try again' })).not.toBeInTheDocument();

  await act(async () => {
    await client.refetchQueries();
  });
  await act(async () => {
    await client.refetchQueries();
  });

  expect(failedBalanceReads).toBe(12);
  await waitFor(() => screen.getByText('Showing last-known data'));
  screen.getByText('12 sats');
  screen.getByText('Readiness unavailable');
});

// ListSeats and ListPaymentFederations resolve, so the page renders past its
// loading branch — but the per-seat fee queries have not answered. Summing those
// as zero would state a total the fleet never earned.
const mockAdminCallWithFees = (guardianFees: () => Promise<GuardianFeesResponse>) => {
  vi.spyOn(adminCallModule, 'adminCall').mockImplementation((request) => {
    if (request === 'ListSeats') {
      return Promise.resolve({
        seats: [
          {
            seat_id: 'seat1',
            fi_id: 'fi1',
            plan: { InfiniteBestEffort: { price_msats: 50_000_000 } },
            created_at_ms: 0,
            payment_claim: { state: 'success', at_ms: 1_700_000_000_000 },
            decommissioned: false
          }
        ]
      });
    }
    if (request === 'ListPaymentFederations') {
      return Promise.resolve({
        federations: [
          {
            federation_id: 'fed1',
            accepted: true,
            receivable: true,
            wallet: walletStatus(12_000)
          }
        ]
      });
    }
    if (request === 'ShowPlans') return Promise.resolve({ plans: [] });
    if (typeof request === 'object' && request !== null && 'GuardianFees' in request) {
      return guardianFees();
    }
    return Promise.resolve({
      service_pubkey: 'abc',
      service_nostr_pubkey: MOCK_SERVICE_NOSTR_PUBKEY,
      nostr: AUTHORIZED_NOSTR
    });
  });
};

it('should show an em dash, not zero, while the per-seat fee lookups are pending', async () => {
  mockAdminCallWithFees(() => new Promise(() => {}));
  renderPage();

  await waitFor(() => screen.getByText('12 sats'));

  expect(screen.getAllByText('—').length).toBeGreaterThan(0);
  expect(screen.queryByText('0 sats')).not.toBeInTheDocument();
});

it('should show an em dash, not zero, when every fee lookup failed', async () => {
  mockAdminCallWithFees(() => Promise.reject(new AdminApiError('no fee account')));
  renderPage();

  await waitFor(() => screen.getByText(/Guardian fees for 1 seat\(s\) couldn't be read/));

  expect(screen.getAllByText('—').length).toBeGreaterThan(0);
  expect(screen.queryByText('0 sats')).not.toBeInTheDocument();
});

it('should show an em dash, not a partial sum, when one federation balance is unreadable', async () => {
  // The daemon reports unreadable available ecash as null in the wallet projection.
  // Adding that in as a zero would state a seat-sale balance under "Not paid out yet" that the
  // fleet cannot vouch for — and the Wallet screen would show a different figure
  // for the same wallets.
  vi.spyOn(adminCallModule, 'adminCall').mockImplementation((request) => {
    if (request === 'ListSeats') return Promise.resolve({ seats: [] });
    if (request === 'ListPaymentFederations') {
      return Promise.resolve({
        federations: [
          {
            federation_id: 'fed1',
            accepted: true,
            receivable: true,
            wallet: walletStatus(12_000)
          },
          {
            federation_id: 'fed2',
            accepted: true,
            receivable: true,
            wallet: walletStatus(null)
          }
        ]
      });
    }
    if (request === 'ShowPlans') return Promise.resolve({ plans: [] });
    return Promise.resolve({
      service_pubkey: 'abc',
      service_nostr_pubkey: MOCK_SERVICE_NOSTR_PUBKEY,
      nostr: AUTHORIZED_NOSTR
    });
  });
  renderPage();

  await waitFor(() => screen.getByText('Advertised and healthy'));

  expect(screen.getByText('—')).toBeInTheDocument();
  expect(screen.queryByText('12 sats')).not.toBeInTheDocument();
});

it('should still total the balance when every federation reported one', async () => {
  vi.spyOn(adminCallModule, 'adminCall').mockImplementation((request) => {
    if (request === 'ListSeats') return Promise.resolve({ seats: [] });
    if (request === 'ListPaymentFederations') {
      return Promise.resolve({
        federations: [
          {
            federation_id: 'fed1',
            accepted: true,
            receivable: true,
            wallet: walletStatus(12_000)
          },
          {
            federation_id: 'fed2',
            accepted: true,
            receivable: true,
            wallet: walletStatus(8_000)
          }
        ]
      });
    }
    if (request === 'ShowPlans') return Promise.resolve({ plans: [] });
    return Promise.resolve({
      service_pubkey: 'abc',
      service_nostr_pubkey: MOCK_SERVICE_NOSTR_PUBKEY,
      nostr: AUTHORIZED_NOSTR
    });
  });
  renderPage();

  await waitFor(() => screen.getByText('20 sats'));
});

// W1.3. "Earned, all time" used to be the sum of the `remittances` list, which
// the daemon caps at 20 entries per seat, so the tile understated a busy seat
// forever. This seat has remitted 41,500,000 msat over its life and shows
// 16,000,000 msat of it in its window; with a 50,000,000 msat seat sale the tile
// reads 91,500 sats, where the old windowed sum read 66,000 sats.
it('should read the all-time tile from the lifetime figure, not the remittance window', async () => {
  // A day after the seat sale, so no timeline bucket happens to hold both and
  // the old windowed total is a number nothing else on the page produces.
  const remittedAt = Math.floor(1_700_000_000_000 / 1000) + 86_400;
  mockAdminCallWithFees(() =>
    Promise.resolve(
      guardianFeesResponse({
        lifetime_remitted_msat: 41_500_000,
        remittances: [
          { amount_msat: 6_000_000, txid: 'tx-newest', remitted_at_unix: remittedAt },
          { amount_msat: 4_000_000, txid: 'tx-middle', remitted_at_unix: remittedAt - 60 },
          { amount_msat: 6_000_000, txid: 'tx-oldest-shown', remitted_at_unix: remittedAt - 120 }
        ]
      })
    )
  );
  renderPage();

  await waitFor(() => screen.getByText('91,500 sats'));

  screen.getByText('Earned, all time');
  screen.getByText('41,500 sats');
  // The window's own sum, 16,000,000 msat, still shows on the timeline as recent
  // activity — but the total it used to produce appears nowhere.
  expect(screen.queryByText('66,000 sats')).not.toBeInTheDocument();
});

// The fault behind the old "Held in federations" tile: it read only the payment
// wallets, where seat sales land. A guardian fee lands in the seat's fee pool,
// so the one figure stayed at 12 sats however many fees arrived. The fees not
// paid out yet — pool plus collected ecash — get their own row, and neither the
// lifetime figure (which counts swept fees) nor the seat-sale balance stands in
// for it.
it('should show guardian fees not paid out beside an unchanged seat-sale balance', async () => {
  mockAdminCallWithFees(() =>
    Promise.resolve(
      guardianFeesResponse({
        collectable_msat: 3_000_000,
        wallet: walletStatus(1_000_000),
        lifetime_remitted_msat: 9_000_000
      })
    )
  );
  renderPage();

  const guardianFees = (
    await screen.findByText("Fees from federation members, held in each seat's fee account.")
  ).parentElement?.parentElement as HTMLElement;
  await waitFor(() => within(guardianFees).getByText('4,000 sats'));

  const seatSales = screen.getByText('Buyer payments, held in your payment federations.')
    .parentElement?.parentElement as HTMLElement;
  within(seatSales).getByText('12 sats');
  screen.getByText('9,000 sats');
  expect(screen.getByRole('link', { name: 'Withdraw guardian fees' })).toHaveAttribute(
    'href',
    '/payouts'
  );
});

it('should render the signed-off earnings presentation unchanged once populated', async () => {
  vi.spyOn(adminCallModule, 'adminCall').mockImplementation((request) => {
    if (request === 'ListSeats') {
      return Promise.resolve({
        seats: [
          {
            seat_id: 'seat1',
            fi_id: 'fi1',
            plan: { InfiniteBestEffort: { price_msats: 50_000_000 } },
            created_at_ms: 0,
            payment_claim: { state: 'success', at_ms: 1_700_000_000_000 },
            decommissioned: false
          }
        ]
      });
    }
    if (request === 'ListPaymentFederations') {
      return Promise.resolve({
        federations: [
          {
            federation_id: 'fed1',
            accepted: true,
            receivable: true,
            wallet: walletStatus(12_000)
          }
        ]
      });
    }
    if (request === 'ShowPlans') return Promise.resolve({ plans: [] });
    if (typeof request === 'object' && request !== null && 'GuardianFees' in request) {
      return Promise.resolve(guardianFeesResponse());
    }
    return Promise.resolve({
      service_pubkey: 'abc',
      service_nostr_pubkey: MOCK_SERVICE_NOSTR_PUBKEY,
      nostr: AUTHORIZED_NOSTR
    });
  });
  renderPage();

  await waitFor(() => screen.getByText('Advertised and healthy'));
  screen.getByText('12 sats');
  expect(screen.getAllByText('50,000 sats').length).toBeGreaterThan(0);
  screen.getByText('*Network fees apply');
  screen.getByText(/A seat sale is counted once the buyer's payment has completed/);
});
