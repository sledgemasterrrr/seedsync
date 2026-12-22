<script lang="ts">
  import { tick } from "svelte";
  import { clock } from "../lib/format";
  import { live, toast } from "../lib/state.svelte";

  const LEVELS = ["ERROR", "WARN", "INFO", "DEBUG"] as const;
  let level = $state<(typeof LEVELS)[number]>("INFO");
  let search = $state("");
  let follow = $state(true);
  let box: HTMLDivElement | undefined = $state();
  let width = $state(0);
  let height = $state(0);

  const shown = $derived.by(() => {
    const max = LEVELS.indexOf(level);
    const q = search.trim().toLowerCase();
    return live.logs
      .filter((l) => {
        const i = LEVELS.indexOf(l.level.toUpperCase() as (typeof LEVELS)[number]);
        return (i === -1 || i <= max) && (!q || l.message.toLowerCase().includes(q));
      })
      .slice(-1500);
  });

  $effect(() => {
    // The newest line, not the count: that stops changing at the maximum.
    void shown[shown.length - 1]?.id;
    // Turning a phone or resizing the window wraps the lines differently.
    void [width, height];
    if (follow && box) void tick().then(() => box && (box.scrollTop = box.scrollHeight));
  });

  function onScroll() {
    // Moved by a new size, not by the user: the effect above scrolls it back.
    if (!box || box.clientWidth !== width || box.clientHeight !== height) return;
    follow = box.scrollHeight - box.scrollTop - box.clientHeight < 40;
  }

  async function copyText(text: string) {
    // Browsers only offer navigator.clipboard over HTTPS or on localhost,
    // and SeedSync is usually opened as http://<address>:8800.
    if (navigator.clipboard) return navigator.clipboard.writeText(text);
    const area = document.createElement("textarea");
    area.value = text;
    area.style.position = "fixed";
    area.style.opacity = "0";
    document.body.append(area);
    area.select();
    const done = document.execCommand("copy");
    area.remove();
    if (!done) throw new Error("copy refused");
  }

  async function copy() {
    const text = shown.map((l) => `${new Date(l.at_ms).toISOString()} ${l.level} ${l.message}`).join("\n");
    try {
      await copyText(text);
      toast("ok", `Copied ${shown.length} ${shown.length === 1 ? "line" : "lines"}`);
    } catch {
      toast("error", "Your browser didn't allow copying. Select the lines and copy them by hand.");
    }
  }
</script>

<section class="card">
  <div class="toolbar">
    <input type="search" placeholder="Search the log" bind:value={search} aria-label="Search the log" />
    <select bind:value={level} aria-label="Lowest level to show">
      <option value="ERROR">Errors only</option>
      <option value="WARN">Warnings and errors</option>
      <option value="INFO">Normal</option>
      <option value="DEBUG">Everything</option>
    </select>
    <label class="switch">
      <input type="checkbox" bind:checked={follow} />
      <span class="track"></span>Follow new lines
    </label>
    <button class="small" onclick={copy}>Copy</button>
  </div>
  <div class="log" bind:this={box} bind:clientWidth={width} bind:clientHeight={height} onscroll={onScroll} role="log" aria-live="off">
    {#each shown as l (l.id)}
      <div class="line {l.level.toLowerCase()}">
        <span class="t">{clock(l.at_ms)}</span>
        <span class="lv">{l.level.toUpperCase()}</span>
        <span class="msg">{l.message}</span>
      </div>
    {:else}
      <p class="muted empty">No log lines{search ? " match" : " yet"}.</p>
    {/each}
  </div>
</section>

<style>
  section {
    display: flex;
    flex-direction: column;
    height: calc(100vh - 190px);
    min-height: 360px;
  }
  .toolbar {
    display: flex;
    flex-wrap: wrap;
    gap: 10px;
    align-items: center;
    padding: 12px 16px;
    border-bottom: 1px solid var(--border);
  }
  .toolbar input {
    max-width: 320px;
  }
  .toolbar select {
    width: 200px;
  }
  .log {
    flex: 1;
    overflow: auto;
    font-family: var(--mono);
    font-size: 12.5px;
    padding: 8px 0;
  }
  .line {
    display: grid;
    grid-template-columns: 72px 52px minmax(0, 1fr);
    gap: 10px;
    padding: 1px 16px;
  }
  .line:hover {
    background: var(--surface-2);
  }
  .t {
    color: var(--muted);
  }
  .lv {
    font-weight: 600;
    color: var(--muted);
  }
  .warn .lv {
    color: var(--warn);
  }
  .error .lv,
  .error .msg {
    color: var(--bad);
  }
  .msg {
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }
  .empty {
    padding: 24px 16px;
    font-family: inherit;
  }
</style>
