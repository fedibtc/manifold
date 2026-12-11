import { render, screen } from '@testing-library/react';
import { describe, expect, it } from 'vitest';
import { VerificationComparison } from '../VerificationComparison';

describe('VerificationComparison', () => {
  it('should state the live going price in the verified seat price', () => {
    render(
      <VerificationComparison
        estimate={{ totalMsat: 6_000_000, openSeats: 3, priceMsat: 2_000_000, guardians: 4 }}
      />
    );

    expect(
      screen.getByText(
        'You set it. Fedi-verified guardians ask about 2,000 sats a seat today, the median of 4.'
      )
    ).toBeTruthy();
    expect(screen.getByText('None: guardian codes are free')).toBeTruthy();
  });

  it('should pair each topic with its unverified and verified answers', () => {
    render(<VerificationComparison estimate={null} />);

    const row = screen.getByRole('rowheader', { name: 'Who can add your guardian' }).closest('tr');
    const cells = Array.from(row?.querySelectorAll('td') ?? []).map((cell) => cell.textContent);
    expect(cells).toEqual([
      'Only people you give a guardian code to',
      'Any community setting up a federation in the Fedi app'
    ]);
  });

  it('should name no figure without a going price', () => {
    render(<VerificationComparison estimate={null} />);

    expect(screen.getByText('You set it.')).toBeTruthy();
    expect(screen.queryByText(/sats/)).toBeNull();
  });
});
