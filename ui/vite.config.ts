import { defineConfig } from "vite";
import { svelte } from "@sveltejs/vite-plugin-svelte";

// During `npm run dev`, API calls go to a SeedSync running on port 8800.
export default defineConfig({
  plugins: [svelte()],
  build: { target: "es2022", sourcemap: false, chunkSizeWarningLimit: 300 },
  server: {
    proxy: { "/api": { target: "http://127.0.0.1:8800", changeOrigin: false } },
  },
});
