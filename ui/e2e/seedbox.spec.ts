// Settings really change what SeedSync does. Needs the test SSH server.
import { randomBytes } from "node:crypto";
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import type { Page } from "@playwright/test";
import { box, expect, flip, logIn, save, saveButton, seedbox, type Server, ssh, test, toast } from "./server";

test.skip(!ssh, "no test SSH server");

async function connect(page: Page, server: Server, folder: string) {
  await box(page, "Seedbox address").fill(ssh!.host);
  await box(page, "SSH port").fill(ssh!.port);
  await box(page, "User name").fill(ssh!.user);
  await box(page, "Password").fill(ssh!.password);
  await box(page, "Seedbox folder").fill(folder);
  await box(page, "Download folder").fill(server.downloads);
}

const arrived = (server: Server, name: string, data: Buffer) =>
  expect
    .poll(() => existsSync(join(server.downloads, name)) && readFileSync(join(server.downloads, name)).equals(data), {
      timeout: 30_000,
    })
    .toBe(true);

test("test connection, then both engines use the speed settings", async ({ page, server }) => {
  const one = randomBytes(3_000_000);
  const folder = seedbox({ "one.bin": one, "dir/two.bin": one });
  await server.start();
  await logIn(page, server);
  await connect(page, server, `~/${folder}`);
  // The unsaved port and folder are what gets tested.
  await page.getByRole("button", { name: "Test connection" }).click();
  await expect(page.getByText("Connected. The seedbox folder has 2 items.")).toBeVisible();
  await box(page, "Password").fill("wrong");
  await expect(page.getByText("Connected. The seedbox folder")).toHaveCount(0);
  await page.getByRole("button", { name: "Test connection" }).click();
  await expect(page.locator(".test .bad")).toBeVisible();
  await box(page, "Password").fill(ssh!.password);

  await box(page, "Connections per single file").fill("16");
  await box(page, "Connections per file inside a folder").fill("12");
  await box(page, "Files at the same time per folder").fill("5");
  await box(page, "Connection limit").fill("0");
  await flip(page, "Download to a temporary name first");
  await flip(page, "Detailed logs");
  await save(page);
  await arrived(server, "one.bin", one);
  await arrived(server, "dir/two.bin", one);
  // Detailed logs took effect without a restart and show lftp's commands.
  await expect.poll(() => server.output).toContain("pget -c -n 16 ");
  expect(server.output).toContain("--parallel=5 --use-pget-n=12 ");
  expect(server.output).toContain("set net:connection-limit 0;");
  expect(server.output).toContain("set xfer:use-temp-file yes");

  // The other engine, for the next download.
  await box(page, "Download engine").selectOption("native");
  await save(page);
  await page.getByRole("link", { name: "Files" }).click();
  const before = server.output.length;
  await page.evaluate(() =>
    fetch("/api/files/one.bin/download-again", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: "{}",
    }),
  );
  await expect.poll(() => server.output.slice(before), { timeout: 15_000 }).toContain("download complete");
  expect(server.output.slice(before)).not.toContain("starting lftp");
  await arrived(server, "one.bin", one);
});

test("auto-queue switches and patterns decide what is downloaded", async ({ page, server }) => {
  const data = randomBytes(1000);
  const folder = seedbox({ "keep.mkv": data, "skip.nfo": data });
  await server.start();
  await logIn(page, server);
  await connect(page, server, folder);
  await flip(page, "Download new files automatically");
  await save(page);
  await page.getByRole("link", { name: "Files" }).click();
  await expect(page.getByText("keep.mkv").first()).toBeVisible();
  await page.waitForTimeout(1000);
  expect(existsSync(join(server.downloads, "keep.mkv"))).toBe(false);

  await page.getByRole("link", { name: "Settings" }).click();
  await flip(page, "Download new files automatically");
  await flip(page, "Only files that match a pattern");
  await save(page);
  await page.getByRole("link", { name: "Auto-queue" }).click();
  await expect(page.getByText("On, patterns only")).toBeVisible();
  await box(page, "New pattern").fill("*.mkv");
  await box(page, "New pattern").press("Enter");
  await arrived(server, "keep.mkv", data);
  expect(existsSync(join(server.downloads, "skip.nfo"))).toBe(false);
});

test("a wrong password is reported and fixed from Settings", async ({ page, server }) => {
  const data = randomBytes(1000);
  const folder = seedbox({ "a.bin": data });
  await server.start();
  await logIn(page, server);
  await connect(page, server, folder);
  await box(page, "Password").fill("wrong");
  await save(page);
  await page.getByRole("link", { name: "Files" }).click();
  await expect(page.getByText("The seedbox refused the login")).toBeVisible();
  await page.getByRole("button", { name: "Open settings" }).first().click();
  await box(page, "Password").fill(ssh!.password);
  await saveButton(page).click();
  await expect(toast(page, "Settings saved")).toBeVisible();
  await arrived(server, "a.bin", data);
});
