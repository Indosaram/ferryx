/**
 * RemoteBrowserWorkspace Component (§4.4, §4.5, Phase 6)
 *
 * Full composition view wrapping useRemoteBrowser, useRemoteBrowserDriver,
 * and RemoteBrowser. Wires controls, mainframe point click, and mobile IME handling.
 */

import React, { useCallback, useEffect, useRef, useState } from "react";
import { ChevronLeft, Download, Globe, Keyboard, X } from "lucide-react";
import {
  BROWSER_FOCUS_RING,
  RemoteBrowser,
  useCoarsePointer,
  type RemoteBrowserPointClickEvent,
} from "./RemoteBrowser";
import { RemoteBrowserControls } from "./RemoteBrowserControls";
import { reconcileMapRevision, type BrowserSubscribeOptions } from "./browserProtocol";
import { createRemoteInputQueue } from "./remoteInputQueue";
import { useRemoteBrowser, type UseRemoteBrowserOptions } from "./useRemoteBrowser";
import { useRemoteBrowserDriver } from "./useRemoteBrowserDriver";
import { ErrorNote } from "../components/ui/ErrorNote";
import {
  errorDetail,
  isHostUnknownError,
  plainError,
  userFacingError,
} from "../lib/userFacingError";
import {
  BrowserRouteError,
  formatDownloadSize,
  getEngineInstallStatus,
  installBrowserEngine,
  normalizeTabUrl,
  openHeadlessTab,
  parseEngineInstallFrame,
  type BrowserSessionSummary,
  type HostRequest,
} from "./headlessBrowserApi";

export interface RemoteBrowserWorkspaceProps {
  baseUrl: string;
  browserId: string;
  deviceToken: string;
  options?: BrowserSubscribeOptions;
  capabilities?: {
    supportedCommands?: string[];
    browserAvailable?: boolean;
    pointClickSupported?: boolean;
  };
  onBack?: () => void;
  /** Closes this tab on the host; offered for tabs the phone can close (headless tabs). */
  onCloseTab?: () => Promise<void>;
  openSocket?: UseRemoteBrowserOptions["openSocket"];
  /** A mouse and keyboard drive the page directly, taking control on first use. */
  directInput?: boolean;
  onTitle?: (title: string) => void;
  className?: string;
}

// The remote page tracks the highest fill revision per element (`__ferryx_tracked_revision`) and refuses
// anything older. A per-mount counter restarts at 1 and would be refused after a remount, so revisions
// come from one module-level, strictly increasing, clock-seeded counter shared by every mount.
let lastImeRevision = 0;
function nextImeRevision(): number {
  lastImeRevision = Math.max(lastImeRevision + 1, Date.now());
  return lastImeRevision;
}

function isImeConfirmingKey(e: React.KeyboardEvent, composing: boolean): boolean {
  return composing || e.nativeEvent.isComposing || e.keyCode === 229;
}

function pageLabel(title: string | undefined, url: string | undefined): string {
  const trimmedTitle = title?.trim();
  if (trimmedTitle) return trimmedTitle;
  if (url) {
    try {
      return new URL(url).host || "Browser";
    } catch {
      return "Browser";
    }
  }
  return "Browser";
}

