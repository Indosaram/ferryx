#!/usr/bin/env bun
// Production-code module graph of src-tauri/src: which top-level modules import which.
//
//   bun scripts/module-graph.mjs [--rev <git rev>] [--between <module> <module>]
//
// Prints every strongly connected component larger than one module. With --between it also
// lists each production reference in both directions and exits 1 when any exists.
// `#[cfg(test)]` items and files are ignored, and so are paths that a module only reaches
// through a re-export of another crate (those are no longer modules of src-tauri).
import { execFileSync } from "node:child_process";
import { readFileSync, readdirSync, statSync } from "node:fs";
import path from "node:path";

const root = path.resolve(import.meta.dirname, "..");
const SRC = "src-tauri/src";
const args = process.argv.slice(2);
let rev = null;
let between = null;
for (let i = 0; i < args.length; i++) {
  if (args[i] === "--rev") rev = args[++i];
  else if (args[i] === "--between") between = [args[++i], args[++i]];
  else {
    console.error("usage: module-graph.mjs [--rev <rev>] [--between <module> <module>]");
    process.exit(2);
  }
}

function git(...argv) {
  return execFileSync("git", ["-C", root, ...argv], { encoding: "utf8", maxBuffer: 1 << 28 });
}

function workingFiles(dir) {
  return readdirSync(dir).flatMap((name) => {
    const full = path.join(dir, name);
    return statSync(full).isDirectory() ? workingFiles(full) : [full];
  });
}

const files = rev
  ? git("ls-tree", "-r", "--name-only", rev, "--", SRC).split("\n")
  : workingFiles(path.join(root, SRC)).map((full) => path.relative(root, full).replaceAll("\\", "/"));
const rustFiles = files.filter((file) => file.endsWith(".rs"));

function read(file) {
  return rev ? git("show", `${rev}:${file}`) : readFileSync(path.join(root, file), "utf8");
}

