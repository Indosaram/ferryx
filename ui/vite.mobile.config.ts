import path from "node:path";
import { mergeConfig } from "vite";
import base, { appVersion, buildStamp } from "./vite.config";

// Bundle the existing remote UI locally, not a mutable remote webpage.
// The explicit build flag keeps Tauri's native shell from selecting Desktop App.
export default mergeConfig(base, {
  define: {
    "import.meta.env.VITE_FERRYX_MOBILE": JSON.stringify("1"),
    // The phone app's own version (mobile/src-tauri), not the desktop's.
    __FERRYX_BUILD__: JSON.stringify(buildStamp(appVersion(path.resolve(__dirname, "../mobile/src-tauri/tauri.conf.json")))),
  },
  build: { outDir: "dist-mobile" },
  server: {
    host: "0.0.0.0",
    hmr: { host: process.env.TAURI_DEV_HOST ?? "localhost", clientPort: 5173 },
  },
});
