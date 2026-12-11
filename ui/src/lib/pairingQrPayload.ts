/**
 * The pairing invite a phone scans: a fragment-only URL that fits a version-12 QR code.
 *
 * Everything sensitive or routing-related lives in the URL fragment (`#v=2&...`), which a
 * browser never sends to any server, so the relay that serves the pairing page never sees
 * the pairing token, the attach key or the host's private addresses, and none of it lands in
 * server or proxy logs. The fragment carries:
 *
 * - `r`  relay URL (mandatory; the route that always works)
 * - `k`  the machine attach public key, base64url (mandatory; pins the host identity)
 * - `t`  the one-time pairing token (mandatory)
 * - `ts` one tailnet origin, `m` one mDNS `.local` origin, `l` up to two LAN origins (optional)
 *
 * The size budget is the actual QR version the `qrcode` encoder picks at error correction
 * level M, never a guessed byte count. Optional hints are dropped in a fixed order until the
 * code is at most version 12; the mandatory core is never dropped, and a core that alone is
 * too large fails with `QR_PAYLOAD_TOO_LARGE` instead of producing a bigger code.
 */
import QRCode from "qrcode";

import { normalizeDirectCandidateOrigin, normalizeMdnsCandidateOrigin } from "./directPathUpgrade";

export const PAIRING_QR_FRAGMENT_VERSION = "2";
export const PAIRING_QR_MAX_VERSION = 12;
export const PAIRING_QR_ERROR_CORRECTION_LEVEL = "M";
/** A published route older than this is dropped before any fresh one. */
export const DEFAULT_PAIRING_ROUTE_STALE_AFTER_MS = 10 * 60_000;
export const MAX_PAIRING_LAN_HINTS = 2;
/** QR codes stop at version 40; anything the encoder cannot fit reports as this. */
const OVERFLOW_VERSION = 41;
const MAX_TOKEN_LENGTH = 256;

/** Keys the fragment owns; the page URL's query may not carry any of them. */
const RESERVED_KEYS = ["v", "r", "k", "t", "ts", "m", "l"] as const;

export type PairingRouteHintKind = "tailnet" | "mdns" | "lan";

export interface PairingRouteHint {
  kind: PairingRouteHintKind;
  origin: string;
  /** When the host last observed this route; older than `staleAfterMs` counts as stale. */
  observedAtMs?: number;
}

export interface PairingQrInput {
  /** The pairing page the phone opens. Its query must not carry any fragment key. */
  pageUrl: string;
  relayUrl: string;
  attachPublicKey: string;
  pairingToken: string;
  hints?: readonly PairingRouteHint[];
  nowMs?: number;
  staleAfterMs?: number;
}

/** Why an optional hint was removed, in the order removals are tried. */
export type PairingQrDropStep = "duplicates" | "stale" | "secondLan" | "firstLan" | "mdns" | "tailnet";

export const PAIRING_QR_DROP_ORDER: readonly PairingQrDropStep[] = [
  "duplicates", "stale", "secondLan", "firstLan", "mdns", "tailnet",
];

export interface PairingQrIncludedHints {
  tailnet?: string;
  mdns?: string;
  lan: string[];
}

export type PairingQrResult =
  | {
    ok: true;
    url: string;
    fragment: string;
    version: number;
    hints: PairingQrIncludedHints;
    /** Supplied hints not in the code (invalid, over the per-kind cap, or dropped for size). */
    omittedHintCount: number;
    droppedSteps: PairingQrDropStep[];
  }
  | { ok: false; code: "QR_PAYLOAD_TOO_LARGE"; version: number }
  | { ok: false; code: "INVALID_PAIRING_INPUT"; field: "pageUrl" | "relayUrl" | "attachPublicKey" | "pairingToken" };

/** The QR version the shared encoder picks for `text` at level M. */
export function measurePairingQrVersion(text: string): number {
  try {
    return QRCode.create(text, { errorCorrectionLevel: PAIRING_QR_ERROR_CORRECTION_LEVEL }).version;
  } catch {
    return OVERFLOW_VERSION;
  }
}

/** An http(s)/ws(s) relay URL without credentials, query or fragment; trailing slashes dropped. */
export function normalizePairingRelayUrl(value: unknown): string | null {
  if (typeof value !== "string") return null;
  try {
    const url = new URL(value.trim());
    if (!["http:", "https:", "ws:", "wss:"].includes(url.protocol)) return null;
    if (url.username || url.password || url.search || url.hash || !url.host) return null;
    return `${url.protocol}//${url.host}${url.pathname.replace(/\/+$/, "")}`;
  } catch {
    return null;
  }
}

/** A 32-byte attach key in base64 or base64url, returned as unpadded base64url. */
export function normalizeAttachPublicKey(value: unknown): string | null {
  if (typeof value !== "string") return null;
  const key = value.trim().replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
  return /^[A-Za-z0-9_-]{43}$/.test(key) ? key : null;
}

