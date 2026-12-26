import type {
  MailBackendEvent,
  MailHandlerResult,
  MailStatus,
  MailSubscribeOptions,
  MailTransport,
} from "../mail/shellTransport";
import type { MailErrorInfo } from "../mail/app/mail_errors";
import type { MailAlertWatcher } from "../mail/mailAlerts";
import { remoteFetch, remoteFetchE2E, remoteOpenSocket } from "./relayE2E";

export interface RemoteMailTransportOptions {
  readonly baseUrl: string;
  readonly token: string;
  /**
   * When true (relay `/host/<machineId>` path), every HTTP call goes through `remoteFetchE2E`
   * so mail content and credentials can never travel over plaintext relay HTTP.
   */
  readonly requireE2E: boolean;
}

function toWireArg(value: unknown): unknown {
  return typeof value === "bigint" ? value.toString() : value;
}

function authHeaders(token: string, json = false): Record<string, string> {
  const headers: Record<string, string> = {
    Authorization: `Bearer ${token}`,
  };
  if (json) {
    headers["Content-Type"] = "application/json";
  }
  return headers;
}

function safeDownloadFilename(token: string, filename?: string): string {
  const fallback = token.split(/[\\/]/).pop()?.replace(/^[0-9a-f]{64}_/, "") || "attachment";
  return (filename && filename.trim()) || fallback;
}

async function parseErrorResponse(response: Response): Promise<{ message: string; error: MailErrorInfo }> {
  let code = response.status === 403 ? "MAIL_OWNER_ONLY" : "MAIL_FAILED";
  let message = `Mail request failed (${response.status})`;
  let details: Record<string, unknown> = {};
  try {
    const payload = (await response.json()) as {
      code?: unknown;
      error?: unknown;
      message?: unknown;
      details?: unknown;
    };
    if (typeof payload.code === "string" && payload.code.length > 0) code = payload.code;
    else if (typeof payload.error === "string" && payload.error.length > 0) code = payload.error;
    if (typeof payload.message === "string" && payload.message.length > 0) message = payload.message;
    else if (typeof payload.error === "string" && payload.error.length > 0) message = payload.error;
    if (payload.details && typeof payload.details === "object" && !Array.isArray(payload.details)) {
      details = payload.details as Record<string, unknown>;
    }
  } catch {
    // Keep status-based fallback message.
  }
  return { message, error: { code, message, details } };
}

function triggerBrowserDownload(blob: Blob, filename: string): void {
  if (typeof document === "undefined" || typeof URL === "undefined") return;
  const url = URL.createObjectURL(blob);
  const link = document.createElement("a");
  link.href = url;
  link.download = filename;
  link.rel = "noopener";
  document.body.appendChild(link);
  link.click();
  document.body.removeChild(link);
  setTimeout(() => URL.revokeObjectURL(url), 10_000);
}

/**
 * Pluggable `MailTransport` for `RemoteApp`: routes every mail RPC, attachment stream, and
 * WebSocket event feed through the owner's remote gateway (E2E Noise IK over relay, or direct
 * authenticated owner connection).
 */
