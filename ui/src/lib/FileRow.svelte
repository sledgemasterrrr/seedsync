<script lang="ts">
  import FileRow from "./FileRow.svelte";
  import { api } from "./api";
  import { ask } from "./confirm.svelte";
  import { allowed, stateLabel } from "./files";
  import { bytes, duration, percent, speed } from "./format";
  import Icon from "./Icon.svelte";
  import { attempt } from "./state.svelte";
  import type { ExtractView, FileCommand, ModelFile, QueueView } from "./types";

  let {
    file,
    depth = 0,
    queue,
    extraction,
    deleting = false,
    remoteKnown = true,
  }: {
    file: ModelFile;
    depth?: number;
    queue?: QueueView | undefined;
    extraction?: ExtractView | undefined;
    deleting?: boolean;
    remoteKnown?: boolean;
  } = $props();

  let open = $state(false);
  let busy = $state(false);

  const label = $derived(
    deleting
      ? { text: "Deleting…", tone: "warn" }
      : file.state === "extracting" && extraction && !extraction.running
        ? { text: "Waiting to extract", tone: "info" }
        : stateLabel(file, remoteKnown),
  );
  const extractingNow = $derived(file.state === "extracting" && extraction?.running === true);
  const extractError = $derived(extraction?.error && file.state !== "extracting" ? extraction.error : null);
  const total = $derived(file.remote_size ?? file.local_size);
  const done = $derived(file.state === "downloading" ? (file.transferred_size ?? file.local_size) : file.local_size);
  const pct = $derived(percent(done, file.remote_size));
  const showBar = $derived(
    file.remote_size != null &&
      (file.state === "downloading" || file.state === "queued" || (file.state === "default" && file.local_size != null)),
  );

  async function run(command: FileCommand) {
    // No finished copy here: deleting on the seedbox loses the file for
    // good, so it is its own, plainly worded confirmation.
    if (command === "delete-remote" && file.state !== "downloaded" && file.state !== "extracted") {
      const ok = await ask({
        title: `Delete ${file.name} from the seedbox?`,
        body:
          file.state === "unchecked"
            ? "The copy on this computer hasn't been checked against the seedbox, so it may not be the same file. Use Check first to be sure. Deleting it on the seedbox can't be undone."
            : "There is no finished download of this on this computer. Deleting it on the seedbox can't be undone, and no copy will be left anywhere.",
        confirm: "Delete it anyway",
        danger: true,
      });
      if (!ok) return;
      command = "delete-remote-anyway";
    } else if (command === "delete-local" || command === "delete-remote") {
      const where = command === "delete-local" ? "from this computer" : "from the seedbox";
      const ok = await ask({
        title: `Delete ${file.name}?`,
        body:
          command === "delete-local"
            ? "This deletes the downloaded copy. The file stays on the seedbox."
            : "This deletes the file on the seedbox. It can't be undone, and the downloaded copy stays where it is.",
        confirm: `Delete ${where}`,
        danger: true,
      });
      if (!ok) return;
    }
    busy = true;
    await attempt(() => api.file(file.name, command));
    busy = false;
  }

  // The main buttons stay visible; the rest go in the "more" menu so rows
  // stay on one line.
  const downloadLabel = $derived(
    file.state === "deleted" ? "Download again" : file.local_size != null ? "Finish download" : "Download",
  );
  const mainActions = $derived(
    (
      [
        { command: "queue", label: downloadLabel, icon: "download", primary: true },
        { command: "check", label: "Check", icon: "shield", primary: false },
        { command: "stop", label: "Stop", icon: "stop", primary: false },
        { command: "extract", label: extractError ? "Try extracting again" : "Extract", icon: "archive", primary: false },
      ] as const
    ).filter(
      (a) =>
        allowed(file, a.command) &&
        // A finished download is synced again from the menu, not a big button.
        !(a.command === "queue" && ["downloaded", "extracted", "unchecked"].includes(file.state)) &&
        // Check is a button only while it is needed.
        (a.command !== "check" || file.state === "unchecked"),
    ),
  );
  const menuActions = $derived(
    (
      [
        { command: "queue", label: "Sync again from seedbox", danger: false },
        { command: "check", label: "Check against seedbox", danger: false },
        { command: "delete-local", label: "Delete local copy", danger: true },
        { command: "delete-remote", label: "Delete on seedbox", danger: true },
      ] as const
    ).filter(
      (a) =>
        allowed(file, a.command) &&
        (a.command !== "queue" || ["downloaded", "extracted", "unchecked"].includes(file.state)) &&
        (a.command !== "check" || file.state !== "unchecked"),
    ),
  );

  let menuOpen = $state(false);
  function closeMenu(e: MouseEvent) {
    if (!(e.target as Element).closest?.(".more")) menuOpen = false;
  }