function normalizeToken(value: unknown): string | null {
  if (typeof value !== "string") return null;
  const token = value.trim();
  return token.length > 0 && token.length <= MAX_TOKEN_LENGTH && !/\s/.test(token) ? token : null;
}

function isTailnetHost(hostname: string): boolean {
  const match = /^100\.(\d+)\./.exec(hostname);
  return match !== null && Number(match[1]) >= 64 && Number(match[1]) <= 127;
}

/** Validates one route hint origin for its kind; `null` for anything else. */
export function normalizePairingRouteOrigin(kind: PairingRouteHintKind, value: unknown): string | null {
  if (kind === "mdns") return normalizeMdnsCandidateOrigin(value);
  const origin = normalizeDirectCandidateOrigin(value);
  if (!origin) return null;
  const host = new URL(origin).hostname;
  if (host === "localhost" || host === "[::1]" || host.startsWith("127.")) return null;
  return kind === "tailnet" ? (isTailnetHost(host) ? origin : null) : (isTailnetHost(host) ? null : origin);
}

function encodeValue(value: string): string {
  // ':' and '/' are legal in a fragment; leaving them literal keeps the code smaller.
  return encodeURIComponent(value).replace(/%3A/gi, ":").replace(/%2F/gi, "/");
}

interface Slot {
  key: "ts" | "m" | "l";
  step: "tailnet" | "mdns" | "firstLan" | "secondLan";
  origin: string;
  observedAtMs?: number;
}

function buildFragment(core: { r: string; k: string; t: string }, slots: readonly Slot[]): string {
  const parts = [
    `v=${PAIRING_QR_FRAGMENT_VERSION}`,
    `r=${encodeValue(core.r)}`,
    `k=${encodeValue(core.k)}`,
    `t=${encodeValue(core.t)}`,
  ];
  for (const key of ["ts", "m", "l"] as const) {
    for (const slot of slots) if (slot.key === key) parts.push(`${key}=${encodeValue(slot.origin)}`);
  }
  return parts.join("&");
}

/**
 * Builds the pairing invite URL, dropping optional hints in `PAIRING_QR_DROP_ORDER` until the
 * code fits version 12 at level M. Never drops `r`, `k` or `t`.
 */
export function buildPairingQrPayload(input: PairingQrInput): PairingQrResult {
  let page: URL;
  try {
    page = new URL(input.pageUrl);
  } catch {
    return { ok: false, code: "INVALID_PAIRING_INPUT", field: "pageUrl" };
  }
  if (!["http:", "https:"].includes(page.protocol) || page.username || page.password
    || RESERVED_KEYS.some((key) => page.searchParams.has(key))) {
    return { ok: false, code: "INVALID_PAIRING_INPUT", field: "pageUrl" };
  }
  page.hash = "";
  const relay = normalizePairingRelayUrl(input.relayUrl);
  if (!relay) return { ok: false, code: "INVALID_PAIRING_INPUT", field: "relayUrl" };
  const key = normalizeAttachPublicKey(input.attachPublicKey);
  if (!key) return { ok: false, code: "INVALID_PAIRING_INPUT", field: "attachPublicKey" };
  const token = normalizeToken(input.pairingToken);
  if (!token) return { ok: false, code: "INVALID_PAIRING_INPUT", field: "pairingToken" };

  const supplied = input.hints ?? [];
  const pick = (kind: PairingRouteHintKind, limit: number) => supplied
    .filter((hint) => hint.kind === kind)
    .map((hint) => ({ origin: normalizePairingRouteOrigin(kind, hint.origin), observedAtMs: hint.observedAtMs }))
    .filter((hint): hint is { origin: string; observedAtMs: number | undefined } => hint.origin !== null)
    .slice(0, limit);
  const tailnet = pick("tailnet", 1);
  const mdns = pick("mdns", 1);
  const lan = pick("lan", MAX_PAIRING_LAN_HINTS);
  let slots: Slot[] = [
    ...tailnet.map((hint): Slot => ({ key: "ts", step: "tailnet", ...hint })),
    ...mdns.map((hint): Slot => ({ key: "m", step: "mdns", ...hint })),
    ...lan.map((hint, index): Slot => ({ key: "l", step: index === 0 ? "firstLan" : "secondLan", ...hint })),
  ];

  const core = { r: relay, k: key, t: token };
  const base = page.toString();
  const render = () => {
    const fragment = buildFragment(core, slots);
    const url = `${base}#${fragment}`;
    return { fragment, url, version: measurePairingQrVersion(url) };
  };

  const nowMs = input.nowMs ?? Date.now();
  const staleAfterMs = input.staleAfterMs ?? DEFAULT_PAIRING_ROUTE_STALE_AFTER_MS;
  const removals: Record<PairingQrDropStep, (current: Slot[]) => Slot[]> = {
    duplicates: (current) => {
      const seen = new Set<string>([relay]);
      return current.filter((slot) => {
        if (seen.has(slot.origin)) return false;
        seen.add(slot.origin);
        return true;
      });
    },
    stale: (current) => current.filter((slot) => slot.observedAtMs === undefined
      || !Number.isFinite(slot.observedAtMs) || nowMs - slot.observedAtMs <= staleAfterMs),
    secondLan: (current) => dropLan(current, 1),
    firstLan: (current) => dropLan(current, 0),
    mdns: (current) => current.filter((slot) => slot.key !== "m"),
    tailnet: (current) => current.filter((slot) => slot.key !== "ts"),
  };

  let rendered = render();
  const droppedSteps: PairingQrDropStep[] = [];
  for (const step of PAIRING_QR_DROP_ORDER) {
    if (rendered.version <= PAIRING_QR_MAX_VERSION) break;
    const next = removals[step](slots);
    if (next.length === slots.length) continue;
    slots = next;
    droppedSteps.push(step);
    rendered = render();
  }
  if (rendered.version > PAIRING_QR_MAX_VERSION) {
    return { ok: false, code: "QR_PAYLOAD_TOO_LARGE", version: rendered.version };
  }
  const included: PairingQrIncludedHints = { lan: [] };
  for (const slot of slots) {
    if (slot.key === "ts") included.tailnet = slot.origin;
    else if (slot.key === "m") included.mdns = slot.origin;
    else included.lan.push(slot.origin);
  }
  return {
    ok: true,
    url: rendered.url,
    fragment: rendered.fragment,
    version: rendered.version,
    hints: included,
    omittedHintCount: supplied.length - slots.length,
    droppedSteps,
  };
}

