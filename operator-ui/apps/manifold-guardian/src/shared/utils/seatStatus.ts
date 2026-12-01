import type { ChipTone } from '@operator-ui/common-ui';
import type { SeatHealth, SeatPhase, SeatReport, SeatTransferPhase } from '@operator-ui/types';

const HEALTH_LABEL: Record<SeatHealth, string> = {
  healthy: 'Healthy',
  unavailable: 'Unavailable',
  failed: 'Failed'
};

const HEALTH_TONE: Record<SeatHealth, ChipTone> = {
  healthy: 'ok',
  unavailable: 'warn',
  failed: 'bad'
};

export const describeSeatHealth = (health: SeatHealth): { label: string; tone: ChipTone } => ({
  label: HEALTH_LABEL[health],
  tone: HEALTH_TONE[health]
});

const PHASE_LABEL: Record<SeatPhase['phase'], string> = {
  created: 'Created',
  dkg_in_progress: 'DKG in progress',
  data_loss: 'Data loss',
  running: 'Running',
  AwaitingTransfer: 'Transferring in',
  Transferred: 'Transferred',
  Removed: 'Removed'
};

// The daemon reports every transfer phase as `unavailable`, because this host
// is not serving that guardian. That is the transfer working, not a fault, so
// the chip says what happened instead.
const TRANSFER_LABEL: Record<SeatTransferPhase, string> = {
  AwaitingTransfer: 'Transfer in progress',
  Transferred: 'Moved to another host',
  Removed: 'Moved, data removed'
};

export const isTransferPhase = (phase: SeatPhase['phase']): phase is SeatTransferPhase =>
  phase === 'AwaitingTransfer' || phase === 'Transferred' || phase === 'Removed';

export const describeSeatPhase = (phase: SeatPhase['phase']): string => PHASE_LABEL[phase];

export const describeSeatReport = (report: SeatReport): { label: string; tone: ChipTone } => {
  if (report.state === 'decommissioned') {
    return { label: 'Decommissioned', tone: 'neutral' };
  }
  // The daemon reports a created seat as unavailable because it has no
  // federation to serve yet. That is not a fault, so do not show it as one.
  if (report.phase === 'created') {
    return { label: 'Awaiting setup', tone: 'neutral' };
  }
  if (isTransferPhase(report.phase)) {
    return { label: TRANSFER_LABEL[report.phase], tone: 'neutral' };
  }
  return describeSeatHealth(report.health);
};

// `phase` and `health` are separate axes of the same report, and only one of
// them settles. Formation runs once and ends at `running`; health is what the
// chip reads and it keeps changing for the rest of the seat's life. So a
// completed formation says how *often* a seat is worth asking about, never
// whether it is worth asking at all.
export const isSeatForming = (report: SeatReport): boolean =>
  report.state === 'active' && (report.phase === 'created' || report.phase === 'dkg_in_progress');

// The reports that cannot change again. A decommissioned seat has no health left
// to report, and its row shows no health chip. A removed seat has handed its
// guardian to another host and deleted its data. A transferred seat is not final
// yet: it stays stopped, but its report turns to Removed when its data is deleted.
export const isSeatReportFinal = (report: SeatReport): boolean =>
  report.state === 'decommissioned' || report.phase === 'Removed';
