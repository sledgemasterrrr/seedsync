import { createServer } from "node:net";
import { box, expect, flip, freePort, logIn, save, saveButton, test, toast } from "./server";

/** Every number box, with a value that isn't its default. */
const NUMBERS: Record<string, string> = {
  "SSH port": "2222",
  "Downloads at the same time": "3",
  "Files at the same time per folder": "6",
  "Connections per single file": "16",
  "Connections per file inside a folder": "16",
  "Connection limit": "0",
  "Seedbox scan every": "60000",
  "Download folder scan every": "20000",
  "Progress update every": "500",
};

/** Every switch that is always shown and restarts nothing. */
const SWITCHES = [
  "Log in with an SSH key",
  "Download to a temporary name first",
  "Download new files automatically",
  "Only files that match a pattern",
  "Extract archives after download",
  "Extract next to the download",
  "Replace existing files when extracting",
  "Detailed logs",
];

test("every setting saves and survives a reload and a restart", async ({ page, server }) => {
  await server.start();
  await logIn(page, server);
  const texts: Record<string, string> = {
    "Seedbox address": "127.0.0.1",
    "User name": "me",
    "Seedbox folder": "/data",
    "Download folder": server.downloads,
    "Extra host names": "seedsync.example.com",
  };
  const newPort = await freePort();
  const before: Record<string, boolean> = {};

  // The password box goes away when the SSH key switch is on.
  await box(page, "Password").fill(" secret with spaces ");
  await save(page);
  await expect(box(page, "Password")).toHaveAttribute("placeholder", /Saved/);

  for (const [label, value] of Object.entries({ ...texts, ...NUMBERS })) await box(page, label).fill(value);
  for (const s of SWITCHES) {
    before[s] = await box(page, s).isChecked();
    await flip(page, s);
  }
  await box(page, "Extract to").fill("/tmp/extracted");
  await box(page, "Download engine").selectOption("native");
  await box(page, "Web page port").fill(String(newPort));
  await saveButton(page).click();
  await expect(toast(page, "Restart SeedSync to use the new port")).toBeVisible();

  const check = async () => {
    await expect(box(page, "Seedbox address")).toBeVisible();
    for (const [label, value] of Object.entries({ ...texts, ...NUMBERS }))
      await expect(box(page, label), label).toHaveValue(value);
    for (const s of SWITCHES) expect(await box(page, s).isChecked(), s).toBe(!before[s]);
    await expect(box(page, "Extract to")).toHaveValue("/tmp/extracted");
    await expect(box(page, "Download engine")).toHaveValue("native");
    await expect(box(page, "Web page port")).toHaveValue(String(newPort));
  };
  await check();
  await page.reload();
  await check();
  await server.stop();
  server.port = newPort;
  await server.start();
  await logIn(page, server);
  await check();

  // Every field on the page was covered above.
  const labels = await page.locator("form:not(.pwform) .field .label").allInnerTexts();
  const covered = [...Object.keys(texts), ...Object.keys(NUMBERS), ...SWITCHES, "Extract to", "Download engine", "Web page port"];
  expect(labels.map((l) => l.replace(" (needed)", "")).sort()).toEqual(covered.sort());
});

test("bad numbers are marked with the allowed range and nothing is saved", async ({ page, server }) => {
  await server.start();
  await logIn(page, server);
  for (const label of [...Object.keys(NUMBERS), "Web page port"]) {
    const field = page.locator(".field", { has: box(page, label) });
    const old = await box(page, label).inputValue();
    for (const bad of ["", "-1", "1.5", "lots", "99999999999"]) {
      await box(page, label).fill(bad);
      await saveButton(page).click();
      await expect(field.locator(".error"), `${label}: ${bad}`).toHaveText(/^Enter a whole number from \d+ to \d+\.$/);
      await expect(box(page, label)).toBeFocused();
    }
    await box(page, label).fill(old);
    await expect(field.locator(".error")).toHaveCount(0);
    await expect(page.locator(".savebar")).toBeHidden();
  }
  await page.reload();
  await expect(box(page, "Connection limit")).toHaveValue("16");
});

test("an address or folder that can't work is tidied or explained", async ({ page, server }) => {
  await server.start();
  await logIn(page, server);
  await box(page, "Seedbox address").fill("me@box.example.com");
  await box(page, "Download folder").fill("downloads");
  await saveButton(page).click();
  await expect(page.getByText("The user name has its own box")).toBeVisible();
  await expect(page.getByText("Enter the full path, starting with /.")).toBeVisible();

  await box(page, "Seedbox address").fill("sftp://127.0.0.1/");
  await box(page, "Seedbox folder").fill("~/files");
  await box(page, "Download folder").fill(server.downloads);
  await save(page);
  await expect(box(page, "Seedbox address")).toHaveValue("127.0.0.1");
  await expect(box(page, "Seedbox folder")).toHaveValue("files");

  await flip(page, "Extract next to the download");
  await box(page, "Extract to").fill("");
  await saveButton(page).click();
  await expect(page.getByText("Enter the folder to extract to.")).toBeVisible();
});

