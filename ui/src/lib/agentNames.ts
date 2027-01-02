// The names agents go by, without their pictures: the phone app brings pictures of its own.

// CLI binary names that differ from the agent type their logo is registered under.
export const AGENT_LOGO_ALIASES: Readonly<Record<string, string>> = {
  // Herdr's original antigravity id is agy; its aliases must never fall through to another logo.
  agy: "antigravity",
  "antigravity-cli": "antigravity",
  "cursor-agent": "cursor",
  // oh-my-pi's own icon is white-on-transparent (dark backgrounds only), so it
  // shares the adaptive Pi mark rather than being hand-tinted for light chrome.
  omp: "pi",
  mhc: "maho",
  claude_code: "claude",
  // Harness ids the hub gives one agent reached another way.
  "claude-acp": "claude",
  "agy-acp": "antigravity",
  "omo-compatible": "omo",
};

// Brands whose official mark carries no color of its own (Cursor, xAI, OpenCode,
// Cline, Pi, Factory Droid, OMO). These invert to stay legible on dark chrome;
// every other logo ships its real brand colors and must never be filtered.
export const ADAPTIVE_MONOCHROME_LOGOS: ReadonlySet<string> = new Set([
  "cursor",
  "grok",
  "opencode",
  "cline",
  "pi",
  "droid",
  "omo",
  "maho",
]);

export function canonicalAgentType(value?: string | null): string | null {
  if (!value) return null;
  const normalized = value.trim().toLowerCase();
  if (!normalized) return null;
  return AGENT_LOGO_ALIASES[normalized] ?? normalized;
}

