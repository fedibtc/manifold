import { render, screen } from '@testing-library/react';
import { describe, expect, it } from 'vitest';
import { SeatLegend } from '../SeatLegend';

describe('SeatLegend', () => {
  it('should explain what the FA column is for', () => {
    render(<SeatLegend />);

    expect(screen.getByText(/Federation Ambassador who bought the seat/i)).toBeInTheDocument();
  });

  it('should enumerate every health a seat can report', () => {
    render(<SeatLegend />);

    const health = screen.getByText(/serving normally/i).textContent ?? '';

    expect(health).toContain('Healthy');
    expect(health).toContain('Unavailable');
    expect(health).toContain('Failed');
  });

  // The table prints "—" in two different situations and the legend explained
  // neither, while also using "Created" for a phase and for a timestamp column.
  it('should explain the dash the table shows for a seat with no phase', () => {
    render(<SeatLegend />);

    expect(screen.getByText(/when a seat is decommissioned/i)).toBeInTheDocument();
  });

  it('should enumerate every formation phase a seat can report', () => {
    render(<SeatLegend />);

    const phase = screen.getByText(/generating its keys/i).textContent ?? '';

    expect(phase).toContain('Created');
    expect(phase).toContain('DKG in progress');
    expect(phase).toContain('Running');
    expect(phase).toContain('Data loss');
  });

  it('should enumerate the transfer phases and the health each one shows', () => {
    render(<SeatLegend />);

    const phase = screen.getByText(/generating its keys/i).textContent ?? '';
    expect(phase).toContain('Transferring in');
    expect(phase).toContain('Transferred');
    expect(phase).toContain('Removed');

    const health = screen.getByText(/serving normally/i).textContent ?? '';
    expect(health).toContain('Transfer in progress');
    expect(health).toContain('Moved to another host');
    expect(health).toContain('Moved, data removed');
  });
});
