import { defineConfig, type Rollup } from "vite";
import react from "@vitejs/plugin-react";
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { Agent as HttpsAgent } from "node:https";
import path from "node:path";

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
 * the UI sources this bundle is built from differ from the commit. Only ui/ counts: an app build
 * runs this from inside `tauri build`, after its own steps have rewritten tracked files elsewhere
 * (the patched mobile tauri.conf.json, `bun add` in mobile/, Cargo.lock), and none of those is
 * in the bundle - checking the whole tree marked every clean app build +dirty.
 */
export function buildStamp(version: string): string {
  let revision = "unknown";
  try {
    const sha = execFileSync("git", ["rev-parse", "--short", "HEAD"], { cwd: __dirname }).toString().trim();
    const dirty = execFileSync("git", ["status", "--porcelain", "--", "."], { cwd: __dirname }).toString().trim().length > 0;
    revision = `${sha}${dirty ? "+dirty" : ""}`;
  } catch {
    revision = "unknown";
  }
  const builtAt = new Date().toISOString().slice(0, 16).replace("T", " ");
  return `${version} ${revision} ${builtAt}`;
}

/**
 * Heavy optional vendor graphs that the first desktop paint must not load. Each gets a named
 * chunk so it loads with the feature that needs it, and so `scripts/perf/ui-bundle-budget.mjs`
 * can see by file name when one leaks into the initial static graph. Mermaid's own lazy
 * diagram splits under `dist/chunks/` keep Rollup's default chunking; folding them into one
 * chunk would load every diagram type the first time any diagram renders.
 */
function vendorChunk(modulePath: string): string | undefined {
  const at = modulePath.lastIndexOf("/node_modules/");
  if (at < 0) return undefined;
  const rest = modulePath.slice(at + "/node_modules/".length).split("/");
  const pkg = rest[0].startsWith("@") ? `${rest[0]}/${rest[1]}` : rest[0];
  if (pkg.startsWith("@tiptap/") || pkg.startsWith("prosemirror-")) return "vendor-tiptap";
  if (pkg === "react-big-calendar") return "vendor-big-calendar";
  if (pkg === "recharts") return "vendor-recharts";
  if (pkg === "mermaid") return modulePath.includes("/mermaid/dist/chunks/") ? undefined : "vendor-mermaid";
  if (pkg === "katex") return "vendor-katex";
  if (pkg === "highlight.js") return "vendor-highlight";
  if (pkg === "react-markdown" || pkg === "unified" || pkg.startsWith("remark-") || pkg.startsWith("rehype-")) {
    return "vendor-markdown";
  }
  return undefined;
}

/** Every module reachable from `start` by following `next`, `start` included. */
function closure(start: readonly string[], next: (id: string) => readonly string[]): Set<string> {
  const seen = new Set<string>();
  const pending = [...start];
  for (let id = pending.pop(); id !== undefined; id = pending.pop()) {
    if (seen.has(id)) continue;
    seen.add(id);
    pending.push(...next(id));
  }
  return seen;
}

/** Plugin modules (CommonJS proxies and the like) carry a \0 prefix and a ?query on the real path. */
function modulePathOf(id: string): string {
  return id.replace(/^\0/, "").split("?")[0].split("\\").join("/");
}

/** The vendor chunk of every module that gets one, computed once per module graph. */
const vendorChunkByModuleByGraph = new WeakMap<Rollup.ManualChunkMeta["getModuleInfo"], Map<string, string>>();

/**
 * A vendor chunk also takes the unnamed modules that sit between two of its own modules, such as
 * the CommonJS proxies inside highlight.js: left in a chunk of their own they would import from
 * and be imported by the vendor chunk, a circular chunk whose evaluation order Rollup cannot
 * guarantee.
 */
function vendorChunkByModule(meta: Rollup.ManualChunkMeta): Map<string, string> {
  const cached = vendorChunkByModuleByGraph.get(meta.getModuleInfo);
  if (cached) return cached;
  const membersByChunk = new Map<string, string[]>();
  for (const id of Array.from(meta.getModuleIds())) {
    const chunk = vendorChunk(modulePathOf(id));
    if (chunk) membersByChunk.set(chunk, [...(membersByChunk.get(chunk) ?? []), id]);
  }
  const assigned = new Map<string, string>();
  for (const [chunk, members] of Array.from(membersByChunk)) for (const id of members) assigned.set(id, chunk);
  for (const [chunk, members] of Array.from(membersByChunk)) {
    const above = closure(members, (id) => meta.getModuleInfo(id)?.importers ?? []);
    for (const id of Array.from(closure(members, (id) => meta.getModuleInfo(id)?.importedIds ?? []))) {
      if (above.has(id) && !assigned.has(id)) assigned.set(id, chunk);
    }
  }
  vendorChunkByModuleByGraph.set(meta.getModuleInfo, assigned);
  return assigned;
}

/**
 * A function, not an object: the mobile config merges this base and builds a graph without the
 * desktop-only modules, and a function only names the modules that graph actually contains.
 */
function manualChunks(id: string, meta: Rollup.ManualChunkMeta): string | undefined {
  return vendorChunkByModule(meta).get(id);
}

/**
 * Mail and remote chat are app code the desktop shell also imports statically in part (unread
 * counts, transports, chat helpers), so they are not regrouped through manualChunks: a feature
 * chunk merges modules that different lazy entries load, and Rollup then groups the rest of their
 * lazy graph next to the modules that import the feature, which builds circular chunks. Their
 * lazy entry points (the mail app, its settings and popout, the chat workspace, structured chat
 * and chat math) already get async chunks of their own; this only names those chunks.
 */
const FEATURE_CHUNK_DIRS: ReadonlyArray<readonly [dir: string, prefix: string]> = [
  ["/src/mail/", "feature-mail"],
  ["/src/remote/chat/", "feature-remote-chat"],
];

function chunkFileNames(chunk: Rollup.PreRenderedChunk): string {
  const facade = chunk.facadeModuleId ? modulePathOf(chunk.facadeModuleId) : "";
  const feature = FEATURE_CHUNK_DIRS.find(([dir]) => facade.includes(dir) && !facade.includes("/node_modules/"));
  return feature ? `assets/${feature[1]}-[name]-[hash].js` : "assets/[name]-[hash].js";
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
    },
  },
  clearScreen: false,
  build: {
    rollupOptions: {
      output: {
        manualChunks,
        // Only the modules named above go into a vendor chunk; their dependencies keep default
        // chunking, so a shared module such as react is never pulled into an optional chunk.
        onlyExplicitManualChunks: true,
        chunkFileNames,
      },
    },
  },
  server: {
    host: DEV_HOST,
    port: DEV_PORT,
    strictPort: true,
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
