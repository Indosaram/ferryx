#!/usr/bin/env bun
// Checks that every comparison-table cell about another tool cites a source.
// Every markdown table is checked, with or without a "Ferryx" column. The first column (the row
// label) and any column headed "Ferryx" are exempt; every other cell must contain a link
// (`](http`) or the exact phrase "not stated by the project".
// Usage: bun scripts/check-compare-sources.mjs <file.md>... ; prints the tables and cells checked
// per file, lists every bad cell, and exits 1 when any cell is unsourced.
import { readFileSync } from "node:fs";

const UNKNOWN = "not stated by the project";

const splitRow = (line) =>
  line.trim().replace(/^\|/, "").replace(/\|$/, "").split("|").map((cell) => cell.trim());

export function checkTables(markdown) {
  const problems = [];
  let tables = 0;
  let cells = 0;
  const lines = markdown.split("\n");
  for (let i = 0; i + 1 < lines.length; i++) {
    if (!lines[i].trim().startsWith("|") || !/^\s*\|\s*:?-+/.test(lines[i + 1])) continue;
    tables++;
    const header = splitRow(lines[i]);
    let row = i + 2;
    for (; row < lines.length && lines[row].trim().startsWith("|"); row++) {
      const values = splitRow(lines[row]);
      for (let col = 1; col < header.length; col++) {
        if (header[col] === "Ferryx") continue;
        cells++;
        const cell = values[col] ?? "";
        if (!cell.includes("](http") && !cell.includes(UNKNOWN)) {
          problems.push({ line: row + 1, column: header[col], row: values[0], cell });
        }
      }
    }
    i = row - 1;
  }
  return { tables, cells, problems };
}

if (import.meta.main) {
  const files = process.argv.slice(2);
  if (files.length === 0) {
    console.error("usage: bun scripts/check-compare-sources.mjs <file.md>...");
    process.exit(2);
  }
  let failed = 0;
  for (const file of files) {
    const { tables, cells, problems } = checkTables(readFileSync(file, "utf8"));
    for (const p of problems) console.error(`${file}:${p.line}: ${p.column} / ${p.row}: no source link or "${UNKNOWN}": ${p.cell}`);
    failed += problems.length;
    console.log(`${problems.length ? "FAIL" : "ok"} ${file}: ${tables} table(s), ${cells} cell(s) checked, ${problems.length} unsourced`);
  }
  process.exit(failed ? 1 : 0);
}
