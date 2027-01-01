// @vitest-environment node

import { readdirSync, readFileSync } from "node:fs";
import path from "node:path";
import ts from "typescript";
import { describe, expect, it } from "vitest";

/**
 * packages/remote-core runs in the browser and in React Native, so it may not reach for a page,
 * for page storage, for a framework, or for a network, socket, peer, crypto, timer or console
 * global: those are ports. Only ports.ts may use the timers, to define `systemClock`. The global object itself is off limits too, so no alias, destructuring or `Reflect.get`
 * can reach one of them through it.
 * `typecheck:core` compiles it without the DOM library; this rule also catches what a cast hides.
 */
const CORE_SRC = path.resolve(__dirname, "../../../../packages/remote-core/src");
const TIMER_GLOBALS = new Set(["setTimeout", "clearTimeout", "setInterval", "clearInterval"]);
const FORBIDDEN_GLOBALS = new Set([
  ...TIMER_GLOBALS, "console", "performance",
  "globalThis", "self", "global",
  "window", "document", "localStorage", "sessionStorage", "indexedDB", "navigator", "location",
  "fetch", "WebSocket", "RTCPeerConnection", "XMLHttpRequest", "BroadcastChannel", "crypto",
]);

/** Parses and binds one file on its own, so a name that no declaration in it covers is a global. */
function bind(fileName: string, source: string): { file: ts.SourceFile; checker: ts.TypeChecker } {
  const file = ts.createSourceFile(fileName, source, ts.ScriptTarget.Latest, true);
  const options: ts.CompilerOptions = { noLib: true, noResolve: true, types: [] };
  const host: ts.CompilerHost = { ...ts.createCompilerHost(options), getSourceFile: () => file };
  return { file, checker: ts.createProgram([fileName], options, host).getTypeChecker() };
}

/** True for a name that only selects a member (`ports.fetch`, `{ fetch: get } = ports`), not a reference. */
function isMemberName(node: ts.Identifier): boolean {
  const parent = node.parent;
  if (ts.isPropertyAccessExpression(parent)) return parent.name === node;
  if (ts.isQualifiedName(parent)) return parent.right === node;
  return (ts.isBindingElement(parent) || ts.isImportSpecifier(parent)) && parent.propertyName === node;
}

/** True where the file itself declares the name: a parameter, a variable, an import or a member. */
function isDeclaredHere(checker: ts.TypeChecker, node: ts.Identifier): boolean {
  // In `{ name }` and `export { name }` the identifier refers to a value declared elsewhere.
  const symbol = ts.isShorthandPropertyAssignment(node.parent)
    ? checker.getShorthandAssignmentValueSymbol(node.parent)
    : ts.isExportSpecifier(node.parent) && !node.parent.parent.parent.moduleSpecifier
      ? checker.getExportSpecifierLocalTargetSymbol(node.parent)
      : checker.getSymbolAtLocation(node);
  // `declare const document: any` names the global; it does not replace it.
  return (symbol?.declarations ?? []).some((declaration) =>
    (ts.getCombinedModifierFlags(declaration) & ts.ModifierFlags.Ambient) === 0);
}

function leavesPackage(fileName: string, specifier: string): boolean {
  if (!/^\.\.?(\/|$)/.test(specifier)) return true;
  const target = path.relative(CORE_SRC, path.resolve(CORE_SRC, path.dirname(fileName), specifier));
  return target.startsWith("..") || path.isAbsolute(target);
}

function boundaryViolations(fileName: string, source: string): string[] {
  const { file, checker } = bind(fileName, source);
  const found: string[] = [];
  const report = (node: ts.Node, what: string) =>
    found.push(`${fileName}:${file.getLineAndCharacterOfPosition(node.getStart(file)).line + 1}: ${what}`);
  const visit = (node: ts.Node): void => {
    if (ts.isIdentifier(node) && FORBIDDEN_GLOBALS.has(node.text) && !(fileName === "ports.ts" && TIMER_GLOBALS.has(node.text)) && !isMemberName(node) && !isDeclaredHere(checker, node)) {
      report(node, node.text);
    }
    if (ts.isPropertyAccessExpression(node) && node.getText(file) === "Math.random") report(node, "Math.random");
    if (ts.isStringLiteralLike(node)) {
      const parent = node.parent;
      const isSpecifier = ((ts.isImportDeclaration(parent) || ts.isExportDeclaration(parent)) && parent.moduleSpecifier === node)
        || (ts.isCallExpression(parent) && parent.expression.kind === ts.SyntaxKind.ImportKeyword)
        || (ts.isLiteralTypeNode(parent) && ts.isImportTypeNode(parent.parent));
      if (isSpecifier && leavesPackage(fileName, node.text)) report(node, `import "${node.text}"`);
    }
    ts.forEachChild(node, visit);
  };
  visit(file);
  return found;
}

describe("remote-core boundary", () => {
  it("has no page, storage, network or framework reference", () => {
    const files = readdirSync(CORE_SRC, { recursive: true, encoding: "utf8" }).filter((name) => /\.tsx?$/.test(name));
    expect(files).toContain("tunnelTransport.ts");
    // A run that finds none of the package's tests must not pass.
    expect(readdirSync(path.join(CORE_SRC, "../test")).filter((name) => name.endsWith(".test.ts"))).not.toEqual([]);
    expect(files.flatMap((name) => boundaryViolations(name, readFileSync(path.join(CORE_SRC, name), "utf8")))).toEqual([]);
  });

  it.each([
    ["document.title;", "document"],
    ["const page = window;", "window"],
    ["globalThis.localStorage.getItem('k');", "globalThis"],
    ["(globalThis as any)['document'];", "globalThis"],
    ["const { document: page } = globalThis as any;", "globalThis"],
    ["const root = globalThis as any; root.localStorage.getItem('k');", "globalThis"],
    ["Reflect.get(globalThis, 'document');", "globalThis"],
    ["crypto.getRandomValues(new Uint8Array(4));", "crypto"],
    ["const ports = { crypto };", "crypto"],
    ["declare const crypto: any;", "crypto"],
    ["export { fetch };", "fetch"],
    ["void fetch('/x');", "fetch"],
    ["Math.random();", "Math.random"],
    ["setTimeout(run, 1);", "setTimeout"],
    ["setInterval(run, 1);", "setInterval"],
    ["console.warn('x');", "console"],
    ["performance.now();", "performance"],
    ['import { useState } from "react";', 'import "react"'],
    ['const api = import("@tauri-apps/api/core");', 'import "@tauri-apps/api/core"'],
    ['export * from "./../platform";', 'import "./../platform"'],
    ['import { cn } from "../../../ui/src/lib/cn";', 'import "../../../ui/src/lib/cn"'],
  ])("reports %s", (source, what) => {
    expect(boundaryViolations("added.ts", source)).toEqual([`added.ts:1: ${what}`]);
  });

  it.each([
    'import { x } from "./ports"; ports.fetch(x); const p = { fetch: x };',
    "function seal(crypto: Port) { return crypto.sha1({ crypto }); }",
    "const { crypto, location: place } = options; crypto.randomBytes(place);",
    'import { fetch, crypto as random } from "./ports"; fetch(random);',
    "interface Ports { crypto: Port; fetch(url: string): void }",
    "const crypto = port; export { crypto };",
  ])("allows a port that is named like a global: %s", (source) => {
    expect(boundaryViolations("ok.ts", source)).toEqual([]);
  });

  it("allows a parent import that stays in the package", () => {
    expect(boundaryViolations(path.join("nested", "ok.ts"), 'import { x } from "../ports";')).toEqual([]);
  });
});
