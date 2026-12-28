/**
 * Remote Browser Handoff API & Event Parser (`browserHandoffV1`).
 *
 * Bridges mobile/remote UI to the gateway's dedicated browser handoff wire routes:
 * - `POST /api/v1/browser/{browserId}/request-help`
 * - `POST /api/v1/browser/{browserId}/done-handoff`
 * - `GET  /api/v1/browser/{browserId}/handoff-status`
 *
 * Returns a typed `BrowserRouteError("CAPABILITY_UNSUPPORTED", ...)` when targeting an older
 * paired host that does not advertise `browserHandoffV1` in `/api/v1/capabilities`.
 */

import {
  BrowserRouteError,
  parseBrowserRouteError,
  type HostRequest,
} from "./headlessBrowserApi";

export const BROWSER_HANDOFF_CAPABILITY = "browserHandoffV1";
export const BROWSER_HANDOFF_CHANGED_EVENT = "browserHandoffChanged";
export const CAPABILITY_UNSUPPORTED_CODE = "CAPABILITY_UNSUPPORTED";

export type BrowserHandoffStatus = "idle" | "pending" | "completed" | "cancelled";
export type BrowserHandoffOutcome = "complete" | "cancel";

export interface BrowserHandoffRecord {
  requestId: string;
  browserId: string;
  status: BrowserHandoffStatus;
  reason?: string;
  title?: string;
  url?: string;
  agentControlled: boolean;
  requestedAtMs: number;
  updatedAtMs: number;
  resolvedBy?: string;
}

export function supportsBrowserHandoff(capabilities: readonly string[] | undefined): boolean {
  return capabilities?.includes(BROWSER_HANDOFF_CAPABILITY) === true;
}

function assertCapabilitySupported(capabilities: readonly string[] | undefined): void {
  if (capabilities !== undefined && !supportsBrowserHandoff(capabilities)) {
    throw new BrowserRouteError(
      CAPABILITY_UNSUPPORTED_CODE,
      `Paired host does not support ${BROWSER_HANDOFF_CAPABILITY}`,
      501,
    );
  }
}

async function parseRecordOrThrow(response: Response): Promise<BrowserHandoffRecord> {
  if (!response.ok) {
    const body = await response.text().catch(() => "");
    throw parseBrowserRouteError(response.status, body);
  }
  const data = (await response.json()) as BrowserHandoffRecord;
  return data;
}

export async function requestBrowserHelp(
  request: HostRequest,
  browserId: string,
  reason: string,
  capabilities?: readonly string[],
): Promise<BrowserHandoffRecord> {
  assertCapabilitySupported(capabilities);
  const trimmedId = browserId.trim();
  const trimmedReason = reason.trim();
  if (!trimmedId || !trimmedReason) {
    throw new BrowserRouteError("INVALID_PARAMS", "browserId and reason are required", 400);
  }
  const response = await request(
    `/api/v1/browser/${encodeURIComponent(trimmedId)}/request-help`,
    {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ reason: trimmedReason }),
    },
  );
  return parseRecordOrThrow(response);
}

export async function doneBrowserHandoff(
  request: HostRequest,
  browserId: string,
  outcome: BrowserHandoffOutcome = "complete",
  capabilities?: readonly string[],
): Promise<BrowserHandoffRecord> {
  assertCapabilitySupported(capabilities);
  const trimmedId = browserId.trim();
  if (!trimmedId) {
    throw new BrowserRouteError("INVALID_PARAMS", "browserId is required", 400);
  }
  const response = await request(
    `/api/v1/browser/${encodeURIComponent(trimmedId)}/done-handoff`,
    {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ outcome }),
    },
  );
  return parseRecordOrThrow(response);
}

export async function getBrowserHandoffStatus(
  request: HostRequest,
  browserId: string,
  capabilities?: readonly string[],
): Promise<BrowserHandoffRecord> {
  assertCapabilitySupported(capabilities);
  const trimmedId = browserId.trim();
  if (!trimmedId) {
    throw new BrowserRouteError("INVALID_PARAMS", "browserId is required", 400);
  }
  const response = await request(
    `/api/v1/browser/${encodeURIComponent(trimmedId)}/handoff-status`,
    { method: "GET" },
  );
  return parseRecordOrThrow(response);
}

/**
 * Parses a `browserHandoffChanged` frame from either the mirror socket (`{ event, payload }`)
 * or the machine event socket (`{ type, payload }`).
 */
export function parseBrowserHandoffFrame(frame: unknown): BrowserHandoffRecord | null {
  if (!frame || typeof frame !== "object") return null;
  const obj = frame as { event?: unknown; type?: unknown; payload?: unknown };
  const name = typeof obj.event === "string" ? obj.event : typeof obj.type === "string" ? obj.type : null;
  if (name !== BROWSER_HANDOFF_CHANGED_EVENT) return null;
  const payload = obj.payload;
  if (!payload || typeof payload !== "object") return null;
  const rec = payload as Partial<BrowserHandoffRecord>;
  if (typeof rec.browserId !== "string" || rec.browserId.trim().length === 0) return null;
  const status = rec.status;
  if (status !== "idle" && status !== "pending" && status !== "completed" && status !== "cancelled") {
    return null;
  }
  return {
    requestId: typeof rec.requestId === "string" ? rec.requestId : "",
    browserId: rec.browserId,
    status,
    reason: typeof rec.reason === "string" ? rec.reason : undefined,
    title: typeof rec.title === "string" ? rec.title : undefined,
    url: typeof rec.url === "string" ? rec.url : undefined,
    agentControlled: Boolean(rec.agentControlled),
    requestedAtMs: typeof rec.requestedAtMs === "number" ? rec.requestedAtMs : 0,
    updatedAtMs: typeof rec.updatedAtMs === "number" ? rec.updatedAtMs : 0,
    resolvedBy: typeof rec.resolvedBy === "string" ? rec.resolvedBy : undefined,
  };
}
