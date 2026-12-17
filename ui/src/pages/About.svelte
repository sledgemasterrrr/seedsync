<script lang="ts">
  import { api } from "../lib/api";
  import type { About } from "../lib/types";

  let about = $state<About | null>(null);
  let error = $state<string | null>(null);
  $effect(() => {
    api
      .about()
      .then((a) => (about = a))
      .catch((e: Error) => (error = e.message));
  });
</script>

<section class="card">
  <h2>SeedSync Revamped</h2>
  <p class="muted">Syncs files from your seedbox to this machine over SSH, with automatic retries and repair. A rewrite of SeedSync in Rust.</p>
  {#if error}
    <p class="bad">{error}</p>
  {:else if about}
    <dl>
      <dt>Version</dt>
      <dd>{about.version}</dd>
      <dt>lftp</dt>
      <dd>
        {#if about.lftp_version}{about.lftp_version}{:else}<span class="bad">Not found. Downloads can't run until lftp is installed.</span>{/if}
      </dd>
      <dt>Settings folder</dt>
      <dd><code>{about.config_dir ?? "–"}</code></dd>
    </dl>
  {/if}
  <p class="links">
    <a href="https://github.com/sledgemasterrrr/seedsync" target="_blank" rel="noreferrer">Source code</a>
    ·
    <a href="https://github.com/ipsingh06/seedsync" target="_blank" rel="noreferrer">Original SeedSync</a>
  </p>
</section>

<style>
  section {
    max-width: 640px;
    padding: 20px;
  }
  p.muted {
    margin-top: 4px;
  }
  dl {
    display: grid;
    grid-template-columns: 140px 1fr;
    gap: 8px 16px;
    margin: 20px 0;
  }
  dt {
    color: var(--muted);
  }
  dd {
    margin: 0;
    overflow-wrap: anywhere;
  }
  .bad {
    color: var(--bad);
  }
  .links {
    font-size: 13px;
  }
</style>
