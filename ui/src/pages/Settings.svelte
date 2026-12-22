<script lang="ts">
  import { tick, untrack } from "svelte";
  import { api, ApiError } from "../lib/api";
  import Icon from "../lib/Icon.svelte";
  import { GROUPS, type Field } from "../lib/settingsMeta";
  import { auth, logOut, settingsDraft, toast } from "../lib/state.svelte";

  let pwCurrent = $state("");
  let pwNew = $state("");
  let pwAgain = $state("");
  let pwBusy = $state(false);
  let pwError = $state<string | null>(null);

  async function changePassword(e: SubmitEvent) {
    e.preventDefault();
    pwError = null;
    if (pwNew !== pwAgain) {
      pwError = "The two new passwords don't match.";
      return;
    }
    pwBusy = true;
    try {
      await api.changePassword(pwCurrent, pwNew);
      pwCurrent = pwNew = pwAgain = "";
      auth.temporary = false;
      toast("ok", "Password changed. Other browsers have to log in again.");
    } catch (err) {
      pwError = err instanceof Error ? err.message : String(err);
    }
    pwBusy = false;
  }

  const id = (f: { section: string; key: string }) => `${f.section}.${f.key}`;

  let saved = $state<Record<string, string>>({});
  let hasSecret = $state<Record<string, boolean>>({});
  let missing = $state<string[]>([]);
  let errors = $state<Record<string, string>>({});
  let loadError = $state<string | null>(null);
  let saving = $state(false);
  let testing = $state(false);
  let test = $state<{ ok: boolean; message: string; host_key?: string } | null>(null);
  let loginForm: HTMLFormElement | undefined = $state();

  const CONNECTION = GROUPS[0]!;

  /** What the form shows: the saved settings with the unsaved edits on top.
   *  Always text, also for numbers: that is what the server stores. */
  const values = $derived<Record<string, string>>({ ...saved, ...settingsDraft.values });

  function edit(f: Field, value: string) {
    const k = id(f);
    // While a save is running, `saved` is about to change: going back to the
    // old value is an edit too. load() drops it if it turns out not to be.
    if (value === saved[k] && !saving) delete settingsDraft.values[k];
    else settingsDraft.values[k] = value;
    delete errors[k];
    // An earlier test says nothing about the new values.
    if (CONNECTION.fields.includes(f)) test = null;
  }

  async function load() {
    try {
      const r = await api.settings();
      const v: Record<string, string> = {};
      const s: Record<string, boolean> = {};
      for (const [section, list] of Object.entries(r.sections))
        for (const item of list) {
          v[`${section}.${item.key}`] = item.value;
          if (item.secret) s[`${section}.${item.key}`] = item.has_value;
        }
      saved = v;
      for (const [k, d] of Object.entries(settingsDraft.values)) if (d === v[k]) delete settingsDraft.values[k];
      hasSecret = s;
      missing = r.missing;
      loadError = null;
    } catch (e) {
      loadError = e instanceof Error ? e.message : String(e);
    }
  }
  $effect(() => void untrack(load));

  // The "pick your own password" link: wait for the settings above the login
  // form, or it would move away again when they appear.
  $effect(() => {
    if (!settingsDraft.showLogin || !Object.keys(saved).length) return;
    void tick().then(() => {
      loginForm?.scrollIntoView();
      settingsDraft.showLogin = false;
    });
  });

  // Only fields on the page count: an edit in a box that is now hidden (a
  // password, after switching to an SSH key) is neither sent nor checked.
  const changed = $derived(GROUPS.flatMap((g) => g.fields).filter((f) => visible(f) && id(f) in settingsDraft.values));

  function patch(fields: Field[]): Record<string, Record<string, string>> {
    const p: Record<string, Record<string, string>> = {};
    for (const f of fields) (p[f.section] ??= {})[f.key] = values[id(f)] ?? "";
    return p;
  }

  async function showErrors(e: unknown) {
    if (e instanceof ApiError && e.status === 422 && e.body && typeof e.body === "object" && "fields" in e.body) {
      const next: Record<string, string> = {};
      for (const f of e.body.fields as { section: string; key: string; error: string }[]) next[id(f)] = f.error;
      errors = next;
      toast("error", "Some values need fixing. They are marked in red.");
      await tick();
      document.querySelector<HTMLElement>(".field.invalid :is(input, select)")?.focus();
    } else {
      toast("error", e instanceof Error ? e.message : String(e));
    }
  }

  async function save(e: SubmitEvent) {
    e.preventDefault();
    if (saving || !changed.length) return;
    saving = true;
    errors = {};
    const sent = changed.map((f) => [id(f), values[id(f)]] as const);
    try {
      const r = await api.saveSettings(patch(changed));
      // Keep anything typed while the save was running.
      for (const [k, v] of sent) if (settingsDraft.values[k] === v) delete settingsDraft.values[k];
      toast("ok", r.restart_needed ? "Settings saved. Restart SeedSync to use the new port." : "Settings saved");
      await load();
    } catch (err) {
      for (const [k, d] of Object.entries(settingsDraft.values)) if (d === saved[k]) delete settingsDraft.values[k];
      await showErrors(err);
    }
    saving = false;
  }

  async function runTest() {
    testing = true;
    test = null;
    errors = {};
    try {
      test = await api.testConnection(patch(changed.filter((f) => CONNECTION.fields.includes(f))));
    } catch (err) {
      await showErrors(err);
    }
    testing = false;
  }

  function discard() {
    settingsDraft.values = {};
    errors = {};
    test = null;
  }

  function visible(f: Field) {
    return !f.when || (values[`${f.section}.${f.when.key}`] === "true") === f.when.is;
  }
