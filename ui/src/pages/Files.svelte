<script lang="ts">
  import FileRow from "../lib/FileRow.svelte";
  import { compare, FILTERS, matches, type Filter, type Sort } from "../lib/files";
  import { ago, bytes, speed } from "../lib/format";
  import Icon from "../lib/Icon.svelte";
  import PreviouslyDownloaded from "../lib/PreviouslyDownloaded.svelte";
  import ProblemCard from "../lib/ProblemCard.svelte";
  import { go, live } from "../lib/state.svelte";
  import type { ExtractView, QueueView } from "../lib/types";

  let search = $state("");
  let filter = $state<Filter>("all");
  let sort = $state<Sort>("name");

  const snap = $derived(live.snapshot);
  const files = $derived(snap?.files ?? []);
  const queueByName = $derived(new Map<string, QueueView>((snap?.queue ?? []).map((q) => [q.name, q])));
  const extractByName = $derived(new Map<string, ExtractView>((snap?.extractions ?? []).map((x) => [x.name, x])));
  const deleting = $derived(new Set(snap?.deleting ?? []));

  const counts = $derived.by(() => {
    const c: Record<Filter, number> = { all: 0, active: 0, seedbox: 0, done: 0, local: 0 };
    for (const f of files) for (const { id } of FILTERS) if (matches(f, id)) c[id]++;
    return c;
  });

  const shown = $derived.by(() => {
    const q = search.trim().toLowerCase();
    return files
      .filter((f) => matches(f, filter) && (!q || f.name.toLowerCase().includes(q)))
      .sort(compare(sort));
  });

  const totalSpeed = $derived(files.reduce((s, f) => s + (f.state === "downloading" ? (f.downloading_speed ?? 0) : 0), 0));
  const waitingBytes = $derived(
    files.reduce((s, f) => s + (f.state === "queued" ? Math.max(0, (f.remote_size ?? 0) - (f.local_size ?? 0)) : 0), 0),
  );
  const setupNeeded = $derived(snap?.problems.some((p) => p.id.kind === "not_configured") ?? false);
  const notices = $derived((snap?.notices ?? []).slice(-12).reverse());
</script>

