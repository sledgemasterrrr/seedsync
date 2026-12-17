# Web UI

The SeedSync web UI: a Svelte 5 + TypeScript single-page app, built with
Vite and embedded into the `seedsync` binary. See `docs/developing.md` for
how to build and run it.

- `src/lib/state.svelte.ts`: live state from `/api/stream` (Server-Sent
  Events), a health check, toasts, page routing and the theme.
- `src/lib/api.ts`: every API call. Writes always send JSON, which the
  server requires.
- `src/pages/`: Files, Auto-queue, Logs, Settings, About.
- `public/theme.js`: sets light or dark before the first paint (a file, not
  an inline script, so the strict Content-Security-Policy holds).
