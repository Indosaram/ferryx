import { openExternalUrl } from "./browserTauri";
/**
 * File-preview request lifecycle (plan task 2).
 *
 * This module owns everything stateful about a preview request: the typed
 * bridge to the three frozen Tauri commands, the monotonic generation that
 * makes replacement and close race-safe, and the capability bookkeeping that
 * guarantees every acquired handle is released exactly once — including handles
 * whose `open` resolves after the modal already moved on.
 *
 * It renders nothing. `FilePreviewDialog.tsx` subscribes to the state, and the
 * content renderers (plan tasks 3-5) receive props from that dialog. Shared
 * entry-point wiring (`App.tsx`, `linkRouting.ts`, `NativeTerminalPane.tsx`) is
 * plan task 6 and is deliberately absent here.
 */
import { invoke as tauriInvoke, isTauri } from "@tauri-apps/api/core";

import { loadFileLinkEditor } from "./fileLinkSettings";
import { failureHeadline, previewServiceFailureHeadline } from "./filePreviewFailureCopy";
import { resolveMarkdownDocumentPath } from "./markdownDocLink";
import { remoteFileFetchErrorMessage } from "./terminalLinkTarget";
import { errorDetail, userFacingError } from "./userFacingError";
import { tr } from "../mail/app/i18n/language";
import {
  FILE_PREVIEW_COMMANDS,
  REMOTE_FILE_PREVIEW_COMMANDS,
  filePreviewErrorReason,
  isFilePreviewErrorReason,
  isStreamableRemoteMediaPath,
  type FilePreviewErrorDetails,
  type FilePreviewErrorReason,
  type FilePreviewFailure,
  type FilePreviewHandle,
  type FilePreviewMarkdownCapability,
  type FilePreviewOpenRequest,
  type FilePreviewPayload,
  type FilePreviewSource,
  type RemotePreviewOrigin,
} from "./filePreviewTypes";

/** External-open target: always the ORIGINAL click, never a preview handle. */
export type FilePreviewExternalRequest = {
  readonly path: string;
  readonly backendSessionId: string;
  /** Workspace of the original click; lets the backend refuse remote-shell paths. */
  readonly workspaceId?: string | null;
  readonly line: number | null;
  readonly col: number | null;
};

export type FilePreviewDeps = {
  readonly invoke: <T>(command: string, args: Record<string, unknown>) => Promise<T>;
  readonly openExternalFile: (request: FilePreviewExternalRequest) => Promise<void>;
  readonly openExternalUrl: (url: string) => Promise<void>;
  readonly ownerId?: string;
};

/**
 * Something the modal must tell the user about that is not a request failure.
 *
 * A Markdown document link the user clicks is resolved against the open file's
 * canonical path and opened as a new read-only preview tab through the same
 * admission as a terminal file link (so it may leave the document directory,
 * e.g. `../README.md`). `child-document-unsupported` is reported only when the
 * payload carries no resolved path to anchor the link on.
 */
export type FilePreviewNotice = {
  readonly kind: "child-document-unsupported";
  readonly relativePath: string;
};

export type FilePreviewState =
  | { readonly status: "closed" }
  | {
      readonly status: "loading";
      readonly generation: number;
      readonly source: FilePreviewSource;
      readonly request: FilePreviewOpenRequest;
    }
  | {
      readonly status: "ready";
      readonly generation: number;
      readonly source: FilePreviewSource;
      readonly request: FilePreviewOpenRequest;
      readonly payload: FilePreviewPayload;
      readonly notice: FilePreviewNotice | null;
      readonly refreshing?: boolean;
      readonly refreshFailure?: FilePreviewFailure;
      readonly refreshErrorDetail?: string | null;
    }
  | {
      readonly status: "failed";
      readonly generation: number;
      readonly source: FilePreviewSource;
      readonly request: FilePreviewOpenRequest;
      readonly failure: FilePreviewFailure;
      readonly errorDetail?: string | null;
    };