export function createRemoteMailTransport(
  options: RemoteMailTransportOptions,
): MailTransport & { readonly alertWatcher: MailAlertWatcher } {
  const { baseUrl, token, requireE2E } = options;
  const doFetch = requireE2E ? remoteFetchE2E : remoteFetch;

  const downloadAttachmentBlob = async (attachmentToken: string, filename?: string): Promise<Blob> => {
    const params = new URLSearchParams({ token: attachmentToken });
    if (filename) params.set("filename", filename);
    const response = await doFetch(baseUrl, `/api/v1/mail/attachments/download?${params.toString()}`, {
      method: "GET",
      headers: authHeaders(token),
    });
    if (!response.ok) {
      const parsed = await parseErrorResponse(response);
      throw new Error(parsed.message);
    }
    return await response.blob();
  };

  const alertWatcher: MailAlertWatcher = {
    async watch(request) {
      const response = await doFetch(baseUrl, "/api/v1/mail/watcher", {
        method: "PUT",
        headers: authHeaders(token, true),
        body: JSON.stringify(request),
      });
      if (response.ok) return null;
      // A computer without the route predates mail watching.
      if (response.status === 404) return "MAIL_WATCHER_UNSUPPORTED";
      return (await parseErrorResponse(response)).error.code;
    },
    async unwatch(mailboxHandle) {
      const response = await doFetch(baseUrl, `/api/v1/mail/watcher/${encodeURIComponent(mailboxHandle)}`, {
        method: "DELETE",
        headers: authHeaders(token),
      });
      if (!response.ok) throw new Error((await parseErrorResponse(response)).message);
    },
  };

  return {
    kind: "remote",
    alertWatcher,

    async call(method: string, args: readonly unknown[]): Promise<MailHandlerResult> {
      try {
        const response = await doFetch(baseUrl, "/api/v1/mail/call", {
          method: "POST",
          headers: authHeaders(token, true),
          body: JSON.stringify({ method, args: args.map(toWireArg) }),
        });
        if (!response.ok) {
          const parsed = await parseErrorResponse(response);
          return {
            ok: false,
            resultJson: parsed.message,
            error: parsed.error,
          };
        }
        const payload = (await response.json()) as { ok?: boolean; value?: unknown };
        const value = payload?.value;
        return {
          ok: true,
          resultJson: typeof value === "string" ? value : JSON.stringify(value ?? null),
        };
      } catch (err) {
        const message = err instanceof Error ? err.message : String(err);
        const code =
          err && typeof err === "object" && "code" in err && typeof err.code === "string"
            ? err.code
            : "MAIL_UNAVAILABLE";
        return {
          ok: false,
          resultJson: message,
          error: { code, message, details: {} },
        };
      }
    },

    async status(): Promise<MailStatus> {
      try {
        const response = await doFetch(baseUrl, "/api/v1/mail/status", {
          method: "GET",
          headers: authHeaders(token),
        });
        if (!response.ok) {
          return { configured: false, opened: false };
        }
        const parsed = (await response.json()) as Partial<MailStatus>;
        return {
          configured: Boolean(parsed.configured),
          opened: Boolean(parsed.opened),
        };
      } catch {
        return { configured: false, opened: false };
      }
    },

    subscribe(listener: (event: MailBackendEvent) => void, subscribeOptions?: MailSubscribeOptions): () => void {
      let disposed = false;
      let reconnectTimer: ReturnType<typeof setTimeout> | null = null;
      let activeController: AbortController | null = null;
      let activeSocket: { close: () => void } | null = null;
      let failures = 0;
      let connectedOnce = false;

      const target = subscribeOptions?.passive
        ? "/api/v1/mail/events?passive=true"
        : "/api/v1/mail/events";

      const scheduleReconnect = () => {
        if (disposed) return;
        failures += 1;
        const delayMs = Math.min(1000 * 2 ** Math.min(failures - 1, 5), 30_000);
        reconnectTimer = setTimeout(() => {
          reconnectTimer = null;
          void connect();
        }, delayMs);
      };

      const connect = async () => {
        if (disposed) return;
        const controller = new AbortController();
        activeController = controller;
        try {
          const socket = await remoteOpenSocket(baseUrl, target, token, controller.signal);
          if (disposed) {
            try {
              socket.close();
            } catch {
              // ignore close error on teardown
            }
            return;
          }
          activeSocket = socket;
          // A socket that opens after failed attempts missed events while it was down.
          const recovering = failures > 0;
          failures = 0;

          const onMessage = (raw: unknown) => {
            if (disposed) return;
            const text =
              typeof raw === "string"
                ? raw
                : raw && typeof raw === "object" && "data" in raw && typeof (raw as { data: unknown }).data === "string"
                  ? (raw as { data: string }).data
                  : null;
            if (!text) return;
            try {
              const event = JSON.parse(text) as MailBackendEvent;
              if (event && typeof event === "object" && typeof event.kind === "string") {
                listener(event);
              }
            } catch {
              // Ignore malformed frames.
            }
          };

          const onClose = () => {
            if (activeSocket === socket) activeSocket = null;
            if (!disposed) scheduleReconnect();
          };

          const onOpen = () => {
            if ((connectedOnce || recovering) && !disposed) {
              listener({ kind: "accountsChanged", accountId: "" });
            }
            connectedOnce = true;
          };

          if (typeof WebSocket !== "undefined" && socket instanceof WebSocket) {
            socket.addEventListener("open", onOpen);
            socket.addEventListener("message", onMessage);
            socket.addEventListener("close", onClose);
            socket.addEventListener("error", () => {
              // Close handler drives reconnect.
            });
            if (socket.readyState === WebSocket.OPEN) {
              onOpen();
            }
          } else {
            const tunnelSocket = socket as {
              onmessage: ((ev: { data: string | Uint8Array }) => void) | null;
              onclose: (() => void) | null;
              onerror: (() => void) | null;
              onopen?: (() => void) | null;
              readyState?: number;
            };
            tunnelSocket.onmessage = onMessage;
            tunnelSocket.onclose = onClose;
            tunnelSocket.onerror = () => {};
            if (tunnelSocket.readyState === 1 || tunnelSocket.readyState === undefined) {
              onOpen();
            } else {
              tunnelSocket.onopen = onOpen;
            }
          }
        } catch {
          if (!disposed) scheduleReconnect();
        } finally {
          if (activeController === controller) activeController = null;
        }
      };

      void connect();

      return () => {
        disposed = true;
        if (reconnectTimer !== null) {
          clearTimeout(reconnectTimer);
          reconnectTimer = null;
        }
        activeController?.abort();
        activeController = null;
        if (activeSocket) {
          try {
            activeSocket.close();
          } catch {
            // ignore
          }
          activeSocket = null;
        }
      };
    },

    downloadAttachmentBlob,

    async openAttachment(attachmentToken: string) {
      try {
        const name = safeDownloadFilename(attachmentToken);
        const blob = await downloadAttachmentBlob(attachmentToken, name);
        triggerBrowserDownload(blob, name);
        return { ok: true, errorMsg: "" };
      } catch (err) {
        return {
          ok: false,
          errorMsg: err instanceof Error ? err.message : "Failed to download attachment",
        };
      }
    },

    async saveAttachment(attachmentToken: string, filename?: string) {
      try {
        const name = safeDownloadFilename(attachmentToken, filename);
        const blob = await downloadAttachmentBlob(attachmentToken, name);
        triggerBrowserDownload(blob, name);
        return { ok: true, errorMsg: "", savedPath: name };
      } catch (err) {
        return {
          ok: false,
          errorMsg: err instanceof Error ? err.message : "Failed to save attachment",
          savedPath: "",
        };
      }
    },
  };
}
