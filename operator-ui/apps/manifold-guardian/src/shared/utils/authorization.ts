import type { OnboardingResponse } from '@operator-ui/types';

/**
 * The one place the QR's content is decided.
 *
 * This is the PeerBadge SDK's `HolderAuthorizationRequest`: the holder app
 * parses the scanned or pasted text as JSON and accepts `subject_pubkey`
 * alone, so a bare key is rejected before it reaches the badge picker. The
 * same shape is what `manifold-test-issuer` takes on the command line.
 *
 * Lives in `shared` rather than `features/setup` because `pages/authorization`
 * needs it too, and a page may not reach into a feature's utils for it.
 */
export const buildAuthorizationRequest = (onboarding: OnboardingResponse): string =>
  JSON.stringify({ subject_pubkey: onboarding.service_nostr_pubkey });

export const isAuthorized = (onboarding: OnboardingResponse | undefined): boolean =>
  onboarding?.nostr.state === 'authorization_observed';

/**
 * Whether this host runs without a badge. An MG is badgeless exactly while it
 * retains no authorization once past the badge step (SPEC-admin-socket): that
 * step advances without one only through the skip. Unknown until onboarding
 * answers.
 */
export const isBadgeless = (onboarding: OnboardingResponse | undefined): boolean =>
  onboarding !== undefined &&
  onboarding.stage !== 'holder_authorization' &&
  !isAuthorized(onboarding);

/**
 * Whether this host offers guardian codes: where the network offers bring-your-own
 * guardians (`badgeless_mg`, the published feature flag or the environment
 * default), and always on a host already running without a badge, so turning
 * the flag off never strands one. A badged host where the flag is off has a
 * badge and no guardian codes.
 */
export const guardianCodesAvailable = (onboarding: OnboardingResponse | undefined): boolean =>
  onboarding?.badgeless_mg === true || isBadgeless(onboarding);
