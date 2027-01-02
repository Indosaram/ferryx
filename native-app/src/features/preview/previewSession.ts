// One dev server of the computer, shown on this phone through the loopback proxy of the Rust core.
import { ConnectionError } from "../../connection/faults";
import { type Computer, textOf } from "./computer";
import type { ProxyRoute } from "./proxyRoute";

export const DEFAULT_PORT = 5173;
const TICKET_PATH = "/api/v1/socket-ticket";
const FORWARD_TARGET = "/api/v1/tunnel/tcp/preview";
const ENTRY = /^http:\/\/127\.0\.0\.1:(\d{1,5})\/__ferryx_preview\/enter#t=[A-Za-z0-9_-]{16,128}$/;

export const isPort = (value: number): boolean => Number.isInteger(value) && value >= 1 && value <= 65_535;

export type StartedSite = Readonly<{ siteId: string; origin: string; url: string }>;
export type PreviewCode =
  | "VIEW_ONLY"
  | "TARGET_NOT_LOOPBACK"
  | "MACHINE_KEY_CHANGED"
  | "UNAUTHENTICATED"
  | "UNREACHABLE"
  | "TICKET_UNAVAILABLE"
  | "NO_ROUTE"
  | "BIND_FAILED"
  | "FAILED";

export class PreviewFailure extends Error {
  override readonly name = "PreviewFailure";
  constructor(
    readonly code: PreviewCode,
    override readonly cause?: unknown,
  ) {
    super(code);
  }
}

export interface PreviewCore {
  startPreview(
    request: ProxyRoute & { targetHost: string; targetPort: number; previewSocketTicket: string },
    events: { ticketNeeded(siteId: string): void },
  ): Promise<{ siteId: string; port: number; url: string }>;
  stopPreview(siteId: string): Promise<unknown>;
  supplyPreviewTicket(siteId: string, ticket: string): Promise<void>;
}

/** The library is loaded with the first preview; Jest has none. */
export function rustPreviews(): PreviewCore {
  const { bindings } = require("../../../modules/ferryx-core/src") as typeof import("../../../modules/ferryx-core/src");
  return bindings;
}

type PreviewPorts = Pick<Computer, "send" | "proxyRoute">;

const isRecord = (value: unknown): value is Record<string, unknown> => typeof value === "object" && value !== null;

/** A single-use pass for one connection of the proxy. The computer checks here whether the phone may. */
async function ticket(send: Computer["send"], signal?: AbortSignal): Promise<string> {
  const answer = await send(TICKET_PATH, { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ target: FORWARD_TARGET }), signal });
  if (answer.status === 403) throw new PreviewFailure("VIEW_ONLY");
  const body: unknown = answer.status === 200 ? JSON.parse(textOf(answer.body)) : null;
  if (!isRecord(body) || typeof body.ticket !== "string" || body.ticket === "") throw new PreviewFailure("TICKET_UNAVAILABLE");
  return body.ticket;
}

const CODES: Readonly<Record<string, PreviewCode>> = {
  TargetNotLoopback: "TARGET_NOT_LOOPBACK",
  TicketUnavailable: "TICKET_UNAVAILABLE",
  BindFailed: "BIND_FAILED",
  MachineKeyChanged: "MACHINE_KEY_CHANGED",
  Unauthenticated: "UNAUTHENTICATED",
  Unreachable: "UNREACHABLE",
  Timeout: "UNREACHABLE",
  HandshakeFailed: "UNREACHABLE",
  MACHINE_KEY_CHANGED: "MACHINE_KEY_CHANGED",
  MEDIA_ROUTE_UNAVAILABLE: "NO_ROUTE",
  MACHINE_OFFLINE: "UNREACHABLE",
  REPAIR_REQUIRED: "UNAUTHENTICATED",
  UNAUTHORIZED: "UNAUTHENTICATED",
};

/** Errors of the core carry a tag, and the one of a tunnel sits inside the one of a preview. */
export function failureOf(error: unknown): PreviewFailure {
  if (error instanceof PreviewFailure) return error;
  if (error instanceof ConnectionError) return new PreviewFailure(CODES[error.code] ?? "UNREACHABLE", error);
  const tag = isRecord(error) ? error.tag : undefined;
  const inner: unknown = isRecord(error) && Array.isArray(error.inner) ? error.inner[0] : undefined;
  const name = tag === "Upstream" && isRecord(inner) ? inner.tag : tag;
  return new PreviewFailure((typeof name === "string" && CODES[name]) || "FAILED", error);
}

export type Site = Readonly<{ started: Promise<StartedSite>; stop: () => void }>;

/** Starts a site. `stop` also ends one that is still starting, as soon as it has started. */
export function openSite({ send, proxyRoute }: PreviewPorts, core: PreviewCore, port: number): Site {
  const abort = new AbortController();
  const { signal } = abort;
  const end = (siteId: string) =>
    void core.stopPreview(siteId).catch((error: unknown) => console.warn("the preview did not stop", error));

  const start = async (): Promise<StartedSite> => {
    const [route, previewSocketTicket] = await Promise.all([proxyRoute(signal), ticket(send, signal)]);
    signal.throwIfAborted();
    const events = {
      ticketNeeded(siteId: string) {
        if (signal.aborted) return;
        // Without an answer the proxy gives up by itself and the page shows its own error.
        ticket(send, signal)
          .then((fresh) => core.supplyPreviewTicket(siteId, fresh))
          .catch((error: unknown) => !signal.aborted && console.warn("the preview got no new ticket", error));
      },
    };
    const site = await core.startPreview({ ...route, targetHost: "127.0.0.1", targetPort: port, previewSocketTicket }, events);
    const entry = ENTRY.exec(site.url);
    if (signal.aborted || Number(entry?.[1]) !== site.port) {
      end(site.siteId);
      signal.throwIfAborted();
      throw new PreviewFailure("FAILED");
    }
    signal.addEventListener("abort", () => end(site.siteId), { once: true });
    return { siteId: site.siteId, url: site.url, origin: new URL(site.url).origin };
  };
  return {
    started: start().catch((error: unknown) => {
      throw failureOf(error);
    }),
    stop: () => abort.abort(),
  };
}
