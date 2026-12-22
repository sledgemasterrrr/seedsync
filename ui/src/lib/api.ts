// Calls to the SeedSync server. Every call that changes something sends JSON
// (the server refuses anything else, which blocks cross-site form posts).

import type { About, FileCommand, FixAction, LogLine, SettingsResponse } from "./types";

export class ApiError extends Error {
  constructor(
    message: string,
    readonly status: number,
    readonly body: unknown,
  ) {
    super(message);
  }
}

const TIMEOUT_MS = 20_000;
/** Testing the connection may take the server up to 20 s to connect and 60 s
 *  to list the folder. It gives up by itself before this. */
const TEST_TIMEOUT_MS = 120_000;

/** Called when the server says this browser isn't logged in (any more). */
let loginNeeded: () => void = () => {};
export function onLoginNeeded(f: () => void) {
  loginNeeded = f;
}

async function request<T>(method: string, path: string, body?: unknown, timeoutMs = TIMEOUT_MS): Promise<T> {
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), timeoutMs);
  let res: Response;
  try {
    res = await fetch(path, {
      method,
      signal: ctrl.signal,
      headers: method === "GET" ? {} : { "Content-Type": "application/json" },
      body: method === "GET" ? undefined : JSON.stringify(body ?? {}),
    });
  } catch (e) {
    const timedOut = e instanceof DOMException && e.name === "AbortError";
    throw new ApiError(
      timedOut
        ? "SeedSync took too long to answer. Check that it is still running."
        : "Can't reach SeedSync. Check that it is still running.",
      0,
      null,
    );
  } finally {
    clearTimeout(timer);
  }
  const text = await res.text();
  let data: unknown = null;
  try {
    data = text ? JSON.parse(text) : null;
  } catch {
    data = text;
  }
  if (res.status === 401 && data && typeof data === "object" && "login" in data) {
    loginNeeded();
  }
  if (!res.ok) {
    const msg =
      data && typeof data === "object" && "error" in data && typeof data.error === "string"
        ? data.error
        : `SeedSync answered with error ${res.status}`;
    throw new ApiError(msg, res.status, data);
  }
  return data as T;
}

const seg = encodeURIComponent;

export interface Session {
  logged_in: boolean;
  temporary: boolean;
  /** The password is set by SEEDSYNC_WEB_PASSWORD on every start. */
  password_from_env: boolean;
}

export const api = {
  session: () => request<Session>("GET", "/api/session"),
  login: (password: string) =>
    request<Omit<Session, "logged_in">>("POST", "/api/login", { password }),
  logout: () => request<{ ok: true }>("POST", "/api/logout"),
  changePassword: (current: string, next: string) =>
    request<{ ok: true }>("POST", "/api/password", { current, new: next }),
  about: () => request<About>("GET", "/api/about"),
  logs: (after = 0) => request<LogLine[]>("GET", `/api/logs?after=${after}`),
  settings: () => request<SettingsResponse>("GET", "/api/settings"),
  saveSettings: (patch: Record<string, Record<string, string>>) =>
    request<{ ok: true; restart_needed: boolean }>("PUT", "/api/settings", patch),
  testConnection: (patch: Record<string, Record<string, string>>) =>
    request<{ ok: boolean; message: string; step?: string; host_key?: string }>(
      "POST",
      "/api/settings/test",
      patch,
      TEST_TIMEOUT_MS,
    ),
  file: (name: string, command: FileCommand) =>
    request<{ ok: true }>("POST", `/api/files/${seg(name)}/${command}`),
  setProtected: (name: string, isProtected: boolean) =>
    request<{ ok: true }>("PUT", `/api/files/${seg(name)}/protection`, {
      protected: isProtected,
    }),
  fix: (action: FixAction) => request<{ ok: true }>("POST", "/api/fix", action),
  addPattern: (pattern: string) =>
    request<{ ok: true }>("POST", "/api/autoqueue/patterns", { pattern }),
  removePattern: (pattern: string) =>
    request<{ ok: true }>("DELETE", "/api/autoqueue/patterns", { pattern }),
};
