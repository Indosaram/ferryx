/**
 * Live preview of a dev server running on the paired computer.
 *
 * Only the native companion (`com.ferryx.mobile`) can show it: its Rust side opens an end-to-end
 * encrypted Noise IK stream to the computer and serves the preview from a loopback-only
 * `http://127.0.0.1:<port>` listener (`mobile/src-tauri/src/preview_proxy.rs`), which this sheet
 * frames in a sandboxed iframe. The installed web app has no such listener, so it shows the typed
 * `PREVIEW_REQUIRES_NATIVE_COMPANION` card instead and never falls back to a plaintext relay URL.
 */
import { useCallback, useEffect, useId, useRef, useState } from "react";
import { useOverlayHistory } from "./home/usePhoneNavigation";

export const PREVIEW_REQUIRES_NATIVE_COMPANION = "PREVIEW_REQUIRES_NATIVE_COMPANION";
export const PREVIEW_REQUIRES_MACHINE_SCOPE = "PREVIEW_REQUIRES_MACHINE_SCOPE";
/** The socket-ticket target the machine accepts for `/api/v1/tunnel/tcp?preview=true`. */
export const PREVIEW_FORWARD_TARGET = "/api/v1/tunnel/tcp/preview";
/** Emitted by the native side when a site needs another single-use ticket (`{ siteId }`). */
export const PREVIEW_TICKET_NEEDED_EVENT = "ferryx:preview-ticket-needed";
export const PREVIEW_IFRAME_SANDBOX = "allow-scripts allow-same-origin allow-forms allow-popups";
/** Chrome on Android launches the installed companion (or its store page) from this link. */
export const NATIVE_COMPANION_DEEP_LINK =
  "intent:#Intent;action=android.intent.action.MAIN;category=android.intent.category.LAUNCHER;package=com.ferryx.mobile;end";
const DEFAULT_PORT = 5173;

export type PreviewRuntime = "native" | "pwa";
export type PreviewAccessScope = "machine" | "mirror" | "view";

export interface PreviewMachine {
  readonly machineId: string;
  readonly sessionId: string;
  readonly enrollmentEpoch: string;
  readonly machineAttachPublicKey: string;
  readonly relayOrigin?: string | null;
  readonly directWsUrl?: string | null;
}

export interface StartedPreview {
  readonly siteId: string;
  readonly port: number;
  readonly host: string;
  readonly url: string;
}

type InvokeFn = (command: string, args?: Record<string, unknown>) => Promise<unknown>;
type ListenFn = (event: string, handler: (payload: unknown) => void) => Promise<() => void>;

export function detectPreviewRuntime(): PreviewRuntime {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window ? "native" : "pwa";
}

const LOOPBACK_ENTRY = /^http:\/\/127\.0\.0\.1:(\d{1,5})\/__ferryx_preview\/enter#t=[A-Za-z0-9_-]{16,128}$/;

/** Only the companion's own loopback entry URL may ever reach the iframe. */
export function isLoopbackPreviewUrl(url: string, port: number): boolean {
  const match = LOOPBACK_ENTRY.exec(url);
  return match !== null && Number(match[1]) === port;
}

export function parseStartedPreview(raw: unknown): StartedPreview | null {
  if (!raw || typeof raw !== "object") return null;
  const value = raw as Record<string, unknown>;
  const { siteId, port, host, url } = value;
  if (typeof siteId !== "string" || !siteId || typeof port !== "number" || !Number.isInteger(port)) return null;
  if (typeof host !== "string" || host !== `127.0.0.1:${port}` || typeof url !== "string") return null;
  return isLoopbackPreviewUrl(url, port) ? { siteId, port, host, url } : null;
}

export function isPreviewPort(value: number): boolean {
  return Number.isInteger(value) && value >= 1 && value <= 65_535;
}

export function cliTunnelCommand(machineId: string, port: number): string {
  return `ferryx-cli tunnel --host ${machineId} -L ${port}:127.0.0.1:${port}`;
}

function errorCode(error: unknown): string {
  const code = (error as { code?: unknown } | null)?.code;
  return typeof code === "string" && /^[A-Z_]{3,64}$/.test(code) ? code : "PREVIEW_FAILED";
}