test("a port that is taken is refused, and going back to the running one works", async ({ page, server }) => {
  await server.start();
  await logIn(page, server);
  const other = createServer();
  await new Promise<void>((done) => other.listen(0, "127.0.0.1", done));
  await box(page, "Web page port").fill(String((other.address() as { port: number }).port));
  await saveButton(page).click();
  await expect(page.getByText("another program is using it")).toBeVisible();
  other.close();

  await box(page, "Web page port").fill(String(await freePort()));
  await saveButton(page).click();
  await expect(toast(page, "Restart SeedSync")).toBeVisible();
  await expect(page.locator(".savebar")).toBeHidden();
  await box(page, "Web page port").fill(String(server.port));
  await saveButton(page).click();
  await expect(toast(page, /^\s*Settings saved\s*$/)).toBeVisible();
});

test("extra host names work when pasted as a link and can't lock you out", async ({ page, server }) => {
  await server.start();
  await logIn(page, server);
  await box(page, "Extra host names").fill(`https://seedsync.example.com:${server.port}/`);
  await save(page);

  await logIn(page, { url: () => server.url("#/settings", "seedsync.example.com") } as typeof server);
  await box(page, "Extra host names").fill("other.example.com");
  await saveButton(page).click();
  await expect(page.getByText("You have this page open as seedsync.example.com")).toBeVisible();
});

test("unsaved edits survive a look at another page; Discard and Enter behave", async ({ page, server }) => {
  await server.start();
  await logIn(page, server);
  await box(page, "Connections per single file").fill("9");
  await box(page, "User name").fill("draft");
  await page.getByRole("link", { name: "Logs" }).click();
  await page.getByRole("link", { name: "Settings" }).click();
  await expect(box(page, "User name")).toHaveValue("draft");
  await expect(page.getByText("2 unsaved changes")).toBeVisible();

  await page.getByRole("button", { name: "Discard" }).click();
  await expect(box(page, "Connections per single file")).toHaveValue("4");
  await expect(page.locator(".savebar")).toBeHidden();

  // Enter with nothing changed saves nothing.
  await box(page, "User name").press("Enter");
  await page.waitForTimeout(300);
  await expect(page.locator(".toast")).toHaveCount(0);

  // Enter after a change saves it.
  await box(page, "User name").fill("me");
  await box(page, "User name").press("Enter");
  await expect(toast(page, "Settings saved")).toBeVisible();
});

test("an edit made while a save is running is kept", async ({ page, server }) => {
  await server.start();
  await logIn(page, server);
  let release = () => {};
  const held = new Promise<void>((done) => (release = done));
  await page.route("**/api/settings", async (route) => {
    if (route.request().method() === "PUT") await held;
    await route.continue();
  });
  const connections = box(page, "Connections per single file");
  await connections.fill("9");
  await box(page, "User name").fill("me");
  await saveButton(page).click();
  await connections.fill("4"); // back to what was saved before
  await box(page, "Connection limit").fill("20");
  release();
  await expect(toast(page, "Settings saved")).toBeVisible();
  await expect(connections).toHaveValue("4");
  await expect(page.getByText("2 unsaved changes")).toBeVisible();
  await save(page);
  await page.reload();
  await expect(connections).toHaveValue("4");
  await expect(box(page, "User name")).toHaveValue("me");
  await expect(box(page, "Connection limit")).toHaveValue("20");
});

test("a password typed before switching to an SSH key is left out", async ({ page, server }) => {
  await server.start();
  await logIn(page, server);
  await box(page, "Password").fill("typed");
  await flip(page, "Log in with an SSH key");
  await expect(page.getByText("1 unsaved change")).toBeVisible();
  await saveButton(page).click();
  await expect(toast(page, "Settings saved")).toBeVisible();
  const sections = await page.evaluate(async () => (await (await fetch("/api/settings")).json()).sections);
  expect(sections.Lftp.find((s: { key: string }) => s.key === "remote_password").has_value).toBe(false);
});

test("the connection test says what is missing in plain words", async ({ page, server }) => {
  await server.start();
  await logIn(page, server);
  // Nonsense elsewhere on the page doesn't matter for the test.
  await box(page, "Connection limit").fill("lots");
  await page.getByRole("button", { name: "Test connection" }).click();
  await expect(page.getByText("Fill in first: seedbox address, user name, password, seedbox folder.")).toBeVisible();
  await box(page, "Seedbox address").fill("127.0.0.1");
  await expect(page.getByText("Fill in first")).toHaveCount(0);
});

test("the error message doesn't cover the Save button on a phone", async ({ page, server }) => {
  await page.setViewportSize({ width: 390, height: 800 });
  await server.start();
  await logIn(page, server);
  await box(page, "SSH port").fill("x");
  await saveButton(page).click();
  await expect(toast(page, "need fixing")).toBeVisible();
  await box(page, "SSH port").fill("2200");
  await saveButton(page).click({ timeout: 2000 });
  await expect(toast(page, "Settings saved")).toBeVisible();
});
