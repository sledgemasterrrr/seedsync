<script lang="ts">
  import { api } from "../lib/api";
  import Icon from "../lib/Icon.svelte";
  import PreviouslyDownloaded from "../lib/PreviouslyDownloaded.svelte";
  import { attempt, go, live } from "../lib/state.svelte";

  let pattern = $state("");
  let busy = $state(false);
  let mode = $state<{ enabled: boolean; patternsOnly: boolean } | null>(null);

  const patterns = $derived(live.snapshot?.patterns ?? []);

  $effect(() => {
    api
      .settings()
      .then((s) => {
        const aq = s.sections["AutoQueue"] ?? [];
        const val = (k: string) => aq.find((v) => v.key === k)?.value === "true";
        mode = { enabled: val("enabled"), patternsOnly: val("patterns_only") };
      })
      .catch(() => (mode = null));
  });

  async function add(e: SubmitEvent) {
    e.preventDefault();
    const p = pattern.trim();
    if (!p) return;
    busy = true;
    if (await attempt(() => api.addPattern(p), `Added "${p}"`)) pattern = "";
    busy = false;
  }

  async function remove(p: string) {
    await attempt(() => api.removePattern(p), `Removed "${p}"`);
  }
</script>

<div class="grid">
  <section class="card block">
    <h2>Auto-queue</h2>
    {#if mode}
      <p class="status">
        {#if !mode.enabled}
          <span class="badge">Off</span> New files are not downloaded automatically.
        {:else if mode.patternsOnly}
          <span class="badge accent">On, patterns only</span> Only new files that match a pattern below are downloaded.
        {:else}
          <span class="badge ok">On</span> Every new file on the seedbox is downloaded.
        {/if}
        <button class="small" onclick={() => go("settings")}>Change</button>
      </p>
    {/if}

    <h3>Patterns</h3>
    <p class="muted help">
      A file is queued when its name contains the pattern. Use <code>*</code> and <code>?</code> as wildcards, for
      example <code>*.mkv</code> or <code>Show.Name.S02*</code>. Matching ignores upper and lower case.
    </p>
    <form onsubmit={add}>
      <input type="text" placeholder="Add a pattern" bind:value={pattern} aria-label="New pattern" />
      <button class="primary" disabled={busy || !pattern.trim()}><Icon name="plus" size={14} />Add</button>
    </form>
    {#if patterns.length === 0}
      <p class="muted empty">No patterns yet.</p>
    {:else}
      <ul>
        {#each patterns as p (p)}
          <li>
            <code>{p}</code>
            <button class="small icon danger" aria-label="Remove {p}" onclick={() => remove(p)}><Icon name="x" size={14} /></button>
          </li>
        {/each}
      </ul>
    {/if}
  </section>

  <PreviouslyDownloaded items={live.snapshot?.previously_downloaded ?? []} />
</div>

<style>
  .grid {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(380px, 1fr));
    gap: 16px;
    align-items: start;
  }
  .block {
    padding: 16px 18px;
  }
  .status {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px;
    margin-top: 8px;
  }
  .status button {
    margin-left: auto;
  }
  h3 {
    font-size: 14px;
    margin-top: 20px;
  }
  .help {
    font-size: 13px;
    margin-top: 4px;
  }
  form {
    display: flex;
    gap: 8px;
    margin-top: 12px;
  }
  ul {
    list-style: none;
    padding: 0;
    margin: 12px 0 0;
  }
  li {
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding: 6px 0;
    border-top: 1px solid var(--border);
  }
  .empty {
    margin-top: 12px;
  }
</style>