</script>

<svelte:window onclick={menuOpen ? closeMenu : undefined} onkeydown={(e) => e.key === "Escape" && (menuOpen = false)} />

<div class="row" class:child={depth > 0} style:--depth={depth}>
  <div class="name">
    {#if file.is_dir && file.children.length}
      <button
        class="toggle"
        class:open
        aria-expanded={open}
        aria-label={open ? "Collapse folder" : "Expand folder"}
        onclick={() => (open = !open)}><Icon name="chevron" size={14} /></button
      >
    {:else}
      <span class="toggle-space"></span>
    {/if}
    <span class="kind"><Icon name={file.is_dir ? "folder" : "file"} /></span>
    <span class="title" title={file.name}>{file.name}</span>
  </div>

  <div class="state">
    <span class="badge {label.tone}">{label.text}</span>
  </div>

  <div class="progress">
    {#if extractingNow}
      <div
        class="bar"
        role="progressbar"
        aria-label="Extracting"
        aria-valuenow={extraction?.percent ?? 0}
        aria-valuemin="0"
        aria-valuemax="100"
      >
        <span style:width="{extraction?.percent ?? 0}%" class="moving extract"></span>
      </div>
      <div class="sizes">
        <span>Extracting{extraction?.percent != null ? ` · ${extraction.percent}%` : "…"}</span>
        <span>{bytes(total)}</span>
      </div>
    {:else if showBar}
      <div class="bar" role="progressbar" aria-valuenow={Math.round(pct)} aria-valuemin="0" aria-valuemax="100">
        <span style:width="{pct}%" class:moving={file.state === "downloading"}></span>
      </div>
      <div class="sizes">
        <span>{bytes(done ?? 0)} of {bytes(total)}</span>
        {#if file.state === "downloading" && file.phase === "checking"}
          <span>Comparing with the seedbox…</span>
        {:else if file.state === "downloading" && file.phase === "finishing"}
          <span title="Stop waits until this is done, so nothing is left half moved">Moving into place…</span>
        {:else if file.state === "downloading"}
          <span>{speed(file.downloading_speed)}{file.eta_secs != null ? ` · ${duration(file.eta_secs)} left` : ""}</span>
        {/if}
      </div>
    {:else}
      <div class="sizes"><span>{bytes(total)}</span></div>
    {/if}
  </div>

  <div class="actions">
    {#if depth === 0}
      {#each mainActions as a (a.command)}
        <button
          class="small"
          class:primary={a.primary}
          disabled={busy || deleting || (a.command === "stop" && file.phase === "finishing")}
          title={a.command === "stop" && file.phase === "finishing"
            ? "The checked copy is being moved into place. That can't be stopped half way; it takes a moment."
            : undefined}
          onclick={() => run(a.command)}
        >
          <Icon name={a.icon} size={14} />{a.label}
        </button>
      {/each}
      {#if menuActions.length}
        <div class="more">
          <button
            class="small icon"
            aria-label="More actions for {file.name}"
            aria-haspopup="menu"
            aria-expanded={menuOpen}
            disabled={busy || deleting}
            onclick={() => (menuOpen = !menuOpen)}>⋯</button
          >
          {#if menuOpen}
            <div class="menu" role="menu">
              {#each menuActions as a (a.command)}
                <button
                  role="menuitem"
                  class:danger={a.danger}
                  onclick={() => {
                    menuOpen = false;
                    void run(a.command);
                  }}
                >
                  <Icon name={a.danger ? "trash" : "refresh"} size={14} />{a.label}
                </button>
              {/each}
            </div>
          {/if}
        </div>
      {/if}
    {/if}
  </div>

  {#if extractError}
    <div class="retry error">
      <Icon name="alert" size={13} />
      {extractError}. Press "Try extracting again" once it's fixed.
    </div>
  {/if}

  {#if queue && !queue.running && (queue.last_error || queue.attempts > 0)}
    <div class="retry">
      <Icon name="refresh" size={13} />
      {#if queue.last_error}
        Attempt {queue.attempts} failed: {queue.last_error}.
        {queue.retry_in_secs != null ? `Trying again in ${duration(queue.retry_in_secs)}.` : "Trying again soon."}
      {:else}
        {queue.attempts} failed {queue.attempts === 1 ? "try" : "tries"} so far. SeedSync tries again by itself.
      {/if}
    </div>
  {/if}
</div>

{#if open}
  {#each file.children as child (child.name)}
    <FileRow file={child} depth={depth + 1} {remoteKnown} />
  {/each}
{/if}

<style>
  .row {
    display: grid;
    grid-template-columns: minmax(0, 1fr) 140px 300px 230px;
    align-items: center;
    gap: 14px;
    padding: 10px 16px;
    border-top: 1px solid var(--border);
  }
  .row.child {
    background: var(--surface-2);
    padding-top: 7px;
    padding-bottom: 7px;
  }
  .name {
    display: flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
    padding-left: calc(var(--depth) * 22px);
  }
  .toggle,
  .toggle-space {
    width: 22px;
    height: 22px;
    flex: none;
  }
  .toggle {
    padding: 0;
    border: none;
    background: none;
    justify-content: center;
    color: var(--muted);
  }
  .toggle :global(svg) {
    transition: transform 0.12s;
  }
  .toggle.open :global(svg) {
    transform: rotate(90deg);
  }
  .kind {
    color: var(--muted);
    display: flex;
  }
  .title {
    font-weight: 500;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .child .title {
    font-weight: 400;
  }
  .bar {
    height: 6px;
    border-radius: 999px;
    background: var(--surface-2);
    overflow: hidden;
  }
  .child .bar {
    background: var(--border);
  }
  .bar span {
    display: block;
    height: 100%;
    background: var(--accent);
    border-radius: 999px;
    transition: width 0.4s ease;
  }
  .bar span.moving {
    background-image: linear-gradient(90deg, transparent 0, rgb(255 255 255 / 25%) 50%, transparent 100%);
    background-size: 200% 100%;
    animation: shine 1.6s linear infinite;
  }
  @keyframes shine {
    from {
      background-position: 200% 0;
    }
    to {
      background-position: -200% 0;
    }
  }
  .sizes {
    white-space: nowrap;
    flex-wrap: wrap;
    display: flex;
    justify-content: space-between;
    gap: 8px;
    font-size: 12px;
    color: var(--muted);
    margin-top: 3px;
    font-variant-numeric: tabular-nums;
  }
  .actions {
    display: flex;
    justify-content: flex-end;
    align-items: center;
    gap: 6px;
  }
  .more {
    position: relative;
  }
  .more > button {
    font-size: 18px;
    line-height: 1;
  }
  .menu {
    position: absolute;
    right: 0;
    top: calc(100% + 4px);
    z-index: 5;
    min-width: 210px;
    padding: 4px;
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: 10px;
    box-shadow: 0 10px 30px rgb(0 0 0 / 18%);
    display: grid;
  }
  .menu button {
    border: none;
    background: none;
    justify-content: flex-start;
    width: 100%;
  }
  .menu button:hover {
    background: var(--surface-2);
  }
  .bar span.extract {
    background-color: var(--info);
  }
  .retry.error {
    color: var(--bad);
  }
  .retry {
    grid-column: 1 / -1;
    display: flex;
    align-items: center;
    gap: 6px;
    font-size: 12.5px;
    color: var(--warn);
    padding-left: 50px;
    margin-top: -4px;
  }
  @container files (max-width: 980px) {
    .row {
      grid-template-columns: minmax(0, 1fr) 130px 260px;
    }
    .actions {
      grid-column: 1 / -1;
      justify-content: flex-start;
      padding-left: 50px;
    }
    .actions:empty {
      display: none;
    }
  }
  @container files (max-width: 560px) {
    .row {
      grid-template-columns: minmax(0, 1fr) auto;
    }
    .progress {
      grid-column: 1;
      padding-left: 50px;
      min-width: 0;
    }
    .actions {
      grid-column: 2;
      padding-left: 0;
      justify-content: flex-end;
    }
  }
</style>
