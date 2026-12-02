

Eend to end tests via playwright

to update playwright and chromium:

```
npm install @playwright/test@latest
npx playwright install chromium
```

## Running

**From this directory.** The config path is resolved against the CWD, so
`-c tests/e2e/playwright.coverage.config.ts` from the repo root doubles the
prefix and fails — this is its own npm package, and `package.json`'s scripts
all assume they run here.

```
cd tests/e2e
npm run test:coverage            # the whole suite, per-tab then shared-worker
npm run test:coverage:per-tab    # just the per-tab pass
```

`playwright.coverage.config.ts` is the ONLY config; there is no plain
`playwright.config.ts` to fall back on.

One spec, or one test:

```
npx playwright test -c playwright.coverage.config.ts spa/profile.spec.ts
npx playwright test -c playwright.coverage.config.ts -g 'add and delete'
```

`testDir` is `./spa`, and a positional argument is matched against the file
path — so either `spa/profile.spec.ts` or `profile.spec.ts` selects it.

The run reuses `target/debug/oxicloud` when one is already built and says so.
`E2E_BUILD=cargo` forces a rebuild; do that after changing server code, or
the suite silently tests the old binary.
