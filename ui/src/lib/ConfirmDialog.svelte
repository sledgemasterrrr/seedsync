<script lang="ts">
  import { answer, dialog } from "./confirm.svelte";

  let el: HTMLDialogElement | undefined = $state();

  $effect(() => {
    if (!el) return;
    if (dialog.current && !el.open) el.showModal();
    if (!dialog.current && el.open) el.close();
  });
</script>

<dialog bind:this={el} onclose={() => answer(false)} aria-labelledby="confirm-title">
  {#if dialog.current}
    <h2 id="confirm-title">{dialog.current.title}</h2>
    <p>{dialog.current.body}</p>
    <div class="buttons">
      <button onclick={() => answer(false)}>Cancel</button>
      <button class={dialog.current.danger ? "primary danger-fill" : "primary"} onclick={() => answer(true)}>
        {dialog.current.confirm}
      </button>
    </div>
  {/if}
</dialog>

<style>
  dialog {
    border: 1px solid var(--border);
    border-radius: 14px;
    background: var(--surface);
    color: var(--text);
    padding: 22px;
    width: min(440px, calc(100vw - 32px));
    box-shadow: 0 20px 50px rgb(0 0 0 / 25%);
  }
  dialog::backdrop {
    background: rgb(10 14 20 / 45%);
  }
  h2 {
    font-size: 17px;
    margin-bottom: 8px;
  }
  p {
    color: var(--muted);
    overflow-wrap: anywhere;
  }
  .buttons {
    display: flex;
    justify-content: flex-end;
    gap: 8px;
    margin-top: 20px;
  }
  .danger-fill {
    background: var(--bad);
    border-color: var(--bad);
    color: #fff;
  }
</style>
