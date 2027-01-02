import type { FilePreviewSource, RemotePreviewOrigin } from "./filePreviewTypes";
import { invoke, isTauri } from "@tauri-apps/api/core";
import { toast } from "sonner";
import { isHttpUrl, loadBrowserSettings } from "./browserSettings";
import { openExternalUrl } from "./browserTauri";
import { openContactUrl, safeContactUrl } from "./externalLinks";
import { resolveFilePreviewPath } from "./filePreviewCommands";
import { fileOpenTargetFor } from "./fileOpenTargets";
import { parseRemoteLoopbackUrl, type ParsedRemoteLoopback } from "./remoteLoopbackLink";
import { isPairedWorkspaceId, isRemoteWorkspaceId } from "./remoteProject";
import { revealPath } from "./tauri";
import {
  charIndexToGridCol,
  gridColToCharIndex,
  resolveTokenAtCol as resolveSharedTokenAtCol,
  type TerminalParsedToken,
} from "./terminalLinkParser";

export { charIndexToGridCol, gridColToCharIndex };

/** The shared parser plus UNC paths, which the desktop opens on this computer. */
export function resolveTokenAtCol(line: string, col: number): TerminalParsedToken | null {
  return resolveSharedTokenAtCol(line, col, true);
}

export const TERMINAL_LINK_ACTION_EVENT = "ferryx:terminal-link-actions";
export const REMOTE_LOCALHOST_ACTION_EVENT = "ferryx:remote-localhost-actions";

export type LinkRoutingSource = "app" | "terminal" | "chat" | "browser-popup" | "markdown" | "editor";
export type LinkDestination = "builtin" | "external" | "mini";
export type RemoteLocalhostDestination = "remote-browser" | "port-forward" | "local";
export type ContextualLinkResult = LinkDestination | "remote-browser" | "port-forward" | "chooser" | "contact" | "refused";

export type LinkClickMeta = {
  readonly shiftKey?: boolean;
  readonly modifierKey?: boolean;
};

export type LinkOriginContext =
  | { readonly kind: "local" }
  | { readonly kind: "paired"; readonly hostId: string; readonly hostLabel: string; readonly workspaceId?: string }
  | { readonly kind: "ssh"; readonly hostId: string; readonly hostLabel: string; readonly workspaceId?: string }
  | { readonly kind: "unresolved-remote"; readonly label: string };

export type RemoteLocalhostActionRequest = {
  readonly url: string;
  readonly origin: Extract<LinkOriginContext, { kind: "paired" | "ssh" }>;
  readonly source: LinkRoutingSource;
  readonly shiftKey?: boolean;
  readonly modifierKey?: boolean;
};

export type RemoteLocalhostOpenRequest = {
  readonly url: string;
  readonly parsed: ParsedRemoteLoopback;
  readonly origin: Extract<LinkOriginContext, { kind: "paired" | "ssh" }>;
  readonly mode: "remote-browser" | "port-forward";
  readonly source: LinkRoutingSource;
  readonly shiftKey?: boolean;
  readonly modifierKey?: boolean;
};

export type TerminalToken =
  | Extract<TerminalParsedToken, { type: "url" }>
  | (Extract<TerminalParsedToken, { type: "file" }> & {
      readonly remote?: RemotePreviewOrigin;
      readonly freshRemoteSnapshot?: boolean;
    });

export type LinkRoutingOptions = {
  shiftKey?: boolean;
  modifierKey?: boolean;
  source?: LinkRoutingSource;
  destination?: LinkDestination;
};

export type TerminalLinkActionRequest = {
  url: string;
  source?: LinkRoutingSource;
  forwardLocalhost?: () => Promise<void>;
};

type BuiltInBrowserOpener = (url: string) => void | Promise<void>;
let builtInBrowserOpener: BuiltInBrowserOpener | null = null;

export function registerBuiltInBrowserLinkOpener(opener: BuiltInBrowserOpener): () => void {
  builtInBrowserOpener = opener;
  return () => {
    if (builtInBrowserOpener === opener) builtInBrowserOpener = null;
  };
}

/**
 * The Transient Mini Pane's opener: it is the in-app right split slot, so an unregistered opener
 * means there is nowhere to put a mini and the link falls back to the built-in browser.
 */
type MiniBrowserLinkOpener = (url: string) => void | Promise<void>;
let miniBrowserLinkOpener: MiniBrowserLinkOpener | null = null;

export function registerMiniBrowserLinkOpener(opener: MiniBrowserLinkOpener): () => void {
  miniBrowserLinkOpener = opener;
  return () => {
    if (miniBrowserLinkOpener === opener) miniBrowserLinkOpener = null;
  };
}

