import type { CancelEcashPayoutResponse, PayoutScope } from '@operator-ui/types';
import { useMutation, useQueryClient } from '@tanstack/react-query';
import {
  payoutStatusKey,
  settlePayout
} from '@/features/payouts/api/hooks/use-payout-status/usePayoutStatus';
import { PAYOUTS_KEY } from '@/features/payouts/api/hooks/use-payouts/usePayouts';
import { balanceKeyFor } from '@/features/payouts/utils/balanceKey';
import { sourceOfScope } from '@/features/payouts/utils/payoutSource';
import { adminCall } from '@/shared/api/adminCall';

// Takes a token back into the wallet it left, also after the operator marked it
// redeemed. The daemon answers once the federation has settled the race with
// the operator's own redemption, as `reclaimed` or `already_spent`. The
// mutation takes the payout's scope, to refresh the balance it refills.
export const useCancelEcashPayout = (requestId: string) => {
  const queryClient = useQueryClient();

  return useMutation({
    mutationFn: (_scope: PayoutScope) =>
      adminCall<CancelEcashPayoutResponse>({ CancelEcashPayout: { request_id: requestId } }),
    onSuccess: (payout) => settlePayout(queryClient, payout),
    // An error can be a timeout while the daemon goes on with the reclaim, so
    // the payout is read again either way: `reclaiming` then polls until the
    // federation settles it, instead of the code staying on screen.
    onSettled: (_payout, _error, scope) => {
      void queryClient.invalidateQueries({ queryKey: payoutStatusKey(requestId) });
      void queryClient.invalidateQueries({ queryKey: PAYOUTS_KEY });
      void queryClient.invalidateQueries({ queryKey: balanceKeyFor(sourceOfScope(scope)) });
    }
  });
};