/** Removes the LAN hint at `position` (0 = first, 1 = second) among the remaining LAN hints. */
function dropLan(slots: readonly Slot[], position: number): Slot[] {
  const lanIndexes = slots.flatMap((slot, index) => (slot.key === "l" ? [index] : []));
  const target = lanIndexes[position];
  return target === undefined ? [...slots] : slots.filter((_slot, index) => index !== target);
}

export interface PairingQrFragment {
  relayUrl: string;
  attachPublicKey: string;
  pairingToken: string;
  tailnetOrigin?: string;
  mdnsOrigin?: string;
  lanOrigins: string[];
  /** Optional hints present but refused (unsafe or malformed origins, or over the cap). */
  rejectedHintCount: number;
}

export type PairingQrFragmentParseResult =
  | { ok: true; payload: PairingQrFragment }
  | { ok: false; code: "INVALID_PAIRING_FRAGMENT"; reason: string };

/**
 * Parses `location.hash` from a pairing invite. Refuses a fragment that hides a query string,
 * lacks a mandatory field, repeats one, or names an unknown version. Unsafe optional route
 * origins are dropped and counted, never returned.
 */
export function parsePairingQrFragment(hash: string): PairingQrFragmentParseResult {
  const fail = (reason: string): PairingQrFragmentParseResult => ({ ok: false, code: "INVALID_PAIRING_FRAGMENT", reason });
  const body = hash.startsWith("#") ? hash.slice(1) : hash;
  if (body.length === 0) return fail("empty");
  if (body.includes("?")) return fail("query-string");
  const params = new URLSearchParams(body);
  for (const key of ["v", "r", "k", "t", "ts", "m"]) {
    if (params.getAll(key).length > 1) return fail(`duplicate-${key}`);
  }
  if (params.get("v") !== PAIRING_QR_FRAGMENT_VERSION) return fail("version");
  const relayUrl = normalizePairingRelayUrl(params.get("r"));
  if (!relayUrl) return fail("relay");
  const attachPublicKey = normalizeAttachPublicKey(params.get("k"));
  if (!attachPublicKey) return fail("attach-key");
  const pairingToken = normalizeToken(params.get("t"));
  if (!pairingToken) return fail("token");

  let rejectedHintCount = 0;
  const optional = (kind: PairingRouteHintKind, raw: string | null): string | undefined => {
    if (raw === null) return undefined;
    const origin = normalizePairingRouteOrigin(kind, raw);
    if (!origin) rejectedHintCount += 1;
    return origin ?? undefined;
  };
  const tailnetOrigin = optional("tailnet", params.get("ts"));
  const mdnsOrigin = optional("mdns", params.get("m"));
  const lanOrigins: string[] = [];
  for (const raw of params.getAll("l")) {
    const origin = lanOrigins.length < MAX_PAIRING_LAN_HINTS ? normalizePairingRouteOrigin("lan", raw) : null;
    if (origin && !lanOrigins.includes(origin)) lanOrigins.push(origin);
    else rejectedHintCount += 1;
  }
  return {
    ok: true,
    payload: { relayUrl, attachPublicKey, pairingToken, tailnetOrigin, mdnsOrigin, lanOrigins, rejectedHintCount },
  };
}
