import { defineConfig } from "vitest/config"
import react from "@vitejs/plugin-react"

// The server serves the build under /_hall/.
export default defineConfig({
  base: "/_hall/",
  plugins: [react()],
  server: {
    // `pnpm dev` talks to a local onehall-server; pass its address in HALL_DEV_TARGET.
    proxy: { "/_hall": { target: process.env.HALL_DEV_TARGET ?? "http://127.0.0.1:47301" } },
  },
  test: { environment: "jsdom", globals: true, setupFiles: ["./src/setup.ts"] },
})