function errorMessage(code: string): string {
  switch (code) {
    case "PREVIEW_TARGET_NOT_LOOPBACK":
      return "Preview only reaches 127.0.0.1 on the computer.";
    case "MACHINE_KEY_CHANGED":
      return "The computer no longer proves the key this phone pinned. Add it again with your Ferryx account before previewing.";
    case "UNAUTHENTICATED":
      return "The computer does not recognise this phone.";
    case "UNREACHABLE":
    case "TIMEOUT":
      return "The computer could not be reached.";
    case "PREVIEW_TICKET_UNAVAILABLE":
      return "The preview could not get a fresh connection ticket.";
    default:
      return "The preview could not start.";
  }
}

async function defaultInvoke(command: string, args?: Record<string, unknown>): Promise<unknown> {
  const { invoke } = await import("@tauri-apps/api/core");
  return invoke(command, args);
}

async function defaultListen(event: string, handler: (payload: unknown) => void): Promise<() => void> {
  const { listen } = await import("@tauri-apps/api/event");
  return listen(event, (message) => handler(message.payload));
}

export interface PreviewInitialRequest {
  readonly id: number;
  readonly port: number;
  readonly targetHost: "127.0.0.1" | "::1";
  readonly autoStart: boolean;
}

export interface MobileDevPreviewSheetProps {
  readonly open: boolean;
  readonly onClose: () => void;
  readonly machine: PreviewMachine | null;
  readonly accessScope: PreviewAccessScope;
  /** Mints a single-use socket ticket for {@link PREVIEW_FORWARD_TARGET}. */
  readonly mintPreviewTicket: () => Promise<string>;
  readonly initialRequest?: PreviewInitialRequest | null;
  readonly portHints?: readonly number[];
  readonly runtime?: PreviewRuntime;
  readonly invoke?: InvokeFn;
  readonly listen?: ListenFn;
}

type SheetState =
  | { readonly kind: "idle" }
  | { readonly kind: "starting" }
  | { readonly kind: "running"; readonly preview: StartedPreview }
  | { readonly kind: "failed"; readonly code: string };