export const RemoteBrowserWorkspace: React.FC<RemoteBrowserWorkspaceProps> = ({
  baseUrl,
  browserId,
  deviceToken,
  options,
  capabilities,
  onBack,
  onCloseTab,
  openSocket,
  directInput = false,
  onTitle,
  className = "",
}) => {
  const phone = useCoarsePointer();
  // 1. Screencast viewer stream
  const session = useRemoteBrowser({
    baseUrl,
    browserId,
    deviceToken,
    options,
    openSocket,
  });

  const {
    frame,
    browserState,
    hello,
    error: browserError,
    client,
    subscriptionId,
  } = session;

  const pageTitle = browserState?.title?.trim();
  useEffect(() => {
    if (pageTitle) onTitle?.(pageTitle);
  }, [pageTitle, onTitle]);

  // Extract browser identity guards for command dispatcher
  // No invented instance/epoch fallbacks: a missing identity must make the driver's guard checks refuse the command.
  const browserInstanceId =
    frame?.metadata.browserInstanceId ?? hello?.browserInstanceId ?? null;
  const desktopEpoch =
    frame?.metadata.desktopEpoch ?? hello?.desktopEpoch ?? null;
  const frameGeneration = frame?.metadata.documentGeneration;
  const stateGeneration = browserState?.documentGeneration;
  const documentGeneration = frameGeneration && stateGeneration
    ? (BigInt(frameGeneration) > BigInt(stateGeneration) ? frameGeneration : stateGeneration)
    : frameGeneration ?? stateGeneration ?? "1";
  const viewportRevision = frame?.metadata.viewportRevision;

  // Track snapshotId and mapRevision (reconciled to decimal string)
  const [workspaceSnapshotId, setWorkspaceSnapshotId] = useState<string | null>(
    browserState?.snapshotId ?? null
  );
  const [workspaceMapRevision, setWorkspaceMapRevision] = useState<string | null>(
    reconcileMapRevision(browserState?.mapRevision) ?? null
  );

  useEffect(() => {
    if (browserState?.snapshotId) {
      setWorkspaceSnapshotId(browserState.snapshotId);
    }
    if (browserState?.mapRevision !== undefined) {
      setWorkspaceMapRevision(reconcileMapRevision(browserState.mapRevision) ?? null);
    }
  }, [browserState?.snapshotId, browserState?.mapRevision]);

  // 2. Remote driver lifecycle hook
  const driver = useRemoteBrowserDriver({
    client,
    browserId,
    subscriptionId,
    browserInstanceId,
    desktopEpoch,
    documentGeneration,
    viewportRevision,
    snapshotId: workspaceSnapshotId ?? browserState?.snapshotId,
    mapRevision: workspaceMapRevision ?? reconcileMapRevision(browserState?.mapRevision),
  });

  // Capability check for mainframe point click
  const canPointClick = Boolean(
    hello?.supportedCommands?.includes("click") ||
      capabilities?.supportedCommands?.includes("click") ||
      capabilities?.pointClickSupported
  );
  const [pointClickEnabled, setPointClickEnabled] = useState(true);
  // "show" brings a page the computer hid forward; a host without it never gets the button.
  const canShowOnComputer = Boolean(
    hello?.supportedCommands?.includes("show") || capabilities?.supportedCommands?.includes("show"),
  );

  // Mobile IME handling state
  const [imeText, setImeText] = useState("");
  const composingRef = useRef(false);
  const [imeTargetRef, setImeTargetRef] = useState("active");
  const [showImeBar, setShowImeBar] = useState(false);

  // Revision-Keyed Submission Queue for IME (R4-12, R5-13)
  interface ImeSubmissionRecord {
    revision: number;
    submittedChunk: string;
    fullValue: string;
    targetRef: string;
    queueKey: string;
    completed: boolean;
    superseded?: boolean;
    executing?: boolean;
  }
  const pendingImeSubmissionsRef = useRef<ImeSubmissionRecord[]>([]);
  // Text the remote field already holds per (target, lease). The fill command replaces the whole field value,
  // so every fill must carry committed + still-unsubmitted text, never just the unsubmitted tail.
  const committedImeRef = useRef<Map<string, string>>(new Map());
  const [imeError, setImeError] = useState<Error | null>(null);
  const [actionError, setActionError] = useState<Error | null>(null);
  const surfaceAction = (action: Promise<unknown>) => {
    setActionError(null);
    action.catch((err: unknown) => {
      setActionError(err instanceof Error ? err : new Error(String(err)));
    });
  };
  const runPageAction = (action: () => Promise<unknown>) =>
    surfaceAction(directInput && driver.driverState === "viewing" ? driver.claim().then(action) : action());
  // Per (target, lease) latest queued revision tracking (R5-13)
  const latestQueuedRevRef = useRef<Map<string, number>>(new Map());

  // Wire point click with normalized (u, v) coordinates when in driving mode
  const handlePointClick = (point: RemoteBrowserPointClickEvent) => {
    if (!canPointClick || !pointClickEnabled) return;
    // Text typed before a click belongs to the old field, text typed after it to the clicked one.
    if (directInput) return inputQueue.run(async () => ((await takeControl()) ? clickPoint(onLatestFrame(point)) : undefined));
    if (driver.driverState === "driving") return clickPoint(point);
  };
  const supportsInput = ["scroll", "insertText"].every((command) => hello?.supportedCommands?.includes(command));
  const driverRef = useRef(driver);
  driverRef.current = driver;
  /** Claims the page when nobody drives it; false when someone else does. */
  const takeControl = async () => {
    const { driverState, claim } = driverRef.current;
    if (driverState === "viewing") await claim();
    return driverState === "viewing" || driverState === "driving";
  };
  const frameRef = useRef(frame);
  frameRef.current = frame;
  /**
   * The host refuses a click on a frame older than the last one shown, and newer frames arrive while
   * a click waits its turn. The same page in the same viewport may be named by its newest frame; a
   * click on anything else keeps its own frame and is refused.
   */
  const onLatestFrame = (point: RemoteBrowserPointClickEvent): RemoteBrowserPointClickEvent => {
    const latest = frameRef.current;
    const samePage =
      latest?.metadata.streamId === point.streamId &&
      latest.metadata.browserInstanceId === point.browserInstanceId &&
      latest.metadata.documentGeneration === point.documentGeneration &&
      latest.metadata.viewportRevision === point.viewportRevision;
    return samePage ? { ...point, seq: latest.seq, sequenceNumber: latest.seq } : point;
  };
  const [inputQueue] = useState(() =>
    createRemoteInputQueue(
      async (input) => {
        if (await takeControl()) await driverRef.current.input(input);
      },
      (err) => setActionError(err instanceof Error ? err : new Error(String(err))),
    ),
  );
  const clickPoint = (point: RemoteBrowserPointClickEvent) => {
    return driver.click({
      ...point,
      u: point.u,
      v: point.v,
      streamId: point.streamId,
      sequenceNumber: point.sequenceNumber ?? point.seq,
      documentGeneration: point.documentGeneration,
      viewportRevision: point.viewportRevision,
      browserInstanceId: point.browserInstanceId,
    });
  };

  // Mobile IME submission: do NOT dispatch intermediate composition keystrokes; send confirmed text via fill
  // Revision-Keyed Submission Queue: monotonic revision counter, ordered completion, and coherent full-value replacement (R4-12, R5-13)
  const handleImeSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (composingRef.current) {
      return;
    }
    if (driver.driverState !== "driving") return;

    // Calculate characters currently in flight across pending submissions
    let inFlightLength = 0;
    for (const record of pendingImeSubmissionsRef.current) {
      if (!record.completed) {
        inFlightLength += record.submittedChunk.length;
      }
    }

    const unsubmittedText = imeText.slice(inFlightLength);
    if (!unsubmittedText.trim()) return;

    // Monotonic submission revision counter
    const targetRef = imeTargetRef || "active";
    const queueKey = `${targetRef}:${driver.leaseEpoch || "none"}`;
    setImeError(null);
    const submissionRev = nextImeRevision();
    latestQueuedRevRef.current.set(queueKey, submissionRev);

    // Cancel any older non-executing pending submissions for the same target and lease (R5-13)
    for (const older of pendingImeSubmissionsRef.current) {
      if (older.targetRef === targetRef && older.revision < submissionRev && !older.executing) {
        older.superseded = true;
      }
    }

    // Coherent full-value replacement: the remote already holds the committed text, the buffer holds the rest.
    const fullValue = `${committedImeRef.current.get(queueKey) ?? ""}${imeText}`;
    const record: ImeSubmissionRecord = {
      revision: submissionRev,
      submittedChunk: unsubmittedText,
      fullValue,
      targetRef,
      queueKey,
      completed: false,
    };
    pendingImeSubmissionsRef.current.push(record);

    const retireCompleted = () => {
      while (
        pendingImeSubmissionsRef.current.length > 0 &&
        pendingImeSubmissionsRef.current[0].completed
      ) {
        const head = pendingImeSubmissionsRef.current.shift()!;
        committedImeRef.current.set(
          head.queueKey,
          `${committedImeRef.current.get(head.queueKey) ?? ""}${head.submittedChunk}`
        );
        setImeText((current) => {
          // Only slice if current buffer starts with this chunk, preserving unrelated edits
          if (current.startsWith(head.submittedChunk)) {
            return current.slice(head.submittedChunk.length);
          }
          return current;
        });
      }
    };

    // Check if superseded before execution starts (R5-13)
    if (record.superseded || (latestQueuedRevRef.current.get(queueKey) ?? 0) > record.revision) {
      record.completed = true;
      retireCompleted();
      return;
    }

    record.executing = true;

    // Distinct fill flows (R6-10):
    // 'active'-element fills and CSS-selector fills must NOT require/attach a snapshot reference;
    // only snapshot-id fills attach snapshotId+mapRevision.
    const trimmedTarget = (record.targetRef || "").trim();
    const isActiveTarget = !trimmedTarget || trimmedTarget === "active";
    const isCssTarget =
      !isActiveTarget &&
      (trimmedTarget.startsWith("#") ||
        trimmedTarget.startsWith(".") ||
        trimmedTarget.startsWith("["));
    const isSnapshotRef = !isActiveTarget && !isCssTarget;

    let effectiveSnapId = workspaceSnapshotId ?? driver.snapshotId;
    let effectiveMapRev = workspaceMapRevision ?? driver.mapRevision;
    if (isSnapshotRef && (!effectiveSnapId || !effectiveMapRev) && client && typeof client.takeSnapshot === "function") {
      try {
        const snap = await client.takeSnapshot(browserId);
        effectiveSnapId = snap.snapshotId;
        effectiveMapRev = reconcileMapRevision(snap.mapRevision) ?? null;
        setWorkspaceSnapshotId(effectiveSnapId);
        setWorkspaceMapRevision(effectiveMapRev);
      } catch {
        // Fall through to driver.fill which handles/reports
      }
    }

    // Recheck supersession before remote write (R5-13)
    if ((latestQueuedRevRef.current.get(queueKey) ?? 0) > record.revision) {
      record.completed = true;
      retireCompleted();
      return;
    }

    try {
      if (client && driver.leaseEpoch && browserInstanceId && desktopEpoch && documentGeneration) {
        const fillParams: Record<string, unknown> = {
          value: record.fullValue,
          text: record.fullValue,
          revision: record.revision,
          imeRevision: record.revision,
        };

        if (isSnapshotRef) {
          fillParams.reference = record.targetRef;
          if (effectiveSnapId) {
            fillParams.snapshotId = effectiveSnapId;
          }
          if (effectiveMapRev) {
            fillParams.mapRevision = effectiveMapRev;
          }
        } else if (isCssTarget) {
          fillParams.selector = record.targetRef;
        }
        // Active element targets attach neither reference nor selector nor snapshot metadata

        await client.sendCommand({
          browserId,
          leaseEpoch: driver.leaseEpoch,
          browserInstanceId,
          desktopEpoch,
          documentGeneration,
          command: "fill",
          params: fillParams,
        });
      } else {
        if (isSnapshotRef) {
          await driver.fill(
            record.targetRef,
            record.fullValue,
            {
              snapshotId: effectiveSnapId ?? undefined,
              mapRevision: effectiveMapRev ?? undefined,
            }
          );
        } else {
          await driver.fill(
            record.targetRef,
            record.fullValue
          );
        }
      }
      // Mark this submission record completed
      record.completed = true;
      retireCompleted();
    } catch (err) {
      // On failure, remove from queue without slicing so user does not lose typed text, and tell the user
      setImeError(err instanceof Error ? err : new Error(String(err)));
      const idx = pendingImeSubmissionsRef.current.indexOf(record);
      if (idx !== -1) {
        pendingImeSubmissionsRef.current.splice(idx, 1);
      }
    }
  };

  const focus = BROWSER_FOCUS_RING;
  const touchTarget = phone ? "min-h-11" : "min-h-7";
  const imeInputCls = `rounded bg-chat-surface border border-chat-border text-chat-foreground text-base sm:text-xs ${focus} ${
    phone ? "min-h-11 px-3" : "px-2 py-1"}`;

  const controls = (
    <div className="flex flex-col">
      {onBack && (
        <div className="flex items-center justify-between gap-2 px-2 py-1 bg-chat-screen border-b border-chat-border text-xs">
          <button
            type="button"
            data-testid="remote-browser-workspace-back-btn"
            onClick={onBack}
            className={`flex items-center gap-1 pr-2 rounded text-chat-foreground-secondary hover:text-chat-foreground transition-colors ${touchTarget} ${focus}`}
          >
            <ChevronLeft className="size-4" aria-hidden="true" />
            Back to sessions
          </button>
          <span data-testid="remote-browser-page-label" className="text-chat-foreground-secondary text-xs truncate min-w-0 flex-1 text-center">
            {pageLabel(browserState?.title, browserState?.url)}
          </span>
          {onCloseTab && (
            <button
              type="button"
              data-testid="remote-browser-close-tab-btn"
              onClick={() => surfaceAction(onCloseTab())}
              className={`flex items-center gap-1.5 px-3 rounded border bg-chat-surface-raised border-chat-border text-chat-foreground-secondary hover:text-chat-foreground transition-colors ${touchTarget} ${focus}`}
            >
              <X className="size-4" aria-hidden="true" />
              Close tab
            </button>
          )}
          <button
            type="button"
            data-testid="remote-browser-ime-toggle-btn"
            aria-pressed={showImeBar}
            onClick={() => setShowImeBar((prev) => !prev)}
            className={`flex items-center gap-1.5 px-3 rounded border transition-colors ${touchTarget} ${focus} ${
              showImeBar
                ? "bg-chat-surface-raised border-chat-primary text-chat-primary"
                : "bg-chat-surface-raised border-chat-border text-chat-foreground-secondary hover:text-chat-foreground"}`}
          >
            <Keyboard className="size-4" aria-hidden="true" />
            Type text
          </button>
        </div>
      )}

      <RemoteBrowserControls
        url={browserState?.url || ""}
        driverState={driver.driverState}
        phone={phone}
        canPointClick={canPointClick}
        pointClickEnabled={pointClickEnabled}
        onTogglePointClick={() => setPointClickEnabled((prev) => !prev)}
        onClaim={() => surfaceAction(driver.claim())}
        onRelease={driver.release}
        directInput={directInput}
        onNavigate={(url) => runPageAction(() => driver.navigate(url))}
        onBack={() => runPageAction(driver.back)}
        onForward={() => runPageAction(driver.forward)}
        onReload={() => runPageAction(driver.reload)}
        onFill={driver.fill}
        onKeypress={driver.keypress}
        onEval={driver.evalJs}
      />

      {showImeBar && (
        <form
          onSubmit={handleImeSubmit}
          data-testid="remote-browser-ime-bar"
          className="flex items-center gap-2 p-1.5 bg-chat-screen border-b border-chat-border text-xs"
        >
          <input
            type="text"
            data-testid="remote-browser-ime-ref-input"
            value={imeTargetRef}
            onChange={(e) => setImeTargetRef(e.target.value)}
            aria-label="Field to type into"
            placeholder="Field (e.g. e1)"
            autoCapitalize="none"
            autoCorrect="off"
            spellCheck={false}
            className={`w-24 font-mono ${imeInputCls}`}
          />
          <input
            type="text"
            data-testid="remote-browser-ime-text-input"
            value={imeText}
            onChange={(e) => setImeText(e.target.value)}
            onCompositionStart={() => {
              composingRef.current = true;
            }}
            onCompositionEnd={(e) => {
              composingRef.current = false;
              setImeText(e.currentTarget.value);
            }}
            onKeyDown={(e) => {
              if (e.key === "Enter" && isImeConfirmingKey(e, composingRef.current)) {
                e.preventDefault();
              }
            }}
            aria-label="Text to type"
            placeholder="Type text..."
            enterKeyHint="send"
            className={`flex-1 min-w-0 ${imeInputCls}`}
          />
          <button
            type="submit"
            data-testid="remote-browser-ime-send-btn"
            disabled={driver.driverState !== "driving" || !imeText.trim()}
            className={`px-4 bg-chat-primary text-chat-primary-foreground hover:brightness-110 disabled:opacity-40 disabled:cursor-not-allowed rounded text-sm font-medium transition-colors ${touchTarget} ${focus}`}
          >
            Send
          </button>
        </form>
      )}

      {(driver.error || imeError || actionError || browserError) && (() => {
        const activeError = driver.error ?? imeError ?? actionError ?? browserError;
        const activeErrorLead = driver.error
          ? "Couldn't control the browser."
          : imeError
            ? "Couldn't send text to the page."
            : actionError
              ? "Couldn't complete that browser action."
              : "Couldn't connect to the browser.";
        return (
          <ErrorNote
            error={plainError(activeError, activeErrorLead)}
            data-testid="remote-browser-driver-error"
            className="px-2 py-1.5 bg-chat-surface-raised border-b border-chat-border text-chat-danger text-xs"
          />
        );
      })()}
    </div>
  );

  return (
    <div
      data-testid="remote-browser-workspace"
      className={`relative flex flex-col w-full h-full overflow-hidden ${className}`}
    >
      <RemoteBrowser
        baseUrl={baseUrl}
        browserId={browserId}
        deviceToken={deviceToken}
        options={options}
        session={session}
        controls={controls}
        onPointClick={handlePointClick}
        onInput={directInput && supportsInput ? inputQueue.push : undefined}
        onShowOnComputer={canShowOnComputer ? () => surfaceAction(driver.show()) : undefined}
      />
    </div>
  );
};

