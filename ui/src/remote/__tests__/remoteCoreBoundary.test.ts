// @vitest-environment node

import { readdirSync, readFileSync } from "node:fs";
import path from "node:path";
import ts from "typescript";
import { describe, expect, it } from "vitest";

/**
 * packages/remote-core runs in the browser and in React Native, so it may not reach for a page,
 * for page storage, for a framework, or for a network, socket or peer global: those are ports.
 * `typecheck:core` compiles it without the DOM library; this rule also catches what a cast hides.
 */
const CORE_SRC = path.resolve(__dirname, "../../../../packages/remote-core/src");
const FORBIDDEN_GLOBALS = new Set([
  "window", "document", "localStorage", "sessionStorage", "indexedDB", "navigator", "location",
  "fetch", "WebSocket", "RTCPeerConnection", "XMLHttpRequest", "BroadcastChannel",
]);
const GLOBAL_OBJECTS = new Set(["globalThis", "self", "global"]);

function isGlobalObject(node: ts.Expression): boolean {
  let inner = node;
  while (ts.isParenthesizedExpression(inner) || ts.isAsExpression(inner) || ts.isNonNullExpression(inner)) inner = inner.expression;
  return ts.isIdentifier(inner) && GLOBAL_OBJECTS.has(inner.text);
}

/** True for a name that only labels a member (`ports.fetch`, `{ fetch: ... }`), not a reference. */
function isMemberName(node: ts.Identifier): boolean {
  const parent = node.parent;
  if (ts.isPropertyAccessExpression(parent)) return parent.name === node && !isGlobalObject(parent.expression);
  if (ts.isQualifiedName(parent)) return parent.right === node;
  if (ts.isBindingElement(parent)) return parent.propertyName === node;
  return (ts.isPropertyAssignment(parent) || ts.isPropertySignature(parent) || ts.isMethodSignature(parent)
    || ts.isMethodDeclaration(parent) || ts.isPropertyDeclaration(parent)) && parent.name === node;
}

function boundaryViolations(fileName: string, source: string): string[] {
  const file = ts.createSourceFile(fileName, source, ts.ScriptTarget.Latest, true);
  const found: string[] = [];
  const report = (node: ts.Node, what: string) =>
    found.push(`${fileName}:${file.getLineAndCharacterOfPosition(node.getStart(file)).line + 1}: ${what}`);
  const visit = (node: ts.Node): void => {
    if (ts.isIdentifier(node) && FORBIDDEN_GLOBALS.has(node.text) && !isMemberName(node)) report(node, node.text);
    if (ts.isElementAccessExpression(node) && isGlobalObject(node.expression)
      && ts.isStringLiteralLike(node.argumentExpression) && FORBIDDEN_GLOBALS.has(node.argumentExpression.text)) {
      report(node, node.argumentExpression.text);
    }
    if (ts.isPropertyAccessExpression(node) && node.getText(file) === "Math.random") report(node, "Math.random");
    if (ts.isStringLiteralLike(node) && !node.text.startsWith("./")) {
      const parent = node.parent;
      const isSpecifier = ((ts.isImportDeclaration(parent) || ts.isExportDeclaration(parent)) && parent.moduleSpecifier === node)
        || (ts.isCallExpression(parent) && parent.expression.kind === ts.SyntaxKind.ImportKeyword)
        || (ts.isLiteralTypeNode(parent) && ts.isImportTypeNode(parent.parent));
      if (isSpecifier) report(node, `import "${node.text}"`);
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
    expect(files.flatMap((name) => boundaryViolations(name, readFileSync(path.join(CORE_SRC, name), "utf8")))).toEqual([]);
  });

  it.each([
    ["document.title;", "document"],
    ["const page = window;", "window"],
    ["globalThis.localStorage.getItem('k');", "localStorage"],
    ["(globalThis as any)['document'];", "document"],
    ["void fetch('/x');", "fetch"],
    ["Math.random();", "Math.random"],
    ['import { useState } from "react";', 'import "react"'],
    ['const api = import("@tauri-apps/api/core");', 'import "@tauri-apps/api/core"'],
  ])("reports %s", (source, what) => {
    expect(boundaryViolations("added.ts", source)).toEqual([`added.ts:1: ${what}`]);
  });

  it("allows a port that is named like a global", () => {
    expect(boundaryViolations("ok.ts", 'import { x } from "./ports";\nports.fetch(x); const p = { fetch: x };')).toEqual([]);
  });
});
