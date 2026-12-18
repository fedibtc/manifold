import { expect, test } from '@playwright/test';
import { signIn } from './support/auth';
import { resetScenario } from './support/mock';

// The daemon reports four authorization states, not two. These three specs pin
// the ones a real browser could not previously reach: before this the dashboard
// answered "not observed" for a fleet nobody had authorized, a fleet whose relay
// had not been read, and a fleet whose relay read had failed.

// No stored approval is how a host set up without a badge runs: it takes seats
// through guardian codes, so neither page treats it as a problem.
test('should report a completed read that found no authorization as badgeless', async ({
  page
}) => {
  await resetScenario(page, 'awaiting-authorization');

  await page.goto('/authorization');
  await signIn(page);

  await expect(page.getByText('No badge connected')).toBeVisible();
  await expect(page.getByText(/Last checked/i)).toBeVisible();

  await page.goto('/');
  await expect(page.getByText('Seat availability')).toBeVisible();
  await expect(page.getByText('This host is not approved yet')).toHaveCount(0);

  // The call to action leads to what verification changes, then Fedi's form.
  await page.getByRole('link', { name: 'Get verified' }).click();
  await expect(page.getByRole('heading', { name: 'Get verified', level: 1 })).toBeVisible();
  await expect(page.getByRole('link', { name: 'Request verification' })).toHaveAttribute(
    'href',
    'https://manifold.fedi.xyz/peerbadge-request.html'
  );
});

// Nothing stored and no read since startup: the daemon reads only when asked,
// so this does not clear on its own, and a host set up without a badge stays
// here. The banner does not claim a read happened.
test('should report a host with no stored approval and no read as badgeless', async ({ page }) => {
  await resetScenario(page, 'authorization-checking');

  await page.goto('/authorization');
  await signIn(page);

  await expect(page.getByText('No badge connected')).toBeVisible();
  await expect(page.getByText(/Last checked/i)).not.toBeVisible();

  await page.goto('/');
  await expect(page.getByText('Seat availability')).toBeVisible();
  await expect(page.getByText('This host is not approved yet')).toHaveCount(0);
});

test('should report a failed relay read as a failure, not as a missing authorization', async ({
  page
}) => {
  await resetScenario(page, 'authorization-relay-error');

  await page.goto('/authorization');
  await signIn(page);

  await expect(page.getByText(/Approval could not be checked/i)).toBeVisible();
  await expect(page.getByText(/connection refused/i)).toBeVisible();
  await expect(page.getByText(/Not approved yet/i)).not.toBeVisible();

  await page.goto('/');
  await expect(page.getByText('Approval could not be checked').first()).toBeVisible();
  await expect(page.getByText('This host is not approved yet')).not.toBeVisible();
});

// Where the bring-your-own-guardians flag is on, a badged host is told guardian
// codes work too.
test('should offer guardian codes to a badged host', async ({ page }) => {
  await resetScenario(page, 'authorization-observed');

  await page.goto('/authorization');
  await signIn(page);

  await expect(page.getByText('Approved', { exact: true })).toBeVisible();
  await expect(page.getByText(/Guardian codes work as well/)).toBeVisible();

  await page.goto('/');
  await expect(page.getByText('Fedi-verified selection')).toBeVisible();
  await expect(page.getByRole('link', { name: 'Guardian codes' })).toBeVisible();
  await expect(
    page.getByRole('link', { name: /^(Create a guardian code|Manage guardian codes)$/ })
  ).toBeVisible();
});

// Where the flag is off, as in production without a published flag, a badged
// host has a badge path and nothing else, so it must not be told codes work.
test('should not mention guardian codes to a badged host where the flag is off', async ({
  page
}) => {
  await resetScenario(page, 'authorization-observed-production');

  await page.goto('/authorization');
  await signIn(page);

  await expect(page.getByText('Approved', { exact: true })).toBeVisible();
  await expect(page.getByText(/guardian code/i)).toHaveCount(0);

  await page.goto('/');
  await expect(page.getByText('Fedi-verified selection')).toBeVisible();
  await expect(page.getByText(/guardian code/i)).toHaveCount(0);
});