{#if snap?.problems.length}
  <div class="problems">
    {#each snap.problems as p (p.id.kind + (p.id.name ?? ""))}
      <ProblemCard problem={p} />
    {/each}
  </div>
{/if}

<div class="tiles">
  <div class="tile card">
    <span class="label">Downloading</span>
    <strong>{snap?.activity.downloading ?? 0}</strong>
    <span class="sub">{speed(totalSpeed) || "Idle"}</span>
  </div>
  <div class="tile card">
    <span class="label">Waiting</span>
    <strong>{snap?.activity.waiting ?? 0}</strong>
    <span class="sub"
      >{waitingBytes ? `${bytes(waitingBytes)} to go` : snap?.activity.waiting ? "in the queue" : "Queue empty"}</span
    >
  </div>
  <div class="tile card">
    <span class="label">Not downloaded yet</span>
    <strong>{counts.seedbox}</strong>
    <span class="sub">on the seedbox</span>
  </div>
  <div class="tile card">
    <span class="label">Downloaded</span>
    <strong>{counts.done}</strong>
    <span class="sub">Seedbox scanned {ago(snap?.last_remote_scan_at, live.now)}</span>
  </div>
</div>

<div class="layout">
  <section class="files card">
    <div class="toolbar">
      <label class="search">
        <Icon name="search" />
        <span class="sr-only">Search files</span>
        <input type="search" placeholder="Search files" bind:value={search} />
      </label>
      <div class="chips" role="tablist" aria-label="Filter files">
        {#each FILTERS as f (f.id)}
          <button role="tab" aria-selected={filter === f.id} class:on={filter === f.id} onclick={() => (filter = f.id)}>
            {f.label} <span class="count">{counts[f.id]}</span>
          </button>
        {/each}
      </div>
      <label class="sort">
        <span class="sr-only">Sort by</span>
        <select bind:value={sort}>
          <option value="name">Name</option>
          <option value="newest">Newest</option>
          <option value="size">Largest</option>
        </select>
      </label>
    </div>

    <div class="list">
      {#if !snap}
        <div class="empty"><span class="spinner"></span>Loading…</div>
      {:else if setupNeeded}
        <div class="empty">
          <p>SeedSync needs your seedbox details before it can show anything.</p>
          <button class="primary" onclick={() => go("settings")}>Open settings</button>
        </div>
      {:else if files.length === 0 && snap.remote.state === "connecting"}
        <div class="empty"><span class="spinner"></span>Scanning your seedbox…</div>
      {:else if files.length === 0 && snap.remote.state !== "connected"}
        <div class="empty">Can't list the seedbox right now. The files show up here once it's connected.</div>
      {:else if files.length === 0}
        <div class="empty">The seedbox folder and the download folder are both empty.</div>
      {:else if shown.length === 0}
        <div class="empty">No files match.</div>
      {:else}
        {#each shown as file (file.name)}
          <FileRow
            {file}
            queue={queueByName.get(file.name)}
            extraction={extractByName.get(file.name)}
            deleting={deleting.has(file.name)}
            remoteKnown={snap.last_remote_scan_at != null} />
        {/each}
      {/if}
    </div>
  </section>

  <aside>
    <section class="card activity">
      <h2>Recent activity</h2>
      {#if notices.length === 0}
        <p class="muted">Nothing yet.</p>
      {:else}
        <ul>
          {#each notices as n, i (i + n.text)}
            <li><span class="when">{ago(n.at, live.now)}</span>{n.text}</li>
          {/each}
        </ul>
      {/if}
    </section>
    <PreviouslyDownloaded items={snap?.previously_downloaded ?? []} limit={5} />
  </aside>
</div>

<style>
  .problems {
    display: grid;
    gap: 12px;
    margin-bottom: 16px;
  }
  .tiles {
    display: grid;
    grid-template-columns: repeat(4, minmax(0, 1fr));
    gap: 12px;
    margin-bottom: 16px;
  }
  .tile {
    padding: 14px 16px;
    display: flex;
    flex-direction: column;
  }
  .tile .label {
    font-size: 12.5px;
    color: var(--muted);
  }
  .tile strong {
    font-size: 24px;
    font-weight: 650;
    line-height: 1.25;
    font-variant-numeric: tabular-nums;
  }
  .tile .sub {
    font-size: 12.5px;
    color: var(--muted);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .layout {
    display: grid;
    grid-template-columns: minmax(0, 1fr) 360px;
    gap: 16px;
    align-items: start;
  }
  .toolbar {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 10px;
    padding: 12px 16px;
  }
  .search {
    position: relative;
    flex: 1 1 200px;
    max-width: 320px;
    color: var(--muted);
  }
  .search :global(svg) {
    position: absolute;
    left: 10px;
    top: 9px;
  }
  .search input {
    padding-left: 32px;
  }
  .chips {
    display: flex;
    flex-wrap: wrap;
    gap: 4px;
  }
  .chips button {
    height: 30px;
    border-color: transparent;
    background: none;
    color: var(--muted);
  }
  .chips button.on {
    background: var(--accent-soft);
    color: var(--accent);
  }
  .count {
    font-size: 11.5px;
    opacity: 0.8;
    font-variant-numeric: tabular-nums;
  }
  .sort {
    margin-left: auto;
    width: 120px;
  }
  .list {
    container: files / inline-size;
  }
  .empty {
    border-top: 1px solid var(--border);
    padding: 48px 16px;
    text-align: center;
    color: var(--muted);
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 12px;
  }
  .spinner {
    width: 22px;
    height: 22px;
    border-radius: 50%;
    border: 2.5px solid var(--border);
    border-top-color: var(--accent);
    animation: spin 0.8s linear infinite;
  }
  @keyframes spin {
    to {
      transform: rotate(360deg);
    }
  }
  .layout > * {
    min-width: 0;
  }
  aside {
    display: grid;
    gap: 16px;
  }
  .activity {
    padding: 16px 18px;
  }
  .activity ul {
    list-style: none;
    margin: 10px 0 0;
    padding: 0;
    font-size: 13px;
  }
  .activity li {
    padding: 6px 0;
    border-top: 1px solid var(--border);
    overflow-wrap: anywhere;
  }
  .when {
    display: block;
    font-size: 11.5px;
    color: var(--muted);
  }
  @media (max-width: 1280px) {
    .layout {
      grid-template-columns: minmax(0, 1fr);
    }
    aside {
      grid-template-columns: repeat(auto-fit, minmax(320px, 1fr));
    }
  }
  @media (max-width: 760px) {
    .tiles {
      grid-template-columns: repeat(2, minmax(0, 1fr));
    }
  }
</style>
