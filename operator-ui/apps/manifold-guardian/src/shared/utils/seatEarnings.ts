import type { GoingSeatPrice } from '@operator-ui/types';
import { formatSats } from '@/shared/utils/format';

export interface SeatEarningsEstimate {
  /** The going price times the open seats, in millisatoshis. */
  totalMsat: number;
  openSeats: number;
  priceMsat: number;
  /** How many guardians' prices the going price is the median of. */
  guardians: number;
}

/**
 * What a host without a badge could earn selling its open seats at the going
 * price. Nothing when there is no going price (the daemon gives none below
 * three guardians) or no seat is open: an estimate of zero, or of seats the
 * host cannot take, would only mislead.
 */
export const estimateSeatEarnings = (
  going: GoingSeatPrice | null | undefined,
  openSeats: number | undefined
): SeatEarningsEstimate | null => {
  if (!going || openSeats === undefined || openSeats <= 0) {
    return null;
  }
  return {
    totalMsat: going.price_msats * openSeats,
    openSeats,
    priceMsat: going.price_msats,
    guardians: going.guardians
  };
};

const seatsWord = (seats: number) => (seats === 1 ? 'seat' : 'seats');

/** The estimate, labelled as one: a going price is what others ask, not a sale. */
export const describeEstimate = ({ totalMsat, openSeats }: SeatEarningsEstimate): string =>
  `Estimate: your ${openSeats} open ${seatsWord(openSeats)} could earn about ${formatSats(totalMsat)} at today's going price.`;

/** Where the going price comes from, so the operator can weigh it. */
export const describeGoingPrice = ({ priceMsat, guardians }: SeatEarningsEstimate): string =>
  `Going price: ${formatSats(priceMsat)} a seat, the median of what ${guardians} Fedi-verified guardians ask.`;
