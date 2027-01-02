import { phoneOpener, type SessionCreateStartup } from "../lib/chatLaunchTypes";

export interface RemoteSessionCreateRequest {
  readonly requestId: string;
  readonly workspaceId: string;
  readonly worktree: { readonly wsId: string; readonly slug: string } | null;
  readonly worktreePath?: string;
  readonly cols: number;
  readonly rows: number;
  readonly inheritFromSessionId: string | null;
  readonly cwdRelative: string | null;
  readonly startup: SessionCreateStartup;
  readonly opener?: "viewer";
}

/** Rows of a session started for a chat. */
export const CHAT_SESSION_ROWS = 60;

export function buildRemoteSessionCreateRequest(args: {
  readonly requestId: string;
  readonly workspaceId: string;
  readonly worktreeSlug?: string | null;
  readonly worktreePath?: string | null;
  readonly cols?: number;
  readonly rows?: number;
  readonly startup?: SessionCreateStartup;
  /** What the host said it supports. */
  readonly capabilities?: readonly string[];
}): RemoteSessionCreateRequest {
  const worktree = args.worktreeSlug
    ? { wsId: args.workspaceId, slug: args.worktreeSlug }
    : null;
  return {
    requestId: args.requestId,
    workspaceId: args.workspaceId,
    worktree,
    ...(args.worktreePath ? { worktreePath: args.worktreePath } : {}),
    cols: args.cols ?? 80,
    // A chat reads the agent's questions off its screen, and nobody sizes that screen until the
    // terminal is opened: 24 rows cut a longer question off.
    rows: args.rows ?? (args.startup && args.startup.kind !== "shell" ? CHAT_SESSION_ROWS : 24),
    inheritFromSessionId: null,
    cwdRelative: null,
    startup: args.startup ?? { kind: "shell" },
    ...phoneOpener(args.capabilities),
  };
}
