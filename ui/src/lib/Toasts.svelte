<script lang="ts">
  import Icon from "./Icon.svelte";
  import { dismiss, toasts } from "./state.svelte";
</script>

<div class="toasts" role="status" aria-live="polite">
  {#each toasts.list as t (t.id)}
    <div class="toast {t.kind}">
      <Icon name={t.kind === "ok" ? "check" : "alert"} />
      <span>{t.text}</span>
      <button class="icon small" aria-label="Dismiss" onclick={() => dismiss(t.id)}><Icon name="x" size={14} /></button>
    </div>
  {/each}
</div>

<style>
  .toasts {
    position: fixed;
    right: 16px;
    bottom: 16px;
    display: flex;
    flex-direction: column;
    gap: 8px;
    z-index: 50;
    max-width: min(420px, calc(100vw - 32px));
  }
  /* Leave the Settings page's Save bar reachable. */
  :global(body:has(.savebar.show)) .toasts {
    bottom: 88px;
  }
  .toast {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 10px 8px 10px 14px;
    border-radius: 10px;
    background: var(--surface);
    border: 1px solid var(--border);
    box-shadow: 0 8px 24px rgb(0 0 0 / 15%);
    animation: in 0.15s ease-out;
  }
  .toast span {
    flex: 1;
  }
  .toast.ok :global(svg:first-child) {
    color: var(--ok);
  }
  .toast.error {
    border-color: var(--bad);
  }
  .toast.error :global(svg:first-child) {
    color: var(--bad);
  }
  .toast button {
    border: none;
    background: none;
  }
  @keyframes in {
    from {
      transform: translateY(8px);
      opacity: 0;
    }
  }
</style>
