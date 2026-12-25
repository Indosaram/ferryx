import type { NativeMenuEntry } from "./nativeMenu";

/**
 * Strips leading/trailing separators, collapses consecutive separators, and drops empty submenus
 * without mutating the input array.
 */
export function normalizeMenuEntries(entries: readonly NativeMenuEntry[]): NativeMenuEntry[] {
  const result: NativeMenuEntry[] = [];
  for (const entry of entries) {
    if (entry.kind === "separator") {
      if (result.length === 0 || result[result.length - 1]?.kind === "separator") continue;
      result.push(entry);
    } else if (entry.kind === "submenu") {
      const children = normalizeMenuEntries(entry.items);
      if (children.length === 0) continue;
      result.push({ ...entry, items: children });
    } else {
      result.push(entry);
    }
  }
  while (result.length > 0 && result[result.length - 1]?.kind === "separator") {
    result.pop();
  }
  return result;
}
