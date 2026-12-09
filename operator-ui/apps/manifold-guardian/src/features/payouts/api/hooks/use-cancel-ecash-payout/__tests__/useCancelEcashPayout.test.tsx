import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { renderHook, waitFor } from '@testing-library/react';
import type { ReactNode } from 'react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { payoutStatusKey } from '@/features/payouts/api/hooks/use-payout-status/usePayoutStatus';
import * as adminCallModule from '@/shared/api/adminCall';
import { useCancelEcashPayout } from '../useCancelEcashPayout';

const SCOPE = { kind: 'payment_federation', federation_id: 'fed1aaa' } as const;

afterEach(() => {
  vi.restoreAllMocks();
});

describe('useCancelEcashPayout', () => {
  // A cancel can outlast the request timeout while the daemon goes on with the
  // reclaim. The payout's own status must be read again, or the open dialog
  // keeps showing the code as waiting to be redeemed.
  it('should mark the payout status stale when the cancel fails', async () => {
    vi.spyOn(adminCallModule, 'adminCall').mockRejectedValue(new Error('timed out'));
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    client.setQueryData(payoutStatusKey('r1'), { ecash: { state: 'issued', token: 't' } });
    const wrapper = ({ children }: { children: ReactNode }) => (
      <QueryClientProvider client={client}>{children}</QueryClientProvider>
    );

    const { result } = renderHook(() => useCancelEcashPayout('r1'), { wrapper });
    result.current.mutate(SCOPE);

    await waitFor(() => expect(result.current.isError).toBe(true));
    expect(client.getQueryState(payoutStatusKey('r1'))?.isInvalidated).toBe(true);
  });
});
