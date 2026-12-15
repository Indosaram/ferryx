/**
 * The phone's side of the host's headless browser routes (opened without the desktop app):
 * `POST /api/v1/browser/sessions` opens a tab, `DELETE /api/v1/browser/sessions/{id}` closes one,
 * `POST /api/v1/browser/engine/install` installs the browser engine, whose progress and outcome
 * arrive on the `/api/v1/events` socket.
 *
 * Errors are branched on their typed `code`, never on message text.
 */

export type HostRequest = (path: string, init?: RequestInit) => Promise<Response>;

export interface BrowserSessionSummary {
  browserId: string;
  title?: string;
  url?: string;
  visible?: boolean;
}

/** Every headless tab's browser id starts with this; desktop tab ids never do. */
export const HEADLESS_BROWSER_ID_PREFIX = "headless-";

/** The first engine that paints tabs off screen on macOS and Windows (Linux: ferryx.2). */
export const OFFSCREEN_ENGINE_MIN_VERSION = "156.2.0-ferryx.3";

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

function isErrorCode(token: string): boolean {
  if (token.length === 0) return false;
  for (const char of token) {
    const upper = char >= "A" && char <= "Z";
    const digit = char >= "0" && char <= "9";
    if (!upper && !digit && char !== "_") return false;
  }
  return true;
}

/**
 * Reads a refused route's body: a structured `{code, message, details}` JSON body, or the
 * gateway's `CODE: message` text. A body with neither gets `HTTP_<status>`.
 */
export function parseBrowserRouteError(status: number, body: string): BrowserRouteError {
  const text = body.trim();
  if (text.startsWith("{")) {
    try {
      const parsed = JSON.parse(text) as { code?: unknown; message?: unknown; details?: unknown };
      if (typeof parsed.code === "string" && parsed.code.length > 0) {
        return new BrowserRouteError(
          parsed.code,
          typeof parsed.message === "string" ? parsed.message : parsed.code,
          status,
          parsed.details,
        );
      }
    } catch {
      return new BrowserRouteError(`HTTP_${status}`, text, status);
    }
  }
  const colon = text.indexOf(":");
  if (colon > 0) {
    const code = text.slice(0, colon);
    if (isErrorCode(code)) {
      return new BrowserRouteError(code, text.slice(colon + 1).trim(), status);
    }
  }
  return new BrowserRouteError(`HTTP_${status}`, text || `HTTP ${status}`, status);
}

async function refusal(response: Response): Promise<BrowserRouteError> {
  return parseBrowserRouteError(response.status, await response.text().catch(() => ""));
}

/** A typed address: an address with no scheme is taken as `https://`. */
export function normalizeTabUrl(input: string): string {
  const trimmed = input.trim();
  if (trimmed.length === 0 || trimmed.includes("://")) return trimmed;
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
  const { event, payload } = message as { event?: unknown; payload?: unknown };
  if (!payload || typeof payload !== "object") return null;
  const body = payload as Record<string, unknown>;
  if (event === ENGINE_INSTALL_PROGRESS_EVENT) {
    const received = body.receivedBytes;
    const total = body.totalBytes;
    if (typeof received !== "number" || typeof total !== "number") return null;
    return { kind: "progress", receivedBytes: received, totalBytes: total };
  }
  if (event === ENGINE_INSTALL_FINISHED_EVENT) {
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
  return null;
}

export function formatDownloadSize(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "0 B";
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}
