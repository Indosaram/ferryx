// Mirrors `src-tauri/src/agent_control/outcome.rs` and the schema gate and deep-link helpers in
// `src-tauri/src/remote/machine_protocol.rs`. Inputs are untrusted wire JSON.
import {
  DEEP_LINK_PANEL_PARAM,
  DEEP_LINK_PANELS,
  DEEP_LINK_SESSION_PARAM,
  type CanonicalDeliveryState,
  type DeepLinkPanel,
  type SchemaCompatibility,
  type SchemaGate,
  type SentReceipt,
} from "./scopedContracts";

export const OPERATION_OUTCOME_UNKNOWN = "OPERATION_OUTCOME_UNKNOWN";

export function isOutcomeUnknownCode(code: string): boolean {
  return code.includes(OPERATION_OUTCOME_UNKNOWN);
}

export function unknownDeliveryState(code: string, message: string): CanonicalDeliveryState {
  return { state: "unknown", code, message, held: true };
}

/** A failure, unless its code says the outcome is unknown: then it is held, never failed. */
export function failedDeliveryState(code: string, message: string): CanonicalDeliveryState {
  return isOutcomeUnknownCode(code) ? unknownDeliveryState(code, message) : { state: "failed", code, message };
}

export function isHeldDeliveryState(state: CanonicalDeliveryState): boolean {
  return state.state === "unknown";
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function optionalString(value: unknown): value is string | undefined {
  return value === undefined || typeof value === "string";
}

function parseSentReceipt(value: unknown): SentReceipt | null {
  if (!isRecord(value) || typeof value.requestId !== "string") return null;
  if (!optionalString(value.sessionId) || !optionalString(value.runId)) return null;
  return {
    requestId: value.requestId,
    ...(value.sessionId === undefined ? {} : { sessionId: value.sessionId }),
    ...(value.runId === undefined ? {} : { runId: value.runId }),
  };
}

/** Parses one wire state; anything outside the closed taxonomy is `null`. */
export function parseCanonicalDeliveryState(value: unknown): CanonicalDeliveryState | null {
  if (!isRecord(value)) return null;
  switch (value.state) {
    case "sent": {
      const receipt = parseSentReceipt(value.receipt);
      return receipt ? { state: "sent", receipt } : null;
    }
    case "queued":
      return typeof value.reason === "string" ? { state: "queued", reason: value.reason } : null;
    case "failed":
      return typeof value.code === "string" && typeof value.message === "string"
        ? failedDeliveryState(value.code, value.message)
        : null;
    case "unknown":
      return typeof value.code === "string" && typeof value.message === "string" && value.held === true
        ? unknownDeliveryState(value.code, value.message)
        : null;
    default:
      return null;
  }
}

/** Only a major mismatch is incompatible; a fingerprint difference alone never rejects a peer. */
export function classifySchemaCompatibility(local: SchemaGate, peer: SchemaGate): SchemaCompatibility {
  if (local.schemaMajor !== undefined && peer.schemaMajor !== undefined) {
    if (local.schemaMajor !== peer.schemaMajor) return "incompatible";
    if (local.schemaFingerprint !== undefined && local.schemaFingerprint === peer.schemaFingerprint) {
      return "exact";
    }
  }
  return "compatibleSkew";
}

function isUnreserved(byte: number): boolean {
  return (byte >= 0x30 && byte <= 0x39)
    || (byte >= 0x41 && byte <= 0x5a)
    || (byte >= 0x61 && byte <= 0x7a)
    || byte === 0x2d || byte === 0x2e || byte === 0x5f || byte === 0x7e;
}

/** Percent-encodes every byte outside RFC 3986 unreserved characters, exactly as the host does. */
function encodeQueryComponent(value: string): string {
  let encoded = "";
  for (const byte of new TextEncoder().encode(value)) {
    encoded += isUnreserved(byte)
      ? String.fromCharCode(byte)
      : `%${byte.toString(16).toUpperCase().padStart(2, "0")}`;
  }
  return encoded;
}

function decodeQueryComponent(value: string): string | null {
  const bytes: number[] = [];
  for (let index = 0; index < value.length; index += 1) {
    const char = value.charCodeAt(index);
    if (char === 0x25) {
      const hex = value.slice(index + 1, index + 3);
      if (!/^[0-9A-Fa-f]{2}$/.test(hex)) return null;
      bytes.push(Number.parseInt(hex, 16));
      index += 2;
    } else if (char < 0x80) {
      bytes.push(char);
    } else {
      return null;
    }
  }
  try {
    return new TextDecoder("utf-8", { fatal: true }).decode(new Uint8Array(bytes));
  } catch {
    return null;
  }
}

export function buildDeepLink(panel: DeepLinkPanel, sessionRef: string): string {
  return `/?${DEEP_LINK_PANEL_PARAM}=${panel}&${DEEP_LINK_SESSION_PARAM}=${encodeQueryComponent(sessionRef)}`;
}

export function decisionDeepLink(sessionRef: string): string {
  return buildDeepLink("decision", sessionRef);
}

export function sessionDeepLink(sessionRef: string): string {
  return buildDeepLink("session", sessionRef);
}

/** Parses a canonical deep link; anything else is `null`. */
export function parseDeepLink(link: string): { panel: DeepLinkPanel; sessionRef: string } | null {
  if (!link.startsWith("/?")) return null;
  let panel: DeepLinkPanel | undefined;
  let sessionRef: string | undefined;
  for (const pair of link.slice(2).split("&")) {
    const at = pair.indexOf("=");
    if (at < 0) return null;
    const key = pair.slice(0, at);
    const value = pair.slice(at + 1);
    if (key === DEEP_LINK_PANEL_PARAM && panel === undefined) {
      const known = DEEP_LINK_PANELS.find((candidate) => candidate === value);
      if (!known) return null;
      panel = known;
    } else if (key === DEEP_LINK_SESSION_PARAM && sessionRef === undefined) {
      const decoded = decodeQueryComponent(value);
      if (decoded === null) return null;
      sessionRef = decoded;
    } else {
      return null;
    }
  }
  return panel && sessionRef ? { panel, sessionRef } : null;
}