</script>

{#if loadError}
  <div class="card notice bad">
    <p>Couldn't load the settings: {loadError}</p>
    <button onclick={load}>Try again</button>
  </div>
{:else if Object.keys(saved).length}
  <form onsubmit={save}>
    {#if missing.length}
      <div class="card notice warn">
        <Icon name="alert" />
        <p>Fill in the highlighted fields so SeedSync can connect to your seedbox.</p>
      </div>
    {/if}

    {#each GROUPS as g (g.title)}
      <section class="card group">
        <div class="intro">
          <h2>{g.title}</h2>
          {#if g.intro}<p class="muted">{g.intro}</p>{/if}
        </div>
        <div class="fields">
          {#each g.fields.filter(visible) as f (id(f))}
            {@const k = id(f)}
            <div class="field" class:missing={missing.includes(k) && !values[k]} class:invalid={errors[k]}>
              {#if f.kind === "bool"}
                <label class="switch big">
                  <input
                    type="checkbox"
                    checked={values[k] === "true"}
                    onchange={(e) => edit(f, e.currentTarget.checked ? "true" : "false")}
                  />
                  <span class="track"></span>
                  <span class="label">{f.label}</span>
                </label>
              {:else if f.kind === "select"}
                <label for={k} class="label">{f.label}</label>
                <select id={k} value={values[k]} onchange={(e) => edit(f, e.currentTarget.value)}>
                  {#each f.options ?? [] as o (o.value)}
                    <option value={o.value}>{o.label}</option>
                  {/each}
                </select>
              {:else}
                <label for={k} class="label">{f.label}</label>
                <input
                  id={k}
                  type={f.kind === "secret" ? "password" : "text"}
                  inputmode={f.kind === "number" ? "numeric" : undefined}
                  autocomplete={f.kind === "secret" ? "new-password" : "off"}
                  spellcheck="false"
                  placeholder={f.kind === "secret" && hasSecret[k] ? "Saved. Type a new one to change it" : f.placeholder}
                  value={values[k]}
                  oninput={(e) => edit(f, e.currentTarget.value)}
                  aria-invalid={errors[k] ? "true" : undefined}
                  aria-describedby={errors[k] || f.help ? `${k}-note` : undefined}
                />
              {/if}
              {#if errors[k]}
                <p class="error" id="{k}-note">{errors[k]}</p>
              {:else if f.help}
                <p class="help" id="{k}-note">{f.help}</p>
              {/if}
            </div>
          {/each}
        </div>
        {#if g === CONNECTION}
          <div class="test">
            <button type="button" onclick={runTest} disabled={testing}>
              <Icon name="refresh" size={14} />{testing ? "Testing…" : "Test connection"}
            </button>
            {#if test}
              <p class={test.ok ? "ok" : "bad"}>
                <Icon name={test.ok ? "check" : "alert"} size={14} />
                {test.message}
              </p>
              {#if test.ok && test.host_key}
                <p class="muted key">Seedbox key: <code>{test.host_key}</code></p>
              {/if}
            {/if}
          </div>
        {/if}
      </section>
    {/each}

    <div class="savebar" class:show={changed.length > 0}>
      <span>{changed.length} unsaved {changed.length === 1 ? "change" : "changes"}</span>
      <button type="button" onclick={discard}>Discard</button>
      <button class="primary" disabled={saving}>{saving ? "Saving…" : "Save"}</button>
    </div>
  </form>
{:else}
  <p class="muted">Loading settings…</p>
{/if}

<form class="pwform" onsubmit={changePassword} id="login" bind:this={loginForm}>
  <section class="card group">
    <div class="intro">
      <h2>Login</h2>
      <p class="muted">The password for this page. Changing it logs out every other browser.</p>
    </div>
    <div class="fields">
      {#if auth.temporary}
        <p class="notice warn"><Icon name="alert" />You're still using the password SeedSync made up. Pick your own.</p>
      {/if}
      {#if auth.passwordFromEnv}
        <p class="notice warn">
          <Icon name="alert" />
          <span>
            This password is set by the <code>SEEDSYNC_WEB_PASSWORD</code> variable (Unraid: "Web UI password" in the
            container's settings). Change it there: a password picked here only lasts until SeedSync restarts.
          </span>
        </p>
      {/if}
      <!-- A hidden user name helps password managers file the password. -->
      <input type="text" name="username" value="seedsync" autocomplete="username" hidden readonly />
      <div class="field">
        <label for="pw-current" class="label">Current password</label>
        <input id="pw-current" type="password" autocomplete="current-password" required bind:value={pwCurrent} />
      </div>
      <div class="field">
        <label for="pw-new" class="label">New password</label>
        <input id="pw-new" type="password" autocomplete="new-password" minlength="8" required bind:value={pwNew} />
        <p class="help">At least 8 characters.</p>
      </div>
      <div class="field">
        <label for="pw-again" class="label">New password again</label>
        <input id="pw-again" type="password" autocomplete="new-password" minlength="8" required bind:value={pwAgain} />
      </div>
      {#if pwError}<p class="error" role="alert">{pwError}</p>{/if}
      <div class="row">
        <button class="primary" disabled={pwBusy}>{pwBusy ? "Saving…" : "Change password"}</button>
        <button type="button" onclick={() => void logOut()}>Log out</button>
      </div>
    </div>
  </section>
</form>

<style>
  form {
    display: grid;
    gap: 16px;
    max-width: 980px;
    padding-bottom: 80px;
  }
  form:not(.pwform) {
    padding-bottom: 16px;
  }
  .pwform {
    /* Clear of the sticky header when scrolled to. */
    scroll-margin-top: 165px;
    margin-top: 16px;
    padding-bottom: 80px;
  }
  .row {
    display: flex;
    gap: 10px;
    flex-wrap: wrap;
  }
  .notice {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 12px 16px;
  }
  .notice :global(svg) {
    flex: none;
  }
  .notice.warn {
    border-color: var(--warn);
    background: var(--warn-soft);
    color: var(--warn);
  }
  .notice.bad {
    border-color: var(--bad);
  }
  .group {
    display: grid;
    grid-template-columns: 260px minmax(0, 1fr);
    gap: 24px;
    padding: 20px;
  }
  .intro p {
    font-size: 13px;
    margin-top: 4px;
  }
  .fields {
    display: grid;
    gap: 16px;
  }
  .label {
    display: block;
    font-weight: 500;
    margin-bottom: 5px;
    color: var(--text);
    font-size: 13.5px;
  }
  .switch.big .label {
    margin: 0;
    white-space: normal;
  }
  .help,
  .error {
    font-size: 12.5px;
    color: var(--muted);
    margin-top: 4px;
  }
  .error {
    color: var(--bad);
  }
  .field.missing input,
  .field.invalid input,
  .field.invalid select {
    border-color: var(--bad);
  }
  .field.missing .label::after {
    content: " (needed)";
    color: var(--bad);
    font-weight: 400;
  }
  .test {
    grid-column: 2;
    display: grid;
    gap: 8px;
    justify-items: start;
  }
  .test p {
    display: flex;
    gap: 6px;
    align-items: center;
    overflow-wrap: anywhere;
  }
  .test .ok {
    color: var(--ok);
  }
  .test .bad {
    color: var(--bad);
  }
  .key {
    font-size: 12.5px;
  }
  .savebar {
    position: fixed;
    left: 50%;
    bottom: 20px;
    width: max-content;
    max-width: calc(100vw - 24px);
    transform: translate(-50%, 140%);
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 10px 10px 10px 18px;
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: 12px;
    box-shadow: 0 10px 30px rgb(0 0 0 / 18%);
    transition:
      transform 0.2s ease,
      visibility 0.2s;
    visibility: hidden;
    z-index: 20;
  }
  .savebar.show {
    transform: translate(-50%, 0);
    visibility: visible;
  }
  .savebar span {
    white-space: nowrap;
    margin-right: 8px;
    font-weight: 500;
  }
  @media (max-width: 760px) {
    .group {
      grid-template-columns: 1fr;
      gap: 12px;
    }
    .test {
      grid-column: 1;
    }
  }
</style>
