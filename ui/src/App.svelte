<script lang="ts">
  import ConfirmDialog from "./lib/ConfirmDialog.svelte";
  import { ago, duration } from "./lib/format";
  import Icon from "./lib/Icon.svelte";
  import { auth, go, live, route, setTheme, theme, type Page } from "./lib/state.svelte";
  import Toasts from "./lib/Toasts.svelte";
  import About from "./pages/About.svelte";
  import AutoQueue from "./pages/AutoQueue.svelte";
  import Files from "./pages/Files.svelte";
  import Logs from "./pages/Logs.svelte";
  import Settings from "./pages/Settings.svelte";

  const NAV: { page: Page; label: string }[] = [
    { page: "files", label: "Files" },
    { page: "autoqueue", label: "Auto-queue" },
    { page: "logs", label: "Logs" },
    { page: "settings", label: "Settings" },
    { page: "about", label: "About" },
  ];

  const snap = $derived(live.snapshot);
  const problems = $derived(snap?.problems.length ?? 0);

  // The seedbox connection pill.
  const pill = $derived.by(() => {
    const r = snap?.remote;
    if (!r) return { tone: "", text: "Starting" };
    if (snap?.problems.some((p) => p.id.kind === "not_configured")) return { tone: "warn", text: "Not set up yet" };
    switch (r.state) {
      case "connected":
        return { tone: "ok", text: "Seedbox connected" };
      case "connecting":
        return { tone: "accent", text: "Connecting to seedbox" };
      case "retrying": {
        const secs = Math.max(0, Math.round(r.next_try_at - live.now / 1000));
        return { tone: "warn", text: secs > 0 ? `Can't reach seedbox, retrying in ${duration(secs)}` : "Retrying now" };
      }
      case "failed":
        return { tone: "bad", text: "Seedbox not connected" };
    }
  });

  // One line saying what SeedSync is doing right now.
  const doing = $derived.by(() => {
    const a = snap?.activity;
    if (!a) return "";
    const parts: string[] = [];
    if (a.paused_because) parts.push(`Downloads paused: ${a.paused_because}`);
    if (a.downloading) parts.push(`Downloading ${a.downloading}`);
    if (a.waiting) parts.push(`${a.waiting} waiting`);
    const x = snap?.extractions.find((e) => e.running);
    if (x) parts.push(`Extracting ${x.name}${x.percent != null ? ` (${x.percent}%)` : "…"}`);
    if (snap?.deleting.length) parts.push(`Deleting ${snap.deleting.join(", ")}…`);
    if (a.scanning) parts.push("Scanning seedbox…");
    if (!parts.length) parts.push("Idle");
    return parts.join(" · ");
  });

  const lostFor = $derived(live.lostSince ? Math.round((live.now - live.lostSince) / 1000) : 0);
</script>

