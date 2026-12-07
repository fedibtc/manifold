import type { SeatStatusResponse } from '@operator-ui/types';
import { render, screen } from '@testing-library/react';
import { describe, expect, it } from 'vitest';
import { SeatRecoveryNotices } from '../SeatRecoveryNotices';

type Report = SeatStatusResponse['report'];

const render_ = (report: Report) => render(<SeatRecoveryNotices report={report} />);

describe('SeatRecoveryNotices', () => {
  it('should explain an unavailable seat as supervised and recovering', () => {
    render_({
      state: 'active',
      health: 'unavailable',
      phase: 'running',
      invite_code: 'fed11testinvite'
    });

    expect(screen.getByText(/supervised and currently recovering/i)).toBeTruthy();
  });

  it('should explain that a DKG-in-progress seat has no start/restart control', () => {
    render_({ state: 'active', health: 'healthy', phase: 'dkg_in_progress' });

    expect(screen.getByText(/no Start\/Restart control here/i)).toBeTruthy();
  });

  it('should distinguish durable guardian data loss from temporary recovery', () => {
    render_({
      state: 'active',
      health: 'unavailable',
      phase: 'data_loss',
      invite_code: 'fed11lostinvite'
    });

    expect(screen.getByText(/guardian data is missing/i)).toBeTruthy();
    expect(screen.queryByText(/not necessarily broken/i)).toBeNull();
  });

  it('should explain a created seat as awaiting setup, not recovering', () => {
    render_({ state: 'active', health: 'unavailable', phase: 'created' });

    expect(screen.getByText(/not set up yet/i)).toBeTruthy();
    expect(screen.queryByText(/currently recovering/i)).toBeNull();
  });

  it('should explain an incoming transfer, not call it recovering', () => {
    render_({ state: 'active', health: 'unavailable', phase: 'AwaitingTransfer' });

    expect(screen.getByText(/taking over a guardian from another host/i)).toBeTruthy();
    expect(screen.queryByText(/currently recovering/i)).toBeNull();
  });

  it('should explain a transferred seat as moved and still holding its data', () => {
    render_({ state: 'active', health: 'unavailable', phase: 'Transferred' });

    expect(screen.getByText(/still holds its guardian data/i)).toBeTruthy();
    expect(screen.queryByText(/currently recovering/i)).toBeNull();
  });

  it('should explain a removed seat as moved with its data deleted', () => {
    render_({ state: 'active', health: 'unavailable', phase: 'Removed' });

    expect(screen.getByText(/deleted the seat's guardian data and backup/i)).toBeTruthy();
    expect(screen.queryByText(/still holds/i)).toBeNull();
    expect(screen.queryByText(/currently recovering/i)).toBeNull();
  });

  it('should render nothing for a healthy running seat', () => {
    render_({ state: 'active', health: 'healthy', phase: 'running', invite_code: 'fed1abc' });

    expect(screen.queryByText(/recovering/i)).toBeNull();
    expect(screen.queryByText(/Start\/Restart/i)).toBeNull();
  });
});
