import { SectionCard } from '@operator-ui/common-ui';
import { Link } from 'react-router-dom';
import { formatSats } from '@/shared/utils/format';
import styles from './NotPaidOut.module.css';

interface NotPaidOutProps {
  /** Seat-sale ecash in the payment federations. Null reads as unknown. */
  seatSalesMsat: number | null;
  /** Guardian fees in the seats' fee accounts. Null reads as unknown. */
  guardianFeesMsat: number | null;
  /** Set while a payment wallet's recovery scan keeps its balance unknown. */
  seatSalesNote?: string;
}

/**
 * Money earned and still waiting for a withdrawal, one row per place it waits.
 * Seat sales and guardian fees sit in different wallets and leave through
 * different rows of the Payouts page, so one figure for both would hide which
 * of them a new payment moved.
 */
export const NotPaidOut = ({ seatSalesMsat, guardianFeesMsat, seatSalesNote }: NotPaidOutProps) => {
  const seatSalesDetail = seatSalesNote ?? 'Buyer payments, held in your payment federations.';

  return (
    <SectionCard title="Not paid out yet">
      <div className={styles.root}>
        <div className={styles.row}>
          <div className={styles.text}>
            <span className={styles.name}>Seat sales</span>

            <span className={styles.detail}>{seatSalesDetail}</span>
          </div>

          <span className={styles.value}>{formatSats(seatSalesMsat)}</span>

          <Link to="/payouts" className={styles.link}>
            Withdraw seat sales
          </Link>
        </div>

        <div className={styles.row}>
          <div className={styles.text}>
            <span className={styles.name}>Guardian fees</span>

            <span className={styles.detail}>
              Fees from federation members, held in each seat's fee account.
            </span>
          </div>

          <span className={styles.value}>{formatSats(guardianFeesMsat)}</span>

          <Link to="/payouts" className={styles.link}>
            Withdraw guardian fees
          </Link>
        </div>
      </div>
    </SectionCard>
  );
};