/** True when a Transient Mini Pane can take a link right now. */
export function hasMiniBrowserLinkOpener(): boolean {
  return miniBrowserLinkOpener !== null;
}

type RemoteLocalhostOpener = (
  request: RemoteLocalhostOpenRequest,
) => "remote-browser" | "port-forward" | "refused" | void | Promise<"remote-browser" | "port-forward" | "refused" | void>;
let remoteLocalhostOpener: RemoteLocalhostOpener | null = null;

export function registerRemoteLocalhostLinkOpener(opener: RemoteLocalhostOpener): () => void {
  remoteLocalhostOpener = opener;
  return () => {
    if (remoteLocalhostOpener === opener) remoteLocalhostOpener = null;
  };
}

export type WorktreePathOpener = (path: string) => boolean;
let worktreePathOpener: WorktreePathOpener | null = null;

export function registerWorktreePathOpener(opener: WorktreePathOpener): () => void {
  worktreePathOpener = opener;
  return () => {
    if (worktreePathOpener === opener) worktreePathOpener = null;
  };
}

export async function routeHttpLink(url: string, options: LinkRoutingOptions = {}): Promise<LinkDestination> {
  const normalized = url.trim();
  if (!isHttpUrl(normalized)) throw new Error("Only http(s) links can be opened by the browser router.");

  const settings = loadBrowserSettings();
  const preferred = options.modifierKey ? settings.modifierClickTarget : settings.linkClickTarget;
  // Shift on a terminal/app link is the "peek" gesture: the page opens beside the terminal in the
  // Transient Mini Pane, unless the user made Shift mean the system browser. An explicit
  // destination always wins over the gesture.
  const shiftPrefersMini =
    options.shiftKey === true &&
    !settings.shiftOpensSystemBrowser &&
    (options.source === "terminal" || options.source === "app" || options.source === "chat") &&
    miniBrowserLinkOpener !== null;
  const destination = options.destination
    ?? (options.shiftKey && settings.shiftOpensSystemBrowser
      ? "external"
      : shiftPrefersMini
        ? "mini"
        : preferred === "builtin" && builtInBrowserOpener
          ? "builtin"
          : preferred === "external"
            ? "external"
            : settings.openLinksInBuiltInBrowser && builtInBrowserOpener
              ? "builtin"
              : "external");

  if (destination === "mini") {
    if (miniBrowserLinkOpener) {
      await miniBrowserLinkOpener(normalized);
      return "mini";
    }
    // No mini slot mounted (no host, or a surface that has none): a built-in browser is the
    // closest thing to the peek, and an unavailable one still leaves the user a working link.
    if (builtInBrowserOpener) {
      await builtInBrowserOpener(normalized);
      return "builtin";
    }
    await openExternalUrl(normalized);
    return "external";
  }

  if (destination === "builtin") {
    if (!builtInBrowserOpener) {
      await openExternalUrl(normalized);
      return "external";
    }
    await builtInBrowserOpener(normalized);
    return "builtin";
  }

  await openExternalUrl(normalized);
  return "external";
}

export type ContextualLinkOptions = LinkRoutingOptions & {
  origin?: LinkOriginContext;
  remoteLocalhostMode?: RemoteLocalhostDestination;
  skipChooser?: boolean;
};

/**
 * Unified desktop link router for Terminal, Workspace Chat, Browser Chat, Supervisor Chat,
 * and PR checks. Handles safe `mailto:`/`tel:` contact URIs, routes remote loopback URLs
 * (`localhost`, `127.0.0.1`, `[::1]`, `*.localhost`, `0.0.0.0`, `[::]`) according to origin
 * and `remoteLocalhostAction`, and delegates all other HTTP(S) URLs to `routeHttpLink`.
 */
