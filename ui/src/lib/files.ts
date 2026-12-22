// Rules for what each file row shows and allows. The allowed actions mirror
// ModelFile::check_command in crates/core, so buttons never offer something
// the server would refuse.

import type { FileCommand, ModelFile } from "./types";

export const onRemote = (f: ModelFile) => f.remote_size != null;
export const onLocal = (f: ModelFile) => f.local_size != null;

/** `remoteKnown` is false until the seedbox has been scanned once since
 * SeedSync started; until then "only here" can't be told apart from
 * "downloaded". */
export function stateLabel(f: ModelFile, remoteKnown = true): { text: string; tone: string } {
  switch (f.state) {
    case "downloading":
      if (f.phase === "checking") return { text: "Checking", tone: "accent" };
      if (f.phase === "finishing") return { text: "Finishing", tone: "accent" };
      return { text: "Downloading", tone: "accent" };
    case "queued":
      return { text: "Queued", tone: "info" };
    case "downloaded":
      return { text: "Downloaded", tone: "ok" };
    case "extracting":
      return { text: "Extracting", tone: "info" };
    case "extracted":
      return { text: "Extracted", tone: "ok" };
    case "unchecked":
      // The right size, but not confirmed to be the seedbox's file.
      return { text: "Not checked", tone: "info" };
    case "deleted":
      return { text: "Removed locally", tone: "" };
    default:
      if (onRemote(f) && onLocal(f)) return { text: "Partly downloaded", tone: "warn" };
      if (onLocal(f)) return { text: remoteKnown ? "Local only" : "On this computer", tone: "" };
      return { text: "On seedbox", tone: "" };
  }
}

const KEEP_STATES = ["default", "downloaded", "extracted", "unchecked"];

export function allowed(f: ModelFile, command: FileCommand): boolean {
  switch (command) {
    case "queue":
      return onRemote(f) && !["downloading", "queued", "extracting"].includes(f.state);
    case "stop":
      return f.state === "downloading" || f.state === "queued";
    case "extract":
      return f.is_extractable && KEEP_STATES.includes(f.state) && onLocal(f);
    case "delete-local":
      return KEEP_STATES.includes(f.state) && onLocal(f);
    case "delete-remote":
      return [...KEEP_STATES, "deleted"].includes(f.state) && onRemote(f);
    case "delete-remote-anyway":
      return false;
    case "check":
      return ["downloaded", "extracted", "unchecked"].includes(f.state) && onRemote(f) && onLocal(f);
    case "download-again":
      return false;
  }
}

export type Filter = "all" | "active" | "seedbox" | "done" | "local";

export const FILTERS: { id: Filter; label: string }[] = [
  { id: "all", label: "All" },
  { id: "active", label: "Active" },
  { id: "seedbox", label: "Not downloaded" },
  { id: "done", label: "Downloaded" },
  { id: "local", label: "Local only" },
];

export function matches(f: ModelFile, filter: Filter): boolean {
  switch (filter) {
    case "all":
      return true;
    case "active":
      return ["downloading", "queued", "extracting"].includes(f.state);
    case "seedbox":
      return onRemote(f) && f.state === "default";
    case "done":
      return ["downloaded", "extracted", "unchecked"].includes(f.state);
    case "local":
      return !onRemote(f) && onLocal(f);
  }
}

export type Sort = "name" | "size" | "newest";

export function compare(sort: Sort) {
  const order: Record<string, number> = { downloading: 0, extracting: 1, queued: 2 };
  return (a: ModelFile, b: ModelFile) => {
    // Active work always first, in a stable order.
    const oa = order[a.state] ?? 9;
    const ob = order[b.state] ?? 9;
    if (oa !== ob) return oa - ob;
    if (sort === "size")
      return (b.remote_size ?? b.local_size ?? 0) - (a.remote_size ?? a.local_size ?? 0);
    if (sort === "newest") {
      const ta = a.remote_modified ?? a.local_modified ?? 0;
      const tb = b.remote_modified ?? b.local_modified ?? 0;
      if (ta !== tb) return tb - ta;
    }
    return a.name.localeCompare(b.name, undefined, { numeric: true, sensitivity: "base" });
  };
}