export interface PendingRemoteBrowserOpenRequest {
  readonly id: number;
  readonly url: string;
  readonly needsInstall?: boolean;
}

export interface RemoteBrowserNewTabProps {
  /** Sends one authorized request to the host. */
  request: HostRequest;
  /** Hears every `/api/v1/events` frame of the host until the returned function is called. */
  subscribeEvents: (handler: (frame: unknown) => void) => () => void;
  onOpened: (session: BrowserSessionSummary) => void;
  /** A pending URL handed off from a localhost link click (optionally jumping to engine install). */
  pendingOpenRequest?: PendingRemoteBrowserOpenRequest | null;
  /** Called when the user cancels a pending open/install request so it does not replay on remount. */
  onDismissPendingOpen?: () => void;
  /** The host's tab list could not be read. A new tab can still be opened. */
  listFailed?: boolean;
  onRefresh?: () => void;
  onBack?: () => void;
}

type NewTabPhase =
  | { kind: "form"; error: Error | null }
  | { kind: "opening" }
  | { kind: "needsInstall" }
  | {
      kind: "installing";
      receivedBytes: number | null;
      totalBytes: number | null;
      joined: boolean;
      /** The host has answered the install request (or this phone only follows another's). */
      answered: boolean;
    }
  | { kind: "installFailed"; reason: string | null; text?: string; detail: string | null }
  | { kind: "offscreenUnsupported" };

