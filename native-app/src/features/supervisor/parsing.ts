import type {
  LaneLifecycleModel,
  PanelFrame,
  PanelSnapshot,
  PrLane,
  StandingRule,
} from "./types";

const utf8Decoder = new TextDecoder();

export function decodeBody(body: Uint8Array | string): string {
  if (typeof body === "string") {
    return body;
  }
  return utf8Decoder.decode(body);
}

export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function parseJsonSafe(raw: string): { readonly ok: true; readonly value: unknown } | { readonly ok: false } {
  try {
    return { ok: true, value: JSON.parse(raw) as unknown };
  } catch {
    return { ok: false };
  }
}

export function isSnapshot(value: unknown): value is Partial<PanelSnapshot> & {
  readonly decisions: readonly unknown[];
  readonly handling: readonly unknown[];
  readonly sessions: readonly unknown[];
  readonly log: readonly unknown[];
} {
  if (!isRecord(value)) {
    return false;
  }
  return (
    Array.isArray(value.decisions) &&
    Array.isArray(value.handling) &&
    Array.isArray(value.sessions) &&
    Array.isArray(value.log)
  );
}

export function normalizeSnapshot(raw: unknown): PanelSnapshot | null {
  if (!isSnapshot(raw)) {
    return null;
  }
  return {
    decisions: raw.decisions as PanelSnapshot["decisions"],
    handling: raw.handling as PanelSnapshot["handling"],
    sessions: raw.sessions as PanelSnapshot["sessions"],
    log: raw.log as PanelSnapshot["log"],
    rules: Array.isArray(raw.rules) ? (raw.rules as readonly StandingRule[]) : [],
    paused: raw.paused === true,
    setupRequired: raw.setupRequired === true,
  };
}

export function isPrLane(value: unknown): value is PrLane {
  if (!isRecord(value)) {
    return false;
  }
  return Array.isArray(value.prs) && typeof value.refreshedAtMs === "number";
}

export function extractErrorCodes(raw: unknown): readonly string[] {
  if (!isRecord(raw)) {
    return [];
  }
  const codes: string[] = [];
  if (typeof raw.code === "string") {
    codes.push(raw.code);
  }
  if (isRecord(raw.error)) {
    if (typeof raw.error.code === "string") {
      codes.push(raw.error.code);
    }
    if (isRecord(raw.error.details) && typeof raw.error.details.code === "string") {
      codes.push(raw.error.details.code);
    }
  }
  if (isRecord(raw.details) && typeof raw.details.code === "string") {
    codes.push(raw.details.code);
  }
  return codes;
}

export function parsePanelFrame(
  raw: unknown,
  isLaneLifecycleModel: (value: unknown) => value is LaneLifecycleModel,
): PanelFrame | null {
  if (!isRecord(raw) || typeof raw.type !== "string") {
    return null;
  }

  switch (raw.type) {
    case "panel.decision":
      if (typeof raw.sessionRef !== "string") {
        return null;
      }
      return { type: "panel.decision", sessionRef: raw.sessionRef, raw };

    case "panel.action":
      if (!isRecord(raw.action)) {
        return null;
      }
      return { type: "panel.action", action: raw.action };

    case "panel.session":
      if (!isRecord(raw.session)) {
        return null;
      }
      return { type: "panel.session", session: raw.session };

    case "panel.rules":
      if (!Array.isArray(raw.rules)) {
        return null;
      }
      return { type: "panel.rules", rules: raw.rules as readonly StandingRule[] };

    case "panel.prs":
      // Fixed Defect #21: validate with isPrLane (prs array + refreshedAtMs number).
      if (!isPrLane(raw.lane)) {
        return null;
      }
      return { type: "panel.prs", lane: raw.lane };

    case "panel.lanes":
      if (!isLaneLifecycleModel(raw.model)) {
        return null;
      }
      return { type: "panel.lanes", model: raw.model };

    default:
      return null;
  }
}
