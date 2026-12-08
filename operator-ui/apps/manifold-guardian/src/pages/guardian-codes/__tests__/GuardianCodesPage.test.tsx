import type { AdminRequest, SeatGrantEntry } from '@operator-ui/types';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { createMemoryRouter, RouterProvider } from 'react-router-dom';
import { afterEach, expect, it, vi } from 'vitest';
import { SEAT_GRANTS_KEY } from '@/features/guardian-codes/api/hooks/use-seat-grants/useSeatGrants';
import { GuardianCodesPage } from '@/pages/guardian-codes/GuardianCodesPage';
import * as adminCallModule from '@/shared/api/adminCall';

const NONCE = 'ab'.repeat(32);
const URI = 'manifold:seat-grant?v=1&grant=lisbon';
const unused: SeatGrantEntry = {
  grant_nonce: NONCE,
  label: 'Lisbon meetup',
  issued_at: 1_786_000_000,
  status: { state: 'unused', uri: URI }
};

let client: QueryClient;

const renderAt = (answer: (request: AdminRequest) => unknown) => {
  const call = vi
    .spyOn(adminCallModule, 'adminCall')
    .mockImplementation((request) => Promise.resolve(answer(request)));
  client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const router = createMemoryRouter(
    [
      { path: '/', element: <p>Overview page</p> },
      { path: '/guardian-codes', element: <GuardianCodesPage /> }
    ],
    { initialEntries: ['/guardian-codes'] }
  );
  render(
    <QueryClientProvider client={client}>
      <RouterProvider router={router} />
    </QueryClientProvider>
  );
  return call;
};

const requested = (call: ReturnType<typeof renderAt>) =>
  call.mock.calls.map(([request]) =>
    typeof request === 'string' ? request : Object.keys(request)[0]
  );

afterEach(() => vi.restoreAllMocks());

const badged = { stage: 'complete', nostr: { state: 'authorization_observed' } };

// Flag off: the page lives only while an unused code remains to view or
// revoke, for a badged host and a host without a badge alike.
it.each([
  ['no code was issued', []],
  ['every code is used or revoked', [{ ...unused, status: { state: 'revoked' } }]]
] as const)('should send the operator to the Overview where codes are off and %s', async (_n, grants) => {
  const call = renderAt((request) =>
    request === 'Onboarding' ? { ...badged, badgeless_mg: false } : { grants }
  );

  await screen.findByText('Overview page');
  expect(requested(call)).not.toContain('ShowCapacity');
});

it.each([
  ['a badged host', badged],
  ['a host without a badge', { stage: 'complete', nostr: { state: 'checking' } }]
])('should let %s view and revoke unused codes, but not create one, where codes are off', async (_n, host) => {
  renderAt((request) => {
    if (request === 'Onboarding') return { ...host, badgeless_mg: false };
    if (request === 'ListSeatGrants') return { grants: [unused] };
    if (request === 'ShowCapacity') return { available_slots: 2 };
    return {};
  });

  expect(await screen.findByRole('button', { name: 'Show code' })).toBeTruthy();
  expect(screen.getByRole('button', { name: 'Revoke' })).toBeTruthy();
  expect(screen.queryByRole('button', { name: 'Create a guardian code' })).toBeNull();
  expect(screen.queryByText('Overview page')).toBeNull();
});

// A failed list read is not proof there is nothing to revoke: the page stays
// and says so.
it('should stay on the page when the code list cannot be read where codes are off', async () => {
  renderAt((request) => {
    if (request === 'Onboarding') return { ...badged, badgeless_mg: false };
    if (request === 'ListSeatGrants') return Promise.reject(new Error('daemon restarting'));
    if (request === 'ShowCapacity') return { available_slots: 2 };
    return {};
  });

  expect(await screen.findByRole('heading', { name: 'Guardian codes' })).toBeTruthy();
  expect(screen.queryByText('Overview page')).toBeNull();
  expect(screen.queryByRole('button', { name: 'Create a guardian code' })).toBeNull();
});

