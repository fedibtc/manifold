import type { OnboardingResponse } from '@operator-ui/types';
import { describe, expect, it } from 'vitest';
import { MOCK_HOLDER_PUBKEY, MOCK_SERVICE_NOSTR_PUBKEY } from '@/mocks/world/keys';
import {
  buildAuthorizationRequest,
  guardianCodesAvailable,
  isAuthorized,
  isBadgeless
} from '@/shared/utils/authorization';

const waiting: OnboardingResponse = {
  stage: 'holder_authorization',
  runtime: 'starting',
  fman_name: 'mutual-hamster',
  service_pubkey: '02abc',
  service_nostr_pubkey: MOCK_SERVICE_NOSTR_PUBKEY,
  badgeless_mg: true,
  nostr: { state: 'not_observed', checked_at: 1_760_000_000 },
  fman_version: { current: '0.1.0', latest: '0.1.0', update_required: false }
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

describe('buildAuthorizationRequest', () => {
  it('should encode the SDK request naming the service nostr key as the subject', () => {
    expect(buildAuthorizationRequest(waiting)).toBe(
      `{"subject_pubkey":"${MOCK_SERVICE_NOSTR_PUBKEY}"}`
    );
  });

  it('should produce JSON a holder app can parse', () => {
    expect(JSON.parse(buildAuthorizationRequest(waiting))).toEqual({
      subject_pubkey: MOCK_SERVICE_NOSTR_PUBKEY
    });
  });

  // Load-bearing, not tidiness: credential-app parses this with a `.strict()`
  // Zod schema (`parseHolderAuthorizationRequest`), so any added key — a
  // `type`, a `version`, an environment tag — makes the holder application
  // reject the whole request. BE-FMAN-AUTH-002 has to change both sides at once.
  it('should carry no field beyond the subject the holder signs over', () => {
    expect(Object.keys(JSON.parse(buildAuthorizationRequest(waiting)))).toEqual(['subject_pubkey']);
  });
});

describe('isAuthorized', () => {
  it('should be false while the relay still reports waiting', () => {
    expect(isAuthorized(waiting)).toBe(false);
  });

  it('should be true once an authorization is observed', () => {
    expect(isAuthorized(observed)).toBe(true);
  });

  it('should be false with no response at all', () => {
    expect(isAuthorized(undefined)).toBe(false);
  });
});

describe('isBadgeless', () => {
  const running = { ...waiting, stage: 'complete' as const };

  // Past the badge step only the skip leaves a host without an authorization,
  // whatever the flag says now.
  it('should be true for a set-up host with no authorization, flag on or off', () => {
    expect(isBadgeless(running)).toBe(true);
    expect(isBadgeless({ ...running, badgeless_mg: false })).toBe(true);
    expect(isBadgeless({ ...running, stage: 'initial_offer' })).toBe(true);
  });

  // At the badge step nothing is decided yet.
  it('should be false at the badge step', () => {
    expect(isBadgeless(waiting)).toBe(false);
  });

  it('should be false once a badge is connected', () => {
    expect(isBadgeless({ ...observed, stage: 'complete' })).toBe(false);
  });

  it('should be false with no response at all', () => {
    expect(isBadgeless(undefined)).toBe(false);
  });
});

describe('guardianCodesAvailable', () => {
  const badged = { ...observed, stage: 'complete' as const };

  it('should follow the flag for a badged host', () => {
    expect(guardianCodesAvailable({ ...badged, badgeless_mg: true })).toBe(true);
    expect(guardianCodesAvailable({ ...badged, badgeless_mg: false })).toBe(false);
  });

  // Turning the flag off must not strand a host that takes seats only
  // through its codes.
  it('should stay on for a host without a badge when the flag is off', () => {
    expect(guardianCodesAvailable({ ...waiting, stage: 'complete', badgeless_mg: false })).toBe(
      true
    );
  });

  it('should be false with no response at all', () => {
    expect(guardianCodesAvailable(undefined)).toBe(false);
  });
});
