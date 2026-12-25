import type {
  ListSeatGrantsResponse,
  OnboardingResponse,
  SeatGrantStatus
} from '@operator-ui/types';
import { describe, expect, it } from 'vitest';
import { MOCK_HOLDER_PUBKEY, MOCK_SERVICE_NOSTR_PUBKEY } from '@/mocks/world/keys';
import {
  buildAuthorizationRequest,
  guardianCodesOffered,
  guardianCodesShown,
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

describe('guardianCodesOffered', () => {
  const badged = { ...observed, stage: 'complete' as const };
  const badgeless = { ...waiting, stage: 'complete' as const };

  it('should follow the flag for a badged host and a host without a badge alike', () => {
    expect(guardianCodesOffered({ ...badged, badgeless_mg: true })).toBe(true);
    expect(guardianCodesOffered({ ...badged, badgeless_mg: false })).toBe(false);
    expect(guardianCodesOffered({ ...badgeless, badgeless_mg: true })).toBe(true);
    // No exception for a host without a badge: the flag off stops new codes.
    expect(guardianCodesOffered({ ...badgeless, badgeless_mg: false })).toBe(false);
  });

  it('should be false with no response at all', () => {
    expect(guardianCodesOffered(undefined)).toBe(false);
  });
});

describe('guardianCodesShown', () => {
  const off = { ...waiting, stage: 'complete' as const, badgeless_mg: false };
  const grants = (...states: SeatGrantStatus[]): ListSeatGrantsResponse => ({
    grants: states.map((status, index) => ({
      grant_nonce: `nonce-${index}`,
      label: null,
      issued_at: 0,
      status
    }))
  });
  const unused: SeatGrantStatus = { state: 'unused', uri: 'manifold:seat-grant?x' };

  it('should show where the flag is on, before any code exists', () => {
    expect(guardianCodesShown({ ...off, badgeless_mg: true }, grants())).toBe(true);
    expect(guardianCodesShown({ ...off, badgeless_mg: true }, undefined)).toBe(true);
  });

  // Flag off: an unused code is still live, so it must stay visible to
  // revoke; used and revoked codes alone do not keep the page.
  it('should show with the flag off only while an unused code remains', () => {
    expect(guardianCodesShown(off, grants({ state: 'revoked' }, unused))).toBe(true);
    expect(
      guardianCodesShown(off, grants({ state: 'revoked' }, { state: 'used', seat_id: 'seat-1' }))
    ).toBe(false);
    expect(guardianCodesShown(off, grants())).toBe(false);
    expect(guardianCodesShown(off, undefined)).toBe(false);
  });
});
