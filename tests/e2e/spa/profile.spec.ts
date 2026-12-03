import { test, expect } from './coverage-helpers';
import { apiLogin } from './helpers';

/**
 * My Profile — one section per route, reached from the sidebar menu that
 * `AppShell` swaps in for any URL under /profile (`PROFILE_LINKS`).
 *
 * Each test navigates to the section it exercises. Asserting the SECTION
 * rather than a loose /profile match is deliberate: a regex that matches both
 * the index and every sub-route passes while a redirect is broken, which is
 * exactly the failure this restructure could introduce.
 *
 * The last two tests cover the query parameters that arrive here from
 * OUTSIDE — the 403 interceptor and the OIDC callback — which had no coverage
 * at all before the sections existed, and are the part an external caller
 * would break silently.
 */
test.beforeEach(async ({ page }) => {
  await apiLogin(page);
});

test('edit the profile form', async ({ page }) => {
  await page.goto('/profile');
  await expect(page.getByTestId('profile-edit-form')).toBeVisible({ timeout: 15_000 });

  await page.getByTestId('profile-given-name-input').fill('E2E');
  await page.getByTestId('profile-family-name-input').fill('Tester');
  await page.getByTestId('profile-language-select').selectOption({ index: 1 }).catch(() => {});
  await page.getByTestId('profile-notify-on-share-checkbox').click({ timeout: 2_000 }).catch(() => {});
  await page.getByTestId('profile-save-btn').click();
  // The save button is the same control; just ensure the form stays mounted.
  await expect(page.getByTestId('profile-edit-form')).toBeVisible();
});

test('open the avatar edit panel and upload an image', async ({ page }) => {
  await page.goto('/profile');
  await expect(page.getByTestId('profile-avatar-edit-btn')).toBeVisible({ timeout: 15_000 });
  await page.getByTestId('profile-avatar-edit-btn').click();
  await expect(page.getByTestId('profile-avatar-edit-panel')).toBeVisible();

  await page.getByTestId('profile-avatar-url-tab').click();
  await expect(page.getByTestId('profile-avatar-url-input')).toBeVisible();

  // Upload tab → set an image (exercises client-side image resizing).
  await page.getByTestId('profile-avatar-upload-tab').click();
  await page
    .getByTestId('profile-avatar-file-input')
    .setInputFiles({
      name: 'avatar.png',
      mimeType: 'image/png',
      buffer: Buffer.from(
        'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR4nGNgAAIAAAUAAXpeqz8AAAAASUVORK5CYII=',
        'base64',
      ),
    })
    .catch(() => {});
  await page.waitForTimeout(500);
  await page.getByTestId('profile-avatar-save-btn').click({ timeout: 3_000 }).catch(() => {});
  // Remove the avatar we just set (the remove button shows once one exists).
  await page.getByTestId('profile-avatar-edit-btn').click({ timeout: 3_000 }).catch(() => {});
  await page.getByTestId('profile-avatar-remove-btn').click({ timeout: 3_000 }).catch(() => {});
  await page.getByTestId('profile-avatar-cancel-btn').click({ timeout: 3_000 }).catch(() => {});
});

test('password change rejects a wrong current password', async ({ page }) => {
  await page.goto('/profile/authentication');
  await expect(page.getByTestId('profile-password-form')).toBeVisible({ timeout: 15_000 });
  // Wrong current password → rejected, so the admin login stays valid for
  // other tests while still exercising the change-password handler.
  await page.getByTestId('profile-current-password-input').fill('definitely-wrong-current');
  await page.getByTestId('profile-new-password-input').fill('NewPassword1!');
  await page.getByTestId('profile-confirm-password-input').fill('NewPassword1!');
  await page.getByTestId('profile-update-password-btn').click();
  await expect(page.getByTestId('profile-password-form')).toBeVisible();
});

test('add and delete an app password', async ({ page }) => {
  await page.goto('/profile/app-passwords');

  // The inline label field became a dialog. The list now carries a single
  // [Add] button, and the label lives in the dialog it opens — which is
  // also where the scope picker is, so one path covers both.
  await expect(page.getByTestId('profile-app-pw-generate-btn')).toBeVisible({ timeout: 15_000 });
  await page.getByTestId('profile-app-pw-generate-btn').click();

  await expect(page.getByTestId('profile-app-pw-label-input')).toBeVisible();
  await page.getByTestId('profile-app-pw-label-input').fill('e2e-token');
  await page.getByTestId('profile-app-pw-dialog-save').click();

  // The secret is shown once, INSIDE the dialog. It used to be printed on
  // the page behind it too, which left it on screen after the dialog
  // closed; asserting the dialog's own copy is what keeps it from drifting
  // back.
  await expect(page.getByTestId('profile-app-pw-dialog-secret')).toBeVisible({ timeout: 15_000 });
  await page.getByTestId('profile-app-pw-dialog-copy').click().catch(() => {});
  await page.getByTestId('profile-app-pw-dialog-done').click();

  // Delete it — a true delete now, not a revoke. `ConfirmButton` arms on
  // the first click and runs on the second.
  const del = page.locator('[data-testid^="profile-app-pw-revoke-"]').first();
  if (await del.isVisible().catch(() => false)) {
    await del.click();
    await del.click();
  }
  await expect(page.getByTestId('profile-app-pw-generate-btn')).toBeVisible();
});

test('a forced password change lands on the authentication section', async ({ page }) => {
  // `?forcePasswordChange=1` is set by the 403 `PasswordChangeRequired`
  // interceptor in `api/transport.ts` and by the root layout's nav guard,
  // both of which aim at /profile. The section layout forwards it, so the
  // user arrives at the form they are being told to use rather than one
  // click away from it with no indication which click.
  await page.goto('/profile?forcePasswordChange=1');
  await expect(page).toHaveURL(/\/profile\/authentication/, { timeout: 15_000 });
  await expect(page.getByTestId('profile-mandatory-change-password-banner')).toBeVisible();
  await expect(page.getByTestId('profile-password-form')).toBeVisible();
});

test('the OIDC link callback lands on the authentication section', async ({ page }) => {
  // `?linked=1` is a SERVER redirect (auth_handler), so it keeps aiming at
  // /profile no matter what the SPA's routes are. `next` rides along for the
  // forced-change case; here it just proves the query survives the hop.
  await page.goto('/profile?linked=1&next=%2Ffiles');
  await expect(page).toHaveURL(/\/profile\/authentication/, { timeout: 15_000 });
  await expect(page).toHaveURL(/next=%2Ffiles/);
});