// Blanks comments, string and char literals, keeping newlines so line numbers stay.
function blank(source) {
  const out = source.split("");
  const erase = (from, to) => {
    for (let k = from; k < to; k++) if (out[k] !== "\n") out[k] = " ";
  };
  let i = 0;
  while (i < source.length) {
    const two = source.slice(i, i + 2);
    let end = null;
    if (two === "//") {
      const nl = source.indexOf("\n", i);
      end = nl === -1 ? source.length : nl;
    } else if (two === "/*") {
      let depth = 1;
      end = i + 2;
      while (end < source.length && depth > 0) {
        if (source.startsWith("/*", end)) (depth++, (end += 2));
        else if (source.startsWith("*/", end)) (depth--, (end += 2));
        else end++;
      }
    } else if (/^b?r#*"/.test(source.slice(i, i + 40)) && !/\w/.test(source[i - 1] ?? "")) {
      const open = source.slice(i).match(/^b?r(#*)"/);
      const close = source.indexOf(`"${open[1]}`, i + open[0].length);
      end = close === -1 ? source.length : close + 1 + open[1].length;
    } else if (source[i] === '"') {
      end = i + 1;
      while (end < source.length && source[end] !== '"') end += source[end] === "\\" ? 2 : 1;
      end++;
    } else if (source[i] === "'") {
      const literal = source.slice(i, i + 12).match(/^'(\\u\{[0-9a-fA-F]+\}|\\x..|\\.|[^\\'\n])'/u);
      if (literal) end = i + literal[0].length;
    }
    if (end === null) {
      i++;
    } else {
      erase(i, end);
      i = end;
    }
  }
  return out.join("");
}

// Items and statements that end at their body or `;`: a comma in one belongs to its generics or its
// where clause. Fields, variants, arms and arguments end at the first comma outside <>.
const COMMA_INSIDE =
  /^(?:\s|#\[[^\]]*\])*(?:pub(?:\([^)]*\))?\s+)?(?:(?:default|async|unsafe|const|extern)\s+)*(?:fn|impl|struct|enum|union|trait|type|const|static|let)\b/;

// Removes every item behind #[cfg(test)] / #[cfg(all(test, ...))] and returns the file modules
// declared that way, so their files are skipped too.
function stripTests(text) {
  const out = text.split("");
  const testMods = [];
  const attr = /#\[cfg\(\s*(?:all\(\s*)?test\b[^\]]*\]/g;
  let match;
  while ((match = attr.exec(text))) {
    let i = match.index + match[0].length;
    const commaInside = COMMA_INSIDE.test(text.slice(i));
    let angles = 0;
    let depth = 0;
    let end = text.length;
    for (; i < text.length; i++) {
      const c = text[i];
      // rustfmt puts spaces around ->, => and the comparison and shift operators, never around <>.
      const operator = /\s/.test(text[i - 1]) && text.slice(i, i + 4).match(/^(?:[-=]>|<<=?|>>=?|[<>]=?)(?=\s)/);
      if (operator) {
        i += operator[0].length - 1;
        continue;
      }
      if (depth === 0 && c === "<") angles++;
      else if (depth === 0 && c === ">") angles--;
      if (c === "{" || c === "(" || c === "[") depth++;
      else if (c === "}" || c === ")" || c === "]") {
        depth--;
        if (depth < 0 || (depth === 0 && c === "}")) {
          end = depth < 0 ? i : i + 1;
          break;
        }
      } else if (depth === 0 && (c === ";" || (c === "," && !commaInside && angles <= 0))) {
        end = i + 1;
        break;
      }
    }
    const item = text.slice(match.index + match[0].length, end);
    const mod = item.match(/^(?:\s|#\[[^\]]*\])*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;/);
    if (mod) testMods.push(mod[1]);
    for (let k = match.index; k < end; k++) if (out[k] !== "\n") out[k] = " ";
    attr.lastIndex = end;
  }
  return { text: out.join(""), testMods };
}

const moduleSegments = (file) => {
  const parts = file.slice(SRC.length + 1, -3).split("/");
  if (parts.at(-1) === "mod") parts.pop();
  return parts;
};

const sources = new Map();
const testModules = [];
for (const file of rustFiles) {
  const { text, testMods } = stripTests(blank(read(file)));
  sources.set(file, text);
  const own = moduleSegments(file);
  const base = own.length === 1 && (own[0] === "lib" || own[0] === "main") ? [] : own;
  for (const name of testMods) testModules.push([...base, name].join("/"));
}
const isTestFile = (file) => {
  const key = moduleSegments(file).join("/");
  return testModules.some((mod) => key === mod || key.startsWith(`${mod}/`));
};

const roots = new Set(
  rustFiles
    .map((file) => file.slice(SRC.length + 1).split("/")[0].replace(/\.rs$/, ""))
    .filter((name) => !["lib", "main", "bin"].includes(name)),
);

// Splits the body of a use group at its top-level commas and returns each branch head.
function groupHeads(text, open) {
  const heads = [];
  let depth = 0;
  let start = open + 1;
  for (let i = open; i < text.length; i++) {
    const c = text[i];
    if (c === "{") depth++;
    else if (c === "}") depth--;
    if ((c === "," && depth === 1) || (c === "}" && depth === 0)) {
      const head = text.slice(start, i).match(/^\s*(\w+)/);
      if (head) heads.push([head[1], start]);
      start = i + 1;
      if (depth === 0) break;
    }
  }
  return heads;
}

const edges = new Map(); // "from>to" -> ["file:line"]
for (const [file, text] of sources) {
  const segments = moduleSegments(file);
  const from = segments[0];
  if (!roots.has(from) || isTestFile(file)) continue;
  const add = (to, index) => {
    if (to === from || !roots.has(to)) return;
    const key = `${from}>${to}`;
    if (!edges.has(key)) edges.set(key, []);
    edges.get(key).push(`${file}:${text.slice(0, index).split("\n").length}`);
  };
  const record = (after) => {
    if (text[after] === "{") for (const [head, at] of groupHeads(text, after)) add(head, at);
    else {
      const head = text.slice(after, after + 200).match(/^\w+/);
      if (head) add(head[0], after);
    }
  };
  for (const match of text.matchAll(/(?<![\w$])(?:\$)?crate::/g)) record(match.index + match[0].length);
  for (const match of text.matchAll(/(?<![\w:])(?:super::)+/g)) {
    const depth = match[0].length / "super::".length;
    // Only a chain that climbs back to the crate root can name another top-level module.
    // Inline modules inside a file are deeper than the file path, so this can only undercount.
    if (depth === segments.length) record(match.index + match[0].length);
  }
}

const graph = new Map([...roots].map((name) => [name, []]));
for (const key of edges.keys()) {
  const [from, to] = key.split(">");
  graph.get(from).push(to);
}

function components() {
  let counter = 0;
  const index = new Map();
  const low = new Map();
  const stack = [];
  const found = [];
  const visit = (node) => {
    index.set(node, counter);
    low.set(node, counter++);
    stack.push(node);
    for (const next of graph.get(node)) {
      if (!index.has(next)) {
        visit(next);
        low.set(node, Math.min(low.get(node), low.get(next)));
      } else if (stack.includes(next)) low.set(node, Math.min(low.get(node), index.get(next)));
    }
    if (low.get(node) === index.get(node)) found.push(stack.splice(stack.indexOf(node)).sort());
  };
  for (const node of [...graph.keys()].sort()) if (!index.has(node)) visit(node);
  return found.filter((c) => c.length > 1).sort((a, b) => b.length - a.length);
}

const lineCount = (name) =>
  rustFiles
    .filter((file) => moduleSegments(file)[0] === name)
    .reduce((sum, file) => sum + read(file).split("\n").length - 1, 0);

console.log(`revision: ${rev ?? "working tree"}`);
console.log(`modules: ${roots.size}, production edges: ${edges.size}`);
for (const component of components()) {
  const lines = component.reduce((sum, name) => sum + lineCount(name), 0);
  console.log(`cycle of ${component.length} modules, ${lines} lines: ${component.join(" ")}`);
}
if (between) {
  const [a, b] = between;
  let total = 0;
  for (const [from, to] of [[a, b], [b, a]]) {
    const refs = edges.get(`${from}>${to}`) ?? [];
    total += refs.length;
    console.log(`${from} -> ${to}: ${refs.length} reference(s)`);
    for (const ref of refs) console.log(`  ${ref}`);
  }
  process.exit(total === 0 ? 0 : 1);
}