const INSTALL_FAILURE_COPY: Record<string, string> = {
  diskFull: "Your computer doesn't have enough free disk space for the browser engine.",
  network: "The engine download failed. Check your computer's internet connection.",
  partial: "The engine download stopped before it finished.",
  checksumMismatch: "The downloaded engine didn't pass verification, so it wasn't installed.",
  badSignature: "The downloaded engine didn't pass verification, so it wasn't installed.",
  unsigned: "The downloaded engine didn't pass verification, so it wasn't installed.",
  unsupported: "No browser engine is published for your computer's platform.",
  noWord: "Your computer stopped reporting on the install. Check that it's online, then try again.",
};

/** How often the install card reads the host's install state while it waits. */
export const INSTALL_STATUS_POLL_MS = 3_000;
/** How many reads (here, about fifteen minutes) before the card stops waiting. */
export const INSTALL_STATUS_POLL_LIMIT = 300;

function routeCode(error: unknown): string | null {
  return error instanceof BrowserRouteError ? error.code : null;
}

function openTabErrorText(error: Error): string {
  if (error instanceof BrowserRouteError) {
    switch (error.code) {
      case "BROWSER_UNAVAILABLE":
        return "This computer can't open browser tabs from your phone yet. Update Ferryx on it, then try again.";
      case "BROWSER_FORBIDDEN":
        return "This phone is view-only, so it can't open tabs. Sign in with your Ferryx account to get control.";
      case "BROWSER_URL_SCHEME_DENIED":
        return "Only web addresses (http or https) can be opened.";
      case "BROWSER_INVALID_REQUEST":
        return "That address doesn't look right.";
    }
  }
  return userFacingError(error, { lead: "Couldn't open the tab." });
}

