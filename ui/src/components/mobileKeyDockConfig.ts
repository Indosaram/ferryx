import { MOBILE_KEY_DOCK_CONFIG_STORAGE_KEY } from "../lib/storageKeys";

export type CustomKeyEntry = {
  readonly id: string;
  readonly label: string;
  /** Canonical terminal sequence sent to PTY (e.g. "\u001ba", "\u001b[1;3B", "/answer"). */
  readonly sequence: string;
  /** Optional human-readable shortcut caption (e.g. "Alt+A"). */
  readonly chordLabel?: string;
};

export type KeyPackId = "core" | "agent-qa" | (string & {});

export type KeyPack = {
  readonly id: string;
  readonly name: string;
  readonly builtIn?: boolean;
  readonly keys: readonly CustomKeyEntry[];
};

export type MobileKeyDockConfig = {
  readonly version: 1;
  readonly activePackId: string;
  readonly favorites: readonly CustomKeyEntry[];
  readonly customPacks: readonly KeyPack[];
};

export const AGENT_QA_PACK_ID = "agent-qa";
export const CORE_PACK_ID = "core";

export const BUILTIN_AGENT_QA_KEYS: readonly CustomKeyEntry[] = [
  { id: "builtin-agent-ask", label: "질문", sequence: "\u001ba", chordLabel: "Alt+A" },
  { id: "builtin-agent-next", label: "다음", sequence: "\u001b[1;3B", chordLabel: "Alt+Down" },
  { id: "builtin-agent-answer", label: "/answer", sequence: "/answer", chordLabel: "/answer" },
];

export const BUILTIN_KEY_PACKS: readonly KeyPack[] = [
  { id: CORE_PACK_ID, name: "Core", builtIn: true, keys: [] },
  { id: AGENT_QA_PACK_ID, name: "Agent / Q&A", builtIn: true, keys: BUILTIN_AGENT_QA_KEYS },
];

export const DEFAULT_MOBILE_KEY_DOCK_CONFIG: MobileKeyDockConfig = {
  version: 1,
  activePackId: CORE_PACK_ID,
  favorites: [],
  customPacks: [],
};

const NAMED_KEY_SEQUENCES: Readonly<Record<string, string>> = {
  esc: "\u001b",
  escape: "\u001b",
  tab: "\t",
  enter: "\r",
  return: "\r",
  space: " ",
  backspace: "\u007f",
  up: "\u001b[A",
  down: "\u001b[B",
  right: "\u001b[C",
  left: "\u001b[D",
  home: "\u001b[H",
  end: "\u001b[F",
  pgup: "\u001b[5~",
  pageup: "\u001b[5~",
  pgdn: "\u001b[6~",
  pagedown: "\u001b[6~",
};

const NAV_FINALS: Readonly<Record<string, string>> = {
  up: "A",
  down: "B",
  right: "C",
  left: "D",
  home: "H",
  end: "F",
};

function controlByteForChar(ch: string): number | null {
  if (ch.length !== 1) return null;
  const lower = ch.toLowerCase();
  if (lower >= "a" && lower <= "z") return lower.charCodeAt(0) - 96;
  switch (ch) {
    case "@":
    case "2":
      return 0;
    case "[":
    case "3":
      return 27;
    case "\\":
    case "4":
      return 28;
    case "]":
    case "5":
      return 29;
    case "^":
    case "6":
      return 30;
    case "_":
    case "7":
      return 31;
    case "?":
    case "8":
      return 127;
    default:
      return null;
  }
}

export type SequenceValidationResult =
  | { readonly ok: true; readonly sequence: string; readonly chordLabel: string }
  | { readonly ok: false; readonly error: string };

/**
 * Unescapes user-entered escape literals (`\u001b`, `\x1b`, `\e`, `\r`, `\n`, `\t`, `\\`).
 * Returns null if an escape sequence is malformed or incomplete.
 */
