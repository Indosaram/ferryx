import { existsSync, readFileSync, statSync } from "node:fs";
import { resolve } from "node:path";

import { describe, expect, it } from "vitest";

describe("ferryx browser document identity", () => {
  it("uses the ferryx title and ferryx favicon with small icons listed first", () => {
    const html = readFileSync(resolve(process.cwd(), "index.html"), "utf8");

    expect(html).toContain("<title>Ferryx</title>");
    expect(html).toContain('href="/src/assets/ferryx-icon.png"');
    expect(html).not.toContain("ferryx-icon.svg");
    expect(html).not.toContain("crab-Orca");

    // Small 32x32 favicon must precede the 1024x1024 icon so browsers never fetch the
    // ~800 KB full-resolution PNG as the tab favicon on cold mobile/web load.
    const smallIconIdx = html.indexOf('href="/favicon-32x32.png"');
    const fullIconIdx = html.indexOf('href="/src/assets/ferryx-icon.png"');
    expect(smallIconIdx).toBeGreaterThan(-1);
    expect(fullIconIdx).toBeGreaterThan(smallIconIdx);
    const firstIconLink = html.match(/<link\s+rel="icon"\s[^>]*>/);
    expect(firstIconLink?.[0]).toContain('href="/favicon-32x32.png"');
    expect(statSync(resolve(process.cwd(), "public/favicon-32x32.png")).size).toBeLessThan(4096);
  });

  it("keeps the boot splash mark on a shipped asset", () => {
    const html = readFileSync(resolve(process.cwd(), "index.html"), "utf8");

    // The splash is the first paint: a missing mark shows an empty screen with no error.
    expect(html).toContain('id="boot-splash"');
    expect(html).toContain('src="/boot-crown.png"');
    const mark = resolve(process.cwd(), "public/boot-crown.png");
    expect(existsSync(mark)).toBe(true);
    expect(statSync(mark).size).toBeGreaterThan(1000);
  });

  it("uses semantic body theme tokens", () => {
    const html = readFileSync(resolve(process.cwd(), "index.html"), "utf8");

    expect(html).toContain('<body class="bg-background text-foreground antialiased">');
    expect(html).not.toContain("bg-[#09090b]");
    expect(html).not.toContain("text-[#fafafa]");
  });

  it("ships no inline script, so the desktop CSP can drop 'unsafe-inline' from script-src", () => {
    const html = readFileSync(resolve(process.cwd(), "index.html"), "utf8");
    const scripts = [...html.matchAll(/<script\b([^>]*)>/g)].map((match) => match[1]);
    expect(scripts.length).toBeGreaterThan(0);
    for (const attributes of scripts) expect(attributes).toMatch(/\bsrc=/);

    const config = JSON.parse(readFileSync(resolve(process.cwd(), "../src-tauri/tauri.conf.json"), "utf8"));
    const scriptSrc = String(config.app.security.csp)
      .split(";")
      .map((directive: string) => directive.trim())
      .find((directive: string) => directive.startsWith("script-src"));
    expect(scriptSrc).toBe("script-src 'self'");
  });

  it("installs the crypto polyfill as the first module main.tsx evaluates", () => {
    const source = readFileSync(resolve(process.cwd(), "src/main.tsx"), "utf8");
    const firstImport = source.match(/^import\s+[^;]+;/m)?.[0];
    expect(firstImport).toBe('import "./lib/uuid";');
  });

  it("does not statically import both App and RemoteApp in main.tsx", () => {
    const source = readFileSync(resolve(process.cwd(), "src/main.tsx"), "utf8");
    const hasStaticApp = /^\s*import\s+App\s+from\s+["']\.\/App["'];?/m.test(source);
    const hasStaticRemote = /^\s*import\s+\{\s*RemoteApp\s*\}\s+from\s+["']\.\/remote\/RemoteApp["'];?/m.test(source);
    expect(hasStaticApp && hasStaticRemote).toBe(false);
    expect(source).toContain('import("./App")');
    expect(source).toContain('import("./remote/RemoteApp")');
  });
});
