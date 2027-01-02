/**
 * The phone's side of the host's headless browser routes (opened without the desktop app):
 * `POST /api/v1/browser/sessions` opens a tab, `DELETE /api/v1/browser/sessions/{id}` closes one,
 * `POST /api/v1/browser/engine/install` installs the browser engine, whose progress and outcome
 * arrive on the `/api/v1/events` socket, and `GET /api/v1/browser/engine` reads where it stands.
 *
 * Errors are branched on their typed `code`, never on message text.
 */

import { parseRemoteLoopbackUrl } from "../lib/remoteLoopbackLink";

export type HostRequest = (path: string, init?: RequestInit) => Promise<Response>;

export type MachineTabOwner = "desktop" | "headless" | "none";
export type MachineTabState = "live" | "asleep";

export interface BrowserSessionSummary {
  browserId: string;
  title?: string;
  url?: string;
  visible?: boolean;
  /** Shared registry tab identifier when listed by a Machine + Control peer. */
  tabId?: string;
  /** Machine identifier owning this entry. */
  machineId?: string;
  hostId?: string;
  hostLabel?: string;
  /** Local runtime owner on that machine (`"desktop"`, `"headless"`, or `"none"` when asleep). */
  owner?: MachineTabOwner;
  /** Lifecycle state on that machine (`"live"` or `"asleep"`). */
  state?: MachineTabState;
  profileId?: string;
  isAgentTab?: boolean;
}

/** Every headless tab's browser id starts with this; desktop tab ids never do. */
export const HEADLESS_BROWSER_ID_PREFIX = "headless-";

/** Advertised in `/api/v1/capabilities` when this device may open headless tabs on the host. */
export const HEADLESS_BROWSER_CAPABILITY = "browserHeadlessV1";

/**
 * Whether the phone offers its browser view: a tab is already open on the host, or the host
 * advertises headless tabs this device may open. Otherwise there is nothing to show there.
 */
export function canOpenBrowserView(
  connected: boolean,
  openTabs: number,
  capabilities: readonly string[] | undefined,
): boolean {
  return connected && (openTabs > 0 || capabilities?.includes(HEADLESS_BROWSER_CAPABILITY) === true);
}

export const ENGINE_INSTALL_PROGRESS_EVENT = "browserEngineInstallProgress";
export const ENGINE_INSTALL_FINISHED_EVENT = "browserEngineInstallFinished";

export function isHeadlessBrowserId(browserId: string): boolean {
  return browserId.startsWith(HEADLESS_BROWSER_ID_PREFIX);
}

export class BrowserRouteError extends Error {
  readonly code: string;
  readonly status: number;
  readonly details: unknown;

  constructor(code: string, message: string, status: number, details?: unknown) {
    super(message);
    this.name = "BrowserRouteError";
    this.code = code;
    this.status = status;
    this.details = details;
  }
}

/**
 * Reads a refused route's body, the gateway's structured envelope
 * `{error: {code, message, details}}`. Any other body gets `HTTP_<status>`.
 */
export function parseBrowserRouteError(status: number, body: string): BrowserRouteError {
  const fallback = new BrowserRouteError(`HTTP_${status}`, body.trim() || `HTTP ${status}`, status);
  let parsed: unknown;
  try {
    parsed = JSON.parse(body);
  } catch {
    return fallback;
  }
  const error = parsed && typeof parsed === "object" ? (parsed as { error?: unknown }).error : undefined;
  if (!error || typeof error !== "object") return fallback;
  const { code, message, details } = error as { code?: unknown; message?: unknown; details?: unknown };
  if (typeof code !== "string" || code.length === 0) return fallback;
  return new BrowserRouteError(code, typeof message === "string" ? message : code, status, details);
}

async function refusal(response: Response): Promise<BrowserRouteError> {
  return parseBrowserRouteError(response.status, await response.text().catch(() => ""));
}

const LOOPBACK_OR_IPV4_HOST =
  /^(?:(?:[a-z0-9-]+\.)*localhost|127\.0\.0\.1|0\.0\.0\.0|\[::1\]|\[::\]|\d{1,3}(?:\.\d{1,3}){3})(?::\d{1,5})?(?:[/?#]|$)/i;

/**
 * Normalizes a typed address for remote headless browsing:
 * - Loopback (`localhost`, `*.localhost`, `127.0.0.1`, `[::1]`, `0.0.0.0`, `[::]`) and IPv4
 *   literals without a scheme default to `http://`.
 * - Wildcard bind hosts (`0.0.0.0`, `[::]`) normalize to `127.0.0.1` / `[::1]`.
 * - Other scheme-less hosts default to `https://`.
 */
export function normalizeTabUrl(input: string): string {
  const trimmed = input.trim();
  if (trimmed.length === 0) return trimmed;
  if (trimmed.includes("://")) {
    const loopback = parseRemoteLoopbackUrl(trimmed);
    return loopback ? loopback.remoteUrl : trimmed;
  }
  if (LOOPBACK_OR_IPV4_HOST.test(trimmed)) {
    const withHttp = `http://${trimmed}`;
    const loopback = parseRemoteLoopbackUrl(withHttp);
    return loopback ? loopback.remoteUrl : withHttp;
  }
  return `https://${trimmed}`;
}

export async function openHeadlessTab(request: HostRequest, url: string): Promise<BrowserSessionSummary> {
  const response = await request("/api/v1/browser/sessions", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ url }),
  });
  if (!response.ok) throw await refusal(response);
  return (await response.json()) as BrowserSessionSummary;
}

