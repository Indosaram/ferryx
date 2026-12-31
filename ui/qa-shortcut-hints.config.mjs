import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import path from "node:path";

export default defineConfig({
  plugins: [react()],
  resolve: {
    alias: {
      "@": path.resolve(import.meta.dirname, "src"),
      "@ferryx/remote-core": path.resolve(import.meta.dirname, "../packages/remote-core/src"),
    },
  },
  server: { host: "127.0.0.1", port: 5187, strictPort: true, hmr: false },
});