// Where the flag is on, the list is not needed to decide, and create shows
// before any code exists.
it('should offer create where codes are on, with no code yet', async () => {
  renderAt((request) => {
    if (request === 'Onboarding') return { ...badged, badgeless_mg: true };
    if (request === 'ListSeatGrants') return { grants: [] };
    if (request === 'ShowCapacity') return { available_slots: 2 };
    return {};
  });

  expect(await screen.findByRole('button', { name: 'Create a guardian code' })).toBeTruthy();
  expect(await screen.findByText(/Create one when/)).toBeTruthy();
});

it('should show nothing and read no codes until onboarding answers', async () => {
  const call = renderAt((request) =>
    request === 'Onboarding' ? new Promise(() => {}) : { grants: [] }
  );

  await waitFor(() => expect(requested(call)).toContain('Onboarding'));
  expect(screen.queryByRole('heading', { name: 'Guardian codes' })).toBeNull();
  expect(screen.queryByText('Overview page')).toBeNull();
  expect(requested(call)).not.toContain('ListSeatGrants');
});

// An FA can redeem the code while its share view is open; the view must not
// keep offering a code that no longer works.
it.each([
  ['used', { state: 'used', seat_id: 'seat-7' }],
  ['revoked', { state: 'revoked' }]
] as const)('should close the share view once the code is %s', async (_name, status) => {
  let grants: SeatGrantEntry[] = [unused];
  renderAt((request) => {
    if (request === 'Onboarding') return { badgeless_mg: true };
    if (request === 'ListSeatGrants') return { grants };
    if (request === 'ShowCapacity') return { available_slots: 2 };
    return {};
  });

  fireEvent.click(await screen.findByRole('button', { name: 'Show code' }));
  expect(screen.getByText(URI)).toBeTruthy();

  grants = [{ ...unused, status }];
  await act(() => client.invalidateQueries({ queryKey: SEAT_GRANTS_KEY }));

  await waitFor(() => expect(screen.queryByText(URI)).toBeNull());
  expect(screen.queryByRole('button', { name: 'Copy guardian code' })).toBeNull();
  expect(screen.getByRole('button', { name: 'Create a guardian code' })).toBeTruthy();
});

// The daemon confirmed the revocation; a list read failing afterwards must not
// leave the code shown as unused with its Show code and Revoke still offered.
it('should show a confirmed revocation even when the next list read fails', async () => {
  let listReads = 0;
  vi.spyOn(adminCallModule, 'adminCall').mockImplementation((request) => {
    if (request === 'Onboarding') return Promise.resolve({ badgeless_mg: true });
    if (request === 'ShowCapacity') return Promise.resolve({ available_slots: 2 });
    if (request === 'ListSeatGrants') {
      listReads += 1;
      return listReads === 1
        ? Promise.resolve({ grants: [unused] })
        : Promise.reject(new Error('relay down'));
    }
    if (typeof request === 'object' && 'RevokeSeatGrant' in request) {
      return Promise.resolve({ ...unused, status: { state: 'revoked' } });
    }
    return Promise.resolve({});
  });
  client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const router = createMemoryRouter([{ path: '/', element: <GuardianCodesPage /> }]);
  render(
    <QueryClientProvider client={client}>
      <RouterProvider router={router} />
    </QueryClientProvider>
  );

  fireEvent.click(await screen.findByRole('button', { name: 'Revoke' }));
  fireEvent.click(screen.getByRole('button', { name: 'Revoke code' }));

  await screen.findByText('Revoked');
  await waitFor(() => expect(listReads).toBeGreaterThan(1));
  expect(screen.getByText('Revoked')).toBeTruthy();
  expect(screen.queryByRole('button', { name: 'Show code' })).toBeNull();
  expect(screen.queryByText('Unused')).toBeNull();
});
