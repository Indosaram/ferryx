import { useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import type { ComponentProps, KeyboardEvent as ReactKeyboardEvent } from "react";
import {
  ChevronDown,
  Download,
  ExternalLink,
  FileDown,
  FileText,
  FolderDown,
  MoreHorizontal,
  RotateCcw,
} from "lucide-react";
import { ErrorNote } from "./ui/ErrorNote";
import { toast } from "./ui/sonner";

import type { BrowserPaneDragHandleProps } from "./BrowserToolbar";
import { FilePreviewArchive } from "./FilePreviewArchive";
import { FilePreviewAudio } from "./FilePreviewAudio";
import { FilePreviewCsv } from "./FilePreviewCsv";
import { FilePreviewHtml } from "./FilePreviewHtml";
import { FilePreviewImage } from "./FilePreviewImage";
import { FilePreviewLargeText } from "./FilePreviewLargeText";
import { FilePreviewNotebook } from "./FilePreviewNotebook";
import { FilePreviewOffice } from "./FilePreviewOffice";
import { FilePreviewPdf } from "./FilePreviewPdf";
import { FilePreviewText } from "./FilePreviewText";
import { FilePreviewVideo } from "./FilePreviewVideo";
import { cn } from "../lib/cn";
import { desktopAssetReader } from "../lib/previewAssetsDesktop";
import type { FilePreviewController, FilePreviewState } from "../lib/filePreview";
import { checkFilePreviewChanged } from "../lib/filePreviewCommands";
import {
  formatPreviewBytes,
  inspectFilePreviewStructured,
  isStructuredPreviewPath,
  pickSaveAsPath,
  type FilePreviewStructuredPayload,
} from "../lib/filePreviewExtras";
import { getFilePreview, retainFilePreview, subscribeFilePreviews } from "../lib/filePreviewTabRegistry";
import type { FilePreviewOpenRequest, FilePreviewSource, RemotePreviewOrigin } from "../lib/filePreviewTypes";
import { filePreviewErrorReason } from "../lib/filePreviewTypes";
import { failureHeadline } from "../lib/filePreviewFailureCopy";
import { remoteFileFetchErrorMessage } from "../lib/terminalLinkTarget";
import { toastError } from "../lib/toastError";
import { errorDetail, plainError, type PlainError } from "../lib/userFacingError";
import { openPermissionsSystemSettings, revealPath } from "../lib/tauri";
import { tr } from "../mail/app/i18n/language";
import { copyTextToClipboard } from "../lib/clipboard";
import { handleContextMenuKeyDown, openContextMenu, type NativeMenuEntry, type NativeMenuPoint } from "../lib/contextMenu";
import { hasSelectionAtPoint } from "../lib/contextMenuGuard";
import { listOpenWithApps, openWithApp, printCurrentWebview, type OpenWithApps } from "../lib/fileOpenWith";
import { getHostPlatform } from "../lib/platform";
import "../styles/filePreviewPrint.css";

const COMPACT_HEADER_WIDTH = 520;
const FOLLOW_POLL_MS = 2000;

function revealFileLabel(): string {
  const platform = getHostPlatform();
  if (platform === "macos") return "Reveal in Finder";
  if (platform === "windows") return "Show in Explorer";
  return "Show in File Manager";
}

function fileBaseName(path: string): string {
  return path.split(/[\\/]/).pop() || path;
}

function toastRemoteOrIpcError(error: unknown, lead: string): void {
  const specific = remoteFileFetchErrorMessage(error);
  if (specific) {
    const detail = errorDetail(error);
    toast.error(
      specific,
      detail
        ? { action: { label: tr("Copy details", "자세히 복사"), onClick: () => void copyTextToClipboard(detail) } }
        : undefined,
    );
    return;
  }
  toastError(error, lead);
}

export type FilePreviewPaneProps = {
  remote?: FilePreviewOpenRequest["remote"];
  previewId: string;
  path: string;
  backendSessionId: string;
  line: number | null;
  col: number | null;
  workspaceId: string | null;
  /**
   * Whether the pane is currently shown. Hidden (inactive or restored) tabs neither
   * read the file nor poll for disk changes until they are shown. Defaults to true.
   */
  visible?: boolean;
  /** When hosted inside `TerminalSplitView`, merges the pane drag handle and pane controls into this single bar. */
  paneDragHandle?: BrowserPaneDragHandleProps;
};

export function FilePreviewPane(props: FilePreviewPaneProps) {
  const visible = props.visible ?? true;
  const request: FilePreviewOpenRequest = {
    ...(props.remote ? { remote: props.remote } : {}),
    path: props.path,
    backendSessionId: props.backendSessionId,
    line: props.line,
    col: props.col,
  };
  const source: FilePreviewSource = {
    leafId: props.previewId,
    sessionId: props.previewId,
    backendSessionId: props.backendSessionId,
    workspaceId: props.workspaceId,
  };
  const controller = useSyncExternalStore(
    (listener) => {
      const unsubscribeRegistry = subscribeFilePreviews(listener);
      const unsubscribeController = getFilePreview(props.previewId)?.subscribe(listener);
      return () => {
        unsubscribeRegistry();
        unsubscribeController?.();
      };
    },
    () => getFilePreview(props.previewId),
    () => null,
  );
  useEffect(() => {
    // A hidden tab must not read its file: open lazily the first time it is shown.
    if (!visible) return;
    if (getFilePreview(props.previewId)) return;
    retainFilePreview(props.previewId, source, request);
  }, [visible, props.previewId, props.path, props.backendSessionId, props.line, props.col, props.workspaceId, props.remote]);
  if (!controller) {
    return (
      <div data-testid="file-preview-pane-missing" className="flex h-full w-full flex-col bg-background">
        {props.paneDragHandle ? (
          <div
            ref={props.paneDragHandle.setNodeRef}
            {...(props.paneDragHandle.attributes ?? {})}
            {...(props.paneDragHandle.listeners ?? {})}
            data-testid="pane-toolbar"
            data-dnd-type="pane"
            className="flex h-9 shrink-0 items-center justify-end border-b border-border bg-card px-2"
          >
            {props.paneDragHandle.trailingActions}
          </div>
        ) : null}
      </div>
    );
  }
  return (
    <FilePreviewPaneBody
      previewId={props.previewId}
      path={props.path}
      backendSessionId={props.backendSessionId}
      workspaceId={props.workspaceId}
      remote={props.remote}
      controller={controller}
      visible={visible}
      paneDragHandle={props.paneDragHandle}
    />
  );
}

function FilePreviewPaneBody({
  previewId,
  path,
  backendSessionId,
  workspaceId,
  remote,
  controller,
  visible,
  paneDragHandle,
}: {
  previewId: string;
  path: string;
  backendSessionId: string;
  workspaceId: string | null;
  remote?: RemotePreviewOrigin;
  controller: FilePreviewController;
  visible: boolean;
  paneDragHandle?: BrowserPaneDragHandleProps;
}) {
  const state = useSyncExternalStore(controller.subscribe, controller.getState, controller.getState);
  // Prefer the controller's resolved remote origin (canonical path returned by fetch) over initial props.
  const activeRemote = (state.status !== "closed" ? state.request?.remote : undefined) ?? remote;
  const isRemote = Boolean(activeRemote);

  const [sourceMode, setSourceMode] = useState(false);
  const [hasDiskChange, setHasDiskChange] = useState(false);
  const [following, setFollowing] = useState(false);
  const [openWithOpen, setOpenWithOpen] = useState(false);
  const [paneMoreOpen, setPaneMoreOpen] = useState(false);
  const [headerWidth, setHeaderWidth] = useState(0);
  const [loadedForPath, setLoadedForPath] = useState<string | null>(null);
  const [appsData, setAppsData] = useState<OpenWithApps>({ apps: [], supportsChooser: false });
  const [isLoadingApps, setIsLoadingApps] = useState(false);
  const [isDownloading, setIsDownloading] = useState(false);
  const [isOpeningExternal, setIsOpeningExternal] = useState(false);
  const [largeTextMode, setLargeTextMode] = useState(false);
  const [structuredState, setStructuredState] = useState<
    | { status: "idle" }
    | { status: "loading" }
    | { status: "ready"; payload: FilePreviewStructuredPayload; loadingEntry?: boolean; entryError?: PlainError | null }
    | { status: "failed" }
  >({ status: "idle" });

  const openingExternalRef = useRef(false);
  const menuRef = useRef<HTMLDivElement | null>(null);
  const paneMoreRef = useRef<HTMLDivElement | null>(null);
  const openWithTriggerRef = useRef<HTMLButtonElement | null>(null);
  const openWithMenuRef = useRef<HTMLDivElement | null>(null);
  const hiddenWhileReadyRef = useRef(false);
  const paneRef = useRef<HTMLDivElement | null>(null);
  const headerElementRef = useRef<HTMLDivElement | null>(null);
  const paneDragHandleRef = useRef(paneDragHandle);
  paneDragHandleRef.current = paneDragHandle;
  const inspectedKeyRef = useRef<string | null>(null);
  const entrySeqRef = useRef(0);
  const contextMenuAbortRef = useRef<AbortController | null>(null);
  useEffect(() => () => contextMenuAbortRef.current?.abort(), []);

  const setHeaderNode = useCallback((node: HTMLDivElement | null) => {
    headerElementRef.current = node;
    paneDragHandleRef.current?.setNodeRef(node);
  }, []);

  const isClosed = state.status === "closed";
  const generation = state.status === "closed" ? 0 : state.generation;
  const readyHandle = state.status === "ready" ? state.payload.handle : null;

  // Measure header width so narrow split panes collapse labels into clean icon buttons.
  useEffect(() => {
    const el = headerElementRef.current;
    if (!el || typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver((entries) => {
      const width = entries[0]?.contentRect.width ?? 0;
      setHeaderWidth(width);
    });
    observer.observe(el);
    return () => observer.disconnect();
  }, [isClosed]);

  const compactHeader = headerWidth > 0 && headerWidth < COMPACT_HEADER_WIDTH;

  useEffect(() => {
    setHasDiskChange(false);
    setLargeTextMode(false);
    setStructuredState({ status: "idle" });
    inspectedKeyRef.current = null;
    entrySeqRef.current += 1;
  }, [generation]);

  const resolvedLocalPath =
    state.status === "ready"
      ? ((state.payload as { resolvedPath?: string | null }).resolvedPath ?? path)
      : path;

  // Never show or copy the local remote-files cache path for a remote file: always show the remote path.
  const displayPath = activeRemote?.path ?? resolvedLocalPath;
  const isStreamedRemote = state.status !== "closed" && Boolean(state.request?.remote?.streamed);

  // Auto-inspect archives (.zip/.tar/.tar.gz/.tgz/.gz) and Office documents (.xlsx/.docx/.pptx)
  // when the core preview reports UnsupportedFormat (or TooLarge for 8–32 MiB remote containers).
  const shouldInspectStructured =
    state.status === "failed" &&
    (state.failure.reason === "UnsupportedFormat" || (isRemote && state.failure.reason === "TooLarge")) &&
    isStructuredPreviewPath(displayPath);

  useEffect(() => {
    if (!shouldInspectStructured || !visible) return;
    const key = `${generation}:${displayPath}`;
    if (inspectedKeyRef.current === key) return;
    inspectedKeyRef.current = key;
    let alive = true;
    setStructuredState({ status: "loading" });
    void inspectFilePreviewStructured({
      path,
      backendSessionId,
      workspaceId,
      remote: activeRemote,
    }).then(
      (payload) => {
        if (alive) setStructuredState({ status: "ready", payload });
      },
      () => {
        if (alive) setStructuredState({ status: "failed" });
      },
    );
    return () => {
      alive = false;
    };
  }, [shouldInspectStructured, visible, generation, displayPath, path, backendSessionId, workspaceId, activeRemote]);

  const handleSelectArchiveEntry = useCallback(
    (entryPath: string) => {
      const seq = ++entrySeqRef.current;
      setStructuredState((prev) =>
        prev.status === "ready" ? { ...prev, loadingEntry: true, entryError: null } : prev,
      );
      void inspectFilePreviewStructured({
        path,
        backendSessionId,
        workspaceId,
        remote: activeRemote,
        entryPath,
      }).then(
        (payload) => {
          if (seq !== entrySeqRef.current) return;
          setStructuredState({ status: "ready", payload, loadingEntry: false, entryError: null });
        },
        (err) => {
          if (seq !== entrySeqRef.current) return;
          setStructuredState((prev) =>
            prev.status === "ready"
              ? {
                  ...prev,
                  loadingEntry: false,
                  entryError: plainError(
                    err,
                    tr("Couldn't preview this archive entry.", "이 압축 파일 항목을 미리 보지 못했습니다."),
                  ),
                }
              : prev,
          );
        },
      );
    },
    [activeRemote, backendSessionId, path, workspaceId],
  );

  const handleClearArchiveEntry = useCallback(() => {
    setStructuredState((prev) =>
      prev.status === "ready" && prev.payload.kind === "archive"
        ? {
            ...prev,
            payload: { ...prev.payload, entryPreview: null },
            loadingEntry: false,
            entryError: null,
          }
        : prev,
    );
  }, []);

  useEffect(() => {
    if (!readyHandle) return;
    if (!visible) {
      hiddenWhileReadyRef.current = true;
      return;
    }
    const handle = readyHandle;

    const onCheckChange = () => {
      checkFilePreviewChanged(handle)
        .then((changed: boolean) => {
          if (changed) {
            if (following) {
              void controller.reload();
            } else {
              setHasDiskChange(true);
            }
          }
        })
        .catch((error: unknown) => {
          if (filePreviewErrorReason(error) === "ExpiredHandle") void controller.reload();
        });
    };

    const handleVisibilityChange = () => {
      if (document.visibilityState === "visible") {
        onCheckChange();
      }
    };

    window.addEventListener("focus", onCheckChange);
    document.addEventListener("visibilitychange", handleVisibilityChange);

    if (hiddenWhileReadyRef.current) {
      hiddenWhileReadyRef.current = false;
      onCheckChange();
    }

    const followTimer = following ? setInterval(onCheckChange, FOLLOW_POLL_MS) : null;

    return () => {
      window.removeEventListener("focus", onCheckChange);
      document.removeEventListener("visibilitychange", handleVisibilityChange);
      if (followTimer) clearInterval(followTimer);
    };
  }, [readyHandle, controller, visible, following]);

  useEffect(() => {
    if (!openWithOpen && !paneMoreOpen) return;

    const handlePointerDown = (event: MouseEvent) => {
      if (openWithOpen && menuRef.current && !menuRef.current.contains(event.target as Node)) {
        setOpenWithOpen(false);
      }
      if (paneMoreOpen && paneMoreRef.current && !paneMoreRef.current.contains(event.target as Node)) {
        setPaneMoreOpen(false);
      }
    };

    document.addEventListener("mousedown", handlePointerDown);
    return () => document.removeEventListener("mousedown", handlePointerDown);
  }, [openWithOpen, paneMoreOpen]);

  useEffect(() => {
    if (!openWithOpen) return;
    openWithMenuRef.current?.querySelector<HTMLElement>('[role="menuitem"]')?.focus();
  }, [openWithOpen]);

  const handleOpenWithKeyDown = useCallback(
    (event: ReactKeyboardEvent<HTMLDivElement>) => {
      if (!openWithOpen) return;
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        setOpenWithOpen(false);
        openWithTriggerRef.current?.focus();
        return;
      }
      const items = Array.from(
        openWithMenuRef.current?.querySelectorAll<HTMLElement>('[role="menuitem"]') ?? [],
      );
      if (items.length === 0) return;
      const current = items.indexOf(document.activeElement as HTMLElement);
      let next: number;
      if (event.key === "ArrowDown") next = current < 0 ? 0 : (current + 1) % items.length;
      else if (event.key === "ArrowUp") next = current < 0 ? items.length - 1 : (current - 1 + items.length) % items.length;
      else if (event.key === "Home") next = 0;
      else if (event.key === "End") next = items.length - 1;
      else return;
      event.preventDefault();
      items[next]?.focus();
    },
    [openWithOpen],
  );

  const notifyDownloadSaved = useCallback((localPath: string, remotePath: string, isCustomDest: boolean) => {
    const name = fileBaseName(remotePath);
    const label = isCustomDest ? `Saved ${name}` : `Saved ${name} to Downloads`;
    toast.success(label, {
      action: localPath
        ? {
            label: revealFileLabel(),
            onClick: () => {
              void revealPath(localPath).catch((err) => {
                toastError(err, tr("Couldn't reveal the file.", "파일 위치를 열지 못했습니다."));
              });
            },
          }
        : undefined,
    });
  }, []);

  const handleDownloadRemote = useCallback(async () => {
    if (!isRemote || isDownloading) return;
    setOpenWithOpen(false);
    setPaneMoreOpen(false);
    setIsDownloading(true);
    try {
      const result = await controller.downloadRemote?.();
      if (result) {
        notifyDownloadSaved(result.localPath, result.remotePath, false);
      }
    } catch (error) {
      toastRemoteOrIpcError(error, tr("Couldn't download the remote file.", "원격 파일을 다운로드하지 못했습니다."));
    } finally {
      setIsDownloading(false);
    }
  }, [controller, isDownloading, isRemote, notifyDownloadSaved]);

  const handleSaveAsRemote = useCallback(async () => {
    if (!isRemote || isDownloading) return;
    setOpenWithOpen(false);
    setPaneMoreOpen(false);
    const defaultName = fileBaseName(displayPath);
    let chosenPath: string | null = null;
    try {
      chosenPath = await pickSaveAsPath(defaultName);
    } catch (error) {
      toastError(error, tr("Couldn't open the save dialog.", "저장 대화상자를 열지 못했습니다."));
      return;
    }
    if (!chosenPath) return;
    setIsDownloading(true);
    try {
      const result = await controller.downloadRemote?.({ savePath: chosenPath });
      if (result) {
        notifyDownloadSaved(result.localPath, result.remotePath, true);
      }
    } catch (error) {
      toastRemoteOrIpcError(error, tr("Couldn't save the remote file.", "원격 파일을 저장하지 못했습니다."));
    } finally {
      setIsDownloading(false);
    }
  }, [controller, displayPath, isDownloading, isRemote, notifyDownloadSaved]);

  const hasLocalCachedFile = (!isRemote || state.status === "ready") && !isStreamedRemote;

  const handleToggleOpenWith = useCallback(() => {
    const next = !openWithOpen;
    setOpenWithOpen(next);
    if (!hasLocalCachedFile) return;
    if (next && loadedForPath !== resolvedLocalPath) {
      setIsLoadingApps(true);
      listOpenWithApps(resolvedLocalPath)
        .then((data) => {
          setAppsData(data);
          setLoadedForPath(resolvedLocalPath);
        })
        .catch((error) => {
          toastError(error, tr("Couldn't load apps for this file.", "이 파일을 열 수 있는 앱 목록을 불러오지 못했습니다."));
          setAppsData({ apps: [], supportsChooser: false });
          setLoadedForPath(resolvedLocalPath);
        })
        .finally(() => {
          setIsLoadingApps(false);
        });
    }
  }, [openWithOpen, hasLocalCachedFile, resolvedLocalPath, loadedForPath]);

  const handleSelectApp = useCallback(
    async (appId: string) => {
      setOpenWithOpen(false);
      try {
        await openWithApp(resolvedLocalPath, appId);
      } catch (error) {
        toastError(error, tr("Couldn't open the file.", "파일을 열지 못했습니다."));
      }
    },
    [resolvedLocalPath],
  );

  const handleOpenDefault = useCallback(async () => {
    if (openingExternalRef.current) return;
    setOpenWithOpen(false);
    openingExternalRef.current = true;
    setIsOpeningExternal(true);
    try {
      await controller.openExternal();
    } catch (error) {
      toastRemoteOrIpcError(error, tr("Couldn't open the file.", "파일을 열지 못했습니다."));
    } finally {
      openingExternalRef.current = false;
      setIsOpeningExternal(false);
    }
  }, [controller]);

  const handleExportPdf = useCallback(async () => {
    setPaneMoreOpen(false);
    const root = paneRef.current?.querySelector<HTMLElement>("[data-file-preview-print-root]");
    if (!root) return;
    try {
      await printCurrentWebview(root);
    } catch (error) {
      toastError(error, tr("Couldn't print the preview.", "미리보기를 인쇄하지 못했습니다."));
    }
  }, []);

  const isMarkdownReady = state.status === "ready" && state.payload.kind === "markdown";

  const openFilePreviewMenu = useCallback(
    (position: NativeMenuPoint) => {
      contextMenuAbortRef.current?.abort();
      const controllerAbort = new AbortController();
      contextMenuAbortRef.current = controllerAbort;
      const items: NativeMenuEntry[] = [
        { kind: "item", id: "copy-path", label: "Copy File Path" },
        ...(!isRemote ? [{ kind: "item" as const, id: "reveal", label: revealFileLabel(), icon: "reveal" }] : []),
        ...(isRemote
          ? [
              { kind: "item" as const, id: "download", label: "Download to Downloads" },
              { kind: "item" as const, id: "save-as", label: "Save As…" },
            ]
          : []),
        { kind: "item", id: "open-external", label: "Open Externally" },
        { kind: "separator" },
        { kind: "item", id: "reload", label: "Reload", icon: "refresh" },
        ...(isMarkdownReady ? [{ kind: "item" as const, id: "export-pdf", label: "Export PDF" }] : []),
      ];
      void openContextMenu(
        "cmd_native_popup_menu",
        items,
        position,
        (id) => {
          if (id === "copy-path") {
            void copyTextToClipboard(displayPath).then(
              (ok) => {
                if (ok) toast.success("Path copied to clipboard");
                else toast.error(tr("Couldn't copy the path to the clipboard.", "경로를 클립보드에 복사하지 못했습니다."));
              },
              (error) => toastError(error, tr("Couldn't copy the path to the clipboard.", "경로를 클립보드에 복사하지 못했습니다.")),
            );
          } else if (id === "reveal") {
            void revealPath(resolvedLocalPath).catch((error) => {
              toastError(error, tr("Couldn't reveal the file.", "파일 위치를 열지 못했습니다."));
            });
          } else if (id === "download") {
            void handleDownloadRemote();
          } else if (id === "save-as") {
            void handleSaveAsRemote();
          } else if (id === "open-external") {
            void handleOpenDefault();
          } else if (id === "reload") {
            void controller.reload();
          } else if (id === "export-pdf") {
            void handleExportPdf();
          }
        },
        { signal: controllerAbort.signal, ariaLabel: "File preview actions" },
      ).catch(() => undefined);
    },
    [
      controller,
      displayPath,
      handleDownloadRemote,
      handleExportPdf,
      handleOpenDefault,
      handleSaveAsRemote,
      isMarkdownReady,
      isRemote,
      resolvedLocalPath,
    ],
  );

  if (state.status === "closed") {
    return (
      <div data-testid="file-preview-pane-pending" data-status="closed" className="flex h-full w-full flex-col bg-background">
        {paneDragHandle ? (
          <div
            ref={setHeaderNode}
            {...(paneDragHandle.attributes ?? {})}
            {...(paneDragHandle.listeners ?? {})}
            data-testid="pane-toolbar"
            data-dnd-type="pane"
            className="flex h-9 shrink-0 items-center justify-end border-b border-border bg-card px-2"
          >
            {paneDragHandle.trailingActions}
          </div>
        ) : null}
      </div>
    );
  }

  const rendererProps = {
    generation: state.generation,
    onReload: () => {
      void controller.reload();
    },
    onExternalOpen: () => {
      void handleOpenDefault();
    },
    onFailure: (failure: Parameters<FilePreviewController["reportFailure"]>[1]) => {
      controller.reportFailure(state.generation, failure);
    },
  };

  const stopDragPropagation = (event: React.PointerEvent) => {
    event.stopPropagation();
  };

  const canOpenLargeText =
    state.status === "failed" &&
    state.failure.reason === "TooLarge" &&
    !(state.failure.details && "width" in state.failure.details);

  const byteSizeLabel =
    state.status === "ready" && state.payload.byteLength > 0
      ? formatPreviewBytes(state.payload.byteLength)
      : structuredState.status === "ready" && structuredState.payload.byteLength > 0
        ? formatPreviewBytes(structuredState.payload.byteLength)
        : null;

  const showPrimaryReadyActions =
    state.status === "ready" || structuredState.status === "ready" || largeTextMode;

  return (
    <div
      ref={paneRef}
      data-testid="file-preview-pane"
      data-preview-id={previewId}
      className="flex h-full min-h-0 w-full flex-col bg-background"
    >
      {/* Unified 1-row top header merging pane drag handle, path, file actions, and pane controls. */}
      <div
        ref={setHeaderNode}
        {...(paneDragHandle?.attributes ?? {})}
        {...(paneDragHandle?.listeners ?? {})}
        data-testid={paneDragHandle ? "pane-toolbar" : undefined}
        data-dnd-type={paneDragHandle ? "pane" : undefined}
        data-compact={compactHeader ? "true" : "false"}
        onPointerDown={paneDragHandle?.onPointerDown}
        onKeyDown={(event) => {
          paneDragHandle?.onKeyDown?.(event);
          if (event.defaultPrevented) return;
          if (menuRef.current?.contains(event.target as Node)) return;
          handleContextMenuKeyDown(event, openFilePreviewMenu);
        }}
        onClick={paneDragHandle?.onClick}
        onContextMenu={(event) => {
          if (event.defaultPrevented) return;
          if (menuRef.current?.contains(event.target as Node)) return;
          event.preventDefault();
          event.stopPropagation();
          openFilePreviewMenu({ x: event.clientX, y: event.clientY });
        }}
        onMouseEnter={paneDragHandle?.onMouseEnter}
        onMouseLeave={paneDragHandle?.onMouseLeave}
        onFocusCapture={paneDragHandle?.onFocusCapture}
        onBlurCapture={paneDragHandle?.onBlurCapture}
        className={cn(
          "relative z-30 flex h-9 shrink-0 items-center justify-between gap-2 border-b border-border bg-card px-2.5 select-none",
          paneDragHandle && "cursor-grab touch-none active:cursor-grabbing",
          paneDragHandle?.isDragging && "opacity-30",
        )}
      >
        <div className="flex min-w-0 flex-1 items-center gap-1.5">
          {isRemote ? (
            <span
              data-testid="file-preview-remote-badge"
              className="shrink-0 rounded bg-accent/80 px-1.5 py-0.5 text-[10px] font-medium text-muted-foreground"
            >
              Remote
            </span>
          ) : null}
          <span
            data-testid="file-preview-path"
            title={displayPath}
            className="min-w-0 truncate text-[11px] text-muted-foreground"
          >
            {displayPath}
          </span>
          {byteSizeLabel ? (
            <span className="hidden xl:inline shrink-0 font-mono text-[10px] text-muted-foreground/65">
              {byteSizeLabel}
            </span>
          ) : null}
        </div>

        <div className="flex shrink-0 items-center gap-1.5" onPointerDown={stopDragPropagation}>
          {isMarkdownReady && !compactHeader && (
            <button
              type="button"
              data-testid="file-preview-export-pdf"
              title="Export PDF"
              className="inline-flex h-6 items-center gap-1 rounded px-1.5 text-[11px] text-muted-foreground hover:bg-accent/60 hover:text-foreground"
              onClick={handleExportPdf}
            >
              <FileDown className="size-3" aria-hidden />
              Export PDF
            </button>
          )}
          {showPrimaryReadyActions && (
            <button
              type="button"
              data-testid="file-preview-header-reload"
              aria-label="Reload"
              title="Reload"
              className="inline-flex h-6 items-center gap-1 rounded px-1.5 text-[11px] text-muted-foreground hover:bg-accent/60 hover:text-foreground"
              onClick={() => void controller.reload()}
            >
              <RotateCcw className="size-3" aria-hidden />
              {!compactHeader ? <span>Reload</span> : null}
            </button>
          )}
          {isRemote && showPrimaryReadyActions && (
            <button
              type="button"
              data-testid="file-preview-download"
              aria-label={isDownloading ? "Downloading…" : "Download"}
              title="Download to Downloads"
              disabled={isDownloading}
              className="inline-flex h-6 items-center gap-1 rounded px-1.5 text-[11px] text-muted-foreground hover:bg-accent/60 hover:text-foreground disabled:opacity-50"
              onClick={() => void handleDownloadRemote()}
            >
              <Download className="size-3" aria-hidden />
              {!compactHeader ? <span>{isDownloading ? "Downloading…" : "Download"}</span> : null}
            </button>
          )}
          <button
            type="button"
            data-testid="file-preview-open-external"
            aria-label="Open externally"
            title="Open externally"
            disabled={isOpeningExternal}
            className="inline-flex h-6 items-center gap-1 rounded px-1.5 text-[11px] text-muted-foreground hover:bg-accent/60 hover:text-foreground disabled:opacity-50"
            onClick={() => void handleOpenDefault()}
          >
            <ExternalLink className="size-3" aria-hidden />
            {!compactHeader ? <span>Open externally</span> : null}
          </button>
          <div className="relative inline-block" ref={menuRef} onKeyDown={handleOpenWithKeyDown}>
            <button
              ref={openWithTriggerRef}
              type="button"
              data-testid="file-preview-open-with"
              aria-haspopup="menu"
              aria-expanded={openWithOpen}
              title="Open with"
              className="inline-flex h-6 items-center gap-1 rounded px-1.5 text-[11px] text-muted-foreground hover:bg-accent/60 hover:text-foreground"
              onClick={handleToggleOpenWith}
            >
              <span>Open with</span>
              <ChevronDown className="size-3" aria-hidden />
            </button>
            {openWithOpen && (
              <div
                ref={openWithMenuRef}
                role="menu"
                aria-label="Open with"
                className="absolute right-0 top-full z-50 mt-1 min-w-[196px] rounded-md border border-border bg-popover p-1 text-popover-foreground shadow-md"
              >
                <button
                  type="button"
                  role="menuitem"
                  className="flex w-full items-center rounded-sm px-2 py-1.5 text-left text-[12px] hover:bg-accent hover:text-accent-foreground"
                  onClick={handleOpenDefault}
                >
                  {isStreamedRemote ? "Download & open in default app" : "Default app"}
                </button>
                {isRemote ? (
                  <>
                    <button
                      type="button"
                      role="menuitem"
                      disabled={isDownloading}
                      className="flex w-full items-center rounded-sm px-2 py-1.5 text-left text-[12px] hover:bg-accent hover:text-accent-foreground disabled:opacity-50"
                      onClick={() => void handleDownloadRemote()}
                    >
                      {isDownloading ? "Downloading…" : "Download to Downloads"}
                    </button>
                    <button
                      type="button"
                      role="menuitem"
                      data-testid="file-preview-save-as"
                      disabled={isDownloading}
                      className="flex w-full items-center rounded-sm px-2 py-1.5 text-left text-[12px] hover:bg-accent hover:text-accent-foreground disabled:opacity-50"
                      onClick={() => void handleSaveAsRemote()}
                    >
                      Save As…
                    </button>
                  </>
                ) : null}
                {!hasLocalCachedFile ? null : isLoadingApps ? (
                  <div
                    role="presentation"
                    className="px-2 py-1.5 text-[12px] text-muted-foreground"
                  >
                    Loading…
                  </div>
                ) : (
                  <>
                    {isRemote && appsData.apps.length > 0 ? <div className="my-1 h-px bg-border" /> : null}
                    {appsData.apps.map((app) => (
                      <button
                        key={app.id}
                        type="button"
                        role="menuitem"
                        className="flex w-full items-center rounded-sm px-2 py-1.5 text-left text-[12px] hover:bg-accent hover:text-accent-foreground"
                        onClick={() => handleSelectApp(app.id)}
                      >
                        {app.name}
                      </button>
                    ))}
                    {appsData.apps.length === 0 && (
                      <div
                        role="presentation"
                        className="px-2 py-1.5 text-[12px] text-muted-foreground"
                      >
                        No other apps found
                      </div>
                    )}
                    {appsData.supportsChooser && (
                      <button
                        type="button"
                        role="menuitem"
                        className="flex w-full items-center rounded-sm border-t border-border mt-1 pt-1.5 px-2 py-1.5 text-left text-[12px] hover:bg-accent hover:text-accent-foreground"
                        onClick={() => handleSelectApp("chooser")}
                      >
                        Choose application...
                      </button>
                    )}
                  </>
                )}
              </div>
            )}
          </div>

          {paneDragHandle?.moreActions || (compactHeader && isMarkdownReady) ? (
            <div className="relative inline-block" ref={paneMoreRef}>
              <button
                type="button"
                data-testid="file-preview-pane-more"
                aria-label="More pane actions"
                aria-expanded={paneMoreOpen}
                title="More actions & split"
                onClick={() => setPaneMoreOpen((open) => !open)}
                className="inline-flex size-6 items-center justify-center rounded text-muted-foreground hover:bg-accent/60 hover:text-foreground"
              >
                <MoreHorizontal className="size-3.5" aria-hidden />
              </button>
              {paneMoreOpen ? (
                <div
                  data-testid="file-preview-pane-more-popover"
                  className="absolute right-0 top-full z-50 mt-1 flex flex-col gap-1 rounded-md border border-border bg-popover p-1.5 text-popover-foreground shadow-md"
                >
                  {compactHeader && isMarkdownReady ? (
                    <button
                      type="button"
                      data-testid="file-preview-export-pdf"
                      onClick={handleExportPdf}
                      className="flex items-center gap-1.5 whitespace-nowrap rounded px-2 py-1 text-[11px] hover:bg-accent"
                    >
                      <FileDown className="size-3" aria-hidden />
                      Export PDF
                    </button>
                  ) : null}
                  {paneDragHandle?.moreActions ? (
                    <div className="flex items-center gap-0.5">{paneDragHandle.moreActions}</div>
                  ) : null}
                </div>
              ) : null}
            </div>
          ) : null}

          {paneDragHandle?.trailingActions ? (
            <div className="flex items-center gap-0.5 border-l border-border/70 pl-1.5">
              {paneDragHandle.trailingActions}
            </div>
          ) : null}
        </div>
      </div>

      {hasDiskChange && state.status === "ready" && (
        <div
          data-testid="file-preview-changed-banner"
          className="flex h-8 shrink-0 items-center justify-between border-b border-amber-500/20 bg-amber-500/10 px-3 text-[12px] text-amber-200"
        >
          <span>This file changed on disk.</span>
          <button
            type="button"
            data-testid="file-preview-changed-reload"
            className="inline-flex items-center gap-1 rounded px-2 py-0.5 text-[11px] font-medium text-amber-200 hover:bg-amber-500/20"
            onClick={() => void controller.reload()}
          >
            <RotateCcw className="size-3" aria-hidden />
            Reload
          </button>
        </div>
      )}
      {state.status === "ready" && state.refreshing && (
        <p role="status" className="px-3 py-1 text-[12px] text-muted-foreground">Refreshing remote file...</p>
      )}
      {state.status === "ready" && state.refreshFailure && (
        <ErrorNote
          error={{ text: state.refreshFailure.message, detail: state.refreshErrorDetail ?? null }}
          className="selectable px-3 py-2 text-[12px] text-foreground"
        />
      )}
      <div
        className="min-h-0 flex-1 overflow-hidden"
        onKeyDown={(event) => {
          const targetEl =
            event.target instanceof Element
              ? event.target
              : event.target instanceof Node
                ? event.target.parentElement
                : null;
          if (
            targetEl?.closest(
              'input, textarea, [contenteditable="true"], [contenteditable=""], [contenteditable="plaintext-only"]',
            )
          ) {
            return;
          }
          handleContextMenuKeyDown(event, openFilePreviewMenu);
        }}
        onContextMenu={(event) => {
          if (event.defaultPrevented) return;
          const targetEl =
            event.target instanceof Element
              ? event.target
              : event.target instanceof Node
                ? event.target.parentElement
                : null;
          if (
            targetEl?.closest(
              'input, textarea, [contenteditable="true"], [contenteditable=""], [contenteditable="plaintext-only"]',
            )
          ) {
            return;
          }
          if (hasSelectionAtPoint(targetEl, event.clientX, event.clientY, event.currentTarget)) {
            return;
          }
          event.preventDefault();
          event.stopPropagation();
          openFilePreviewMenu({ x: event.clientX, y: event.clientY });
        }}
      >
        {structuredState.status === "loading" ? (
          <div data-testid="file-preview-structured-loading" className="flex h-full items-center justify-center text-[12px] text-muted-foreground">
            Inspecting container…
          </div>
        ) : structuredState.status === "ready" ? (
          structuredState.payload.kind === "archive" ? (
            <FilePreviewArchive
              payload={structuredState.payload}
              loadingEntry={structuredState.loadingEntry}
              entryError={structuredState.entryError}
              onSelectEntry={handleSelectArchiveEntry}
              onClearEntry={handleClearArchiveEntry}
            />
          ) : (
            <FilePreviewOffice payload={structuredState.payload} />
          )
        ) : largeTextMode ? (
          <FilePreviewLargeText
            path={path}
            backendSessionId={backendSessionId}
            workspaceId={workspaceId}
            remote={activeRemote}
            visible={visible}
          />
        ) : state.status === "failed" ? (
          (() => {
            const headline = failureHeadline(state.failure.reason);
            const showMessage = Boolean(state.failure.message) && state.failure.message !== headline;
            const detail = state.errorDetail ?? null;
            return (
          <div
            data-testid="file-preview-failure"
            data-reason={state.failure.reason ?? "unknown"}
            className="flex h-full flex-col items-center justify-center gap-3 p-6 text-center"
          >
            {showMessage ? (
              <>
                <p className="text-[13px] font-semibold text-foreground">{headline}</p>
                <ErrorNote
                  error={{ text: state.failure.message, detail }}
                  className="selectable max-w-prose text-[11px] text-muted-foreground"
                />
              </>
            ) : (
              <ErrorNote
                error={{ text: headline, detail }}
                className="selectable max-w-prose text-[13px] font-semibold text-foreground"
              />
            )}
            {state.failure.details?.fullDiskAccessRequired === true ? (
              <div data-testid="file-preview-fda-explainer" className="flex max-w-prose flex-col items-center gap-2 rounded-md border border-border bg-muted/20 px-4 py-3">
                <p className="text-[12px] text-foreground">
                  {tr(
                    "macOS blocked this read because the file is in a protected folder. Turn on Full Disk Access for Ferryx, then reload.",
                    "파일이 보호된 폴더에 있어 macOS가 읽기를 차단했습니다. Ferryx의 전체 디스크 접근 권한을 켠 뒤 새로 고치세요.",
                  )}
                </p>
                <button
                  type="button"
                  data-testid="file-preview-open-fda-settings"
                  className="inline-flex items-center gap-1.5 rounded-md border border-border px-3 py-1.5 text-[11px]"
                  onClick={() => void openPermissionsSystemSettings("full_disk_access").catch(() => {})}
                >
                  <ExternalLink className="size-3.5" aria-hidden />
                  Open System Settings
                </button>
              </div>
            ) : null}
            <div className="flex flex-wrap items-center justify-center gap-2">
              {canOpenLargeText ? (
                <button
                  type="button"
                  data-testid="file-preview-open-large-text"
                  className="inline-flex items-center gap-1.5 rounded-md bg-foreground px-3 py-1.5 text-[11px] text-background hover:opacity-90"
                  onClick={() => setLargeTextMode(true)}
                >
                  <FileText className="size-3.5" aria-hidden />
                  View Head / Tail
                </button>
              ) : null}
              {isRemote &&
              state.failure.reason !== "MissingFile" &&
              state.failure.reason !== "NotRegularFile" &&
              state.failure.reason !== "PermissionDenied" &&
              state.failure.reason !== "RemoteUnsupported" ? (
                <>
                  <button
                    type="button"
                    data-testid="file-preview-failure-download"
                    disabled={isDownloading}
                    className="inline-flex items-center gap-1.5 rounded-md bg-foreground px-3 py-1.5 text-[11px] text-background hover:opacity-90 disabled:opacity-50"
                    onClick={() => void handleDownloadRemote()}
                  >
                    <Download className="size-3.5" aria-hidden />
                    {isDownloading ? "Downloading…" : "Download to Downloads"}
                  </button>
                  <button
                    type="button"
                    data-testid="file-preview-failure-save-as"
                    disabled={isDownloading}
                    className="inline-flex items-center gap-1.5 rounded-md border border-border px-3 py-1.5 text-[11px] hover:bg-accent disabled:opacity-50"
                    onClick={() => void handleSaveAsRemote()}
                  >
                    <FolderDown className="size-3.5" aria-hidden />
                    Save As…
                  </button>
                </>
              ) : null}
              {state.failure.reason !== "MissingFile" && state.failure.reason !== "NotRegularFile" ? (
                <button
                  type="button"
                  data-testid="file-preview-failure-open-external"
                  disabled={isOpeningExternal}
                  className="inline-flex items-center gap-1.5 rounded-md border border-border px-3 py-1.5 text-[11px] hover:bg-accent disabled:opacity-50"
                  onClick={() => void handleOpenDefault()}
                >
                  <ExternalLink className="size-3.5" aria-hidden />
                  Open externally
                </button>
              ) : null}
              <button
                type="button"
                data-testid="file-preview-reload"
                className="inline-flex items-center gap-1.5 rounded-md border border-border px-3 py-1.5 text-[11px] hover:bg-accent"
                onClick={() => void controller.reload()}
              >
                <RotateCcw className="size-3.5" aria-hidden />
                Reload
              </button>
            </div>
          </div>
            );
          })()
        ) : state.status === "loading" ? (
          <div data-testid="file-preview-loading" className="flex h-full items-center justify-center text-[12px] text-muted-foreground">
            Opening preview…
          </div>
        ) : (
          <ReadyPreview
            state={state}
            controller={controller}
            displayPath={displayPath}
            remote={activeRemote}
            visible={visible}
            following={following}
            onToggleFollow={() => setFollowing((f) => !f)}
            sourceMode={sourceMode}
            onSourceModeChange={setSourceMode}
            rendererProps={rendererProps}
          />
        )}
      </div>
    </div>
  );
}

function ReadyPreview({
  state,
  controller,
  displayPath,
  remote,
  visible,
  following,
  onToggleFollow,
  sourceMode,
  onSourceModeChange,
  rendererProps,
}: {
  state: Extract<FilePreviewState, { status: "ready" }>;
  controller: FilePreviewController;
  displayPath: string;
  remote?: RemotePreviewOrigin;
  visible: boolean;
  following: boolean;
  onToggleFollow: () => void;
  sourceMode: boolean;
  onSourceModeChange: (sourceMode: boolean) => void;
  rendererProps: {
    generation: number;
    onReload: () => void;
    onExternalOpen: () => void;
    onFailure: (failure: Parameters<FilePreviewController["reportFailure"]>[1]) => void;
  };
}) {
  const payload = state.payload;
  const readAsset = useMemo(() => desktopAssetReader(payload.handle, remote), [payload.handle, remote]);

  if (payload.kind === "text" && payload.text !== null) {
    const lowerName = payload.displayName.toLowerCase();
    if (lowerName.endsWith(".csv") || lowerName.endsWith(".tsv")) {
      return <FilePreviewCsv text={payload.text} displayName={payload.displayName} hideFilename />;
    }
    if (lowerName.endsWith(".ipynb")) {
      return <FilePreviewNotebook text={payload.text} />;
    }
  }
  if (payload.kind === "text" || payload.kind === "markdown") {
    const preview = (
      <FilePreviewText
        {...rendererProps}
        payload={payload}
        target={payload.target}
        sourceMode={sourceMode}
        onSourceModeChange={onSourceModeChange}
        markdown={payload.kind === "markdown" ? controller.markdownCapability() : null}
        displayPath={displayPath}
        readAsset={payload.kind === "markdown" ? readAsset : undefined}
        following={following}
        onToggleFollow={payload.kind === "text" && !remote ? onToggleFollow : undefined}
      />
    );
    if (payload.kind === "markdown") {
      return (
        <div data-file-preview-print-root className="h-full w-full">
          {preview}
        </div>
      );
    }
    return preview;
  }
  if (payload.kind === "html") {
    return (
      <DesktopHtmlPreview
        {...rendererProps}
        payload={payload}
        remote={remote}
        sourceMode={sourceMode}
        onSourceModeChange={onSourceModeChange}
      />
    );
  }
  if (payload.kind === "image") return <FilePreviewImage {...rendererProps} payload={payload} />;
  if (payload.kind === "audio") return <FilePreviewAudio {...rendererProps} payload={payload} visible={visible} />;
  if (payload.kind === "pdf") return <FilePreviewPdf {...rendererProps} payload={payload} interactive />;
  return <FilePreviewVideo {...rendererProps} payload={payload} hideHeader visible={visible} />;
}

function DesktopHtmlPreview(
  props: Omit<ComponentProps<typeof FilePreviewHtml>, "readAsset"> & { remote?: RemotePreviewOrigin },
) {
  const { handle } = props.payload;
  const readAsset = useMemo(() => desktopAssetReader(handle, props.remote), [handle, props.remote]);
  return <FilePreviewHtml {...props} readAsset={readAsset} />;
}