<header>
  <div class="inner">
    <a class="brand" href="#/files">
      <img src="/favicon.svg" alt="" width="26" height="26" />
      <span>SeedSync Revamped</span>
    </a>
    <nav aria-label="Pages">
      {#each NAV as n (n.page)}
        <a href="#/{n.page}" class:on={route.page === n.page} aria-current={route.page === n.page ? "page" : undefined}>
          {n.label}
          {#if n.page === "files" && problems}<span class="dot" title="{problems} problem(s)">{problems}</span>{/if}
        </a>
      {/each}
    </nav>
    <div class="right">
      <span class="badge {pill.tone} pill" role="status"><span class="led"></span>{pill.text}</span>
      <button
        class="icon"
        aria-label={theme.value === "dark" ? "Switch to light mode" : "Switch to dark mode"}
        title={theme.value === "dark" ? "Light mode" : "Dark mode"}
        onclick={() => setTheme(theme.value === "dark" ? "light" : "dark")}
      >
        <Icon name={theme.value === "dark" ? "sun" : "moon"} />
      </button>
    </div>
  </div>
  <div class="statusbar">
    <div class="inner">
      <span>{doing}</span>
      {#if snap}<span class="muted">Last seedbox scan {ago(snap.last_remote_scan_at, live.now)}</span>{/if}
    </div>
  </div>
</header>

{#if live.link === "lost" || live.link === "worker-stopped"}
  <div class="linkdown" role="alert">
    <div class="inner">
      <Icon name="alert" />
      {#if live.link === "worker-stopped"}
        <div>
          <strong>SeedSync's background worker stopped.</strong>
          Restart SeedSync (in Unraid: restart the container). If it keeps happening, copy the Logs page into a bug report.
        </div>
      {:else}
        <div>
          <strong>Lost contact with SeedSync{lostFor > 5 ? ` ${duration(lostFor)} ago` : ""}.</strong>
          This page keeps trying to reconnect by itself. If it doesn't come back, check that SeedSync (or its Docker container)
          is running.
        </div>
      {/if}
    </div>
  </div>
{/if}

{#if auth.temporary}
  <div class="temppw" role="status">
    <div class="inner">
      <Icon name="shield" />
      <div>
        You're logged in with the password SeedSync made up on first start.
        <a href="#/settings" onclick={() => setTimeout(() => document.getElementById("login")?.scrollIntoView(), 50)}>Pick your own</a>.
      </div>
    </div>
  </div>
{/if}

<main class="inner">
  {#if route.page !== "files" && problems}
    <button class="problembar" onclick={() => go("files")}>
      <Icon name="alert" />
      {problems === 1 ? "There is a problem that needs attention." : `There are ${problems} problems that need attention.`}
      <span>See how to fix</span>
    </button>
  {/if}
  {#if route.page === "files"}
    <Files />
  {:else if route.page === "autoqueue"}
    <AutoQueue />
  {:else if route.page === "logs"}
    <Logs />
  {:else if route.page === "settings"}
    <Settings />
  {:else}
    <About />
  {/if}
</main>

<ConfirmDialog />
<Toasts />

<style>
  .inner {
    max-width: 1560px;
    margin: 0 auto;
    padding: 0 24px;
  }
  header {
    position: sticky;
    top: 0;
    z-index: 10;
    background: color-mix(in srgb, var(--surface) 92%, transparent);
    backdrop-filter: blur(8px);
    border-bottom: 1px solid var(--border);
  }
  header > .inner {
    display: flex;
    align-items: center;
    gap: 28px;
    height: 58px;
  }
  .brand {
    display: flex;
    align-items: center;
    gap: 9px;
    font-weight: 650;
    font-size: 16.5px;
    color: var(--text);
    text-decoration: none;
    letter-spacing: -0.01em;
  }
  nav {
    display: flex;
    gap: 2px;
    overflow-x: auto;
  }
  nav a {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    padding: 6px 12px;
    border-radius: 8px;
    color: var(--muted);
    text-decoration: none;
    font-weight: 500;
    white-space: nowrap;
  }
  nav a:hover {
    color: var(--text);
    background: var(--surface-2);
  }
  nav a.on {
    color: var(--text);
    background: var(--surface-2);
  }
  .dot {
    min-width: 18px;
    height: 18px;
    padding: 0 5px;
    border-radius: 999px;
    background: var(--bad);
    color: #fff;
    font-size: 11px;
    font-weight: 700;
    display: inline-grid;
    place-items: center;
  }
  .right {
    margin-left: auto;
    display: flex;
    align-items: center;
    gap: 10px;
  }
  .pill {
    padding: 4px 10px;
  }
  .led {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    background: currentColor;
  }
  .pill.ok .led {
    box-shadow: 0 0 0 3px color-mix(in srgb, currentColor 25%, transparent);
  }
  .pill.accent .led,
  .pill.warn .led {
    animation: pulse 1.2s ease-in-out infinite;
  }
  @keyframes pulse {
    50% {
      opacity: 0.3;
    }
  }
  .statusbar {
    border-top: 1px solid var(--border);
    font-size: 12.5px;
  }
  .statusbar .inner {
    display: flex;
    justify-content: space-between;
    gap: 16px;
    height: 30px;
    align-items: center;
  }
  .linkdown {
    background: var(--bad-soft);
    color: var(--bad);
    border-bottom: 1px solid var(--bad);
  }
  .linkdown .inner {
    display: flex;
    gap: 10px;
    align-items: flex-start;
    padding-top: 10px;
    padding-bottom: 10px;
  }
  .temppw {
    background: var(--warn-soft);
    color: var(--warn);
    border-bottom: 1px solid var(--warn);
  }
  .temppw .inner {
    display: flex;
    gap: 10px;
    align-items: center;
    padding-top: 10px;
    padding-bottom: 10px;
  }
  .temppw a {
    color: inherit;
    font-weight: 600;
  }
  main.inner {
    padding-top: 20px;
    padding-bottom: 40px;
  }
  .problembar {
    width: 100%;
    height: auto;
    justify-content: flex-start;
    flex-wrap: wrap;
    white-space: normal;
    text-align: left;
    padding: 10px 14px;
    margin-bottom: 16px;
    border-color: var(--warn);
    background: var(--warn-soft);
    color: var(--warn);
  }
  .problembar span {
    margin-left: auto;
    text-decoration: underline;
  }
  @media (max-width: 900px) {
    header > .inner {
      flex-wrap: wrap;
      height: auto;
      padding-top: 8px;
      padding-bottom: 8px;
      gap: 8px 16px;
    }
    nav {
      order: 3;
      width: 100%;
    }
    .inner {
      padding: 0 14px;
    }
  }
</style>
