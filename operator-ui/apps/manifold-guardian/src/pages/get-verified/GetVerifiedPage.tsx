import { SectionCard } from '@operator-ui/common-ui';
import { Link } from 'react-router-dom';
import { VerificationComparison } from '@/features/get-verified/components/verification-comparison/VerificationComparison';
import { useCapacity } from '@/shared/api/hooks/use-capacity/useCapacity';
import { useGoingSeatPrice } from '@/shared/api/hooks/use-going-seat-price/useGoingSeatPrice';
import { useOnboarding } from '@/shared/api/hooks/use-onboarding/useOnboarding';
import { isBadgeless } from '@/shared/utils/authorization';
import {
  describeEstimate,
  describeGoingPrice,
  estimateSeatEarnings
} from '@/shared/utils/seatEarnings';
import { VERIFICATION_REQUEST_URL } from '@/shared/utils/verificationRequest';
import styles from './GetVerifiedPage.module.css';

// The step between the Overview's "Get verified" and Fedi's request form: what
// verification changes, and what this host's open seats could earn. It says
// "verified" throughout; the badge comes up only for an operator Fedi already
// approved, who adds it on the Guardian badge page.
export const GetVerifiedPage = () => {
  const onboarding = useOnboarding();
  const badgeless = isBadgeless(onboarding.data);
  // Neither read decides whether the page renders: without them it shows the
  // comparison with no figures.
  const goingSeatPrice = useGoingSeatPrice(badgeless);
  const capacity = useCapacity();
  const estimate = badgeless
    ? estimateSeatEarnings(goingSeatPrice.data?.going_seat_price, capacity.data?.available_slots)
    : null;

  return (
    <div className={styles.root}>
      <h1 className={styles.heading}>Get verified</h1>

      <p className={styles.intro}>
        Get found by new federations and earn from seats. Fedi verifies guardians on a short call
        before communities in the Fedi app can pick them.
      </p>

      <SectionCard title="Unverified and Fedi-verified">
        <VerificationComparison estimate={estimate} />
      </SectionCard>
      {estimate ? (
        <div className={styles.estimate}>
          <p className={styles.estimateLine}>{describeEstimate(estimate)}</p>

          <p className={styles.hint}>{describeGoingPrice(estimate)}</p>
        </div>
      ) : null}
      <div className={styles.request}>
        <a
          className={styles.requestLink}
          href={VERIFICATION_REQUEST_URL}
          target="_blank"
          rel="noopener noreferrer"
        >
          Request verification
        </a>

        <p className={styles.hint}>
          Opens Fedi's request form in a new tab. Your answers go to Fedi's team, who arrange the
          call.
        </p>
      </div>

      <p className={styles.hint}>
        Already approved by Fedi?{' '}
        <Link to="/authorization" className={styles.inlineLink}>
          Add your badge
        </Link>
        .
      </p>
    </div>
  );
};