/** Closes a headless tab. A tab the host no longer has counts as closed. */
export async function closeHeadlessTab(request: HostRequest, browserId: string): Promise<void> {
  const response = await request(`/api/v1/browser/sessions/${encodeURIComponent(browserId)}`, {
    method: "DELETE",
  });
  if (response.ok) return;
  const error = await refusal(response);
  if (error.code === "BROWSER_NOT_FOUND") return;
  throw error;
}

/** `installed`: the engine is already there. `started`: an install now runs on the host. */
export interface EngineInstallAnswer {
  installed: boolean;
  started: boolean;
}

export async function installBrowserEngine(request: HostRequest): Promise<EngineInstallAnswer> {
  const response = await request("/api/v1/browser/engine/install", { method: "POST" });
  if (!response.ok) throw await refusal(response);
  const body = (await response.json()) as { installed?: unknown; started?: unknown };
  return { installed: body.installed === true, started: body.started === true };
}

export type EngineInstallFrame =
  | { kind: "progress"; receivedBytes: number; totalBytes: number }
  | { kind: "finished"; ok: true }
  | { kind: "finished"; ok: false; code: string; message: string; reason: string | null };

export type EngineInstallFinished = Extract<EngineInstallFrame, { kind: "finished" }>;

/** Decodes one `/api/v1/events` frame (text or parsed) when it is about an engine install. */
export function parseEngineInstallFrame(frame: unknown): EngineInstallFrame | null {
  let message: unknown = frame;
  if (typeof frame === "string") {
    if (!frame.includes("browserEngineInstall")) return null;
    try {
      message = JSON.parse(frame);
    } catch {
      return null;
    }
  }
  if (!message || typeof message !== "object") return null;
  // The mirror's socket names a frame's kind `event`; the machine events socket names it `type`.
  const { event, type, payload } = message as { event?: unknown; type?: unknown; payload?: unknown };
  const kind = event ?? type;
  if (!payload || typeof payload !== "object") return null;
  const body = payload as Record<string, unknown>;
  if (kind === ENGINE_INSTALL_PROGRESS_EVENT) {
    const received = body.receivedBytes;
    const total = body.totalBytes;
    if (typeof received !== "number" || typeof total !== "number") return null;
    return { kind: "progress", receivedBytes: received, totalBytes: total };
  }
  if (kind === ENGINE_INSTALL_FINISHED_EVENT) return parseInstallFinished(body);
  return null;
}

/** Decodes a `browserEngineInstallFinished` payload: `{ok: true}` or `{ok: false, code, message, details}`. */
function parseInstallFinished(body: Record<string, unknown>): EngineInstallFinished {
  if (body.ok === true) return { kind: "finished", ok: true };
  const details = body.details;
  const reason =
    details && typeof details === "object" && typeof (details as { reason?: unknown }).reason === "string"
      ? (details as { reason: string }).reason
      : null;
  return {
    kind: "finished",
    ok: false,
    code: typeof body.code === "string" ? body.code : "BROWSER_ENGINE_INSTALL_FAILED",
    message: typeof body.message === "string" ? body.message : "",
    reason,
  };
}

/**
 * Where the host's engine install stands: `ready` once the engine can open tabs, `installing`
 * while an install runs, and `lastInstall` the outcome of the last install, if any.
 */
export interface EngineInstallStatus {
  ready: boolean;
  installing: boolean;
  lastInstall: EngineInstallFinished | null;
}

/**
 * Reads the install's state from the host, for a phone whose events socket dropped or never
 * carried the install's events.
 */
export async function getEngineInstallStatus(request: HostRequest): Promise<EngineInstallStatus> {
  const response = await request("/api/v1/browser/engine");
  if (!response.ok) throw await refusal(response);
  const body = (await response.json()) as { ready?: unknown; installing?: unknown; lastInstall?: unknown };
  const last = body.lastInstall;
  return {
    ready: body.ready === true,
    installing: body.installing === true,
    lastInstall: last && typeof last === "object" ? parseInstallFinished(last as Record<string, unknown>) : null,
  };
}

export function formatDownloadSize(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "0 B";
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}
