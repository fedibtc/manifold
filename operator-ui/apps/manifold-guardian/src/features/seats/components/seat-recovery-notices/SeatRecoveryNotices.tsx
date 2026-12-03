import { Banner } from '@operator-ui/common-ui';
import type { SeatStatusResponse } from '@operator-ui/types';
import { isTransferPhase } from '@/shared/utils/seatStatus';

interface SeatRecoveryNoticesProps {
  report: SeatStatusResponse['report'];
}

export const SeatRecoveryNotices = ({ report }: SeatRecoveryNoticesProps) => (
  <>
    {report.state === 'active' &&
      report.health === 'unavailable' &&
      report.phase !== 'data_loss' &&
      report.phase !== 'created' &&
      !isTransferPhase(report.phase) && (
        <Banner variant="warn">
          This seat is supervised and currently recovering — not necessarily broken. Decommissioning
          is a choice, not something you need to do right now.
        </Banner>
      )}

    {report.state === 'active' && report.phase === 'data_loss' && (
      <Banner variant="error">
        This seat has formed but its guardian data is missing. Restore its backup before expecting
        it to serve the federation.
      </Banner>
    )}

    {report.state === 'active' && report.phase === 'created' && (
      <Banner variant="info">
        This seat is paid for, but its federation is not set up yet. It starts serving when the
        Federation Ambassador completes the setup ceremony. You do not need to do anything.
      </Banner>
    )}

    {report.state === 'active' && report.phase === 'AwaitingTransfer' && (
      <Banner variant="info">
        This seat is taking over a guardian from another host. It starts serving when the transfer
        finishes. You do not need to do anything.
      </Banner>
    )}

    {report.state === 'active' && report.phase === 'Transferred' && (
      <Banner variant="info">
        This seat's guardian moved to another host, which serves the federation now. This host
        stopped the seat for good and still holds its guardian data. You do not need to do anything.
      </Banner>
    )}

    {report.state === 'active' && report.phase === 'Removed' && (
      <Banner variant="info">
        This seat's guardian moved to another host, which serves the federation now. This host
        deleted the seat's guardian data and backup. You do not need to do anything.
      </Banner>
    )}

    {report.state === 'active' && report.phase === 'dkg_in_progress' && (
      <Banner variant="info">
        The setup ceremony is driven by the Federation Ambassador over their own protocol — there is
        no Start/Restart control here because the admin API has none.
      </Banner>
    )}
  </>
);
