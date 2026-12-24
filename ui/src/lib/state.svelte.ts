// The live app state. One EventSource brings the snapshot and log lines; a
// health check every 10 s notices when SeedSync itself stops answering, so
// the page never sits there looking fine while nothing works.

import { api, onLoginNeeded, type Session } from "./api";
import type { LogLine, Snapshot } from "./types";

export type Link = "connecting" | "live" | "lost" | "worker-stopped";

const MAX_LOG_LINES = 5000;
const HEALTH_EVERY_MS = 10_000;

export const live = $state({
  snapshot: null as Snapshot | null,
  link: "connecting" as Link,
  /** When the link went down, ms. */
  lostSince: null as number | null,
  logs: [] as LogLine[],
  now: Date.now(),
});

/** Login state. `checked` turns true once the server has answered. */
export const auth = $state({ checked: false, loggedIn: false, temporary: false, passwordFromEnv: false });

/** Settings typed but not saved yet, by "Section.key". Kept here so looking
 *  at another page doesn't throw them away. `showLogin` asks the Settings
 *  page to scroll to its Login part. */
export const settingsDraft = $state({ values: {} as Record<string, string>, showLogin: false });

let source: EventSource | null = null;
let lastLogId = 0;

function addLogs(lines: LogLine[]) {
  const fresh = lines.filter((l) => l.id > lastLogId);
  if (fresh.length === 0) return;
  lastLogId = fresh[fresh.length - 1]!.id;
  const next = live.logs.concat(fresh);
  live.logs = next.length > MAX_LOG_LINES ? next.slice(next.length - MAX_LOG_LINES) : next;
}

function setLink(link: Link) {
  if (link === "live") live.lostSince = null;
  else if (live.lostSince === null && link !== "connecting") live.lostSince = Date.now();
  live.link = link;
}

async function loadMissedLogs() {
  try {
    addLogs(await api.logs(lastLogId));
  } catch {
    // The health check reports a dead server; nothing more to do here.
  }
}

function connect() {
  source?.close();
  source = new EventSource("/api/stream");
  source.addEventListener("open", () => {
    setLink("live");
    void loadMissedLogs();
  });
  source.addEventListener("snapshot", (e) => {
    live.snapshot = JSON.parse((e as MessageEvent<string>).data) as Snapshot;
    if (live.link !== "live") setLink("live");
  });
  source.addEventListener("log", (e) => {
    addLogs([JSON.parse((e as MessageEvent<string>).data) as LogLine]);
  });
  source.addEventListener("error", () => {
    // EventSource retries by itself while readyState is CONNECTING. If the
    // browser gave up (CLOSED), start again after a short wait.
    setLink("lost");
    if (source?.readyState === EventSource.CLOSED) setTimeout(connect, 3000);
  });
}

/** The stream can't report a 401, so ask whether the session ended. */
async function stillLoggedIn(): Promise<boolean> {
  try {
    const s = await api.session();
    if (!s.logged_in) loggedOut();
    return s.logged_in;
  } catch {
    return true;
  }
}

function loggedOut() {
  source?.close();
  source = null;
  auth.loggedIn = false;
  auth.temporary = false;
  settingsDraft.values = {};
  live.snapshot = null;
  live.link = "connecting";
}

/** After a successful login. */
export function loggedIn(s: Omit<Session, "logged_in">) {
  auth.loggedIn = true;
  auth.temporary = s.temporary;
  auth.passwordFromEnv = s.password_from_env;
  connect();
}

export async function logOut() {
  try {
    await api.logout();
  } finally {
    loggedOut();
  }
}

async function checkHealth() {
  if (!auth.loggedIn) return;
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), 5000);
  try {
    const res = await fetch("/healthz", { signal: ctrl.signal, cache: "no-store" });
    if (res.status === 503) setLink("worker-stopped");
    else if (res.ok && live.link !== "live" && (await stillLoggedIn())) {
      // The server is back but the stream isn't: reconnect it now.
      connect();
    }
  } catch {
    setLink("lost");
  } finally {
    clearTimeout(timer);
  }
}

export async function start() {
  onLoginNeeded(loggedOut);
  for (;;) {
    try {
      const s = await api.session();
      auth.loggedIn = s.logged_in;
      auth.temporary = s.temporary;
      auth.passwordFromEnv = s.password_from_env;
      break;
    } catch {
      // SeedSync not answering yet; try again shortly.
      await new Promise((r) => setTimeout(r, 3000));
    }
  }
  auth.checked = true;
  if (auth.loggedIn) connect();
  setInterval(() => void checkHealth(), HEALTH_EVERY_MS);
  // A clock for "5 s ago" labels and retry countdowns.
  setInterval(() => (live.now = Date.now()), 1000);
}

// ---- Toasts -------------------------------------------------------------

export interface Toast {
  id: number;
  kind: "ok" | "error";
  text: string;
}

export const toasts = $state({ list: [] as Toast[] });
let toastId = 0;

export function toast(kind: Toast["kind"], text: string) {
  const id = ++toastId;
  toasts.list.push({ id, kind, text });
  setTimeout(() => dismiss(id), kind === "error" ? 8000 : 3500);
}

export function dismiss(id: number) {
  toasts.list = toasts.list.filter((t) => t.id !== id);
}

/** Runs an API call and reports a failure as a toast. Returns true on success. */
export async function attempt(work: () => Promise<unknown>, done?: string): Promise<boolean> {
  try {
    await work();
    if (done) toast("ok", done);
    return true;
  } catch (e) {
    toast("error", e instanceof Error ? e.message : String(e));
    return false;
  }
}

// ---- Page routing (hash based, so reloads and bookmarks work) -------------

export const PAGES = ["files", "autoqueue", "logs", "settings", "about"] as const;
export type Page = (typeof PAGES)[number];

function pageFromHash(): Page {
  const h = location.hash.replace(/^#\/?/, "");
  return (PAGES as readonly string[]).includes(h) ? (h as Page) : "files";
}

export const route = $state({ page: pageFromHash() });
addEventListener("hashchange", () => (route.page = pageFromHash()));

export function go(page: Page) {
  location.hash = `/${page}`;
}

// ---- Theme ----------------------------------------------------------------

export type Theme = "light" | "dark";

function currentTheme(): Theme {
  const set = document.documentElement.dataset.theme;
  if (set === "light" || set === "dark") return set;
  return matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light";
}

export const theme = $state({ value: currentTheme() });

export function setTheme(t: Theme) {
  theme.value = t;
  document.documentElement.dataset.theme = t;
  try {
    localStorage.setItem("seedsync-theme", t);
  } catch {
    // Private mode: the choice lasts until the tab closes.
  }
}
