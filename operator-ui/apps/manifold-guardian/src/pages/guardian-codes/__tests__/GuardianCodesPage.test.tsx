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

it('should send the host to the Overview and read no codes where codes are off', async () => {
  const call = renderAt((request) =>
    request === 'Onboarding' ? { badgeless_mg: false } : { grants: [] }
  );

  await screen.findByText('Overview page');
  expect(requested(call)).not.toContain('ListSeatGrants');
  expect(requested(call)).not.toContain('ShowCapacity');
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
