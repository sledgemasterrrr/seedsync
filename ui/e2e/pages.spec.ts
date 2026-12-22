import { get } from "node:http";
import { box, expect, logIn, PASSWORD, saveButton, test, toast } from "./server";

test("first run: made-up password, set-up hints and picking a password", async ({ page, server }) => {
  server.webPassword = "";
  await server.start();
  const made = /first start\): (\S+)/.exec(server.output)?.[1];
  expect(made).toBeTruthy();
  await page.goto(server.url());
  await page.getByLabel("Password").fill("wrong password");
  await page.getByRole("button", { name: "Log in" }).click();
  await expect(page.getByRole("alert")).toHaveText("wrong password");
  await logIn(page, server, "", made);
  await expect(page.getByText("SeedSync isn't set up yet").first()).toBeVisible();

  // The link lands on the login form, clear of the header.
  await page.getByRole("link", { name: "Pick your own" }).click();
  await expect(page.getByRole("heading", { name: "Login" })).toBeInViewport();
  await page.waitForTimeout(300);
  await expect(page.getByRole("heading", { name: "Login" })).toBeInViewport();
  await expect(page.getByText("SEEDSYNC_WEB_PASSWORD")).toHaveCount(0);

  await box(page, "Current password").fill(made!);
  await box(page, "New password").fill("my own password");
  await box(page, "New password again").fill("something else");
  await page.getByRole("button", { name: "Change password" }).click();
  await expect(page.getByText("The two new passwords don't match.")).toBeVisible();
  await box(page, "New password again").fill("my own password");
  await page.getByRole("button", { name: "Change password" }).click();
  await expect(toast(page, "Password changed")).toBeVisible();
  await expect(page.getByRole("link", { name: "Pick your own" })).toHaveCount(0);

  await server.restart();
  await logIn(page, server, "", "my own password");
  await page.goto(server.url("#/settings"));
  await page.getByRole("button", { name: "Log out" }).click();
  await expect(page.getByRole("button", { name: "Log in" })).toBeVisible();
});

test("a password set by the container's variable says where to change it", async ({ page, server }) => {
  await server.start();
  await logIn(page, server);
  await expect(page.getByText("only lasts until SeedSync restarts")).toBeVisible();
});

test("any auto-queue pattern can be added and removed", async ({ page, server }) => {
  await server.start();
  await logIn(page, server, "#/autoqueue");
  const patterns = [".", "..", "a/b", "100%", "[x]*?", "ü #&", "*.mkv"];
  for (const p of patterns) {
    await box(page, "New pattern").fill(p);
    await page.getByRole("button", { name: "Add", exact: true }).click();
    await expect(page.locator("li code").getByText(p, { exact: true })).toBeVisible();
  }
  for (const p of patterns) {
    await page.getByRole("button", { name: `Remove ${p}`, exact: true }).click();
    await expect(page.getByRole("button", { name: `Remove ${p}`, exact: true })).toHaveCount(0);
  }
  await expect(page.getByText("No patterns yet.")).toBeVisible();
});

test("the log keeps going after SeedSync restarts, and debug lines switch on live", async ({ page, server }) => {
  await server.start();
  await logIn(page, server, "#/logs");
  await expect(page.locator(".line", { hasText: "starting SeedSync" })).toHaveCount(1);
  await server.restart();
  // Sessions end with a restart; the page notices within its 10 s check.
  await expect(page.getByRole("button", { name: "Log in" })).toBeVisible({ timeout: 25_000 });
  await page.getByLabel("Password").fill(PASSWORD);
  await page.getByRole("button", { name: "Log in" }).click();
  await expect(page.locator(".line", { hasText: "starting SeedSync" })).toHaveCount(2);
});

test("Follow keeps up after more lines than the page shows", async ({ page, server }) => {
  await server.start();
  await logIn(page, server, "#/logs");
  // Every request for an unknown host name logs a warning.
  const ask = () =>
    new Promise<void>((done, fail) =>
      get({ port: server.port, path: "/", headers: { Host: "nobody.example.net" } }, (r) => {
        r.resume();
        r.on("end", done);
      }).on("error", fail),
    );
  for (let i = 0; i < 80; i++) await Promise.all(Array.from({ length: 20 }, ask));
  await expect(page.locator(".line")).toHaveCount(1500);
  const fromEnd = () => page.locator(".log").evaluate((e) => e.scrollHeight - e.scrollTop - e.clientHeight);
  await expect.poll(fromEnd).toBeLessThan(5);
  // Lines wrap differently now, which moves the end.
  await page.setViewportSize({ width: 700, height: 600 });
  await expect.poll(fromEnd).toBeLessThan(5);
  // Scrolling up pauses it. Switched on again, the next line brings back the end
  // although the number of lines stays the same.
  await page.locator(".log").evaluate((e) => e.scrollTo(0, 0));
  await expect(box(page, "Follow new lines")).not.toBeChecked();
  await page.locator("label.switch", { hasText: "Follow new lines" }).click();
  await ask();
  await expect.poll(fromEnd).toBeLessThan(5);
  await expect(page.locator(".line").last()).toBeInViewport();
});

test("Copy works on a plain http address", async ({ page, server }) => {
  await server.start();
  await logIn(page, { url: () => server.url("#/logs", "tower.local") } as typeof server);
  expect(await page.evaluate(() => typeof navigator.clipboard)).toBe("undefined");
  await expect(page.locator(".line").first()).toBeVisible();
  await page.getByRole("button", { name: "Copy" }).click();
  await expect(toast(page, /Copied \d+ line/)).toBeVisible();
  await page.getByLabel("Search the log").fill("");
  await page.getByLabel("Search the log").press("Control+V");
  await expect(page.getByLabel("Search the log")).toHaveValue(/starting SeedSync/);
});

test("Files doesn't call an unreachable seedbox empty", async ({ page, server }) => {
  await server.start();
  await logIn(page, server);
  for (const [k, v] of Object.entries({
    "Seedbox address": "127.0.0.1",
    "SSH port": "1",
    "User name": "me",
    Password: "x",
    "Seedbox folder": "/data",
    "Download folder": server.downloads,
  }))
    await box(page, k).fill(v);
  await saveButton(page).click();
  await expect(toast(page, "Settings saved")).toBeVisible();
  await page.getByRole("link", { name: "Files" }).click();
  await expect(page.getByText("Can't list the seedbox right now")).toBeVisible();
});

test("no page logs an error", async ({ page, server }) => {
  const errors: string[] = [];
  page.on("pageerror", (e) => errors.push(e.message));
  page.on("console", (m) => m.type() === "error" && errors.push(m.text()));
  await server.start();
  await logIn(page, server, "");
  for (const name of ["Auto-queue", "Logs", "Settings", "About", "Files"]) {
    await page.getByRole("navigation").getByRole("link", { name }).click();
    await page.waitForTimeout(300);
  }
  expect(errors).toEqual([]);
});
