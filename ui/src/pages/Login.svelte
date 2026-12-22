<script lang="ts">
  import { api } from "../lib/api";
  import Icon from "../lib/Icon.svelte";
  import { loggedIn } from "../lib/state.svelte";

  let password = $state("");
  let busy = $state(false);
  let error = $state<string | null>(null);

  async function submit(e: SubmitEvent) {
    e.preventDefault();
    busy = true;
    error = null;
    try {
      const r = await api.login(password);
      password = "";
      loggedIn(r.temporary);
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    }
    busy = false;
  }
</script>

<main class="login">
  <form class="card" onsubmit={submit}>
    <div class="brand">
      <img src="/favicon.svg" alt="" width="40" height="40" />
      <h1>SeedSync Revamped</h1>
    </div>
    <label for="password" class="label">Password</label>
    <!-- svelte-ignore a11y_autofocus -->
    <input
      id="password"
      type="password"
      autocomplete="current-password"
      autofocus
      required
      bind:value={password}
    />
    {#if error}
      <p class="error" role="alert"><Icon name="alert" size={14} />{error}</p>
    {/if}
    <button class="primary" disabled={busy || !password}>{busy ? "Checking…" : "Log in"}</button>
    <details class="muted">
      <summary>First time, or forgot the password?</summary>
      <ol>
        <li>On first start SeedSync made up a password and printed it once in its log (Docker/Unraid: the container's log).</li>
        <li>
          Lost it? Run <code>seedsync set-password</code> (Docker: <code>docker exec -it seedsync seedsync set-password</code>),
          then restart SeedSync.
        </li>
        <li>Or set the <code>SEEDSYNC_WEB_PASSWORD</code> variable (Unraid: edit the container) and restart.</li>
      </ol>
    </details>
  </form>
</main>

<style>
  .login {
    display: grid;
    place-items: center;
    min-height: 100vh;
    padding: 16px;
  }
  form {
    display: grid;
    gap: 10px;
    width: min(380px, 100%);
    padding: 28px;
  }
  .brand {
    display: flex;
    align-items: center;
    gap: 12px;
    margin-bottom: 10px;
  }
  h1 {
    font-size: 20px;
  }
  .label {
    font-weight: 500;
  }
  .error {
    display: flex;
    gap: 6px;
    align-items: center;
    color: var(--bad);
  }
  details {
    font-size: 13px;
    margin-top: 6px;
  }
  details ol {
    margin: 8px 0 0 18px;
    display: grid;
    gap: 6px;
  }
  code {
    overflow-wrap: anywhere;
  }
</style>
