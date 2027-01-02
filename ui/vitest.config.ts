import react from "@vitejs/plugin-react";
import { closeSync, openSync, readdirSync, readSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { defineConfig } from "vitest/config";

function resolveMaxWorkers(): number {
  const raw = process.env.VITEST_MAX_WORKERS;
  if (raw) {
    const parsed = Number.parseInt(raw, 10);
    if (Number.isFinite(parsed) && parsed >= 1) return parsed;
  }
  const cpus = typeof os.availableParallelism === "function" ? os.availableParallelism() : os.cpus().length;
  // Cap at ~1 worker per 1.5 GiB RAM (and 12 max) so workers saturate cores without OOM.
  const byMem = Math.floor(os.totalmem() / (1.5 * 1024 ** 3));
  return Math.max(1, Math.min(cpus, byMem || 1, 12));
}

// Discover `.test.ts` files marked with `@vitest-environment node` once at config load so they
// run in the lightweight `node` project (zero jsdom / React Testing Library startup overhead).
function findNodeEnvTests(rootDir: string): string[] {
  const srcRoot = path.join(rootDir, "src");
  const out: string[] = [];
  const buf = Buffer.alloc(256);
  const walk = (dir: string) => {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      const full = path.join(dir, entry.name);
      if (entry.isDirectory()) {
        if (entry.name === "mail" || entry.name === "input-latency-soak" || entry.name === "node_modules") continue;
        walk(full);
      } else if (entry.name.endsWith(".test.ts")) {
        const fd = openSync(full, "r");
        try {
          const n = readSync(fd, buf, 0, buf.length, 0);
          if (buf.subarray(0, n).toString("utf8").includes("@vitest-environment node")) {
            out.push(path.relative(rootDir, full).replaceAll("\\", "/"));
          }
        } finally {
          closeSync(fd);
        }
      }
    }
  };
  walk(srcRoot);
  return out.sort();
}

const REMOTE_CORE = path.resolve(__dirname, "../packages/remote-core");
const MAIL_HTML = path.resolve(__dirname, "../packages/mail-html");
const nodeEnvTests = findNodeEnvTests(__dirname);
const alias = {
  "@": path.resolve(__dirname, "./src"),
  "@ferryx/remote-core": path.resolve(REMOTE_CORE, "src"),
  "@ferryx/mail-html": path.resolve(MAIL_HTML, "src"),
  "@ferryx/mail-editor": path.resolve(__dirname, "../packages/mail-editor/src"),
  // The packages have no node_modules of their own.
  dompurify: path.resolve(__dirname, "node_modules/dompurify"),
};

export default defineConfig({
  plugins: [react(), {
    name: "workspace-store-test-hmr",
    enforce: "pre",
    transform(source, id) {
      if (id.split("?")[0].replaceAll("\\", "/").endsWith("/src/state/workspaceStore.ts")) {
        return source.replaceAll("import.meta.hot", "globalThis.__workspaceStoreTestHot");
      }
    },
  }],
  resolve: { alias, dedupe: ["@tiptap/core", "@tiptap/pm", "@tiptap/starter-kit", "@tiptap/extension-image", "@tiptap/extension-link"] },
  test: {
    environment: "jsdom",
    setupFiles: ["./src/test/setup.ts"],
    // Five-project split:
    // - `node`: pure-Node `.test.ts` files (no jsdom / RTL overhead)
    // - `app`: DOM `.test.tsx` and DOM-dependent `.test.ts` files
    // - `remote-core`: the shared client core in ../packages, without a DOM or any setup file.
    //   Its tests use only the global describe/it/expect, so another runner can run them as they are.
    // - `mail-html`: the offline page that prepares mail for the phone app, over hostile messages
    // - `mail`: ported mail client suite with English i18n and its own jsdom stubs
    projects: [
      ...(nodeEnvTests.length > 0
        ? [{
            extends: true,
            test: {
              name: "node",
              environment: "node" as const,
              include: nodeEnvTests,
              setupFiles: ["./src/test/setup.node.ts"],
            },
          }]
        : []),
      {
        extends: true,
        test: {
          name: "app",
          exclude: [
            "src/mail/**",
            "**/node_modules/**",
            "**/dist/**",
            "src/remote/input-latency-soak/**",
            ...nodeEnvTests,
          ],
        },
      },
      {
        root: REMOTE_CORE,
        test: {
          name: "remote-core",
          environment: "node",
          globals: true,
          include: ["test/**/*.test.ts"],
        },
      },
      {
        root: MAIL_HTML,
        resolve: { alias },
        // A DOM test is served like a page, and its files are outside of ui.
        server: { fs: { strict: false } },
        test: { name: "mail-html", environment: "jsdom", globals: true, include: ["test/**/*.test.ts"] },
      },
      {
        extends: true,
        test: {
          name: "mail",
          include: ["src/mail/**/*.test.{ts,tsx}"],
          setupFiles: ["./src/mail/app/__tests__/setup.ts"],
          // The shared editor lies outside of ui. Loaded by Node, it would get a second copy of ProseMirror.
          server: { deps: { inline: [/@tiptap\//, /\/prosemirror-/] } },
        },
      },
    ],
    clearMocks: true,
    restoreMocks: true,
    fileParallelism: true,
    maxWorkers: resolveMaxWorkers(),
    // The input-latency soak harness is an opt-in Bun measurement, run with
    // `bun test ./ui/src/remote/input-latency-soak/soak.test.mjs`. It imports
    // `bun:test`, which Vite externalizes for the jsdom/browser environment,
    // so sweeping it into this suite fails the file on every run.
    exclude: [
      "**/node_modules/**",
      "**/dist/**",
      "src/remote/input-latency-soak/**",
    ],
    coverage: {
      provider: "v8",
      reporter: ["text", "json-summary"],
      reportsDirectory: "coverage",
      include: ["src/**/*.{ts,tsx}"],
      exclude: [
        "src/**/*.test.{ts,tsx}",
        "src/**/*.bench.ts",
        "src/**/*.check.ts",
        "src/test/**",
      ],
    },
  },
});
