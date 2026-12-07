import {
  describeSeatHealth,
  describeSeatPhase,
  describeSeatReport,
  isSeatForming,
  isSeatReportFinal
} from '../seatStatus';

it('should describe healthy as an ok chip', () => {
  expect(describeSeatHealth('healthy')).toEqual({ label: 'Healthy', tone: 'ok' });
});

it('should describe unavailable as a warn chip, not a failure', () => {
  expect(describeSeatHealth('unavailable')).toEqual({ label: 'Unavailable', tone: 'warn' });
});

it('should describe failed as a bad chip', () => {
  expect(describeSeatHealth('failed')).toEqual({ label: 'Failed', tone: 'bad' });
});

it('should label every seat phase', () => {
  expect(describeSeatPhase('created')).toBe('Created');
  expect(describeSeatPhase('dkg_in_progress')).toBe('DKG in progress');
  expect(describeSeatPhase('data_loss')).toBe('Data loss');
  expect(describeSeatPhase('running')).toBe('Running');
});

it('should describe a decommissioned report as neutral regardless of prior health', () => {
  expect(describeSeatReport({ state: 'decommissioned', at_ms: 1 })).toEqual({
    label: 'Decommissioned',
    tone: 'neutral'
  });
});

it('should call a seat forming until its phase reaches running', () => {
  expect(isSeatForming({ state: 'active', health: 'healthy', phase: 'dkg_in_progress' })).toBe(
    true
  );
  expect(
    isSeatForming({ state: 'active', health: 'healthy', phase: 'running', invite_code: 'invite' })
  ).toBe(false);
  expect(
    isSeatForming({
      state: 'active',
      health: 'unavailable',
      phase: 'data_loss',
      invite_code: 'invite'
    })
  ).toBe(false);
  expect(isSeatForming({ state: 'decommissioned', at_ms: 1 })).toBe(false);
});

// A running seat is settled, not finished: its health is still being reported.
it('should call only a decommissioned report final', () => {
  expect(isSeatReportFinal({ state: 'decommissioned', at_ms: 1 })).toBe(true);
  expect(
    isSeatReportFinal({
      state: 'active',
      health: 'healthy',
      phase: 'running',
      invite_code: 'invite'
    })
  ).toBe(false);
});

it('should describe an active report by its health', () => {
  expect(
    describeSeatReport({
      state: 'active',
      health: 'unavailable',
      phase: 'running',
      invite_code: 'invite'
    })
  ).toEqual({ label: 'Unavailable', tone: 'warn' });
});

it('should describe a created seat as awaiting setup, not unavailable', () => {
  expect(describeSeatReport({ state: 'active', health: 'unavailable', phase: 'created' })).toEqual({
    label: 'Awaiting setup',
    tone: 'neutral'
  });
});

// A transfer report always arrives as `unavailable`: the daemon cannot serve a
// guardian it is still pulling in or has handed away. None of that is a fault.
it('should describe an incoming transfer as in progress, not unavailable', () => {
  expect(
    describeSeatReport({ state: 'active', health: 'unavailable', phase: 'AwaitingTransfer' })
  ).toEqual({ label: 'Transfer in progress', tone: 'neutral' });
});

it('should describe a transferred seat as moved, not unavailable', () => {
  expect(
    describeSeatReport({ state: 'active', health: 'unavailable', phase: 'Transferred' })
  ).toEqual({ label: 'Moved to another host', tone: 'neutral' });
});

it('should describe a removed seat as moved with its data removed', () => {
  expect(describeSeatReport({ state: 'active', health: 'unavailable', phase: 'Removed' })).toEqual({
    label: 'Moved, data removed',
    tone: 'neutral'
  });
});

it('should label every transfer phase', () => {
  expect(describeSeatPhase('AwaitingTransfer')).toBe('Transferring in');
  expect(describeSeatPhase('Transferred')).toBe('Transferred');
  expect(describeSeatPhase('Removed')).toBe('Removed');
});

// Removed is the end of a transferred seat. Transferred is not: the seat stays
// stopped, but its report still changes to Removed once its data is deleted.
// An incoming transfer becomes a running seat.
it('should call a removed report final, and a transferred or incoming one not', () => {
  expect(isSeatReportFinal({ state: 'active', health: 'unavailable', phase: 'Removed' })).toBe(
    true
  );
  expect(isSeatReportFinal({ state: 'active', health: 'unavailable', phase: 'Transferred' })).toBe(
    false
  );
  expect(
    isSeatReportFinal({ state: 'active', health: 'unavailable', phase: 'AwaitingTransfer' })
  ).toBe(false);
});
