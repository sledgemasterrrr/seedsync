import { defineConfig } from "@playwright/test";

// Browser tests: the real page against the real server (see docs/developing.md).
export default defineConfig({
  testDir: "e2e",
  fullyParallel: true,
  forbidOnly: !!process.env.CI,
  retries: 0,
  workers: process.env.CI ? 2 : 3,
  timeout: 60_000,
  reporter: [["list"]],
  use: {
    launchOptions: {
      executablePath: process.env.SEEDSYNC_TEST_CHROMIUM || undefined,
      // A LAN name, to test the page as opened over plain http: browsers
      // switch off some features there, unlike on localhost.
      args: ["--host-resolver-rules=MAP tower.local 127.0.0.1, MAP seedsync.example.com 127.0.0.1"],
    },
  },
});
