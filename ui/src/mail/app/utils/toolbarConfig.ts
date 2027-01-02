// The buttons of an open message and where they are. The phone app reads the same setting, so there
// is no component and no DOM in here.

export const DEFAULT_SHORTCUTS = {
  archive: "e",
  reply: "r",
  "reply-ai": null,
  forward: "f",
  star: "s",
  delete: "Delete",
  print: null,
  pin: null,
  snooze: null,
  remind: null,
  delegate: null,
  mute: null,
  "pop-out": null,
} as const satisfies Record<string, string | null>;

export type ActionId = keyof typeof DEFAULT_SHORTCUTS;

export const ALL_ACTION_IDS = Object.keys(DEFAULT_SHORTCUTS) as readonly ActionId[];

export interface ToolbarConfig {
  primary: ActionId[];
  overflow: ActionId[];
  shortcuts: Record<ActionId, string | null>;
}

export const DEFAULT_TOOLBAR_CONFIG: ToolbarConfig = {
  primary: ["archive", "reply", "reply-ai", "forward", "star", "delete"],
  overflow: ["print", "pin", "snooze", "remind", "delegate", "mute", "pop-out"],
  shortcuts: { ...DEFAULT_SHORTCUTS },
};

export function isActionId(value: unknown): value is ActionId {
  return typeof value === "string" && (ALL_ACTION_IDS as readonly string[]).includes(value);
}

export function sanitizeConfig(input: unknown): ToolbarConfig {
  if (!input || typeof input !== "object") return DEFAULT_TOOLBAR_CONFIG;
  const obj = input as Record<string, unknown>;
  const primary = Array.isArray(obj.primary) ? obj.primary.filter(isActionId) : DEFAULT_TOOLBAR_CONFIG.primary;
  const overflow = Array.isArray(obj.overflow) ? obj.overflow.filter(isActionId) : DEFAULT_TOOLBAR_CONFIG.overflow;

  const seen = new Set<ActionId>();
  const dedupedPrimary = primary.filter((id) => (seen.has(id) ? false : (seen.add(id), true)));
  const dedupedOverflow = overflow.filter((id) => (seen.has(id) ? false : (seen.add(id), true)));

  const shortcuts: Record<ActionId, string | null> = { ...DEFAULT_TOOLBAR_CONFIG.shortcuts };
  if (obj.shortcuts && typeof obj.shortcuts === "object") {
    for (const [key, value] of Object.entries(obj.shortcuts as Record<string, unknown>)) {
      if (isActionId(key)) {
        shortcuts[key] = typeof value === "string" && value.length > 0 ? value : null;
      }
    }
  }

  return { primary: dedupedPrimary, overflow: dedupedOverflow, shortcuts };
}
