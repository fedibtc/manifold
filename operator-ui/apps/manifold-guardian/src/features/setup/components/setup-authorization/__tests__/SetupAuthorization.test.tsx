import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { act, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { MOCK_HOLDER_PUBKEY, MOCK_SERVICE_NOSTR_PUBKEY } from '@/mocks/world/keys';
import * as adminCallModule from '@/shared/api/adminCall';
import { AdminApiError } from '@/shared/api/errors';
import { ONBOARDING_KEY, useOnboarding } from '@/shared/api/hooks/use-onboarding/useOnboarding';
import { SetupAuthorization } from '../SetupAuthorization';

const waiting = {
  service_pubkey: '02abc',
  service_nostr_pubkey: MOCK_SERVICE_NOSTR_PUBKEY,
  badgeless_mg: true,
  holder_authorization_skippable: true,
  nostr: { state: 'not_observed', checked_at: 1_760_000_000 }
};

const observed = {
  ...waiting,
  nostr: {
    state: 'authorization_observed',
    authorizations: [],
    holders: [MOCK_HOLDER_PUBKEY],
    checked_at: 1_760_000_000
  }
};

const renderAuthorization = (onSettled = vi.fn(), initial: unknown = waiting) => {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  client.setQueryData(ONBOARDING_KEY, initial);
  render(
    <QueryClientProvider client={client}>
      <SetupAuthorization onSettled={onSettled} />
    </QueryClientProvider>
  );
  return { onSettled };
};

afterEach(() => {
  vi.restoreAllMocks();
});

describe('SetupAuthorization', () => {
  it('should contact the relay only when the operator checks now', async () => {
    const adminCall = vi.spyOn(adminCallModule, 'adminCall').mockResolvedValueOnce(waiting);
    renderAuthorization();

    await screen.findByText(MOCK_SERVICE_NOSTR_PUBKEY);
    expect(adminCall).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('button', { name: 'Check approval' }));
    await vi.waitFor(() => expect(adminCall).toHaveBeenCalledWith('RefreshHolderAuthorizations'));
  });

  it('should let the operator start the first relay read from a fresh start', async () => {
    const adminCall = vi.spyOn(adminCallModule, 'adminCall').mockResolvedValueOnce(observed);
    renderAuthorization(vi.fn(), { ...waiting, nostr: { state: 'checking' } });

    await screen.findByText(MOCK_SERVICE_NOSTR_PUBKEY);
    expect(adminCall).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('button', { name: 'Check approval' }));
    await vi.waitFor(() => expect(adminCall).toHaveBeenCalledWith('RefreshHolderAuthorizations'));
    await screen.findByText(/Approved\. Continuing to the terms step/i);
  });

  // The relay read used to share the Onboarding query, so any later
  // invalidation of that key repeated it without the operator asking.
  it('should not repeat the relay read when onboarding is invalidated after a check', async () => {
    const adminCall = vi.spyOn(adminCallModule, 'adminCall').mockResolvedValue(waiting);
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    client.setQueryData(ONBOARDING_KEY, waiting);
    // SetupGate's observer, which keeps the Onboarding query enabled in the app.
    const Gate = () => {
      useOnboarding();
      return null;
    };
    render(
      <QueryClientProvider client={client}>
        <Gate />

        <SetupAuthorization onSettled={vi.fn()} />
      </QueryClientProvider>
    );

    fireEvent.click(screen.getByRole('button', { name: 'Check approval' }));
    await vi.waitFor(() => expect(adminCall).toHaveBeenCalledWith('RefreshHolderAuthorizations'));
    await act(async () => {
      await client.invalidateQueries({ queryKey: ONBOARDING_KEY });
    });

    expect(adminCall.mock.calls.map(([request]) => request)).toEqual([
      'RefreshHolderAuthorizations',
      'Onboarding'
    ]);
  });

  it('should keep a refresh result over an older onboarding read still in flight', async () => {
    let releaseOnboarding!: (value: typeof waiting) => void;
    let finishRefresh!: (value: typeof observed) => void;
    const adminCall = vi.spyOn(adminCallModule, 'adminCall').mockImplementation((request) =>
      request === 'Onboarding'
        ? new Promise((resolve) => {
            releaseOnboarding = resolve;
          })
        : new Promise((resolve) => {
            finishRefresh = resolve;
          })
    );
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    client.setQueryData(ONBOARDING_KEY, waiting);
    const Gate = () => {
      useOnboarding();
      return null;
    };
    render(
      <QueryClientProvider client={client}>
        <Gate />

        <SetupAuthorization onSettled={vi.fn()} />
      </QueryClientProvider>
    );

    await act(async () => {
      void client.refetchQueries({ queryKey: ONBOARDING_KEY });
    });
    fireEvent.click(screen.getByRole('button', { name: 'Check approval' }));
    await vi.waitFor(() => expect(adminCall).toHaveBeenCalledWith('RefreshHolderAuthorizations'));
    await act(async () => {
      finishRefresh(observed);
    });
    await screen.findByText(/Approved\. Continuing to the terms step/i);
    await act(async () => {
      releaseOnboarding(waiting);
    });

    expect(client.getQueryData(ONBOARDING_KEY)).toEqual(observed);
    expect(client.getQueryState(ONBOARDING_KEY)?.status).toBe('success');
  });

  it('should move on without a badge when the operator skips', async () => {
    const skipped = { ...waiting, stage: 'initial_offer' };
    const adminCall = vi.spyOn(adminCallModule, 'adminCall').mockResolvedValue(skipped);
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    client.setQueryData(ONBOARDING_KEY, waiting);
    const onSettled = vi.fn();
    render(
      <QueryClientProvider client={client}>
        <SetupAuthorization onSettled={onSettled} />
      </QueryClientProvider>
    );

    fireEvent.click(screen.getByRole('button', { name: 'Set up without a badge' }));

    await vi.waitFor(() => expect(onSettled).toHaveBeenCalledTimes(1));
    expect(adminCall.mock.calls.map(([request]) => request)).toEqual(['SkipHolderAuthorization']);
    expect(client.getQueryData(ONBOARDING_KEY)).toEqual(skipped);
  });

  // The daemon decides; the flag alone does not, either way.
  it.each([
    ['the daemon refuses the skip', { badgeless_mg: false, holder_authorization_skippable: false }],
    ['the daemon does not say', { badgeless_mg: true, holder_authorization_skippable: undefined }]
  ])('should offer no badgeless path where %s', async (_name, fields) => {
    renderAuthorization(vi.fn(), { ...waiting, ...fields });

    await screen.findByText(MOCK_SERVICE_NOSTR_PUBKEY);
    expect(screen.queryByRole('button', { name: 'Set up without a badge' })).toBeNull();
    expect(screen.queryByText(/No Trusted badge\?/)).toBeNull();
  });

  // Flag off, but restored seats came from guardian codes: the skip gets the
  // host through setup, without promising new codes.
  it('should offer the skip for restored code seats without promising new codes', async () => {
    renderAuthorization(vi.fn(), {
      ...waiting,
      badgeless_mg: false,
      holder_authorization_skippable: true
    });

    expect(await screen.findByRole('button', { name: 'Set up without a badge' })).toBeTruthy();
    expect(screen.getByText(/restored with seats that came from guardian codes/)).toBeTruthy();
    expect(screen.queryByText(/you give a guardian code to/)).toBeNull();
  });

  it('should stay on the step and say why when the skip is refused', async () => {
    vi.spyOn(adminCallModule, 'adminCall').mockRejectedValue(
      new AdminApiError('this Manifold Fedimint Guardian has not completed setup')
    );
    const { onSettled } = renderAuthorization();

    fireEvent.click(screen.getByRole('button', { name: 'Set up without a badge' }));

    await screen.findByText('this Manifold Fedimint Guardian has not completed setup');
    expect(onSettled).not.toHaveBeenCalled();
  });

  it('should show the key an attester signs over', async () => {
    renderAuthorization();

    await screen.findByText(MOCK_SERVICE_NOSTR_PUBKEY);
  });

  it('should say it is waiting while no approval has been observed', async () => {
    renderAuthorization();

    await screen.findByText(/Waiting for approval/i);
  });

  // Design sign-off: a greyed-out Continue made "Continue without a badge" look
  // like the fast way forward. The badge path has the one primary action, and
  // the badgeless route comes after the badge steps, not before them.
  it('should put the badge path first and the badgeless route after it', async () => {
    renderAuthorization();

    await screen.findByText(/Waiting for approval/i);
    expect(screen.queryByRole('button', { name: 'Continue' })).toBeNull();
    const steps = screen.getByText('Open PeerBadge');
    const check = screen.getByRole('button', { name: 'Check approval' });
    const skip = screen.getByRole('button', { name: 'Set up without a badge' });
    expect(steps.compareDocumentPosition(check) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(check.compareDocumentPosition(skip) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  });

  // The paragraph used to render in both states, so an approved operator read
  // "setup cannot continue past this step" beside an enabled Continue button.
  it('should drop the blocked-setup sentence once the fleet is approved', async () => {
    renderAuthorization(vi.fn(), observed);

    await screen.findByText(/Approved\. Continuing to the terms step/i);
    expect(screen.queryByText(/setup cannot continue past this step/i)).toBeNull();
    expect(screen.getByRole('button', { name: 'Continue now' })).toBeTruthy();
  });

  it('should show only the approved confirmation once the host is authorised', async () => {
    renderAuthorization(vi.fn(), observed);

    await screen.findByText(/Approved\. Continuing to the terms step/i);
    expect(screen.getByText('Approved')).toBeTruthy();
    expect(screen.queryByRole('heading', { name: 'Open PeerBadge' })).toBeNull();
    expect(screen.queryByRole('heading', { name: 'Open your badge' })).toBeNull();
    expect(screen.queryByRole('heading', { name: 'Scan this code' })).toBeNull();
    expect(screen.queryByRole('img')).toBeNull();
    expect(document.querySelector('svg')).toBeNull();
    expect(screen.queryByText(MOCK_SERVICE_NOSTR_PUBKEY)).toBeNull();
    expect(screen.queryByRole('button', { name: /copy the authorization request/i })).toBeNull();
    expect(screen.queryByRole('button', { name: 'Check approval' })).toBeNull();
    expect(screen.queryByRole('button', { name: /What is PeerBadge\?/ })).toBeNull();
    expect(screen.queryByRole('button', { name: /Need a Trusted badge\?/ })).toBeNull();
    expect(screen.queryByRole('button', { name: /Having trouble\?/ })).toBeNull();
    expect(screen.queryByText(/Use the PeerBadge app on your phone/)).toBeNull();
    expect(screen.getByRole('button', { name: 'Continue now' })).toBeTruthy();
  });

  // Fake timers never advance here, so no automatic tick can stand in for the
  // click: the calls after it are the ones the operator asked for.
  it('should force an immediate poll when the operator checks now', async () => {
    vi.useFakeTimers();
    try {
      const adminCall = vi.spyOn(adminCallModule, 'adminCall').mockResolvedValue(waiting);
      renderAuthorization();

      await vi.waitFor(() => screen.getByText('Scan this code'));
      const button = screen.getByRole('button', { name: 'Check approval' });
      const callsBeforeClick = adminCall.mock.calls.length;

      await act(async () => {
        fireEvent.click(button);
      });

      expect(adminCall.mock.calls.slice(callsBeforeClick).map(([request]) => request)).toEqual([
        'RefreshHolderAuthorizations'
      ]);
    } finally {
      vi.useRealTimers();
    }
  });

  it('should retain the last observed state when a manual refresh fails', async () => {
    vi.spyOn(adminCallModule, 'adminCall').mockRejectedValue(
      new AdminApiError('authorization watch unavailable')
    );
    renderAuthorization();

    fireEvent.click(screen.getByRole('button', { name: 'Check approval' }));
    await vi.waitFor(() => expect(screen.getByText(/Waiting for approval/i)).toBeTruthy());
  });

  it('should continue on its own once the authorization is observed', async () => {
    vi.useFakeTimers();
    try {
      const { onSettled } = renderAuthorization(vi.fn(), observed);

      await vi.waitFor(() => expect(screen.getByRole('status').textContent).toMatch(/approved/i));
      expect(screen.queryByRole('button', { name: 'Skip for now' })).toBeNull();
      expect(onSettled).not.toHaveBeenCalled();

      await act(async () => {
        vi.advanceTimersByTime(2000);
      });

      expect(onSettled).toHaveBeenCalledTimes(1);
    } finally {
      vi.useRealTimers();
    }
  });

  it('should continue once when the timer and the manual action race', async () => {
    vi.useFakeTimers();
    try {
      const { onSettled } = renderAuthorization(vi.fn(), observed);

      const button = await vi.waitFor(() => screen.getByRole('button', { name: 'Continue now' }));

      await act(async () => {
        fireEvent.click(button);
        vi.advanceTimersByTime(2000);
      });

      expect(onSettled).toHaveBeenCalledTimes(1);
    } finally {
      vi.useRealTimers();
    }
  });

  it('should clear its timer when it unmounts', async () => {
    vi.useFakeTimers();
    try {
      vi.spyOn(adminCallModule, 'adminCall').mockResolvedValue(observed);
      const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
      client.setQueryData(ONBOARDING_KEY, observed);
      const onSettled = vi.fn();
      const { unmount } = render(
        <QueryClientProvider client={client}>
          <SetupAuthorization onSettled={onSettled} />
        </QueryClientProvider>
      );

      await vi.waitFor(() => expect(screen.getByRole('status')).toBeTruthy());
      unmount();

      await act(async () => {
        vi.advanceTimersByTime(5000);
      });

      expect(onSettled).not.toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
    }
  });
});
