import { normalizeGitRemote } from "./projectGrouping";

/**
 * The owner (org or user) segment of a git remote, or null for local-only projects and
 * remotes without an owner segment. Reads the normalized "host/owner/repo" form from
 * projectGrouping so every remote spelling (SSH, HTTPS, ssh.github.com) resolves alike.
 * Casing follows the host's convention (github.com is lowercased by the normalizer).
 */
export function gitRemoteOwner(gitRemote: string | null | undefined): string | null {
  const normalized = normalizeGitRemote(gitRemote);
  if (!normalized) return null;
  // Normalized form is "host/owner/repo" (see projectGrouping.normalizeGitRemote).
  const path = normalized.slice(normalized.indexOf("/") + 1);
  const slash = path.indexOf("/");
  if (slash <= 0) return null;
  return path.slice(0, slash);
}

export const MONOGRAM_TONES = ["accent", "primary", "status-success", "status-warning", "destructive", "status-idle"] as const;
export type MonogramTone = (typeof MONOGRAM_TONES)[number];

/** Stable per-project tone so two repos read as different colors in the sidebar. */
export function monogramToneFor(seed: string): MonogramTone {
  let hash = 0;
  for (let i = 0; i < seed.length; i++) hash = (hash * 31 + seed.charCodeAt(i)) | 0;
  return MONOGRAM_TONES[Math.abs(hash) % MONOGRAM_TONES.length];
}

/** Up to two letters that identify a project at a glance. */
export function monogramLetters(label: string): string {
  const words = label.trim().split(/[^\p{L}\p{N}]+/u).filter(Boolean);
  if (words.length === 0) return "?";
  if (words.length === 1) return words[0].slice(0, 2).toUpperCase();
  return (words[0][0] + words[1][0]).toUpperCase();
}
