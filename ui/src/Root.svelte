<script lang="ts">
  import App from "./App.svelte";
  import { auth } from "./lib/state.svelte";
  import Login from "./pages/Login.svelte";
</script>

{#if !auth.checked}
  <p class="waiting muted">Connecting to SeedSync…</p>
{:else if auth.loggedIn}
  <App />
{:else}
  <Login />
{/if}

<style>
  .waiting {
    text-align: center;
    margin-top: 20vh;
  }
</style>
