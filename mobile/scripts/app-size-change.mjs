// The app size change against the base revision, as a Markdown table.
//   bun mobile/scripts/app-size-change.mjs <unit> <base-size.txt> <head-size.txt>
// Each size file holds "<size> <path>" lines (`du -sk`, `stat -c '%s %n'`) under a heading.
import { readFileSync } from "node:fs";

export function sizes(text) {
  return new Map([...text.matchAll(/^(\d+)\s+(.+)$/gm)].map(([, size, name]) => [name, Number(size)]));
}

export function sizeChange(unit, base, head) {
  const before = sizes(base);
  const after = sizes(head);
  if (before.size === 0 || after.size === 0) throw new Error("a size file lists no app");
  const rows = [...new Set([...before.keys(), ...after.keys()])].sort().map(name => {
    const [old, now] = [before.get(name), after.get(name)];
    const change = old === undefined || now === undefined ? "-" : `${now >= old ? "+" : ""}${now - old}`;
    return `| ${name} | ${old ?? "-"} | ${now ?? "-"} | ${change} |`;
  });
  return [`| App (${unit}) | Base | Head | Change |`, "|---|---|---|---|", ...rows].join("\n");
}

if (import.meta.main) {
  const [unit, base, head] = process.argv.slice(2);
  if (!head) {
    console.error("usage: app-size-change.mjs <unit> <base-size.txt> <head-size.txt>");
    process.exit(2);
  }
  console.log(sizeChange(unit, readFileSync(base, "utf8"), readFileSync(head, "utf8")));
}
