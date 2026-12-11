import { describe, expect, it } from 'vitest';
import { estimateSeatEarnings } from '../seatEarnings';

const going = { price_msats: 25_000_000, guardians: 7, checked_at: 1_760_000_000 };

describe('estimateSeatEarnings', () => {
  it('should multiply the going price by the open seats', () => {
    expect(estimateSeatEarnings(going, 3)).toEqual({
      totalMsat: 75_000_000,
      openSeats: 3,
      priceMsat: 25_000_000,
      guardians: 7
    });
  });

  it('should give one open seat the going price itself', () => {
    expect(estimateSeatEarnings(going, 1)?.totalMsat).toBe(25_000_000);
  });

  it('should estimate nothing with no seat open', () => {
    expect(estimateSeatEarnings(going, 0)).toBeNull();
  });

  it('should estimate nothing before capacity answers', () => {
    expect(estimateSeatEarnings(going, undefined)).toBeNull();
  });

  it('should estimate nothing without a going price', () => {
    expect(estimateSeatEarnings(null, 3)).toBeNull();
    expect(estimateSeatEarnings(undefined, 3)).toBeNull();
  });
});
