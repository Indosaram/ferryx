#!/usr/bin/env bun
// Keeps docs/mail truthful about two machine-checkable things: the documented OAuth scopes are the
// ones production source requests, and the published privacy page carries the mail policy text.
import { readdirSync, readFileSync } from "node:fs";
import { join, relative, resolve } from "node:path";

const SOURCE_ROOTS = ["crates", "src-tauri/src", "mobile/src-tauri/src", "mobile/android-templates", "mobile/ios-templates", "ui/src"];
const SKIPPED_DIRS = new Set(["target", "node_modules", "gen", "tests", "fixtures", "__tests__"]);
const SOURCE_FILE = /\.(rs|swift|kt|tsx?)$/;
const TEST_FILE = /(^|[_.])tests?\.(rs|swift|kt|tsx?)$|Test\.kt$/;

const IDENTITY = new Set(["openid", "email", "profile", "offline_access"]);
const GOOGLE = /^https:\/\/(mail\.google\.com\/|www\.googleapis\.com\/auth\/[A-Za-z._-]+)$/;
const MICROSOFT = /^https:\/\/(graph\.microsoft\.com|outlook\.office(365)?\.com)\/[A-Z][A-Za-z]*(\.[A-Za-z]+)+$/;
// Microsoft accepts a Graph permission without its resource.
const BARE_GRAPH = /^[A-Z][A-Za-z]*\.(Read|ReadBasic|ReadWrite|Send)(\.All)?$/;

/** The scopes named by string literals that are wholly a scope list. */
export function scopesIn(source) {
  const production = source.split(/^#\[cfg\(test\)\]\s*\nmod \w+ \{/m)[0];
  const found = new Set();
  for (const line of production.split("\n")) {
    if (line.trimStart().startsWith("//")) continue;
    for (const [, literal] of line.matchAll(/"((?:[^"\\]|\\.)*)"/g)) {
      const tokens = literal.split(" ").filter(Boolean);
      const scope = (token) => IDENTITY.has(token) || GOOGLE.test(token) || MICROSOFT.test(token) || BARE_GRAPH.test(token);
      // A lone "email" or "Mail.Send" is an ordinary word; a list names a URL, openid or offline_access.
      const anchored = tokens.some((t) => t === "openid" || t === "offline_access" || GOOGLE.test(t) || MICROSOFT.test(t));
      if (!anchored || !tokens.every(scope)) continue;
      for (const token of tokens) found.add(BARE_GRAPH.test(token) ? `https://graph.microsoft.com/${token}` : token);
    }
  }
  return found;
}

function sourceFiles(dir) {
  return readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    const path = join(dir, entry.name);
    if (entry.isDirectory()) return SKIPPED_DIRS.has(entry.name) ? [] : sourceFiles(path);
    return SOURCE_FILE.test(entry.name) && !TEST_FILE.test(entry.name) ? [path] : [];
  });
}

/** Scope to the repository files that request it. */
export function sourceScopes(root) {
  const scopes = new Map();
  for (const file of SOURCE_ROOTS.flatMap((dir) => sourceFiles(join(root, dir)))) {
    for (const scope of scopesIn(readFileSync(file, "utf8"))) {
      scopes.set(scope, [...(scopes.get(scope) ?? []), relative(root, file)]);
    }
  }
  return scopes;
}

function marked(markdown, name) {
  const block = markdown.split(`<!-- ${name}:start -->`)[1]?.split(`<!-- ${name}:end -->`);
  if (!block || block.length < 2) throw new Error(`missing ${name} markers`);
  return block[0].trim();
}

export function documentedScopes(markdown) {
  return new Set([...marked(markdown, "scopes").matchAll(/^\| `([^`]+)` \|/gm)].map((match) => match[1]));
}

export function policyText(markdown) {
  return marked(markdown, "mail-policy");
}

export function check(root) {
  const read = (path) => readFileSync(join(root, path), "utf8");
  const source = sourceScopes(root);
  const documented = documentedScopes(read("docs/mail/scope-justifications.md"));
  const problems = [];
  for (const [scope, files] of source) {
    if (!documented.has(scope)) problems.push(`undocumented scope ${scope} (${files.join(", ")})`);
  }
  for (const scope of documented) {
    if (!source.has(scope)) problems.push(`documented scope ${scope} is not requested by source`);
  }
  if (policyText(read("docs/mail/privacy-policy.md")) !== policyText(read("site/src/content/docs/privacy.md"))) {
    problems.push("the privacy page and docs/mail/privacy-policy.md differ");
  }
  return { scopes: [...source.keys()].sort(), problems };
}

if (import.meta.main) {
  const { scopes, problems } = check(resolve(import.meta.dir, ".."));
  console.log(scopes.join("\n"));
  for (const problem of problems) console.error(problem);
  process.exit(problems.length ? 1 : 0);
}