export type FilePreviewController = {
  getState(): FilePreviewState;
  subscribe(listener: () => void): () => void;
  open(source: FilePreviewSource, request: FilePreviewOpenRequest): Promise<void>;
  reload(): Promise<void>;
  close(): Promise<void>;
  openExternal(): Promise<void>;
  downloadRemote?(options?: { savePath?: string }): Promise<{ localPath: string; remotePath: string; byteLength: number } | null>;
  markdownCapability(): FilePreviewMarkdownCapability | null;
  reportFailure(generation: number, failure: FilePreviewFailure): void;
};

/** A refusal raised by the frontend capability layer itself, carrying a machine reason when one applies. */
export class FilePreviewCapabilityError extends Error {
  readonly failure: FilePreviewFailure;
  readonly details: FilePreviewErrorDetails | null;

  constructor(failure: FilePreviewFailure) {
    super(failure.message);
    this.name = "FilePreviewCapabilityError";
    this.failure = failure;
    this.details = failure.details;
  }
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

function isAbsoluteOrHomeRemotePath(path: string): boolean {
  return /^(?:[/\\~]|[a-zA-Z]:[\\/])/.test(path);
}

/**
 * Paired-host reads only consult `sessionId` when the path is relative and no `cwd` is available.
 * Omitting `sessionId` once a path is absolute (or has an explicit `cwd`) ensures closing the
 * originating terminal pane never breaks Reload, Download, or Open Externally.
 */
function effectiveRemoteSessionId(remote: RemotePreviewOrigin): string | null {
  if (isAbsoluteOrHomeRemotePath(remote.path) || remote.cwd) return null;
  return remote.sessionId ?? null;
}

function mappedRemoteErrorReason(error: unknown): FilePreviewErrorReason | null {
  const rawReason = isRecord(error) && isRecord(error.details) ? error.details.reason : null;
  switch (rawReason) {
    case "remoteFileMissing":
      return "MissingFile";
    case "remoteFileNotRegular":
      return "NotRegularFile";
    case "remoteFileTooLarge":
      return "TooLarge";
    default:
      return null;
  }
}

/** Reads a rejected preview call into the modal's failure shape. Never branches on prose. */
export function toFilePreviewFailure(error: unknown, fallbackMessage: string): FilePreviewFailure {
  if (error instanceof FilePreviewCapabilityError) return error.failure;
  const reason = filePreviewErrorReason(error) ?? mappedRemoteErrorReason(error);
  // A refusal from the preview service itself (not one of the file-level reasons) gets
  // our own copy, keyed on its machine reason rather than on backend prose.
  const message = previewServiceFailureHeadline(error)
    ?? remoteFileFetchErrorMessage(error)
    ?? (reason !== null ? failureHeadline(reason) : userFacingError(error, { lead: fallbackMessage }));
  const rawDetails = isRecord(error) ? error.details : null;
  const details = isRecord(rawDetails) && isFilePreviewErrorReason(rawDetails.reason)
    ? (rawDetails as unknown as FilePreviewErrorDetails)
    : null;
  return { reason, message, details };
}

function isHttpUrl(value: string): boolean {
  try {
    const parsed = new URL(value);
    return parsed.protocol === "http:" || parsed.protocol === "https:";
  } catch {
    return false;
  }
}

function defaultInvoke<T>(command: string, args: Record<string, unknown>): Promise<T> {
  if (!isTauri()) {
    return Promise.reject(
      new FilePreviewCapabilityError({
        reason: null,
        message: tr(
          "File previews are only available in the desktop app.",
          "파일 미리보기는 데스크톱 앱에서만 사용할 수 있습니다.",
        ),
        details: null,
      }),
    );
  }
  return tauriInvoke<T>(command, args);
}

async function defaultOpenExternalFile(request: FilePreviewExternalRequest): Promise<void> {
  if (!isTauri()) {
    throw new FilePreviewCapabilityError({
      reason: null,
      message: tr(
        "External opening is only available in the desktop app.",
        "외부 앱으로 열기는 데스크톱 앱에서만 사용할 수 있습니다.",
      ),
      details: null,
    });
  }
  // The same command the terminal file link uses, with the original click's
  // identity: the backend session resolves the cwd, the editor preference picks
  // the application. No preview handle is involved.
  await tauriInvoke<boolean>("cmd_open_file_path", {
    path: request.path,
    sessionId: request.backendSessionId,
    workspaceId: request.workspaceId ?? null,
    editor: loadFileLinkEditor(),
    line: request.line ?? undefined,
    col: request.col ?? undefined,
  });
}

async function defaultOpenExternalUrl(url: string): Promise<void> {

  await openExternalUrl(url);
}

export function createFilePreviewController(deps: Partial<FilePreviewDeps> = {}): FilePreviewController {
  const invoke = deps.invoke ?? defaultInvoke;
  const openExternalFile = deps.openExternalFile ?? defaultOpenExternalFile;
  const openExternalUrl = deps.openExternalUrl ?? defaultOpenExternalUrl;

  let generation = 0;
  let openSequence = 0;
  let state: FilePreviewState = { status: "closed" };
  const listeners = new Set<() => void>();

  /** Handles acquired for the CURRENT generation, plus the set already released. */
  let mainHandle: FilePreviewHandle | null = null;
  const released = new Set<FilePreviewHandle>();

  function emit(): void {
    for (const listener of [...listeners]) listener();
  }

  function setState(next: FilePreviewState): void {
    state = next;
    emit();
  }

  /** Idempotent release: a handle is closed at most once per acquisition. */
  function release(handle: FilePreviewHandle): void {
    if (released.has(handle)) return;
    released.add(handle);
    void invoke(FILE_PREVIEW_COMMANDS.close, { handle }).catch(() => {
      // close is idempotent backend-side; an unknown or expired handle is not a
      // user-visible failure and must not resurrect a dismissed modal.
    });
  }

  /**
   * Starts a new generation: every capability of the previous one is released
   * and any in-flight reply from it becomes ignorable.
   */
  function beginGeneration(): number {
    cachedCapability = null;
    generation += 1;
    const stale = [...(mainHandle ? [mainHandle] : [])];
    mainHandle = null;
    for (const handle of stale) release(handle);
    return generation;
  }

  async function runOpen(source: FilePreviewSource, request: FilePreviewOpenRequest): Promise<void> {
    const { freshRemoteSnapshot, ...retainedRequest } = request;
    request = retainedRequest;
    const sequence = ++openSequence;
    const preserved = request.remote && state.status === "ready" ? state : null;
    const current = preserved ? generation : beginGeneration();
    if (preserved) setState({ ...preserved, refreshing: true, refreshFailure: undefined, refreshErrorDetail: undefined });
    else setState({ status: "loading", generation: current, source, request });
    try {
      const useRemoteStreamOpen = Boolean(
        request.remote &&
          (request.remote.streamed ||
            (!freshRemoteSnapshot && isStreamableRemoteMediaPath(request.remote.path))),
      );

      let payload: FilePreviewPayload;
      if (useRemoteStreamOpen && request.remote) {
        const remote = request.remote;
        request = {
          ...request,
          path: remote.path,
          remote: { ...remote, streamed: true },
        };
        payload = await invoke<FilePreviewPayload>(REMOTE_FILE_PREVIEW_COMMANDS.open, {
          ownerId: `${deps.ownerId ?? "remote-preview"}:${crypto.randomUUID()}`,
          workspaceId: remote.workspaceId,
          path: remote.path,
          cwd: remote.cwd ?? null,
          sessionId: effectiveRemoteSessionId(remote),
          line: request.line,
          col: request.col,
        });
        if (payload.resolvedPath) {
          request = {
            ...request,
            path: payload.resolvedPath,
            remote: {
              ...remote,
              path: payload.resolvedPath,
              cwd: null,
              sessionId: null,
              streamed: true,
            },
          };
        }
      } else {
        let escalatedToStream = false;
        if (request.remote && !freshRemoteSnapshot) {
          const remote = request.remote;
          try {
            const fetched = await invoke<{ localPath: string; remotePath: string }>(
              remote.workspaceId.startsWith("daemon:") ? "cmd_paired_file_fetch" : "cmd_remote_file_fetch",
              { workspaceId: remote.workspaceId, path: remote.path, cwd: null, sessionId: null },
            );
            if (sequence !== openSequence) return;
            request = { ...request, path: fetched.localPath, remote: { ...remote, path: fetched.remotePath } };
          } catch (fetchError) {
            const reason = (fetchError as { details?: { reason?: unknown } | null } | null)?.details?.reason;
            const code = (fetchError as { code?: unknown } | null)?.code;
            if (reason === "remoteFileTooLarge" || code === "PAYLOAD_TOO_LARGE" || code === "PayloadTooLarge") {
              escalatedToStream = true;
            } else {
              throw fetchError;
            }
          }
        }
        if (escalatedToStream && request.remote) {
          const remote = request.remote;
          request = {
            ...request,
            path: remote.path,
            remote: { ...remote, streamed: true },
          };
          payload = await invoke<FilePreviewPayload>(REMOTE_FILE_PREVIEW_COMMANDS.open, {
            ownerId: `${deps.ownerId ?? "remote-preview"}:${crypto.randomUUID()}`,
            workspaceId: remote.workspaceId,
            path: remote.path,
            cwd: remote.cwd ?? null,
            sessionId: effectiveRemoteSessionId(remote),
            line: request.line,
            col: request.col,
          });
          if (payload.resolvedPath) {
            request = {
              ...request,
              path: payload.resolvedPath,
              remote: { ...remote, path: payload.resolvedPath, cwd: null, sessionId: null, streamed: true },
            };
          }
        } else {
          payload = await invoke<FilePreviewPayload>(FILE_PREVIEW_COMMANDS.open, {
            ownerId: request.remote ? `${deps.ownerId ?? "remote-preview"}:${crypto.randomUUID()}` : deps.ownerId,
            path: request.path,
            backendSessionId: request.backendSessionId,
            workspaceId: source.workspaceId ?? null,
            line: request.line,
            col: request.col,
          });
        }
      }
      if (sequence !== openSequence || current !== generation) {
        // Late reply from a superseded or closed request: release it and never
        // show it.
        release(payload.handle);
        return;
      }
      const committedGeneration = preserved ? beginGeneration() : current;
      mainHandle = payload.handle;
      setState({
        status: "ready",
        generation: committedGeneration,
        source,
        request,
        payload,
        notice: null,
      });
    } catch (error) {
      if (sequence !== openSequence || current !== generation) return;
      if (preserved) {
        if (state.status === "ready") {
          setState({
            ...state,
            refreshing: false,
            refreshFailure: toFilePreviewFailure(
              error,
              tr("The remote file could not be refreshed.", "원격 파일을 새로 고치지 못했습니다."),
            ),
            refreshErrorDetail: errorDetail(error),
          });
        }
        return;
      }
      setState({
        status: "failed",
        generation: current,
        source,
        request,
        failure: toFilePreviewFailure(
          error,
          tr("The file could not be previewed.", "파일을 미리 볼 수 없습니다."),
        ),
        errorDetail: errorDetail(error),
      });
    }
  }

  let cachedCapability: {
    generation: number;
    parentHandle: string;
    capability: FilePreviewMarkdownCapability;
  } | null = null;

  function markdownCapability(): FilePreviewMarkdownCapability | null {
    const snapshot = state;
    if (snapshot.status !== "ready" || snapshot.payload.kind !== "markdown") {
      cachedCapability = null;
      return null;
    }
    const parentHandle = snapshot.payload.handle;
    const capabilityGeneration = snapshot.generation;

    if (
      cachedCapability &&
      cachedCapability.generation === capabilityGeneration &&
      cachedCapability.parentHandle === parentHandle
    ) {
      return cachedCapability.capability;
    }

    const capability: FilePreviewMarkdownCapability = {
      requestDocument: (relativePath: string): void => {
        if (capabilityGeneration !== generation) return;
        const live = state;
        if (live.status !== "ready" || live.generation !== capabilityGeneration) return;
        const resolvedPath = live.request.remote?.path ?? live.payload.resolvedPath;
        if (typeof resolvedPath === "string" && resolvedPath.length > 0) {
          const target = resolveMarkdownDocumentPath(resolvedPath, relativePath);
          window.dispatchEvent(
            new CustomEvent("ferryx:open-file-preview", {
              detail: {
                source: live.source,
                request: {
                  path: target,
                  ...(live.request.remote ? { remote: { ...live.request.remote, path: target } } : {}),
                  backendSessionId: live.request.backendSessionId,
                  line: null,
                  col: null,
                },
              },
            }),
          );
          return;
        }
        // Containment over convenience: no backend command opens a document
        // under the parent handle's boundary, so the request is reported, not
        // rerouted through the unbounded open command.
        setState({ ...live, notice: { kind: "child-document-unsupported", relativePath } });
      },
      openExternalUrl: (url: string): void => {
        if (!isHttpUrl(url)) return;
        void openExternalUrl(url).catch(() => {
          // Anchor activation is best effort; a failed hand-off must not take
          // the document down.
        });
      },
    };

    cachedCapability = {
      generation: capabilityGeneration,
      parentHandle,
      capability,
    };
    return capability;
  }

  return {
    getState: () => state,
    subscribe: (listener: () => void) => {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    open: (source, request) => runOpen(source, request),
    reload: async () => {
      const snapshot = state;
      if (snapshot.status === "closed") return;
      await runOpen(snapshot.source, snapshot.request);
    },
    close: async () => {
      openSequence += 1;
      beginGeneration();
      if (state.status !== "closed") setState({ status: "closed" });
    },
    openExternal: async () => {
      const snapshot = state;
      if (snapshot.status === "closed") return;
      let targetPath = snapshot.request.path;
      if (snapshot.request.remote?.streamed) {
        const remote = snapshot.request.remote;
        const downloaded = await invoke<{ localPath: string; remotePath: string; byteLength: number }>(
          REMOTE_FILE_PREVIEW_COMMANDS.download,
          {
            workspaceId: remote.workspaceId,
            path: remote.path,
            cwd: remote.cwd ?? null,
            sessionId: effectiveRemoteSessionId(remote),
            destination: "cache",
          },
        );
        targetPath = downloaded.localPath;
      }
      await openExternalFile({
        path: targetPath,
        backendSessionId: snapshot.source.backendSessionId,
        workspaceId: snapshot.source.workspaceId ?? null,
        line: snapshot.request.line,
        col: snapshot.request.col,
      });
    },
    downloadRemote: async (options?: { savePath?: string }) => {
      const snapshot = state;
      if (snapshot.status === "closed" || !snapshot.request.remote) return null;
      const remote = snapshot.request.remote;
      return invoke<{ localPath: string; remotePath: string; byteLength: number }>(
        REMOTE_FILE_PREVIEW_COMMANDS.download,
        {
          workspaceId: remote.workspaceId,
          path: remote.path,
          cwd: remote.cwd ?? null,
          sessionId: effectiveRemoteSessionId(remote),
          destination: "downloads",
          ...(options?.savePath ? { savePath: options.savePath } : {}),
        },
      );
    },
    markdownCapability,
    reportFailure: (reportedGeneration, failure) => {
      const snapshot = state;
      if (snapshot.status === "closed") return;
      if (reportedGeneration !== snapshot.generation) return;
      setState({
        status: "failed",
        generation: snapshot.generation,
        source: snapshot.source,
        request: snapshot.request,
        failure,
      });
    },
  };
}

/** The one preview lifecycle per desktop root. Task 6 mounts the dialog against it. */
export const filePreviewController: FilePreviewController = createFilePreviewController();
