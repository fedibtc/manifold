import type { OnboardingResponse } from '@operator-ui/types';
import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { MOCK_HOLDER_PUBKEY, MOCK_SERVICE_NOSTR_PUBKEY } from '@/mocks/world/keys';
import { AdminApiError, NetworkError } from '@/shared/api/errors';

// The encoded value is the whole point of the QR and is otherwise unreadable
// from the rendered SVG, so the code stands in for the real renderer.
vi.mock('qrcode.react', () => ({
  QRCodeSVG: ({ value }: { value: string }) => <div data-testid="qr">{value}</div>
}));

import { AuthorizationPanel } from '../AuthorizationPanel';

const waiting: OnboardingResponse = {
  stage: 'holder_authorization',
  runtime: 'starting',
  fman_name: 'mutual-hamster',
  service_pubkey: '02abc',
  service_nostr_pubkey: MOCK_SERVICE_NOSTR_PUBKEY,
  badgeless_mg: true,
  nostr: { state: 'not_observed', checked_at: 1_760_000_000 },
  fman_version: {
    current: '0.1.0',
    latest: '0.1.0',
    update_required: false,
    security_update: false
  }
};

const observed: OnboardingResponse = {
  ...waiting,
  nostr: {
    state: 'authorization_observed',
    authorizations: 1,
    holders: [MOCK_HOLDER_PUBKEY],
    checked_at: 1_760_000_000
  }
};

describe('AuthorizationPanel', () => {
  it('should render the service nostr key in full', () => {
    render(<AuthorizationPanel data={waiting} isLoading={false} error={null} />);

    expect(screen.getByText(MOCK_SERVICE_NOSTR_PUBKEY)).toBeTruthy();
  });

  it('should encode a holder-parsable authorization request in the QR', () => {
    render(<AuthorizationPanel data={waiting} isLoading={false} error={null} />);

    expect(screen.getByTestId('qr').textContent).toBe(
      `{"subject_pubkey":"${MOCK_SERVICE_NOSTR_PUBKEY}"}`
    );
  });

  it('should offer a copy control for the request a holder pastes', () => {
    render(<AuthorizationPanel data={waiting} isLoading={false} error={null} />);

    expect(screen.getByRole('button', { name: /copy the authorization request/i })).toBeTruthy();
  });

  // The request is JSON and the key is not. An unlabelled icon beside the key
  // handed over the request, so the operator who wanted the key got the wrong
  // value and read the control as broken.
  it('should name the request copy control on screen, not just to a reader', () => {
    render(<AuthorizationPanel data={waiting} isLoading={false} error={null} />);

    expect(screen.getByText('Copy the authorization request')).toBeTruthy();
  });

  it('should offer a copy control for the key it shows beside it', () => {
    render(<AuthorizationPanel data={waiting} isLoading={false} error={null} />);

    expect(screen.getByRole('button', { name: /copy the service nostr public key/i })).toBeTruthy();
  });

  // The reported defect: the icon beside the key put
  // `{"subject_pubkey":"…"}` on the clipboard. Asserting on the rendered props
  // would not have caught it, so these assert what the clipboard receives.
  describe('what each control puts on the clipboard', () => {
    const originalClipboard = navigator.clipboard;

    afterEach(() => {
      Object.assign(navigator, { clipboard: originalClipboard });
      vi.restoreAllMocks();
    });

    const clickAndReadClipboard = async (name: RegExp) => {
      const writeText = vi.fn().mockResolvedValue(undefined);
      Object.assign(navigator, { clipboard: { writeText } });
      render(<AuthorizationPanel data={waiting} isLoading={false} error={null} />);

      fireEvent.click(screen.getByRole('button', { name }));

      await waitFor(() => expect(writeText).toHaveBeenCalled());
      return writeText.mock.calls[0][0];
    };

    it('should put the bare key on the clipboard, not a JSON envelope', async () => {
      const copied = await clickAndReadClipboard(/copy the service nostr public key/i);

      expect(copied).toBe(MOCK_SERVICE_NOSTR_PUBKEY);
      expect(copied).not.toContain('subject_pubkey');
    });

    it('should put the parsable request on the clipboard from the request control', async () => {
      const copied = await clickAndReadClipboard(/copy the authorization request/i);

      expect(copied).toBe(`{"subject_pubkey":"${MOCK_SERVICE_NOSTR_PUBKEY}"}`);
    });
  });

  // The operator scans this themselves in the PeerBadge app. The hint has to name
  // what the value is and what to do with it, and it may not call a host-wide
  // key a bare "guardian ID" — a guardian is one seat and a host runs many.
  // "Manifold Fedimint Guardian ID" is the product name, not the role, so it is
  // the one spelling that may precede "Guardian ID".
  it('should tell the operator what the key is and how to present it', () => {
    render(<AuthorizationPanel data={waiting} isLoading={false} error={null} />);

    expect(screen.getByText(/your Manifold Fedimint Guardian ID/i)).toBeTruthy();
    expect(screen.getByText(/scan it with the PeerBadge app/i)).toBeTruthy();
    expect(screen.queryByText(/(?<!Manifold Fedimint )guardian ID/i)).toBeNull();
  });

  it('should show a loading state instead of waiting text before the first response', () => {
    render(<AuthorizationPanel data={undefined} isLoading error={null} />);

    expect(screen.getByText(/reading the authorization state/i)).toBeTruthy();
    expect(screen.queryByText(/no authorization has been observed/i)).toBeNull();
  });

  it('should show the error state when it has no data at all', () => {
    render(
      <AuthorizationPanel
        data={undefined}
        isLoading={false}
        error={new AdminApiError('relay unavailable')}
      />
    );

    expect(screen.getByText('relay unavailable')).toBeTruthy();
    expect(screen.queryByText(/no authorization has been observed/i)).toBeNull();
  });

  it('should keep the last known state and warn when a refresh fails', () => {
    render(<AuthorizationPanel data={observed} isLoading={false} error={new NetworkError()} />);

    expect(screen.getByText(MOCK_SERVICE_NOSTR_PUBKEY)).toBeTruthy();
    expect(screen.getByText('Approved')).toBeTruthy();
    expect(screen.getByText(/could not be refreshed/i)).toBeTruthy();
  });

  // The daemon now separates a completed read from no read, so the panel states
  // the result of the read instead of hedging about what it might still be doing.
  it('should report a completed read that found no approval', () => {
    render(<AuthorizationPanel data={waiting} isLoading={false} error={null} />);

    expect(screen.getByText(/Not approved yet/i)).toBeTruthy();
  });
});
