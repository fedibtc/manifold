import { formatSats } from '@/shared/utils/format';
import type { SeatEarningsEstimate } from '@/shared/utils/seatEarnings';
import styles from './VerificationComparison.module.css';

interface ComparisonRow {
  topic: string;
  unverified: string;
  verified: string;
}

const describeVerifiedPrice = (estimate: SeatEarningsEstimate | null) =>
  estimate
    ? `You set it. Fedi-verified guardians ask about ${formatSats(estimate.priceMsat)} a seat today, the median of ${estimate.guardians}.`
    : 'You set it.';

interface VerificationComparisonProps {
  /** The going price behind the seat price row; null shows no figure. */
  estimate: SeatEarningsEstimate | null;
}

// What verification changes for this host, row by row. The seat price is read
// live from what other guardians advertise, never written into the copy.
export const VerificationComparison = ({ estimate }: VerificationComparisonProps) => {
  const rows: ComparisonRow[] = [
    {
      topic: 'Who can add your guardian',
      unverified: 'Only people you give a guardian code to',
      verified: 'Any community setting up a federation in the Fedi app'
    },
    {
      topic: 'Seat price',
      unverified: 'None: guardian codes are free',
      verified: describeVerifiedPrice(estimate)
    },
    {
      topic: 'Guardian fees',
      unverified: 'From federations you join by code',
      verified: 'From those, plus every federation that picks you'
    }
  ];

  // A native table rather than DataTable: each topic is a row header, and on a
  // phone the row stacks so the verified column is never scrolled off screen.
  return (
    <table className={styles.table}>
      <thead>
        <tr className={styles.headRow}>
          <td className={styles.corner} />

          <th scope="col" className={styles.headCell}>
            Unverified (today)
          </th>

          <th scope="col" className={styles.headCell}>
            Fedi-verified
          </th>
        </tr>
      </thead>

      <tbody>
        {rows.map((row) => (
          <tr key={row.topic} className={styles.bodyRow}>
            <th scope="row" className={styles.topic}>
              {row.topic}
            </th>

            <td className={styles.bodyCell}>{row.unverified}</td>

            <td className={styles.bodyCell}>{row.verified}</td>
          </tr>
        ))}
      </tbody>
    </table>
  );
};
