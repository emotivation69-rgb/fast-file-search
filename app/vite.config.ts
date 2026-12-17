import { defineConfig } from "vite";

// Tauri serves the built files; the dev server is only used with `tauri dev`.
export default defineConfig({
  clearScreen: false,
  server: { port: 1420, strictPort: true },
  build: { target: "chrome120", outDir: "dist", emptyOutDir: true },
});
