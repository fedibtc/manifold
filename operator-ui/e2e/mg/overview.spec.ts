import { expect, test } from '@playwright/test';
import { signIn } from './support/auth';
import { resetScenario } from './support/mock';

test('should report an advertised, healthy fleet when every federation is receivable', async ({
  page
}) => {
  await resetScenario(page, 'seats-mixed');

  await page.goto('/');
  await signIn(page);

  await expect(page.getByRole('heading', { name: 'Overview', level: 1 })).toBeVisible();
  await expect(page.getByText('Advertised and healthy')).toBeVisible();
});

test('should lead with the money: what is not paid out and both revenue streams', async ({
  page
}) => {
  await resetScenario(page, 'earnings');

  await page.goto('/');
  await signIn(page);

  await expect(page.getByRole('heading', { name: 'Not paid out yet', level: 2 })).toBeVisible();
  await expect(page.getByText('162,000 sats')).toBeVisible();
  // Pool plus collected ecash across both earning seats: 24,000 + 2,500 sats.
  await expect(page.getByText('26,500 sats')).toBeVisible();
  await expect(page.getByText('Paid by members of Riverside Savings Circle').first()).toBeVisible();
  await expect(page.getByText('Seat sales, all time')).toBeVisible();
  await expect(page.getByText('Guardian fees, all time')).toBeVisible();
});

test('should bucket earnings by day, showing seat sales and guardian fees together', async ({
  page
}) => {
  await resetScenario(page, 'earnings');

  await page.goto('/');
  await signIn(page);

  await expect(page.getByRole('heading', { name: 'Earnings', level: 2 })).toBeVisible();
  await expect(page.getByText('Seat sold').first()).toBeVisible();
  await expect(page.getByText('Guardian fee').first()).toBeVisible();
});

test('should state the network-fee and completed-payment caveats on screen', async ({ page }) => {
  await resetScenario(page, 'earnings');

  await page.goto('/');
  await signIn(page);

  await expect(
    page.getByText(/Amounts shown are what buyers paid. Network fees apply./)
  ).toBeVisible();
  await expect(
    page.getByText(/A seat sale is counted once the buyer's payment has completed/)
  ).toBeVisible();
});

test('should invite the operator to earn when nothing has landed yet', async ({ page }) => {
  await resetScenario(page, 'fresh-fleet');

  await page.goto('/');
  await signIn(page);

  await expect(page.getByText(/Nothing earned yet/)).toBeVisible();
});

test('should flag a non-receivable payment federation as needing attention', async ({ page }) => {
  await resetScenario(page, 'wallet-not-receivable');

  await page.goto('/');
  await signIn(page);

  await expect(page.getByText('Needs your attention')).toBeVisible();
  await expect(page.getByRole('heading', { name: 'Needs attention', level: 2 })).toBeVisible();
  await expect(page.getByText('Payment federation not accepting payments')).toBeVisible();
  await expect(page.getByRole('link', { name: 'Review' }).first()).toHaveAttribute(
    'href',
    '/payouts'
  );
});

test('should send the operator from a failed readiness check to the Health page', async ({
  page
}) => {
  await resetScenario(page, 'not-ready-for-seats');

  await page.goto('/');
  await signIn(page);

  await expect(page.getByText('Not accepting new seats')).toBeVisible();
  await page.getByRole('link', { name: 'Review' }).click();

  await expect(page.getByRole('heading', { name: 'Health', level: 1 })).toBeVisible();
  await expect(page.getByText('Bitcoin Core is still in initial block download.')).toBeVisible();
});
