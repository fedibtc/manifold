import { SectionCard } from '@operator-ui/common-ui';
import { Link } from 'react-router-dom';
import type { SeatEarningsEstimate } from '@/features/overview/utils/seatEarnings';
import { formatSats } from '@/shared/utils/format';
import { describeOffer } from '@/shared/utils/offerPrice';
import styles from './SeatAvailability.module.css';

interface SeatAvailabilityProps {
  priceMsat: number | null;
  /** Whether the guardian codes row shows (`guardianCodesShown`). */
  guardianCodes: boolean;
  /** Whether new codes are offered (`guardianCodesOffered`). */
  canCreate: boolean;
  /** The host runs without a badge (`isBadgeless`). */
  badgeless: boolean;
  /** Absent while the guardian code list has not answered. */
  unusedCodes: number | undefined;
  /** What a host without a badge could earn from its open seats at the
   *  going price; null when there is nothing to estimate. */
  estimate: SeatEarningsEstimate | null;
}

const seatsWord = (seats: number) => (seats === 1 ? 'seat' : 'seats');

const describeEstimate = ({ totalMsat, openSeats }: SeatEarningsEstimate) =>
  `Your ${openSeats} open ${seatsWord(openSeats)} could earn about ${formatSats(totalMsat)} at the going price.`;

const describeGoingPrice = ({ priceMsat, guardians }: SeatEarningsEstimate) =>
  `Going price: ${formatSats(priceMsat)} a seat, the median of what ${guardians} Fedi-verified guardians ask.`;

const describeCodes = (unusedCodes: number | undefined) =>
  unusedCodes === undefined
    ? 'Free setup'
    : `Free setup · ${unusedCodes} unused ${unusedCodes === 1 ? 'code' : 'codes'}`;

// The ways a seat reaches this host. A badge adds Fedi-verified selection
// beside guardian codes; without one, guardian codes are the whole offer and
// there is no price to set (REQ-bring-your-own-guardians). Where this host offers
// no guardian codes, Fedi-verified selection is the only way.
export const SeatAvailability = ({
  priceMsat,
  guardianCodes,
  canCreate,
  badgeless,
  unusedCodes,
  estimate
}: SeatAvailabilityProps) => {
  const codes = guardianCodes ? (
    <div className={styles.row}>
      <div className={styles.text}>
        <span className={styles.name}>Guardian codes</span>

        <span className={styles.detail}>
          Federation Ambassadors you share a code with add this guardian directly.
        </span>
      </div>

      <span className={styles.value}>{describeCodes(unusedCodes)}</span>

      <Link to="/guardian-codes" className={styles.link}>
        {canCreate && unusedCodes === 0 ? 'Create a guardian code' : 'Manage guardian codes'}
      </Link>
    </div>
  ) : null;

  const verified = badgeless ? (
    <div className={styles.row}>
      <div className={styles.text}>
        <span className={styles.name}>Fedi-verified selection</span>

        <span className={styles.benefit}>Get found by new federations and earn from seats.</span>
        {estimate ? (
          <>
            <span className={styles.estimate}>{describeEstimate(estimate)}</span>

            <span className={styles.detail}>{describeGoingPrice(estimate)}</span>
          </>
        ) : null}

        <span className={styles.detail}>Needs a Trusted badge from a Fedi signer.</span>
      </div>

      <span className={styles.valueMuted}>Off</span>

      <Link to="/authorization" className={styles.link}>
        Add a badge
      </Link>
    </div>
  ) : (
    <div className={styles.row}>
      <div className={styles.text}>
        <span className={styles.name}>Fedi-verified selection</span>

        <span className={styles.detail}>
          Federation Ambassadors find and select this guardian through your Trusted badge.
        </span>
      </div>

      <span className={styles.value}>{describeOffer(priceMsat)}</span>

      <Link to="/offer" className={styles.link}>
        Change price and seats
      </Link>
    </div>
  );

  return (
    <SectionCard title="Seat availability">
      <div className={styles.root}>
        {badgeless ? codes : verified}
        {badgeless ? verified : codes}
      </div>
    </SectionCard>
  );
};
