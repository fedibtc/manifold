import type { GuardianLinkResponse } from '@operator-ui/types';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { GuardianLink } from '@/features/phone-link/components/guardian-link/GuardianLink';
import * as adminCallModule from '@/shared/api/adminCall';

const unlinked: GuardianLinkResponse = { availability: 'ready', link: null, offer: null };
const offer = { uri: 'manifold:guardian-link?secret=mock-only', expires_at: 1700004200 };

const renderLink = () => {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  render(
    <QueryClientProvider client={client}>
      <GuardianLink />
    </QueryClientProvider>
  );
  return client;
};

const linkedPhone = (
  state: 'active' | 'inactive' | 'terminal' | 'pull',
  lastCheckedAt: number | null = null
): GuardianLinkResponse => ({
  availability: 'ready',
  link: {
    device_label: 'Pixel 8',
    linked_at: 1700003900,
    last_notified_at: null,
    last_checked_at: lastCheckedAt,
    notified_reasons: [],
    delivery: { state, reason: state === 'terminal' ? 'hook_target_gone' : null }
  },
  offer: null
});

beforeEach(() => vi.spyOn(Date, 'now').mockReturnValue(1700004000000));

afterEach(() => vi.restoreAllMocks());

it('should mint a code on its own when no phone is linked and show it as a QR', async () => {
  let status = unlinked;
  const call = vi.spyOn(adminCallModule, 'adminCall').mockImplementation(async (request) => {
    if (request === 'CreateGuardianLinkOffer') status = { ...unlinked, offer };
    return status as never;
  });
  renderLink();

  expect(await screen.findByRole('img', { name: 'Guardian link QR code' })).toBeInTheDocument();
  expect(call.mock.calls.filter(([request]) => request === 'CreateGuardianLinkOffer')).toHaveLength(
    1
  );
  expect(screen.queryByRole('button', { name: 'Cancel' })).not.toBeInTheDocument();
});

it('should report a failed mint inline once, without claiming there is a code', async () => {
  const call = vi.spyOn(adminCallModule, 'adminCall').mockImplementation(async (request) => {
    if (request === 'CreateGuardianLinkOffer') throw new Error('gateway offline');
    return unlinked as never;
  });
  renderLink();

  expect(await screen.findByRole('alert')).toHaveTextContent('gateway offline');
  expect(screen.queryByRole('img')).not.toBeInTheDocument();
  await waitFor(() =>
    expect(
      call.mock.calls.filter(([request]) => request === 'CreateGuardianLinkOffer')
    ).toHaveLength(1)
  );
});

it('should treat an expired code the daemon still returns as missing and mint a new one', async () => {
  let status: GuardianLinkResponse = { ...unlinked, offer: { ...offer, expires_at: 1 } };
  const call = vi.spyOn(adminCallModule, 'adminCall').mockImplementation(async (request) => {
    if (request === 'CreateGuardianLinkOffer') status = { ...unlinked, offer };
    return status as never;
  });
  renderLink();

  await waitFor(() => expect(call).toHaveBeenCalledWith('CreateGuardianLinkOffer'));
  expect(await screen.findByRole('img', { name: 'Guardian link QR code' })).toBeInTheDocument();
});

it('should drop the connected banner once the new phone stops getting alerts', async () => {
  let status: GuardianLinkResponse = { ...unlinked, offer };
  vi.spyOn(adminCallModule, 'adminCall').mockImplementation(async () => status as never);
  const client = renderLink();
  await screen.findByRole('img', { name: 'Guardian link QR code' });

  status = linkedPhone('active');
  await client.refetchQueries();
  expect(await screen.findByText('Phone connected')).toBeInTheDocument();

  status = linkedPhone('terminal');
  await client.refetchQueries();
  expect(await screen.findByText('Notifications stopped')).toBeInTheDocument();
  expect(screen.queryByText('Phone connected')).not.toBeInTheDocument();
});