export function MobileDevPreviewSheet({
  open,
  onClose,
  machine,
  accessScope,
  mintPreviewTicket,
  initialRequest = null,
  portHints = [],
  runtime,
  invoke = defaultInvoke,
  listen = defaultListen,
}: MobileDevPreviewSheetProps) {
  const titleId = useId();
  const portId = useId();
  const resolvedRuntime = runtime ?? detectPreviewRuntime();
  const [port, setPort] = useState<string>(
    String(initialRequest?.port ?? portHints[0] ?? DEFAULT_PORT),
  );
  const [targetHost, setTargetHost] = useState<"127.0.0.1" | "::1">(
    initialRequest?.targetHost ?? "127.0.0.1",
  );
  const [state, setState] = useState<SheetState>({ kind: "idle" });
  const runningSite = useRef<string | null>(null);
  const startSeqRef = useRef(0);
  const disposedRef = useRef(false);
  const openRef = useRef(open);
  openRef.current = open;
  const lastAppliedReqIdRef = useRef<number | null>(initialRequest?.id ?? null);
  const lastAutoStartedReqIdRef = useRef<number | null>(null);
  useOverlayHistory(open, onClose);
  const latest = useRef({ invoke, mintPreviewTicket });
  latest.current = { invoke, mintPreviewTicket };

  useEffect(() => {
    if (!initialRequest) {
      if (open) setTargetHost("127.0.0.1");
      return;
    }
    if (lastAppliedReqIdRef.current === initialRequest.id) return;
    lastAppliedReqIdRef.current = initialRequest.id;
    setPort(String(initialRequest.port));
    setTargetHost(initialRequest.targetHost);
  }, [initialRequest, open]);

  const stopRunning = useCallback(async () => {
    startSeqRef.current += 1;
    const siteId = runningSite.current;
    runningSite.current = null;
    if (siteId) await latest.current.invoke("preview_stop", { siteId }).catch(() => undefined);
  }, []);

  useEffect(() => {
    if (resolvedRuntime !== "native" || !open) return;
    let unlisten: (() => void) | null = null;
    let disposed = false;
    void listen(PREVIEW_TICKET_NEEDED_EVENT, (payload) => {
      const siteId = (payload as { siteId?: unknown } | null)?.siteId;
      if (typeof siteId !== "string" || siteId !== runningSite.current) return;
      void latest.current
        .mintPreviewTicket()
        .then((ticket) => latest.current.invoke("preview_supply_ticket", { siteId, ticket }))
        .catch(() => undefined);
    }).then((stop) => {
      if (disposed) stop();
      else unlisten = stop;
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [listen, open, resolvedRuntime]);

  useEffect(() => {
    if (!open) {
      void stopRunning();
      setTargetHost("127.0.0.1");
      setState({ kind: "idle" });
    }
  }, [open, stopRunning]);

  useEffect(() => {
    disposedRef.current = false;
    return () => {
      disposedRef.current = true;
      void stopRunning();
    };
  }, [stopRunning]);

  const targetPort = Number(port);
  const canStart = machine !== null && isPreviewPort(targetPort) && state.kind !== "starting";

  const start = useCallback(async (
    overridePort?: number,
    overrideTargetHost?: "127.0.0.1" | "::1",
  ) => {
    const resolvedPort = overridePort ?? targetPort;
    const resolvedHost = overrideTargetHost ?? targetHost;
    if (!machine || !isPreviewPort(resolvedPort)) return;
    await stopRunning();
    const seq = ++startSeqRef.current;
    setState({ kind: "starting" });
    try {
      const ticket = await latest.current.mintPreviewTicket();
      if (disposedRef.current || !openRef.current || startSeqRef.current !== seq) return;
      const raw = await latest.current.invoke("preview_start", {
        request: {
          machineId: machine.machineId,
          targetHost: resolvedHost,
          targetPort: resolvedPort,
          relayOrigin: machine.relayOrigin ?? null,
          sessionId: machine.sessionId,
          enrollmentEpoch: machine.enrollmentEpoch,
          pinnedMachineAttachPublicKey: machine.machineAttachPublicKey,
          previewSocketTicket: ticket,
          directWsUrl: machine.directWsUrl ?? null,
        },
      });
      const preview = parseStartedPreview(raw);
      const siteId = (raw as { siteId?: unknown } | null)?.siteId;
      // The sheet closed, unmounted, or another start superseded this one: stop the leaked site.
      if (disposedRef.current || !openRef.current || startSeqRef.current !== seq) {
        if (typeof siteId === "string") await latest.current.invoke("preview_stop", { siteId }).catch(() => undefined);
        return;
      }
      if (!preview) {
        if (typeof siteId === "string") await latest.current.invoke("preview_stop", { siteId }).catch(() => undefined);
        setState({ kind: "failed", code: "PREVIEW_FAILED" });
        return;
      }
      runningSite.current = preview.siteId;
      setState({ kind: "running", preview });
    } catch (error) {
      if (!disposedRef.current && startSeqRef.current === seq) setState({ kind: "failed", code: errorCode(error) });
    }
  }, [machine, stopRunning, targetHost, targetPort]);

  useEffect(() => {
    if (
      !open
      || resolvedRuntime !== "native"
      || accessScope !== "machine"
      || !machine
      || !initialRequest?.autoStart
      || !isPreviewPort(initialRequest.port)
      || lastAutoStartedReqIdRef.current === initialRequest.id
    ) {
      return;
    }
    lastAutoStartedReqIdRef.current = initialRequest.id;
    void start(initialRequest.port, initialRequest.targetHost);
  }, [accessScope, initialRequest, machine, open, resolvedRuntime, start]);

  const stop = useCallback(async () => {
    await stopRunning();
    setState({ kind: "idle" });
  }, [stopRunning]);

  const close = useCallback(() => {
    void stopRunning();
    onClose();
  }, [onClose, stopRunning]);

  if (!open) return null;

  const body = (() => {
    if (resolvedRuntime === "pwa") {
      return (
        <div role="status" data-testid="preview-requires-native" data-code={PREVIEW_REQUIRES_NATIVE_COMPANION} className="space-y-3 px-4 pb-6 text-sm">
          <p className="text-chat-foreground">Live preview runs in the Ferryx mobile app.</p>
          <p className="text-chat-foreground-secondary">
            Open the Ferryx app (com.ferryx.mobile) on this phone. It reaches the computer's dev server over the
            end-to-end encrypted channel; this browser never loads it through the relay.
          </p>
          <a
            href={NATIVE_COMPANION_DEEP_LINK}
            data-testid="preview-open-native"
            className="flex h-11 w-fit items-center rounded-lg bg-chat-primary px-4 text-sm font-medium text-chat-primary-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          >
            Open the Ferryx app
          </a>
          {machine ? (
            <div className="space-y-1">
              <p className="text-chat-foreground-secondary">From another computer, forward the port instead:</p>
              <code data-testid="preview-cli-command" className="block break-all rounded-lg bg-chat-surface-raised px-3 py-2 text-xs text-chat-foreground">
                {cliTunnelCommand(machine.machineId, isPreviewPort(targetPort) ? targetPort : DEFAULT_PORT)}
              </code>
            </div>
          ) : null}
          <p className="text-xs text-chat-foreground-secondary">{PREVIEW_REQUIRES_NATIVE_COMPANION}</p>
        </div>
      );
    }
    if (accessScope !== "machine") {
      return (
        <p role="status" data-testid="preview-scope-refused" data-code={PREVIEW_REQUIRES_MACHINE_SCOPE} className="px-4 pb-6 text-sm text-chat-foreground-secondary">
          Preview needs full access to this computer. This phone is paired to {accessScope === "mirror" ? "mirror" : "view"} only.
        </p>
      );
    }
    if (!machine) {
      return (
        <p role="status" className="px-4 pb-6 text-sm text-chat-foreground-secondary">
          Connect to a computer to preview its dev server.
        </p>
      );
    }
    if (state.kind === "running") {
      return (
        <div className="flex min-h-0 flex-1 flex-col gap-2 px-4 pb-4">
          <div className="flex items-center gap-2">
            <span data-testid="preview-host" className="min-w-0 flex-1 truncate font-mono text-sm text-chat-foreground-secondary">
              {state.preview.host}
            </span>
            <button
              type="button"
              onClick={() => void stop()}
              className="flex h-11 items-center rounded-lg bg-chat-surface-raised px-3 text-sm font-medium hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            >
              Stop
            </button>
          </div>
          <iframe
            title="Dev server preview"
            src={state.preview.url}
            sandbox={PREVIEW_IFRAME_SANDBOX}
            referrerPolicy="no-referrer"
            className="min-h-[60dvh] w-full flex-1 rounded-lg border border-chat-border bg-chat-surface-raised"
          />
        </div>
      );
    }
    return (
      <form
        className="space-y-3 px-4 pb-6"
        onSubmit={(event) => {
          event.preventDefault();
          void start();
        }}
      >
        <label htmlFor={portId} className="block text-sm text-chat-foreground-secondary">
          Port on the computer (127.0.0.1)
        </label>
        <div className="flex items-center gap-2">
          <input
            id={portId}
            inputMode="numeric"
            value={port}
            onChange={(event) => setPort(event.target.value.replace(/[^0-9]/g, "").slice(0, 5))}
            className="h-11 w-28 rounded-lg border border-chat-border bg-chat-surface-raised px-3 text-phone-input text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          />
          <button
            type="submit"
            disabled={!canStart}
            className="flex h-11 items-center rounded-lg bg-chat-primary px-4 text-sm font-medium text-chat-primary-foreground disabled:opacity-50 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          >
            {state.kind === "starting" ? "Starting..." : "Start preview"}
          </button>
        </div>
        {portHints.length > 0 ? (
          <div className="flex flex-wrap gap-2">
            {portHints.filter(isPreviewPort).map((hint) => (
              <button
                key={hint}
                type="button"
                onClick={() => setPort(String(hint))}
                className="flex min-h-11 items-center rounded-lg border border-chat-border px-3 text-sm hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
              >
                {hint}
              </button>
            ))}
          </div>
        ) : null}
        {state.kind === "failed" ? (
          <p role="alert" data-code={state.code} className="text-sm text-chat-foreground">
            {errorMessage(state.code)}
          </p>
        ) : null}
      </form>
    );
  })();

  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-labelledby={titleId}
      data-testid="mobile-dev-preview-sheet"
      className="fixed inset-x-0 bottom-0 z-50 flex max-h-[92dvh] flex-col rounded-t-2xl border-t border-chat-border bg-chat-surface text-chat-foreground shadow-lg"
    >
      <div className="flex items-center gap-2 px-4 pt-3 pb-2">
        <h2 id={titleId} className="min-w-0 flex-1 text-base font-semibold">Dev server preview</h2>
        <button
          type="button"
          onClick={close}
          className="flex h-11 items-center rounded-lg px-3 text-sm font-medium hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
        >
          Close
        </button>
      </div>
      {body}
    </div>
  );
}
