import type { ShowGoingSeatPriceResponse } from '@operator-ui/types';
import { useQuery } from '@tanstack/react-query';
import { adminCall } from '@/shared/api/adminCall';

export const GOING_SEAT_PRICE_KEY = ['going-seat-price'] as const;

/** What other guardians currently ask for a seat. The daemon reads it hourly
 *  and only on a host without a badge, so only that host asks. */
export const useGoingSeatPrice = (enabled: boolean) =>
  useQuery({
    queryKey: GOING_SEAT_PRICE_KEY,
    queryFn: () => adminCall<ShowGoingSeatPriceResponse>('ShowGoingSeatPrice'),
    enabled,
    refetchInterval: 10 * 60_000
  });
