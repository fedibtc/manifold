import { useCallback } from 'react';
import { useCreateGuardianLinkOffer } from '@/features/phone-link/api/hooks/use-create-guardian-link-offer/useCreateGuardianLinkOffer';
import { useRevokeGuardianLink } from '@/features/phone-link/api/hooks/use-revoke-guardian-link/useRevokeGuardianLink';
import { describeActionError } from '@/shared/utils/describeActionError';

export const useGuardianLinkActions = () => {
  const create = useCreateGuardianLinkOffer();
  const revoke = useRevokeGuardianLink();
  const busy = create.isPending || revoke.isPending;

  // The page starts an offer from an effect that depends on handleCreate, so it
  // must keep its identity across renders. The mutation results are new objects
  // each render; their mutate and reset functions are stable.
  const { mutate: createOffer } = create;
  const { reset: resetRevoke } = revoke;
  const handleCreate = useCallback(() => {
    resetRevoke();
    createOffer();
  }, [createOffer, resetRevoke]);
  const handleRevoke = () => {
    // Revocation closes the offer AND forgets the phone, even while relinking.
    create.reset();
    revoke.reset();
    revoke.mutate();
  };

  const error = create.error ?? revoke.error;
  return {
    busy,
    creating: create.isPending,
    createFailed: create.isError,
    handleCreate,
    handleRevoke,
    error: error ? describeActionError(error) : null
  };
};