export async function routeContextualLink(
  url: string,
  options: ContextualLinkOptions = {},
): Promise<ContextualLinkResult> {
  const normalized = url.trim();
  if (/^(?:mailto|tel):/i.test(normalized)) {
    if (!safeContactUrl(normalized)) return "refused";
    const opened = await openContactUrl(normalized);
    return opened ? "contact" : "refused";
  }

  const origin = options.origin ?? { kind: "local" };
  const source: LinkRoutingSource = options.source ?? "app";
  const settings = loadBrowserSettings();
  const isPlainClick =
    !options.modifierKey &&
    !options.shiftKey &&
    !options.skipChooser &&
    !options.destination &&
    !options.remoteLocalhostMode;

  const parsedLoopback = origin.kind !== "local" ? parseRemoteLoopbackUrl(normalized) : null;
  if (origin.kind !== "local" && parsedLoopback) {
    if (origin.kind === "unresolved-remote") {
      toast.error(
        `Could not resolve remote machine (${origin.label}) for ${normalized}. Refusing to open your local computer's localhost.`,
      );
      return "refused";
    }
    if (options.remoteLocalhostMode === "local") {
      return routeHttpLink(normalized, {
        shiftKey: options.shiftKey,
        modifierKey: options.modifierKey,
        source,
        destination: options.destination,
      });
    }

    const configured = options.remoteLocalhostMode ?? settings.remoteLocalhostAction;
    const shouldAskRemote =
      isPlainClick &&
      typeof window !== "undefined" &&
      (configured === "ask" || (source === "chat" && settings.showTerminalLinkActions));
    if (shouldAskRemote) {
      window.dispatchEvent(
        new CustomEvent<RemoteLocalhostActionRequest>(REMOTE_LOCALHOST_ACTION_EVENT, {
          detail: {
            url: normalized,
            origin,
            source,
            shiftKey: options.shiftKey,
            modifierKey: options.modifierKey,
          },
        }),
      );
      return "chooser";
    }

    const resolvedMode: "remote-browser" | "port-forward" =
      origin.kind === "ssh"
        ? "port-forward"
        : configured === "port-forward"
          ? "port-forward"
          : "remote-browser";

    if (!remoteLocalhostOpener) {
      toast.error(`Cannot open remote localhost link on ${origin.hostLabel} in this context.`);
      return "refused";
    }

    const outcome = await remoteLocalhostOpener({
      url: normalized,
      parsed: parsedLoopback,
      origin,
      mode: resolvedMode,
      source,
      shiftKey: options.shiftKey,
      modifierKey: options.modifierKey,
    });
    return outcome ?? resolvedMode;
  }

  if (source === "chat" && isPlainClick && settings.showTerminalLinkActions && typeof window !== "undefined") {
    if (!isHttpUrl(normalized)) throw new Error("Only http(s) links can be opened by the browser router.");
    window.dispatchEvent(
      new CustomEvent<TerminalLinkActionRequest>(TERMINAL_LINK_ACTION_EVENT, {
        detail: { url: normalized, source: "chat" },
      }),
    );
    return "chooser";
  }

  return routeHttpLink(normalized, {
    shiftKey: options.shiftKey,
    modifierKey: options.modifierKey,
    source,
    destination: options.destination,
  });
}

export async function requestTerminalLinkOpen(
  url: string,
  shiftKey = false,
  options?: { forwardLocalhost?: () => Promise<void> },
): Promise<"chooser" | LinkDestination> {
  const settings = loadBrowserSettings();
  if (shiftKey && settings.shiftOpensSystemBrowser) {
    return routeHttpLink(url, { shiftKey: true, source: "terminal" });
  }
  if (!settings.showTerminalLinkActions) {
    return routeHttpLink(url, { shiftKey, source: "terminal" });
  }
  if (typeof window === "undefined") {
    return routeHttpLink(url, { shiftKey, source: "terminal" });
  }
  window.dispatchEvent(new CustomEvent<TerminalLinkActionRequest>(TERMINAL_LINK_ACTION_EVENT, {
    detail: {
      url,
      ...(options?.forwardLocalhost ? { forwardLocalhost: options.forwardLocalhost } : {}),
    },
  }));
  return "chooser";
}

export function filePathToFileUrl(path: string): string {
  // Normalize Windows backslashes to forward slashes
  const normalized = path.replace(/\\/g, "/");

  // Check if it's a Windows drive path (e.g. C:/... or c:/...)
  const windowsMatch = /^([a-zA-Z]:)(.*)$/.exec(normalized);
  if (windowsMatch) {
    const drive = windowsMatch[1];
    const rest = windowsMatch[2];
    const encodedSegments = rest
      .split("/")
      .map((segment) => encodeURIComponent(segment))
      .join("/");
    return `file:///${drive}${encodedSegments}`;
  }

  // POSIX path
  // If it starts with "/", split("/") gives ["", "a b", "x.html"]
  const encodedSegments = normalized
    .split("/")
    .map((segment) => encodeURIComponent(segment))
    .join("/");

  return `file://${encodedSegments.startsWith("/") ? "" : "/"}${encodedSegments}`;
}

