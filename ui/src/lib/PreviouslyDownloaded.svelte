<script lang="ts">
  import { api } from "./api";
  import { bytes } from "./format";
  import Icon from "./Icon.svelte";
  import { attempt } from "./state.svelte";
  import type { PreviouslyDownloaded } from "./types";

  let { items, limit }: { items: PreviouslyDownloaded[]; limit?: number } = $props();
  let showAll = $state(false);
  const shown = $derived(limit && !showAll ? items.slice(0, limit) : items);
  let busy = $state<string | null>(null);

  async function again(name: string) {
    busy = name;
    await attempt(() => api.file(name, "download-again"), `Downloading ${name} again`);
    busy = null;
  }

  async function protect(name: string, on: boolean) {
    busy = name;
    await attempt(() => api.setProtected(name, on));
    busy = null;
  }
</script>

<section class="card">
  <header>
    <div>
      <h2><Icon name="shield" /> Previously downloaded</h2>
      <p class="muted">
        These were downloaded before and then moved or deleted here. Auto-queue won't download them again unless
        you turn protection off or press Download again.
      </p>
    </div>
  </header>
  {#if items.length === 0}
    <p class="empty muted">Nothing here yet.</p>
  {:else}
    <ul>
      {#each shown as item (item.name)}
        <li>
          <div class="what">
            <span class="name" title={item.name}>{item.name}</span>
            <span class="muted small">
              {bytes(item.remote_size)} on seedbox{item.local_size ? ` · ${bytes(item.local_size)} still here` : ""}
            </span>
          </div>
          <label class="switch" title="When on, auto-queue skips this item">
            <input
              type="checkbox"
              checked={item.protected}
              disabled={busy === item.name}
              onchange={(e) => protect(item.name, e.currentTarget.checked)}
            />
            <span class="track"></span>
            <span class="text">{item.protected ? "Protected" : "Will re-download"}</span>
          </label>
          <button class="small" disabled={busy === item.name} onclick={() => again(item.name)}>
            <Icon name="download" size={14} />Download again
          </button>
        </li>
      {/each}
    </ul>
    {#if limit && items.length > limit}
      <button class="more small" onclick={() => (showAll = !showAll)}>
        {showAll ? "Show fewer" : `Show all ${items.length}`}
      </button>
    {/if}
  {/if}
</section>

<style>
  section {
    padding: 16px 18px;
  }
  h2 {
    display: flex;
    align-items: center;
    gap: 7px;
  }
  header p {
    margin-top: 4px;
    font-size: 13px;
  }
  ul {
    list-style: none;
    margin: 12px 0 0;
    padding: 0;
  }
  li {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 6px 12px;
    padding: 9px 0;
    border-top: 1px solid var(--border);
  }
  .what {
    flex: 1 1 100%;
    min-width: 0;
    display: flex;
    flex-direction: column;
  }
  .name {
    font-weight: 500;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .small {
    font-size: 12px;
  }
  .empty {
    margin-top: 12px;
  }
  .more {
    margin-top: 8px;
  }
  .text {
    width: 104px;
  }
  li button {
    margin-left: auto;
  }
</style>