it('should ask to open the Fedi app while alerts are not reaching the phone', async () => {
  const call = vi
    .spyOn(adminCallModule, 'adminCall')
    .mockResolvedValue(linkedPhone('inactive') as never);
  renderLink();

  expect(await screen.findByText('Not reaching your phone')).toBeInTheDocument();
  expect(screen.getByRole('alert')).toHaveTextContent('Open the Fedi app on your phone');
  expect(screen.queryByText('Notifications active')).not.toBeInTheDocument();
  // Still linked: no new code, and Unlink stays.
  expect(screen.queryByRole('button', { name: 'Reconnect phone' })).not.toBeInTheDocument();
  expect(screen.getByRole('button', { name: 'Unlink' })).toBeInTheDocument();
  expect(call).not.toHaveBeenCalledWith('CreateGuardianLinkOffer');
});

it('should show when a phone that asks for alerts last checked, and offer no test alert', async () => {
  vi.spyOn(adminCallModule, 'adminCall').mockResolvedValue(
    linkedPhone('pull', 1700004000 - 120) as never
  );
  renderLink();

  // One ask proves only that the link worked then: no claim that alerts arrive.
  expect(await screen.findByText('Linked')).toBeInTheDocument();
  expect(screen.queryByText('Notifications active')).not.toBeInTheDocument();
  expect(screen.getByText('Last checked')).toBeInTheDocument();
  expect(screen.getByText(/^Today, \d\d:\d\d$/)).toBeInTheDocument();
  // It is never pushed to, so there is no notification time to show.
  expect(screen.queryByText('Last notification')).not.toBeInTheDocument();
  expect(screen.queryByRole('button', { name: /test alert/ })).not.toBeInTheDocument();
  expect(screen.queryByRole('alert')).not.toBeInTheDocument();
  expect(screen.getByText(/checks for alerts every few hours/)).toBeInTheDocument();
});

it('should claim nothing more than the last check for a phone that stopped asking long ago', async () => {
  // Uninstalled, or linked to another guardian: the MG cannot tell.
  const monthsAgo = 1700004000 - 90 * 24 * 3600;
  vi.spyOn(adminCallModule, 'adminCall').mockResolvedValue(linkedPhone('pull', monthsAgo) as never);
  renderLink();

  expect(await screen.findByText('Linked')).toBeInTheDocument();
  expect(screen.queryByText('Notifications active')).not.toBeInTheDocument();
  expect(screen.queryByText(/^Today/)).not.toBeInTheDocument();
  expect(screen.getByText('Last checked').nextSibling).not.toHaveTextContent('Not yet');
});

it('should say a newly linked phone will check, not that it will get alerts', async () => {
  let status: GuardianLinkResponse = { ...unlinked, offer };
  vi.spyOn(adminCallModule, 'adminCall').mockImplementation(async () => status as never);
  const client = renderLink();
  await screen.findByRole('img', { name: 'Guardian link QR code' });

  status = linkedPhone('pull');
  await client.refetchQueries();
  const banner = await screen.findByRole('status');
  expect(banner).toHaveTextContent('Phone linked');
  expect(banner).toHaveTextContent('will check for guardian alerts every few hours');
  expect(banner).not.toHaveTextContent('will now get guardian alerts');
});

it('should keep a phone an older app linked as pushed, without the check cadence', async () => {
  vi.spyOn(adminCallModule, 'adminCall').mockResolvedValue(linkedPhone('active') as never);
  renderLink();

  expect(await screen.findByText('Notifications active')).toBeInTheDocument();
  expect(screen.getByText('Last notification')).toBeInTheDocument();
  expect(screen.queryByText(/checks for alerts every few hours/)).not.toBeInTheDocument();
});

it('should not call a phone that has not checked yet active', async () => {
  vi.spyOn(adminCallModule, 'adminCall').mockResolvedValue(linkedPhone('pull') as never);
  renderLink();

  expect(await screen.findByText('Waiting for your phone')).toBeInTheDocument();
  expect(screen.queryByText('Notifications active')).not.toBeInTheDocument();
  expect(screen.getByText('Not yet')).toBeInTheDocument();
  expect(screen.getByRole('button', { name: 'Unlink' })).toBeInTheDocument();
});