function unescapeLiteralSequence(raw: string): string | null {
  let out = "";
  for (let i = 0; i < raw.length; i += 1) {
    const ch = raw[i]!;
    if (ch !== "\\") {
      out += ch;
      continue;
    }
    if (i + 1 >= raw.length) return null;
    const next = raw[i + 1]!;
    if (next === "e") {
      out += "\u001b";
      i += 1;
    } else if (next === "r") {
      out += "\r";
      i += 1;
    } else if (next === "n") {
      out += "\n";
      i += 1;
    } else if (next === "t") {
      out += "\t";
      i += 1;
    } else if (next === "\\") {
      out += "\\";
      i += 1;
    } else if (next === "x") {
      const hex = raw.slice(i + 2, i + 4);
      if (!/^[0-9a-fA-F]{2}$/.test(hex)) return null;
      out += String.fromCharCode(Number.parseInt(hex, 16));
      i += 3;
    } else if (next === "u") {
      const hex = raw.slice(i + 2, i + 6);
      if (!/^[0-9a-fA-F]{4}$/.test(hex)) return null;
      out += String.fromCharCode(Number.parseInt(hex, 16));
      i += 5;
    } else {
      return null;
    }
  }
  return out;
}

const MODIFIER_CHORD_LOOKALIKE = /^(ctrl|alt|shift|meta|cmd|super|opt|option)(\+|-)/i;
const INCOMPLETE_CSI = /^\u001b\[[0-9;?]*$/;

/**
 * Parses a human chord (`Alt+A`, `Alt+Down`, `Ctrl+C`, `Shift+Tab`), an escaped control literal
 * (`\u001ba`, `\x1b[1;3B`), or a literal command string (`/answer`) into canonical terminal bytes.
 */
export function parseKeySequenceInput(rawInput: string): SequenceValidationResult {
  if (rawInput.length === 0) {
    return { ok: false, error: "Key chord or sequence is required." };
  }

  const trimmed = rawInput.trim();
  if (trimmed.length === 0) {
    return { ok: false, error: "Key chord or sequence is required." };
  }

  // Reject null bytes outright; they break terminal control streams.
  if (rawInput.includes("\u0000")) {
    return { ok: false, error: "Control sequence cannot contain null bytes." };
  }

  // 1. Human-readable modifier chord (e.g. Alt+A, Alt+Down, Ctrl+Shift+K, Shift+Tab)
  if (MODIFIER_CHORD_LOOKALIKE.test(trimmed)) {
    const separator = trimmed.includes("+") ? "+" : "-";
    const parts = trimmed.split(separator).map((part) => part.trim());
    if (parts.length < 2 || parts.some((part) => part.length === 0)) {
      return { ok: false, error: "Invalid chord: specify a key after the modifier (e.g. Alt+A)." };
    }
    let ctrl = false;
    let alt = false;
    let shift = false;
    const mods = parts.slice(0, -1);
    const baseRaw = parts[parts.length - 1]!;
    for (const mod of mods) {
      const lower = mod.toLowerCase();
      if (lower === "ctrl" || lower === "control") ctrl = true;
      else if (lower === "alt" || lower === "opt" || lower === "option") alt = true;
      else if (lower === "shift") shift = true;
      else {
        return { ok: false, error: `Unsupported modifier "${mod}". Use Ctrl, Alt, or Shift.` };
      }
    }
    const baseLower = baseRaw.toLowerCase();
    const labelParts = [
      ...(ctrl ? ["Ctrl"] : []),
      ...(alt ? ["Alt"] : []),
      ...(shift ? ["Shift"] : []),
      baseRaw.length === 1 ? baseRaw.toUpperCase() : baseRaw[0]!.toUpperCase() + baseRaw.slice(1).toLowerCase(),
    ];
    const chordLabel = labelParts.join("+");

    if (baseRaw.length === 1) {
      let ch = shift && baseLower >= "a" && baseLower <= "z" ? baseLower.toUpperCase() : baseLower;
      if (ctrl) {
        const byte = controlByteForChar(ch);
        if (byte === null) {
          return { ok: false, error: `Invalid Ctrl chord "${trimmed}".` };
        }
        ch = String.fromCharCode(byte);
      }
      const seq = alt ? `\u001b${ch}` : ch;
      if (seq.includes("\u0000")) {
        return { ok: false, error: `Invalid control sequence "${trimmed}".` };
      }
      return { ok: true, sequence: seq, chordLabel };
    }

    const modifierCode = 1 + (shift ? 1 : 0) + (alt ? 2 : 0) + (ctrl ? 4 : 0);
    const navFinal = NAV_FINALS[baseLower];
    if (navFinal) {
      const seq = modifierCode === 1 ? NAMED_KEY_SEQUENCES[baseLower]! : `\u001b[1;${modifierCode}${navFinal}`;
      return { ok: true, sequence: seq, chordLabel };
    }
    if (baseLower === "pageup" || baseLower === "pgup" || baseLower === "pagedown" || baseLower === "pgdn") {
      const code = baseLower === "pageup" || baseLower === "pgup" ? 5 : 6;
      const seq = modifierCode === 1 ? `\u001b[${code}~` : `\u001b[${code};${modifierCode}~`;
      return { ok: true, sequence: seq, chordLabel };
    }
    if (baseLower === "tab" && shift && !ctrl) {
      return { ok: true, sequence: `${alt ? "\u001b" : ""}\u001b[Z`, chordLabel };
    }
    const named = NAMED_KEY_SEQUENCES[baseLower];
    if (named && !ctrl && !shift) {
      return { ok: true, sequence: alt ? `\u001b${named}` : named, chordLabel };
    }
    return { ok: false, error: `Invalid control chord "${trimmed}".` };
  }

  // 2. Named single key (Esc, Tab, Enter, Space, PageUp, etc.)
  const named = NAMED_KEY_SEQUENCES[trimmed.toLowerCase()];
  if (named && trimmed.toLowerCase() !== trimmed.toUpperCase()) {
    // Only match exact named key words, not arbitrary single characters or slash commands.
    return { ok: true, sequence: named, chordLabel: trimmed };
  }

  // 3. Escaped literal notation (\u001ba, \x1b[1;3B, \e[A)
  if (rawInput.includes("\\")) {
    const unescaped = unescapeLiteralSequence(rawInput);
    if (unescaped === null || unescaped.length === 0 || unescaped.includes("\u0000") || INCOMPLETE_CSI.test(unescaped)) {
      return { ok: false, error: "Invalid escape sequence. Use e.g. Alt+A, \\u001ba, or \\x1b[1;3B." };
    }
    return { ok: true, sequence: unescaped, chordLabel: formatSequenceCaption(unescaped) };
  }

  // 4. Raw terminal sequence (e.g. "\u001ba") or plain text command (e.g. "/answer")
  if (INCOMPLETE_CSI.test(rawInput)) {
    return { ok: false, error: "Incomplete ANSI escape sequence." };
  }
  return { ok: true, sequence: rawInput, chordLabel: formatSequenceCaption(rawInput) };
}

export function formatSequenceCaption(sequence: string): string {
  if (sequence.length === 2 && sequence[0] === "\u001b") {
    const ch = sequence[1]!;
    if (ch >= "a" && ch <= "z") return `Alt+${ch.toUpperCase()}`;
    if (ch >= "A" && ch <= "Z") return `Alt+Shift+${ch}`;
  }
  if (sequence === "\u001b[1;3B") return "Alt+Down";
  if (sequence === "\u001b[1;3A") return "Alt+Up";
  if (sequence === "\u001b[1;3C") return "Alt+Right";
  if (sequence === "\u001b[1;3D") return "Alt+Left";
  if (sequence === "\u001b[Z") return "Shift+Tab";
  if (sequence.length === 1) {
    const code = sequence.charCodeAt(0);
    if (code >= 1 && code <= 26) return `Ctrl+${String.fromCharCode(code + 64)}`;
  }
  return sequence.replace(/\u001b/g, "ESC");
}

export type CustomKeyValidationResult =
  | { readonly ok: true; readonly entry: Omit<CustomKeyEntry, "id"> }
  | { readonly ok: false; readonly error: string };

export function validateCustomKeyInput(label: string, rawSequence: string): CustomKeyValidationResult {
  const trimmedLabel = label.trim();
  if (trimmedLabel.length === 0) {
    return { ok: false, error: "Label is required." };
  }
  if (trimmedLabel.length > 24) {
    return { ok: false, error: "Label must be 24 characters or fewer." };
  }
  const parsed = parseKeySequenceInput(rawSequence);
  if (!parsed.ok) return parsed;
  return {
    ok: true,
    entry: {
      label: trimmedLabel,
      sequence: parsed.sequence,
      chordLabel: parsed.chordLabel,
    },
  };
}

function isValidKeyEntry(value: unknown): value is CustomKeyEntry {
  if (!value || typeof value !== "object") return false;
  const candidate = value as Record<string, unknown>;
  return (
    typeof candidate.id === "string" &&
    candidate.id.trim().length > 0 &&
    typeof candidate.label === "string" &&
    candidate.label.trim().length > 0 &&
    typeof candidate.sequence === "string" &&
    candidate.sequence.length > 0 &&
    !candidate.sequence.includes("\u0000") &&
    !INCOMPLETE_CSI.test(candidate.sequence) &&
    (candidate.chordLabel === undefined || typeof candidate.chordLabel === "string")
  );
}

function isValidKeyPack(value: unknown): value is KeyPack {
  if (!value || typeof value !== "object") return false;
  const candidate = value as Record<string, unknown>;
  return (
    typeof candidate.id === "string" &&
    candidate.id.trim().length > 0 &&
    typeof candidate.name === "string" &&
    candidate.name.trim().length > 0 &&
    Array.isArray(candidate.keys) &&
    candidate.keys.every(isValidKeyEntry)
  );
}

function defaultStorage(): Storage | null {
  try {
    return typeof window !== "undefined" && window.localStorage ? window.localStorage : null;
  } catch {
    return null;
  }
}

export function loadMobileKeyDockConfig(
  storage: Pick<Storage, "getItem"> | null = defaultStorage(),
): MobileKeyDockConfig {
  if (!storage) return DEFAULT_MOBILE_KEY_DOCK_CONFIG;
  try {
    const raw = storage.getItem(MOBILE_KEY_DOCK_CONFIG_STORAGE_KEY);
    if (!raw) return DEFAULT_MOBILE_KEY_DOCK_CONFIG;
    const parsed = JSON.parse(raw) as Record<string, unknown>;
    if (!parsed || typeof parsed !== "object" || parsed.version !== 1) {
      return DEFAULT_MOBILE_KEY_DOCK_CONFIG;
    }
    const favorites = Array.isArray(parsed.favorites) ? parsed.favorites.filter(isValidKeyEntry) : [];
    const customPacks = Array.isArray(parsed.customPacks) ? parsed.customPacks.filter(isValidKeyPack) : [];
    const knownPackIds = new Set<string>([
      ...BUILTIN_KEY_PACKS.map((pack) => pack.id),
      ...customPacks.map((pack) => pack.id),
    ]);
    const activePackId =
      typeof parsed.activePackId === "string" && knownPackIds.has(parsed.activePackId)
        ? parsed.activePackId
        : CORE_PACK_ID;
    return { version: 1, activePackId, favorites, customPacks };
  } catch {
    return DEFAULT_MOBILE_KEY_DOCK_CONFIG;
  }
}

export function saveMobileKeyDockConfig(
  config: MobileKeyDockConfig,
  storage: Pick<Storage, "setItem"> | null = defaultStorage(),
): void {
  if (!storage) return;
  try {
    storage.setItem(MOBILE_KEY_DOCK_CONFIG_STORAGE_KEY, JSON.stringify(config));
  } catch {
    // ignore storage quota or private-browsing failures
  }
}

export function resetMobileKeyDockConfig(
  storage: Pick<Storage, "removeItem"> | null = defaultStorage(),
): MobileKeyDockConfig {
  if (storage) {
    try {
      storage.removeItem(MOBILE_KEY_DOCK_CONFIG_STORAGE_KEY);
    } catch {
      // ignore disabled storage
    }
  }
  return DEFAULT_MOBILE_KEY_DOCK_CONFIG;
}

export function nextCustomKeyId(prefix = "fav"): string {
  if (typeof crypto !== "undefined" && typeof crypto.randomUUID === "function") {
    return `${prefix}-${crypto.randomUUID()}`;
  }
  return `${prefix}-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
}

export function addFavoriteKey(
  config: MobileKeyDockConfig,
  entry: Omit<CustomKeyEntry, "id"> & { readonly id?: string },
): MobileKeyDockConfig {
  const id = entry.id ?? nextCustomKeyId("fav");
  return {
    ...config,
    favorites: [
      ...config.favorites,
      {
        id,
        label: entry.label,
        sequence: entry.sequence,
        chordLabel: entry.chordLabel ?? formatSequenceCaption(entry.sequence),
      },
    ],
  };
}

export function removeFavoriteKey(config: MobileKeyDockConfig, id: string): MobileKeyDockConfig {
  return {
    ...config,
    favorites: config.favorites.filter((item) => item.id !== id),
  };
}

export function reorderFavoriteKey(
  config: MobileKeyDockConfig,
  id: string,
  direction: "up" | "down",
): MobileKeyDockConfig {
  const index = config.favorites.findIndex((item) => item.id === id);
  if (index < 0) return config;
  const targetIndex = direction === "up" ? index - 1 : index + 1;
  if (targetIndex < 0 || targetIndex >= config.favorites.length) return config;
  const next = [...config.favorites];
  const [moved] = next.splice(index, 1);
  next.splice(targetIndex, 0, moved!);
  return { ...config, favorites: next };
}
