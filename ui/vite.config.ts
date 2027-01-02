import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { Agent as HttpsAgent } from "node:https";
import path from "node:path";

/** The shared client core: compiled from source, so it needs no install and no lockfile entry. */
const REMOTE_CORE_SRC = path.resolve(__dirname, "../packages/remote-core/src");
const MAIL_HTML_SRC = path.resolve(__dirname, "../packages/mail-html/src");
const MAIL_EDITOR_SRC = path.resolve(__dirname, "../packages/mail-editor/src");

const DEV_HOST = "127.0.0.1";
const DEV_PORT = Number(process.env.FERRYX_DEV_PORT ?? 5173);

/**
 * Dev-only: the Vite SPA fallback answers every unknown path with 200 text/html, so the
 * account-origin probe would otherwise pick the dev origin and post login to Vite. Proxy only
 * the relay-owned account + attach routes to the real relay; the page origin stays the token
 * issuer, and every other /api path is untouched.
 */
const DEV_RELAY_TARGET = "https://relay.ferryx.dev";
/**
 * Relay-only outbound agent pinned to IPv4: from this dev host the relay's AAAA addresses fail
 * with EHOSTUNREACH while IPv4 answers. Scoped to the relay proxies (http + ws); no global DNS
 * or resolver change, no retries.
 */
const devRelayAgent = new HttpsAgent({ family: 4, keepAlive: true });

type ProxyErr = Error & { code?: string; address?: string; port?: number; errors?: ProxyErr[] };
type DevProxyRes = {
  statusCode?: number;
  headers?: Record<string, string | string[] | undefined>;
  on(event: string, cb: (...args: any[]) => void): void;
};

/** Log each failed connect attempt (family/address/code) next to Vite's own proxy error line. */
function logRelayProxyErrors(proxy: {
  on(event: "error", cb: (err: ProxyErr) => void): void;
  on(event: "proxyReq", cb: (proxyReq: { setHeader(name: string, value: string): void }, req: { method?: string; url?: string }) => void): void;
  on(event: "proxyRes", cb: (res: DevProxyRes, req: { method?: string; url?: string }) => void): void;
}) {
  proxy.on("error", (err) => {
    const attempts = (err.errors ?? [err]).map((e) => `${e.code ?? e.name} ${e.address ?? "?"}:${e.port ?? "?"}`);
    console.error(`[dev-relay-proxy] ${err.code ?? err.name} via ${DEV_RELAY_TARGET}: ${attempts.join(", ")}`);
  });
  // Ask the relay for an uncompressed machine list so the summary below can read a copy.
  proxy.on("proxyReq", (proxyReq, req) => {
    if (req.method === "GET" && (req.url ?? "").split("?")[0] === "/api/account/v1/machines") {
      proxyReq.setHeader("accept-encoding", "identity");
    }
  });
  // Dev-only diagnostics: method, path (query stripped), status. The machine list additionally
  // logs an 8-char machineId prefix + online flag from a copy of the body; the response itself
  // is untouched and no tokens, headers, or other bodies are logged.
  proxy.on("proxyRes", (res, req) => {
    const pathOnly = (req.url ?? "").split("?")[0];
    console.log(`[dev-relay-proxy] ${req.method ?? "?"} ${pathOnly} -> ${res.statusCode ?? "?"}`);
    if (req.method !== "GET" || pathOnly !== "/api/account/v1/machines") return;
    const chunks: Buffer[] = [];
    res.on("data", (chunk: Buffer) => chunks.push(chunk));
    res.on("end", () => {
      try {
        const decoded = Buffer.concat(chunks);
        const raw = JSON.parse(decoded.toString("utf8"));
        const list: unknown[] = Array.isArray(raw) ? raw : Array.isArray(raw?.machines) ? raw.machines : [];
        const summary = list.map((m) => {
          const row = m as { machineId?: unknown; online?: unknown };
          return `${String(row.machineId ?? "?").slice(0, 8)}:${row.online === false ? "offline" : "online"}`;
        });
        console.log(`[dev-relay-proxy] machines [${summary.join(", ")}]`);
      } catch (err) {
        const type = String(res.headers?.["content-type"] ?? "?");
        const enc = String(res.headers?.["content-encoding"] ?? "none");
        const bytes = chunks.reduce((n, c) => n + c.length, 0);
        console.log(`[dev-relay-proxy] machines <unparsed body: ${(err as Error).name} type=${type} enc=${enc} bytes=${bytes}>`);
      }
    });
  });
}