/**
 * The phone's way into the browser when no tab is open on the host: opens a tab there (no
 * desktop app needed) and, when the host has no browser engine yet, installs it with progress.
 */
export const RemoteBrowserNewTab: React.FC<RemoteBrowserNewTabProps> = ({
  request,
  subscribeEvents,
  onOpened,
  pendingOpenRequest = null,
  onDismissPendingOpen,
  listFailed = false,
  onRefresh,
  onBack,
}) => {
  const phone = useCoarsePointer();
  const [address, setAddress] = useState(pendingOpenRequest?.url ?? "");
  const [phase, setPhaseState] = useState<NewTabPhase>(() =>
    pendingOpenRequest?.needsInstall
      ? { kind: "needsInstall" }
      : { kind: "form", error: null },
  );
  // Read by the events socket and by request continuations, which outlive the render they began in.
  const phaseRef = useRef(phase);
  const pendingUrlRef = useRef<string | null>(pendingOpenRequest?.url ?? null);
  const lastAppliedPendingIdRef = useRef<number | null>(
    pendingOpenRequest?.needsInstall ? pendingOpenRequest.id : null,
  );
  const mountedRef = useRef(true);
  const setPhase = useCallback((next: NewTabPhase) => {
    phaseRef.current = next;
    if (mountedRef.current) setPhaseState(next);
  }, []);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const openTab = useCallback(
    async (url: string) => {
      pendingUrlRef.current = url;
      setPhase({ kind: "opening" });
      try {
        const session = await openHeadlessTab(request, url);
        pendingUrlRef.current = null;
        setPhase({ kind: "form", error: null });
        onOpened(session);
      } catch (err) {
        const code = routeCode(err);
        if (code === "BROWSER_ENGINE_NOT_INSTALLED") setPhase({ kind: "needsInstall" });
        else if (code === "BROWSER_ENGINE_OFFSCREEN_UNSUPPORTED") setPhase({ kind: "offscreenUnsupported" });
        else {
          console.warn("remote browser: the tab could not be opened", err);
          setPhase({ kind: "form", error: err instanceof Error ? err : new Error(String(err)) });
        }
      }
    },
    [request, onOpened, setPhase],
  );

  const finishInstall = useCallback(() => {
    const url = pendingUrlRef.current;
    if (url) void openTab(url);
    else setPhase({ kind: "form", error: null });
  }, [openTab, setPhase]);

  useEffect(() => {
    if (!pendingOpenRequest || lastAppliedPendingIdRef.current === pendingOpenRequest.id) return;
    lastAppliedPendingIdRef.current = pendingOpenRequest.id;
    setAddress(pendingOpenRequest.url);
    pendingUrlRef.current = pendingOpenRequest.url;
    if (pendingOpenRequest.needsInstall) {
      setPhase({ kind: "needsInstall" });
    } else {
      void openTab(pendingOpenRequest.url);
    }
  }, [openTab, pendingOpenRequest, setPhase]);

  useEffect(
    () =>
      subscribeEvents((frame) => {
        const update = parseEngineInstallFrame(frame);
        if (!update) return;
        const current = phaseRef.current;
        if (update.kind === "progress") {
          // An install another device started is followed too, once this phone needs the engine.
          if (current.kind === "installing" || current.kind === "needsInstall" || current.kind === "installFailed") {
            setPhase({
              kind: "installing",
              receivedBytes: update.receivedBytes,
              totalBytes: update.totalBytes,
              joined: current.kind === "installing" ? current.joined : true,
              answered: current.kind === "installing" ? current.answered : true,
            });
          }
          return;
        }
        if (current.kind !== "installing") return;
        if (update.ok) finishInstall();
        else setPhase({ kind: "installFailed", reason: update.reason, detail: update.message || null });
      }),
    [subscribeEvents, finishInstall, setPhase],
  );

  // The events socket is only one way to hear the outcome: it can drop, and an older host or a
  // relay path may never carry it. While the card waits, the host's install state is read on a
  // bounded interval too, so the card always moves on. Reads start once the install request has
  // been answered, so a read never races the request that starts the install.
  const installing = phase.kind === "installing" && phase.answered;
  useEffect(() => {
    if (!installing) return;
    let cancelled = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let polls = 0;
    const poll = async () => {
      polls += 1;
      const status = await getEngineInstallStatus(request).catch(() => null);
      if (cancelled || phaseRef.current.kind !== "installing") return;
      if (status && !status.installing) {
        const last = status.lastInstall;
        if (status.ready || last?.ok) finishInstall();
        else if (last) setPhase({ kind: "installFailed", reason: last.reason, detail: last.message || null });
        else setPhase({ kind: "installFailed", reason: null, text: "The install stopped on your computer.", detail: null });
        return;
      }
      if (polls >= INSTALL_STATUS_POLL_LIMIT) {
        setPhase({ kind: "installFailed", reason: "noWord", detail: null });
        return;
      }
      timer = setTimeout(() => void poll(), INSTALL_STATUS_POLL_MS);
    };
    timer = setTimeout(() => void poll(), INSTALL_STATUS_POLL_MS);
    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  }, [installing, request, finishInstall, setPhase]);

  const install = useCallback(async () => {
    const starting: NewTabPhase = {
      kind: "installing",
      receivedBytes: null,
      totalBytes: null,
      joined: false,
      answered: false,
    };
    setPhase(starting);
    try {
      const answer = await installBrowserEngine(request);
      // The finished event can arrive before this answer; it has already moved the card on.
      const current = phaseRef.current;
      if (current.kind !== "installing") return;
      if (answer.installed) finishInstall();
      else setPhase({ ...current, answered: true });
    } catch (err) {
      if (phaseRef.current.kind !== "installing") return;
      const code = routeCode(err);
      if (code === "BROWSER_ENGINE_INSTALL_BUSY") {
        const current = phaseRef.current;
        if (current.kind === "installing") setPhase({ ...current, joined: true, answered: true });
      } else if (code === "BROWSER_ENGINE_OFFSCREEN_UNSUPPORTED") {
        setPhase({ kind: "offscreenUnsupported" });
      } else if (code === "BROWSER_ENGINE_NOT_INSTALLED") {
        setPhase({ kind: "installFailed", reason: "unsupported", detail: null });
      } else {
        console.warn("remote browser: the engine install request failed", err);
        const plain = plainError(err, "The browser engine couldn't be installed.");
        setPhase({ kind: "installFailed", reason: null, text: plain.text, detail: isHostUnknownError(err) ? null : plain.detail });
      }
    }
  }, [request, finishInstall, setPhase]);

  const submit = (e: React.FormEvent) => {
    e.preventDefault();
    const url = normalizeTabUrl(address);
    if (!url || phase.kind === "opening") return;
    void openTab(url);
  };

  const focus = BROWSER_FOCUS_RING;
  const touchTarget = phone ? "min-h-11" : "min-h-9";
  const primaryBtn = `flex items-center justify-center gap-1.5 px-4 rounded-lg bg-chat-primary text-chat-primary-foreground hover:brightness-110 disabled:opacity-40 disabled:cursor-not-allowed text-sm font-medium transition-colors ${touchTarget} ${focus}`;
  const secondaryBtn = `flex items-center justify-center px-4 rounded-lg border border-chat-border text-chat-foreground hover:bg-chat-surface-hover text-sm font-medium transition-colors ${touchTarget} ${focus}`;
  const card = "w-full max-w-sm flex flex-col gap-3 rounded-xl border border-chat-border bg-chat-surface p-4 text-left";

  let body: React.ReactNode;
  if (phase.kind === "needsInstall") {
    body = (
      <section data-testid="remote-browser-engine-install-card" aria-labelledby="remote-browser-engine-title" className={card}>
        <h2 id="remote-browser-engine-title" className="flex items-center gap-2 text-base font-semibold text-chat-foreground">
          <Download className="size-4" aria-hidden="true" />
          Install the browser engine
        </h2>
        <p className="text-sm text-chat-foreground-secondary">
          Your computer needs the Ferryx browser engine to open tabs without the Ferryx app. It's a one-time download to your
          computer; its size shows here once the download starts.
        </p>
        <div className="flex flex-wrap gap-2">
          <button type="button" data-testid="remote-browser-engine-install-btn" onClick={() => void install()} className={primaryBtn}>
            Install engine
          </button>
          <button
            type="button"
            onClick={() => {
              pendingUrlRef.current = null;
              onDismissPendingOpen?.();
              setPhase({ kind: "form", error: null });
            }}
            className={secondaryBtn}
          >
            Cancel
          </button>
        </div>
      </section>
    );
  } else if (phase.kind === "installing") {
    const { receivedBytes, totalBytes } = phase;
    const known = receivedBytes !== null && totalBytes !== null && totalBytes > 0;
    const percent = known ? Math.min(100, Math.round((receivedBytes / totalBytes) * 100)) : null;
    body = (
      <section data-testid="remote-browser-engine-install-card" aria-labelledby="remote-browser-engine-title" className={card}>
        <h2 id="remote-browser-engine-title" className="flex items-center gap-2 text-base font-semibold text-chat-foreground">
          <Download className="size-4" aria-hidden="true" />
          Installing the browser engine
        </h2>
        {phase.joined && (
          <p data-testid="remote-browser-engine-install-joined" className="text-sm text-chat-foreground-secondary">
            An install was already running on your computer. Following it here.
          </p>
        )}
        <div
          role="progressbar"
          aria-label="Browser engine download"
          aria-valuemin={0}
          aria-valuemax={100}
          aria-valuenow={percent ?? undefined}
          data-testid="remote-browser-engine-install-progress"
          className="h-1.5 w-full overflow-hidden rounded-full bg-chat-surface-raised"
        >
          <div className="h-full rounded-full bg-chat-primary transition-[width] motion-reduce:transition-none" style={{ width: `${percent ?? 0}%` }} />
        </div>
        <p data-testid="remote-browser-engine-install-size" className="text-xs text-chat-foreground-secondary tabular-nums">
          {known
            ? `${formatDownloadSize(receivedBytes)} of ${formatDownloadSize(totalBytes)} (${percent}%)`
            : "Starting the download..."}
        </p>
      </section>
    );
  } else if (phase.kind === "installFailed") {
    const retryable = phase.reason !== "unsupported";
    const installErrorText =
      (phase.reason && INSTALL_FAILURE_COPY[phase.reason]) ||
      phase.text ||
      "The browser engine couldn't be installed.";
    body = (
      <section data-testid="remote-browser-engine-install-card" aria-labelledby="remote-browser-engine-title" className={card}>
        <h2 id="remote-browser-engine-title" className="text-base font-semibold text-chat-foreground">
          The browser engine wasn't installed
        </h2>
        <ErrorNote
          error={{ text: installErrorText, detail: phase.detail }}
          data-testid="remote-browser-engine-install-error"
          className="text-sm text-chat-danger"
        />
        <div className="flex flex-wrap gap-2">
          {retryable && (
            <button type="button" data-testid="remote-browser-engine-install-retry" onClick={() => void install()} className={primaryBtn}>
              Try again
            </button>
          )}
          <button
            type="button"
            onClick={() => {
              pendingUrlRef.current = null;
              onDismissPendingOpen?.();
              setPhase({ kind: "form", error: null });
            }}
            className={secondaryBtn}
          >
            Back
          </button>
        </div>
      </section>
    );
  } else if (phase.kind === "offscreenUnsupported") {
    body = (
      <section data-testid="remote-browser-engine-unsupported" aria-labelledby="remote-browser-engine-title" className={card}>
        <h2 id="remote-browser-engine-title" className="text-base font-semibold text-chat-foreground">
          Open the Ferryx app on your computer
        </h2>
        <p role="alert" className="text-sm text-chat-foreground-secondary">
          This computer's browser engine can't run tabs without the Ferryx desktop app yet. Open the Ferryx desktop app on your computer instead, and its browser tabs will show up here.
        </p>
        <div className="flex flex-wrap gap-2">
          <button
            type="button"
            onClick={() => {
              pendingUrlRef.current = null;
              onDismissPendingOpen?.();
              setPhase({ kind: "form", error: null });
            }}
            className={secondaryBtn}
          >
            Back
          </button>
        </div>
      </section>
    );
  } else {
    const opening = phase.kind === "opening";
    const error = phase.kind === "form" ? phase.error : null;
    body = (
      <form onSubmit={submit} noValidate data-testid="remote-browser-new-tab-form" aria-labelledby="remote-browser-new-tab-title" className={card}>
        <h2 id="remote-browser-new-tab-title" className="flex items-center gap-2 text-base font-semibold text-chat-foreground">
          <Globe className="size-4" aria-hidden="true" />
          Open a browser tab
        </h2>
        <p className="text-sm text-chat-foreground-secondary">
          {listFailed
            ? "Couldn't load the browsers open on your computer. You can still open a new tab there."
            : "No browser tab is open on your computer. Open one from here; it runs on your computer even when the Ferryx app is closed."}
        </p>
        <input
          type="url"
          inputMode="url"
          data-testid="remote-browser-new-tab-url"
          value={address}
          onChange={(e) => setAddress(e.target.value)}
          aria-label="Web address"
          placeholder="example.com"
          autoCapitalize="none"
          autoCorrect="off"
          spellCheck={false}
          enterKeyHint="go"
          disabled={opening}
          className={`w-full rounded-lg bg-chat-screen border border-chat-border text-chat-foreground text-base sm:text-sm px-3 ${touchTarget} ${focus}`}
        />
        {error && (
          <ErrorNote
            error={{
              text: openTabErrorText(error),
              detail: isHostUnknownError(error) ? null : errorDetail(error),
            }}
            data-testid="remote-browser-new-tab-error"
            className="text-sm text-chat-danger"
          />
        )}
        <div className="flex flex-wrap gap-2">
          <button
            type="submit"
            data-testid="remote-browser-new-tab-btn"
            disabled={opening || !address.trim()}
            className={primaryBtn}
          >
            {opening ? "Opening..." : "New tab"}
          </button>
          {onRefresh && (
            <button type="button" data-testid="remote-fetch-browsers-btn" onClick={onRefresh} className={secondaryBtn}>
              Check again
            </button>
          )}
          {onBack && (
            <button type="button" onClick={onBack} className={secondaryBtn}>
              Back to chat
            </button>
          )}
        </div>
      </form>
    );
  }

  return (
    <div data-testid="remote-browser-new-tab" className="flex flex-1 flex-col items-center justify-center gap-4 p-6 text-chat-foreground">
      {body}
    </div>
  );
};

