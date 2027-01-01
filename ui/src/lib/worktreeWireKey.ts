// How a worktree is named on the wire. Apart from layoutSync.ts so that a phone can name one without the desktop's store.
import { isSameWorktreePath } from "../components/sidebar/sidebarSupervisor";
import type { Worktree } from "./types";

export const WORKTREE_SLUG_PATTERN = /^[A-Za-z0-9._-]{1,128}$/;

/**
 * Path canonicalisation used only to derive a wire key. Mirrors `workspaceStore.canonicalWorktreeKey`
 * but stays apart: the transport layer uses it, which the store itself imports.
 */
export function canonicalWirePath(path: string): string {
  if (!path) return "";
  if (/^\\\\\?\\/.test(path) || /^[a-zA-Z]:[\\/]/.test(path)) return comparableWindowsPath(path);
  return path.replace(/\/+$/, "");
}

/** One spelling of a Windows path: no `\\?\` prefix, forward slashes, lower case. */
export function comparableWindowsPath(path: string): string {
  return path
    .replace(/\\/g, "/")
    .replace(/^\/\/\?\/UNC\//i, "//")
    .replace(/^\/\/\?\//, "")
    .replace(/\/+$/, "")
    .toLowerCase();
}

/** 32-bit FNV-1a; two seeded passes give a 64-bit digest without BigInt. */
function fnv1a32(text: string, seed: number): number {
  let hash = seed >>> 0;
  for (let index = 0; index < text.length; index += 1) {
    hash = (hash ^ text.charCodeAt(index)) >>> 0;
    hash = Math.imul(hash, 0x01000193) >>> 0;
  }
  return hash >>> 0;
}

/** Deterministic 16 lowercase hex characters for a worktree path: `[0-9a-f]{16}`. */
export function worktreePathDigest(path: string): string {
  const canonical = canonicalWirePath(path);
  const high = fnv1a32(canonical, 0x811c9dc5).toString(16).padStart(8, "0");
  const low = fnv1a32(canonical, 0x9e3779b9).toString(16).padStart(8, "0");
  return high + low;
}

/** The `worktreeKey` a document is bucketed under, or `undefined` for the workspace-level
 * document. Managed worktrees travel as their identity slug, the main checkout as `main`, and an
 * unmanaged external worktree as a digest - a raw path (or any part of one) never leaves the
 * machine.
 */
export function wireWorktreeKey(
  worktree: Pick<Worktree, "identity" | "path"> | undefined,
  repoRoot?: string | null,
): string | undefined {
  const slug = worktree?.identity?.slug;
  if (typeof slug === "string" && WORKTREE_SLUG_PATTERN.test(slug) && !slug.includes("..")) return `wt:${slug}`;
  const path = worktree?.path;
  if (typeof path !== "string" || !path) return undefined;
  if (path === "." || (typeof repoRoot === "string" && repoRoot !== ""
    && (isSameWorktreePath(path, repoRoot) || canonicalWirePath(path) === canonicalWirePath(repoRoot)))) return "main";
  return `ext:${worktreePathDigest(path)}`;
}