const devRelayProxy = {
  target: DEV_RELAY_TARGET,
  changeOrigin: true,
  secure: true,
  agent: devRelayAgent,
  configure: logRelayProxyErrors,
};

/** The version of the app a bundle ships in, read from that app's Tauri config. */
export function appVersion(tauriConfPath: string): string {
  return JSON.parse(readFileSync(tauriConfPath, "utf8")).version as string;
}

/**
 * Build identity stamped into the bundle: app version, source revision (dirty-marked), build clock.
 * A phone that shows an older stamp than the host serves is running a stale client.
 *
 * The version is the app's (ui/package.json is a private workspace at 0.1.0), and "dirty" means
 * the sources this bundle is built from differ from the commit. Only ui/ and the shared client
 * core count: an app build runs this from inside `tauri build`, after its own steps have rewritten tracked files elsewhere
 * (the patched mobile tauri.conf.json, `bun add` in mobile/, Cargo.lock), and none of those is
 * in the bundle - checking the whole tree marked every clean app build +dirty.
 */
export function buildStamp(version: string): string {
  let revision = "unknown";
  try {
    const sha = execFileSync("git", ["rev-parse", "--short", "HEAD"], { cwd: __dirname }).toString().trim();
    const dirty = execFileSync("git", ["status", "--porcelain", "--", ".", REMOTE_CORE_SRC], { cwd: __dirname }).toString().trim().length > 0;
    revision = `${sha}${dirty ? "+dirty" : ""}`;
  } catch {
    revision = "unknown";
  }
  const builtAt = new Date().toISOString().slice(0, 16).replace("T", " ");
  return `${version} ${revision} ${builtAt}`;
}

export default defineConfig({
  plugins: [react()],
  define: {
    // The desktop app serves this bundle as its remote client.
    __FERRYX_BUILD__: JSON.stringify(buildStamp(appVersion(path.resolve(__dirname, "../src-tauri/tauri.conf.json")))),
  },
  resolve: {
    alias: {
      "@": path.resolve(__dirname, "./src"),
      "@ferryx/remote-core": REMOTE_CORE_SRC,
      "@ferryx/mail-html": MAIL_HTML_SRC,
      "@ferryx/mail-editor": MAIL_EDITOR_SRC,
      // The packages have no node_modules of their own.
      dompurify: path.resolve(__dirname, "node_modules/dompurify"),
    },
    dedupe: ["@tiptap/core", "@tiptap/pm", "@tiptap/starter-kit", "@tiptap/extension-image", "@tiptap/extension-link"],
  },
  clearScreen: false,
  server: {
    host: DEV_HOST,
    port: DEV_PORT,
    strictPort: true,
    fs: { allow: [__dirname, REMOTE_CORE_SRC, MAIL_HTML_SRC, MAIL_EDITOR_SRC] },
    hmr: {
      protocol: "ws",
      host: DEV_HOST,
      clientPort: DEV_PORT,
    },
    proxy: {
      "/api/account/v1": devRelayProxy,
      "/api/v1/attach/session": devRelayProxy,
      "/tunnel/opaque": { ...devRelayProxy, ws: true },
    },
    watch: {
      usePolling: true,
      interval: 100,
      ignored: ["**/src-tauri/**", "**/target/**", "**/.git/**"],
    },
  },
});
