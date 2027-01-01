import { afterAll, beforeAll, expect, test } from "bun:test";
import { existsSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import plugin from "./index.js";

const { installRules, useRules } = plugin;
const project = mkdtempSync(path.join(tmpdir(), "network-security-"));
const rules = build => readFileSync(path.join(project, `app/src/${build}/res/xml/network_security_config.xml`), "utf8").replace(/<!--[\s\S]*?-->/g, "");
const sections = text =>
  [...text.matchAll(/<(base|domain)-config cleartextTrafficPermitted="(true|false)">([\s\S]*?)<\/\1-config>/g)].map(([, kind, cleartext, body]) => ({
    kind,
    cleartext: cleartext === "true",
    domains: [...body.matchAll(/<domain includeSubdomains="(true|false)">([^<]+)<\/domain>/g)].map(([, below, name]) => (below === "true" ? `*.${name}` : name)),
    certificates: [...body.matchAll(/<certificates src="(\w+)"/g)].map(match => match[1]),
  }));

beforeAll(() => installRules(project));
afterAll(() => rmSync(project, { recursive: true }));

test("the app element names the network rules", () => {
  const manifest = useRules({ manifest: { application: [{ $: { "android:name": ".MainApplication" } }] } });
  expect(manifest.manifest.application[0].$["android:networkSecurityConfig"]).toBe("@xml/network_security_config");
  expect(existsSync(path.join(project, "app/src/main/res/xml/network_security_config.xml"))).toBe(true);
});

test("cleartext is refused everywhere except 127.0.0.1", () => {
  expect(sections(rules("main")).filter(section => section.cleartext).map(section => section.domains)).toEqual([["127.0.0.1"]]);
});

test("Ferryx, Google and Microsoft hosts accept system certificates only", () => {
  expect(sections(rules("main")).filter(section => section.certificates.join() === "system").map(section => section.domains)).toEqual([
    ["*.ferryx.dev", "*.accounts.google.com", "*.googleapis.com", "*.graph.microsoft.com", "*.login.microsoftonline.com"],
  ]);
  expect(sections(rules("main"))[0]).toEqual({ kind: "base", cleartext: false, domains: [], certificates: ["system", "user"] });
});

test("a debug build reaches its development server", () => {
  expect(sections(rules("debug"))[0].cleartext).toBe(true);
});