export type OpenTerminalTokenOptions = {
  shiftKey?: boolean;
  modifierKey?: boolean;
  cwd?: string;
  sessionId?: string;
  editor?: "system" | "vscode" | "cursor" | "zed";
  preview?: boolean;
  source?: FilePreviewSource;
  origin?: LinkOriginContext;
  destination?: LinkDestination;
  remoteLocalhostMode?: RemoteLocalhostDestination;
  skipChooser?: boolean;
  forwardLocalhost?: () => Promise<void>;
};

/**
 * Opens a terminal token:
 * - URLs route through contextual remote/contact routing or requestTerminalLinkOpen
 * - File paths open via Tauri cmd_open_file_path with line/column
 */
export async function openTerminalToken(
  token: TerminalToken,
  options: OpenTerminalTokenOptions = {},
): Promise<boolean> {
  if (token.type === "url") {
    const isRemoteLoopback =
      options.origin !== undefined &&
      options.origin.kind !== "local" &&
      parseRemoteLoopbackUrl(token.target) !== null;

    if (isRemoteLoopback || safeContactUrl(token.target)) {
      await routeContextualLink(token.target, {
        source: "terminal",
        origin: options.origin,
        shiftKey: options.shiftKey,
        modifierKey: options.modifierKey,
        destination: options.destination,
        remoteLocalhostMode: options.remoteLocalhostMode,
        skipChooser: options.skipChooser,
      });
      return true;
    }

    if (options.skipChooser || options.destination || options.modifierKey) {
      await routeHttpLink(token.target, {
        source: "terminal",
        shiftKey: options.shiftKey,
        modifierKey: options.modifierKey,
        destination: options.destination,
      });
      return true;
    }

    await requestTerminalLinkOpen(token.target, options.shiftKey, {
      forwardLocalhost: options.forwardLocalhost,
    });
    return true;
  }

  if (token.type === "file") {
    if (!isTauri()) {
      return false;
    }
    const shouldOpenPreview = options.preview ?? (Boolean(options.source) && !options.shiftKey);
    if (!options.shiftKey && shouldOpenPreview) {
      const source: FilePreviewSource = options.source ?? {
        leafId: options.sessionId ?? "default-leaf",
        sessionId: options.sessionId ?? "default-session",
        backendSessionId: options.sessionId ?? "default-session",
        workspaceId: null,
      };

      let resolved;
      try {
        resolved = await resolveFilePreviewPath(token.path, source.backendSessionId, source.workspaceId);
      } catch {
        // If it throws, fall back to the current dispatch unchanged.
      }

      if (resolved && typeof resolved === "object" && typeof resolved.exists === "boolean") {
        if (!resolved.exists) {
          toast.error(`File not found: ${token.path}`);
          return true;
        }

        // A file fetched from an SSH or paired host is host-controlled content: it
        // opens only in the read-only preview, never as a trusted local file:// page
        // in the built-in browser or through the local folder openers.
        const remoteSource =
          isRemoteWorkspaceId(source.workspaceId) || isPairedWorkspaceId(source.workspaceId);

        if (resolved.isDirectory && !remoteSource) {
          if (worktreePathOpener?.(resolved.resolvedPath)) return true;
          await revealPath(resolved.resolvedPath);
          return true;
        }

        const ext = resolved.resolvedPath.slice(resolved.resolvedPath.lastIndexOf(".")).toLowerCase();
        if (!remoteSource && (ext === ".html" || ext === ".htm") && builtInBrowserOpener) {
          await builtInBrowserOpener(filePathToFileUrl(resolved.resolvedPath));
          return true;
        }
      }

      if (fileOpenTargetFor(resolved?.resolvedPath ?? token.path) !== "external") {
        window.dispatchEvent(new CustomEvent("ferryx:open-file-preview", {
          detail: {
            source,
            request: {
              // Tab identity keys on request.path: use the absolute resolved path so the same
              // relative token from different cwds (or "./x" vs "x") maps to the right single tab.
              path: resolved?.resolvedPath ?? token.path,
              ...(token.remote ? { remote: token.remote } : {}),
              ...(token.freshRemoteSnapshot ? { freshRemoteSnapshot: true } : {}),
              backendSessionId: source.backendSessionId,
              line: token.line ?? null,
              col: token.col ?? null,
            },
          },
        }));
        return true;
      }
    }

    return invoke<boolean>("cmd_open_file_path", {
      path: token.path,
      cwd: options.cwd,
      sessionId: options.source?.backendSessionId ?? options.sessionId,
      workspaceId: options.source?.workspaceId ?? null,
      editor: options.editor,
      line: token.line,
      col: token.col,
    });
  }

  return false;
}
