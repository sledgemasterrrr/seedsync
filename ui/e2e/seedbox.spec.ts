// Settings really change what SeedSync does. Needs the test SSH server.
import { randomBytes } from "node:crypto";
import { existsSync, readdirSync, readFileSync, statSync } from "node:fs";
import { connect as connectTo, createServer } from "node:net";
import { join } from "node:path";
import type { Page } from "@playwright/test";
import { box, expect, flip, logIn, save, seedbox, type Server, ssh, test } from "./server";

test.skip(!ssh, "no test SSH server");

async function connect(page: Page, server: Server, folder: string) {
  // A pasted link works too.
  await box(page, "Seedbox address").fill(`sftp://${ssh!.host}/`);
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
  // A new download starts without -c, so lftp saves its status right away.
  await expect.poll(() => server.output).toContain("pget -n 16 ");
  await page.getByRole("link", { name: "Logs" }).click();
  await page.getByLabel("Lowest level to show").selectOption("DEBUG");
  await expect(page.locator(".line", { hasText: "pget -n 16 " })).toBeVisible();
  await page.getByRole("link", { name: "Settings" }).click();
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

/** A link to the seedbox that can be slowed down and counts what it carries. */
async function slowLink() {
  const link = { port: 0, bytesPerSecond: 0, received: 0, close: () => {} };
  const proxy = createServer((client) => {
    const up = connectTo(Number(ssh!.port), ssh!.host);
    client.pipe(up);
    up.on("data", (d) => {
      link.received += d.length;
      client.write(d);
      if (!link.bytesPerSecond) return;
      up.pause();
      setTimeout(() => up.resume(), (d.length / link.bytesPerSecond) * 1000);
    });
    for (const [a, b] of [[client, up], [up, client]] as const) {
      a.on("error", () => b.destroy());
      a.on("close", () => b.destroy());
    }
  });
  await new Promise<void>((done) => proxy.listen(0, "127.0.0.1", done));
  link.port = (proxy.address() as { port: number }).port;
  link.close = () => void proxy.close();
  return link;
}

for (const engine of ["lftp", "native"])
  for (const tempFirst of [true, false])
    test(`${engine}: switching the temporary name ${tempFirst ? "off" : "on"} mid-download resumes after a restart`, async ({
      page,
      server,
    }) => {
      const size = 12_000_000;
      const data = randomBytes(size);
      const folder = seedbox({ "one.bin": data, "dir/two.bin": data });
      const link = await slowLink();
      // Per connection. lftp first writes down how far it got after 10 s.
      link.bytesPerSecond = engine === "lftp" ? 150_000 : 400_000;
      await server.start();
      await logIn(page, server);
      await connect(page, server, folder);
      await box(page, "Seedbox address").fill("127.0.0.1");
      await box(page, "SSH port").fill(String(link.port));
      await box(page, "Download engine").selectOption(engine);
      if (tempFirst) await flip(page, "Download to a temporary name first");
      await save(page);

      const files = () => readdirSync(server.downloads, { recursive: true }).map(String).sort();
      const suffix = tempFirst ? ".lftp" : "";
      // Downloads are written in the hidden fetch folder, then moved into place.
      const fetching = ".seedsync-fetch/";
      const partial = () => [`${fetching}one.bin${suffix}.lftp-pget-status`, `${fetching}dir/two.bin${suffix}.lftp-pget-status`];
      await expect.poll(() => partial().every((f) => files().includes(f)) && link.received > 5_000_000, { timeout: 30_000 }).toBe(true);
      await flip(page, "Download to a temporary name first");
      await save(page);
      // Still shown as one download under its own name.
      await page.waitForTimeout(1500);
      const listed = await page.evaluate(async () => (await (await fetch("/api/status")).json()).files);
      expect(listed.map((f: { name: string }) => f.name)).toEqual(["dir", "one.bin"]);
      expect(listed[1].local_size).toBeGreaterThan(0);
      await server.stop();
      expect(files()).toEqual(expect.arrayContaining(partial()));
      const inode = (f: string) => statSync(join(server.downloads, f)).ino;
      const before = [inode(`${fetching}one.bin${suffix}`), inode(`${fetching}dir/two.bin${suffix}`)];

      link.bytesPerSecond = 0;
      link.received = 0;
      await server.start();
      await arrived(server, "one.bin", data);
      await arrived(server, "dir/two.bin", data);
      await expect.poll(() => files().filter((f) => !f.startsWith("."))).toEqual(["dir", "dir/two.bin", "one.bin"]);
      // It went on with the same partial files rather than starting over.
      expect([inode("one.bin"), inode("dir/two.bin")]).toEqual(before);
      // lftp reads far past what it needs, also in a plain resume.
      if (engine === "native") expect(link.received).toBeLessThan(2 * size - 2_000_000);
      link.close();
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
  await expect(page.getByRole("heading", { name: "The seedbox refused the login" })).toBeVisible();
  await page.getByRole("button", { name: "Open settings" }).first().click();
  await box(page, "Password").fill(ssh!.password);
  await save(page);
  await arrived(server, "a.bin", data);
});