export interface RemoteBrowserNoTabProps extends RemoteBrowserNewTabProps {
  /** The host advertises headless tabs (`browserHeadlessV1`) for this device. */
  headlessSupported: boolean;
}

/**
 * The browser view with no tab selected. A host that serves headless tabs offers a new one; any
 * other host (an older one, or a view-only device) keeps the plain "no browser open" view.
 */
export const RemoteBrowserNoTab: React.FC<RemoteBrowserNoTabProps> = ({ headlessSupported, ...newTab }) => {
  if (headlessSupported) return <RemoteBrowserNewTab {...newTab} />;
  const { listFailed = false, onRefresh, onBack } = newTab;
  return (
    <div data-testid="remote-browser-empty" className="flex flex-1 flex-col items-center justify-center gap-4 p-6 text-center text-chat-foreground">
      <p className="text-sm">
        {listFailed
          ? "Couldn't load the browsers open on your computer."
          : "No browser is open in this worktree on your computer."}
      </p>
      <div className="flex flex-wrap items-center justify-center gap-2">
        {onRefresh && (
          <button
            type="button"
            data-testid="remote-fetch-browsers-btn"
            onClick={onRefresh}
            className="flex h-11 items-center rounded-lg bg-primary px-4 text-sm font-medium text-primary-foreground transition-colors hover:bg-primary/90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          >
            Check again
          </button>
        )}
        {onBack && (
          <button
            type="button"
            onClick={onBack}
            className="flex h-11 items-center rounded-lg border border-chat-border px-4 text-sm font-medium text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          >
            Back to chat
          </button>
        )}
      </div>
    </div>
  );
};
