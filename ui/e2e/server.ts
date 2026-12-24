// Starts the real seedsync binary on its own port and config folder.

import { test as base, expect, type Page } from "@playwright/test";
import { execFileSync, spawn, type ChildProcess } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const BINARY = process.env.SEEDSYNC_BINARY ?? resolve(import.meta.dirname, "../../target/debug/seedsync");
export const PASSWORD = "browser test password";

export async function freePort(): Promise<number> {
  const s = createServer();
  await new Promise<void>((done) => s.listen(0, "127.0.0.1", done));
  const { port } = s.address() as { port: number };
  await new Promise((done) => s.close(done));
  return port;
}

export class Server {
  readonly dir = mkdtempSync(join(tmpdir(), "seedsync-ui-"));
  readonly downloads = join(this.dir, "downloads");
  /** Everything it printed. */
  output = "";
  /** Set to "" to let SeedSync make up a password. */
  webPassword = PASSWORD;
  private child: ChildProcess | null = null;

  constructor(public port: number) {
    mkdirSync(this.downloads);
    mkdirSync(join(this.dir, "config"));
    // The port is a setting, so give the first start one through the old
    // settings file it imports.
    writeFileSync(join(this.dir, "config/settings.cfg"), `[Web]\nport = ${port}\n`);
  }

  url(path = "", host = "127.0.0.1") {
    return `http://${host}:${this.port}/${path}`;
  }

  async start() {
    const child = spawn(BINARY, ["run", "--config-dir", join(this.dir, "config")], {
      env: {
        PATH: process.env.PATH,
        HOME: this.dir,
        SEEDSYNC_WEB_PASSWORD: this.webPassword,
      },
    });
    this.child = child;
    for (const s of [child.stdout, child.stderr]) s.on("data", (d) => (this.output += d));
    for (let i = 0; i < 100; i++) {
      if (child.exitCode !== null) throw new Error(`seedsync stopped:\n${this.output}`);
      if (await fetch(this.url("healthz")).then((r) => r.ok, () => false)) return;
      await new Promise((r) => setTimeout(r, 100));
    }
    throw new Error(`seedsync did not start:\n${this.output}`);
  }

  async stop() {
    const child = this.child;
    this.child = null;
    if (!child || child.exitCode !== null) return;
    const gone = new Promise((done) => child.once("exit", done));
    child.kill("SIGTERM");
    await gone;
  }

  async restart() {
    await this.stop();
    await this.start();
  }

  remove() {
    rmSync(this.dir, { recursive: true, force: true });
  }
}

export const test = base.extend<{ server: Server }>({
  // eslint-disable-next-line no-empty-pattern
  server: async ({}, use) => {
    const server = new Server(await freePort());
    await use(server);
    await server.stop();
    server.remove();
  },
});
export { expect };

export async function logIn(page: Page, server: Server, path = "#/settings", password = PASSWORD) {
  await page.goto(server.url(path));
  await page.getByLabel("Password").fill(password);
  await page.getByRole("button", { name: "Log in" }).click();
  await expect(page.getByRole("navigation", { name: "Pages" })).toBeVisible();
}

export const box = (page: Page, label: string) => page.getByLabel(label, { exact: true });
/** A switch: the real checkbox is invisible, people click its label. */
export const flip = (page: Page, label: string) => page.locator("label.switch", { hasText: label }).click();
export const saveButton = (page: Page) => page.getByRole("button", { name: "Save", exact: true });
export const toast = (page: Page, text: string | RegExp) => page.locator(".toast", { hasText: text });

export async function save(page: Page) {
  await saveButton(page).click();
  await expect(toast(page, "Settings saved").first()).toBeVisible();
  await expect(page.locator(".savebar")).toBeHidden();
}

/** The test SSH server (tests/e2e/ssh-test-server.sh), if there is one. */
export const ssh = process.env.SEEDSYNC_TEST_SSH_HOST
  ? {
      host: process.env.SEEDSYNC_TEST_SSH_HOST,
      port: process.env.SEEDSYNC_TEST_SSH_PORT ?? "22",
      user: process.env.SEEDSYNC_TEST_SSH_USER ?? "seed",
      password: process.env.SEEDSYNC_TEST_SSH_PASSWORD ?? "",
    }
  : null;
if (!ssh && process.env.SEEDSYNC_REQUIRE_SSH_TESTS === "1") throw new Error("SEEDSYNC_TEST_SSH_HOST is not set");

/** Puts files in a new folder in the test user's seedbox home; returns the
 *  folder's name. */
export function seedbox(files: Record<string, Buffer | string>): string {
  if (!ssh) throw new Error("no test SSH server");
  const local = mkdtempSync(join(tmpdir(), "seedbox-"));
  const name = local.split("/").pop()!;
  for (const [f, data] of Object.entries(files)) {
    mkdirSync(join(local, f, ".."), { recursive: true });
    writeFileSync(join(local, f), data);
  }
  const script = [
    "set sftp:auto-confirm yes",
    "set net:max-retries 3; set net:timeout 10", // the default is to try forever
    `set sftp:connect-program "ssh -a -x -o UserKnownHostsFile=/dev/null -o StrictHostKeyChecking=no"`,
    `open --env-password -u ${ssh.user} -p ${ssh.port} sftp://${ssh.host}`,
    `mirror -R ${local} ${name}`,
  ].join("; ");
  execFileSync("lftp", ["-c", script], { env: { ...process.env, LFTP_PASSWORD: ssh.password }, timeout: 40_000 });
  rmSync(local, { recursive: true });
  return name;
}
