// Wire shape of a workspace's view document (`workspaceViewV1`), kept by the daemon that owns
// the panes: the worktree order and the unread and needs-input marks.

export type PaneMarkRead = { readonly leafId: string; readonly episodeId: string };

export type PaneMark = PaneMarkRead & {
  readonly state: "unread" | "needsInput";
  readonly readAt?: number;
};

export type WorkspaceView = {
  readonly workspaceId: string;
  readonly revision: number;
  /** Shared worktree keys (`main`, `wt:<slug>`, `ext:<hex>`); empty until a desktop stores an order. */
  readonly worktreeOrder: readonly string[];
  readonly marks: readonly PaneMark[];
};

/** Failures that mean the owner of a layout or view document was not reached, so an edit is still worth sending. */
const CONNECTION_LOSS_CODES: ReadonlySet<unknown> = new Set([
  "MACHINE_SERVICE_UNAVAILABLE", "PAIRED_HOST_UNAVAILABLE", "HOST_UNAVAILABLE", "TIMEOUT", "DAEMON_UNAVAILABLE",
]);

export function isOwnerUnreached(error: unknown): boolean {
  return CONNECTION_LOSS_CODES.has((error as { code?: unknown } | null)?.code);
}

export function decodeWorkspaceView(value: unknown): WorkspaceView | null {
  if (!value || typeof value !== "object") return null;
  const row = value as Record<string, unknown>;
  const revision = typeof row.revision === "string" ? Number(row.revision) : row.revision;
  if (typeof row.workspaceId !== "string" || typeof revision !== "number" || !Number.isSafeInteger(revision) || revision < 0) return null;
  const order = row.worktreeOrder ?? [];
  if (!Array.isArray(order) || !order.every((key) => typeof key === "string")) return null;
  const marks = row.marks ?? [];
  if (!Array.isArray(marks)) return null;
  const decoded: PaneMark[] = [];
  for (const entry of marks) {
    const mark = (entry ?? {}) as Record<string, unknown>;
    if (typeof mark.leafId !== "string" || typeof mark.episodeId !== "string"
      || (mark.state !== "unread" && mark.state !== "needsInput")) return null;
    decoded.push({
      leafId: mark.leafId,
      episodeId: mark.episodeId,
      state: mark.state,
      ...(typeof mark.readAt === "number" ? { readAt: mark.readAt } : {}),
    });
  }
  return {
    workspaceId: row.workspaceId,
    revision,
    worktreeOrder: order,
    marks: decoded,
  };
}
