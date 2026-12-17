<script lang="ts">
  import { api } from "./api";
  import { ask } from "./confirm.svelte";
  import Icon from "./Icon.svelte";
  import { attempt, go } from "./state.svelte";
  import type { FixAction, Problem } from "./types";

  let { problem }: { problem: Problem } = $props();
  let busy = $state<string | null>(null);

  const LABELS: Record<FixAction["action"], string> = {
    retry_now: "Try again now",
    reconnect: "Reconnect",
    restart_download: "Restart download",
    clear_job: "Remove from queue",
    accept_new_host_key: "Trust the new key",
    recheck_disk_space: "Check disk space again",
    open_settings: "Open settings",
  };

  const DONE: Partial<Record<FixAction["action"], string>> = {
    retry_now: "Trying again",
    reconnect: "Reconnecting",
    restart_download: "Download restarted",
    clear_job: "Removed from queue",
    accept_new_host_key: "New key trusted. Reconnecting",
    recheck_disk_space: "Checking disk space",
  };

  async function run(a: FixAction) {
    if (a.action === "open_settings") return go("settings");
    if (
      a.action === "accept_new_host_key" &&
      !(await ask({
        title: "Trust the seedbox's new key?",
        body: "Only do this if you know the seedbox changed, for example it was reinstalled or moved to a new server. If you didn't expect a change, someone could be intercepting the connection.",
        confirm: "Trust new key",
        danger: true,
      }))
    )
      return;
    busy = a.action;
    await attempt(() => api.fix(a), DONE[a.action]);
    busy = null;
  }
</script>

<article class="problem card" class:blocking={problem.blocks_downloads}>
  <div class="head">
    <span class="mark"><Icon name="alert" size={18} /></span>
    <div>
      <h2>{problem.title}</h2>
      <p class="detail">{problem.detail}</p>
    </div>
  </div>
  {#if problem.steps.length}
    <div class="steps">
      <h3>How to fix it</h3>
      <ol>
        {#each problem.steps as step, i (i)}
          <li>{step}</li>
        {/each}
      </ol>
    </div>
  {/if}
  {#if problem.actions.length}
    <div class="actions">
      {#each problem.actions as a, i (i)}
        <button class={i === 0 ? "primary" : ""} disabled={busy !== null} onclick={() => run(a)}>
          {busy === a.action ? "Working…" : LABELS[a.action]}
        </button>
      {/each}
    </div>
  {/if}
</article>

<style>
  .problem {
    padding: 16px 18px;
    border-left: 4px solid var(--warn);
  }
  .problem.blocking {
    border-left-color: var(--bad);
  }
  .head {
    display: flex;
    gap: 12px;
  }
  .mark {
    color: var(--warn);
    padding-top: 1px;
  }
  .blocking .mark {
    color: var(--bad);
  }
  .detail {
    color: var(--muted);
    margin-top: 2px;
    overflow-wrap: anywhere;
  }
  .steps {
    margin: 12px 0 0 30px;
  }
  h3 {
    font-size: 12px;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    color: var(--muted);
  }
  ol {
    margin: 6px 0 0;
    padding-left: 20px;
  }
  li + li {
    margin-top: 3px;
  }
  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    margin: 14px 0 0 30px;
  }
</style>
