import { truncateMiddle } from '@operator-ui/common-ui';
import type { EarningEvent, EarningSource } from '@/features/overview/utils/deriveEarnings';
import { formatSats } from '@/shared/utils/format';
import styles from './EarningsRow.module.css';

const kindLabels: Record<EarningEvent['kind'], string> = {
  'seat-sale': 'Seat sold',
  'guardian-fee': 'Guardian fee'
};

// A seat id and a federation id are both 64 hex characters, so a bare id
// says nothing about which one it is. Each line names its kind, and a fee
// names the federation its members belong to.
const describeSource = (source: EarningSource): string => {
  if (source.kind === 'seat-sale') return `Seat ${truncateMiddle(source.seatId, 8, 8)}`;
  const federation =
    source.federationName ?? `federation ${truncateMiddle(source.federationId, 8, 8)}`;
  return `Paid by members of ${federation}`;
};

interface EarningsRowProps {
  event: EarningEvent;
}

export const EarningsRow = ({ event }: EarningsRowProps) => {
  const detail = describeSource(event);

  return (
    <li className={styles.root}>
      <div className={styles.body}>
        <span className={styles.title}>{kindLabels[event.kind]}</span>

        <span className={styles.detail}>{detail}</span>
      </div>

      <span className={styles.amount}>{formatSats(event.amountMsat)}</span>
    </li>
  );
};
