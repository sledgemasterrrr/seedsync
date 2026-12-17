// Number and time formatting for the UI.

const UNITS = ["B", "KB", "MB", "GB", "TB", "PB"];

/** 1536 -> "1.5 KB". Uses 1024 steps, like the old SeedSync UI. */
export function bytes(n: number | null | undefined): string {
  if (n == null) return "–";
  let v = n;
  let i = 0;
  while (v >= 1024 && i < UNITS.length - 1) {
    v /= 1024;
    i++;
  }
  const digits = i === 0 || v >= 100 ? 0 : v >= 10 ? 1 : 2;
  return `${v.toFixed(digits)} ${UNITS[i]}`;
}

export function speed(n: number | null | undefined): string {
  return n == null || n <= 0 ? "" : `${bytes(n)}/s`;
}

/** 3725 -> "1h 2m". */
export function duration(secs: number | null | undefined): string {
  if (secs == null) return "";
  const s = Math.max(0, Math.round(secs));
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m}m ${s % 60}s`;
  const h = Math.floor(m / 60);
  if (h < 48) return `${h}h ${m % 60}m`;
  return `${Math.floor(h / 24)}d ${h % 24}h`;
}

/** Unix seconds -> "just now", "5 min ago", or a date. */
export function ago(unixSecs: number | null | undefined, now = Date.now()): string {
  if (unixSecs == null) return "never";
  const d = Math.round(now / 1000 - unixSecs);
  if (d < 10) return "just now";
  if (d < 60) return `${d}s ago`;
  if (d < 3600) return `${Math.floor(d / 60)} min ago`;
  if (d < 86400) return `${Math.floor(d / 3600)} h ago`;
  return new Date(unixSecs * 1000).toLocaleDateString();
}

export function clock(ms: number): string {
  return new Date(ms).toLocaleTimeString([], { hour12: false });
}

export function percent(done: number | null | undefined, total: number | null | undefined): number {
  if (!total || done == null) return 0;
  return Math.min(100, Math.max(0, (done / total) * 100));
}
