import type { ListSeatGrantsResponse, RevokeSeatGrantResponse } from '@operator-ui/types';
import { useMutation, useQueryClient } from '@tanstack/react-query';
import { SEAT_GRANTS_KEY } from '@/features/guardian-codes/api/hooks/use-seat-grants/useSeatGrants';
import { adminCall } from '@/shared/api/adminCall';

export const useRevokeSeatGrant = () => {
  const queryClient = useQueryClient();

  return useMutation({
    mutationFn: (grantNonce: string) =>
      adminCall<RevokeSeatGrantResponse>({ RevokeSeatGrant: { grant_nonce: grantNonce } }),
    // The daemon confirmed the revocation: show it now, so a failed refresh
    // cannot leave the code listed as unused and shareable. Cancelling first
    // keeps a read that started before the revocation from undoing it.
    onSuccess: async (revoked) => {
      await queryClient.cancelQueries({ queryKey: SEAT_GRANTS_KEY });
      queryClient.setQueryData<ListSeatGrantsResponse>(SEAT_GRANTS_KEY, (current) =>
        current
          ? {
              ...current,
              grants: current.grants.map((grant) =>
                grant.grant_nonce === revoked.grant_nonce ? revoked : grant
              )
            }
          : current
      );
      void queryClient.invalidateQueries({ queryKey: SEAT_GRANTS_KEY });
    }
  });
};
