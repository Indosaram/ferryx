// The phone sidebar's worktree and project actions that need the owning computer: lane lifecycle,
// agent state reset, restore after delete and the project menu. Each is offered only when that
// computer advertises it.
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { toast } from "sonner";

import { ErrorNote } from "../components/ui/ErrorNote";
import { copyTextToClipboard } from "../lib/clipboard";
import { LANE_LIFECYCLE_UNDO_MS, type LaneLifecycleAction, type LaneLifecycleState, type LaneLifecycleView } from "../lib/sidebarPersistence";
import { toastError } from "../lib/toastError";
import { MobileSheet } from "./chat/MobileSheet";
import type { RemoteSidebarTarget } from "./RemoteSidebar";
import { WORKTREES_ROUTE, type WorktreeDeleteTarget, type WorktreeRetirementReceipt, type WorktreeResponse } from "./RemoteWorktreeDeleteSheet";
import type { RemoteSidebarSection } from "./useRemoteSidebarModel";
import { errorDetail, plainError, type PlainError } from "../lib/userFacingError";
import { tr } from "../mail/app/i18n/language";

export type RemoteWorktreeSend = (
  machineId: string | null,
  path: string,
  init: { readonly method: "GET" | "POST" | "DELETE"; readonly body?: string },
) => Promise<WorktreeResponse | null>;

export type RemoteProjectAction = "copy-path" | "add-worktree" | "remove";

export type RemoteProjectActionTarget = {
  readonly machineId: string;
  readonly machineLabel: string;
  readonly workspaceId: string;
  readonly label: string;
  readonly path: string | null;
};

export type RemoteWorktreeRowActions = {
  readonly capabilitiesOf: (machineId: string) => readonly string[];
  readonly onLaneAction: (target: RemoteSidebarTarget, action: LaneLifecycleAction) => void;
  readonly onResetAgentState: (target: RemoteSidebarTarget, sessionIds: readonly string[]) => void;
  readonly onProjectMenuAction: (target: RemoteProjectActionTarget, action: RemoteProjectAction) => void;
};

const LANE_DONE: Record<LaneLifecycleAction, string> = {
  pin: "Pinned",
  settle: "Settled",
  snooze: "Snoozed",
  archive: "Archived",
  activate: "Reactivated",
};

const LANE_STATE: Record<LaneLifecycleAction, LaneLifecycleState> = {
  pin: "pinned",
  settle: "settled",
  snooze: "snoozed",
  archive: "archived",
  activate: "active",
};

const NO_CAPABILITIES: readonly string[] = [];

type LaneOverride = { readonly state: LaneLifecycleState; readonly revision: number };

/** The workspace segment of a lifecycle key (`w:<ws>/<slug>` or `p:<ws>/<path>`). */
function laneWorkspaceId(key: string): string {
  return key.slice(2, key.startsWith("w:") ? key.lastIndexOf("/") : key.indexOf("/"));
}

function parseJson(body: string): Record<string, unknown> | null {
  try {
    const value = JSON.parse(body) as unknown;
    return value !== null && typeof value === "object" ? (value as Record<string, unknown>) : null;
  } catch (error) {
    if (error instanceof SyntaxError) return null;
    throw error;
  }
}

function errorCode(response: WorktreeResponse): string | undefined {
  const code = (parseJson(response.body)?.error as { code?: unknown } | undefined)?.code;
  return typeof code === "string" ? code : undefined;
}

export function useRemoteWorktreeActions({ sections, send, onChanged, onAddWorktree }: {
  readonly sections: readonly RemoteSidebarSection[];
  readonly send: RemoteWorktreeSend;
  readonly onChanged: (machineId: string | null) => void;
  readonly onAddWorktree: (target: { machineId: string; workspaceId: string; machineDisplayName: string }) => void;
}) {
  const sendRef = useRef(send);
  sendRef.current = send;
  const [capabilities, setCapabilities] = useState<Readonly<Record<string, readonly string[]>>>({});
  const requested = useRef(new Set<string>());
  const connected = sections.filter((section) => section.state === "ok").map((section) => section.machineId);
  const connectedKey = connected.join("\u0000");

  useEffect(() => {
    const ids = connectedKey ? connectedKey.split("\u0000") : [];
    // A computer that dropped is asked again when it returns: it may have been updated.
    for (const id of requested.current) if (!ids.includes(id)) requested.current.delete(id);
    for (const machineId of ids) {
      if (requested.current.has(machineId)) continue;
      requested.current.add(machineId);
      const failed = (reason: unknown) => {
        requested.current.delete(machineId);
        console.warn("Capability read failed", machineId, reason);
      };
      void sendRef.current(machineId, "/api/v1/capabilities", { method: "GET" }).then((response) => {
        const names = response?.status === 200 ? parseJson(response.body)?.capabilities : undefined;
        if (!Array.isArray(names)) return failed(response?.status ?? "unreachable");
        setCapabilities((current) => ({ ...current, [machineId]: names.filter((name): name is string => typeof name === "string") }));
      }, failed);
    }
  }, [connectedKey]);

  const capabilitiesOf = useCallback(
    (machineId: string | null) => (machineId ? capabilities[machineId] : undefined) ?? NO_CAPABILITIES,
    [capabilities],
  );

  // What the computer answered to a lane write, shown until the sidebar read catches up.
  const [lanes, setLanes] = useState<Readonly<Record<string, LaneOverride>>>({});
  const [pendingLanes, setPendingLanes] = useState<Readonly<Record<string, LaneLifecycleState>>>({});
  const overlaid = useMemo(() => sections.map((section) => {
    if (!section.model) return section;
    let changed = false;
    const projects = section.model.projects.map((project) => ({
      ...project,
      worktrees: project.worktrees.map((node) => {
        const key = `${section.machineId}\u0000${node.lifecycleKey}`;
        const pending = pendingLanes[key];
        const written = lanes[key];
        const lane = written && written.revision >= (node.lifecycleRevision ?? -Infinity) ? written : null;
        if (!pending && !lane) return node;
        changed = true;
        return {
          ...node,
          ...(lane ? { lifecycle: lane.state, lifecycleRevision: lane.revision } : {}),
          ...(pending ? { lifecycle: pending } : {}),
        };
      }),
    }));
    return changed ? { ...section, model: { ...section.model, projects } } : section;
  }), [lanes, pendingLanes, sections]);

  const writeLane = useCallback(async (
    target: RemoteSidebarTarget,
    action: LaneLifecycleAction,
    expectedRevision: number | undefined,
  ): Promise<number | undefined> => {
    const { machineId, node } = target;
    const name = node.worktreeSlug ?? node.label;
    const failureLead = tr(
      `Couldn't save the lane change for ${name}.`,
      `${name}의 레인 변경 사항을 저장하지 못했습니다.`,
    );
    try {
      const response = await sendRef.current(machineId, `${WORKTREES_ROUTE}/lane`, {
        method: "POST",
        body: JSON.stringify({
          worktreeKey: node.lifecycleKey,
          workspaceId: laneWorkspaceId(node.lifecycleKey),
          path: node.path,
          action,
          ...(action === "pin" ? { pinned: true } : {}),
          ...(expectedRevision === undefined ? {} : { expectedRevision }),
        }),
      });
      // A 409 carries the row the computer actually holds: show it, and say the write lost.
      const row = response ? parseJson(response.body)?.row as LaneLifecycleView | undefined : undefined;
      if (row) {
        setLanes((current) => ({
          ...current,
          [`${machineId}\u0000${node.lifecycleKey}`]: { state: row.effectiveState, revision: row.revision },
        }));
        onChanged(machineId);
      }
      if (response?.status !== 200 || !row) {
        const code = response ? errorCode(response) : undefined;
        console.warn("Lane write refused", response?.status, code);
        if (response?.status === 409) {
          toast.error(tr(
            `${name} changed elsewhere. Showing its current state.`,
            `${name}이(가) 다른 곳에서 변경되었습니다. 현재 상태를 표시합니다.`,
          ));
        } else {
          toastError(
            response ? { status: response.status, ...(code ? { code } : {}) } : new TypeError("unreachable"),
            failureLead,
          );
        }
      }
      return row?.revision;
    } catch (reason) {
      console.warn("Lane write failed", reason);
      toastError(reason, failureLead);
      return undefined;
    }
  }, [onChanged]);

  // As on the desktop, nothing is written until the undo window closes, so Undo leaves the row
  // exactly as it was (pinned, snoozed until, settled).
  const pendingWrites = useRef(new Map<string, { readonly timer: ReturnType<typeof setTimeout>; readonly commit: () => void }>());
  const lastWrites = useRef(new Map<string, Promise<number | undefined>>());

  const dropPending = useCallback((key: string) => {
    const pending = pendingWrites.current.get(key);
    if (!pending) return;
    clearTimeout(pending.timer);
    pendingWrites.current.delete(key);
    setPendingLanes(({ [key]: _dropped, ...rest }) => rest);
  }, []);

  useEffect(() => {
    // A backgrounded phone may never run the timer: write what is still waiting.
    const flush = () => {
      for (const pending of [...pendingWrites.current.values()]) pending.commit();
    };
    const onHidden = () => {
      if (document.visibilityState === "hidden") flush();
    };
    document.addEventListener("visibilitychange", onHidden);
    return () => {
      document.removeEventListener("visibilitychange", onHidden);
      flush();
    };
  }, []);

  const onLaneAction = useCallback((target: RemoteSidebarTarget, action: LaneLifecycleAction) => {
    const { machineId, node } = target;
    const key = `${machineId}\u0000${node.lifecycleKey}`;
    pendingWrites.current.get(key)?.commit();
    const commit = () => {
      dropPending(key);
      const before = lastWrites.current.get(key) ?? Promise.resolve(undefined);
      lastWrites.current.set(key, before.then((written) => writeLane(
        target,
        action,
        written !== undefined && written > (node.lifecycleRevision ?? -Infinity) ? written : node.lifecycleRevision,
      )));
    };
    pendingWrites.current.set(key, { timer: setTimeout(commit, LANE_LIFECYCLE_UNDO_MS), commit });
    setPendingLanes((current) => ({ ...current, [key]: LANE_STATE[action] }));
    toast(`${LANE_DONE[action]} ${node.worktreeSlug ?? node.label}`, {
      duration: LANE_LIFECYCLE_UNDO_MS,
      action: { label: "Undo", onClick: () => dropPending(key) },
    });
  }, [dropPending, writeLane]);

  const onResetAgentState = useCallback((target: RemoteSidebarTarget, sessionIds: readonly string[]) => {
    void Promise.allSettled(sessionIds.map(async (sessionId) => {
      const response = await sendRef.current(target.machineId, `/api/v1/workspace/sessions/${encodeURIComponent(sessionId)}/agent-state/reset`, { method: "POST" });
      if (!response || response.status >= 300) throw new Error(`reset refused: ${response?.status ?? "unreachable"}`);
    })).then((results) => {
      const failures = results.filter((result) => result.status === "rejected");
      if (failures.length === 0) {
        toast.success("Agent state reset");
        onChanged(target.machineId);
        return;
      }
      console.warn("Agent state reset failed", failures);
      toastError(
        failures[0]?.reason,
        tr(
          `Couldn't reset agent state for ${failures.length} of ${sessionIds.length} sessions.`,
          `${sessionIds.length}개 세션 중 ${failures.length}개의 에이전트 상태를 초기화하지 못했습니다.`,
        ),
      );
    });
  }, [onChanged]);

  const restoreAction = useCallback((target: WorktreeDeleteTarget, receipt: WorktreeRetirementReceipt) => ({
    label: "Restore",
    onClick: () => {
      const failureLead = tr(
        `Couldn't restore ${target.label}.`,
        `${target.label}을(를) 복원하지 못했습니다.`,
      );
      void sendRef.current(target.machineId, `${WORKTREES_ROUTE}/restore`, {
        method: "POST",
        body: JSON.stringify({ workspaceId: target.workspaceId, receiptId: receipt.id }),
      }).then((response) => {
        if (response && response.status >= 200 && response.status < 300) {
          onChanged(target.machineId);
          toast.success(`Restored ${target.label}`);
          return;
        }
        const code = response ? errorCode(response) : undefined;
        console.warn("Worktree restore refused", response?.status, code);
        toastError(
          response ? { status: response.status, ...(code ? { code } : {}) } : new TypeError("unreachable"),
          failureLead,
        );
      }, (reason: unknown) => {
        console.warn("Worktree restore failed", reason);
        toastError(reason, failureLead);
      });
    },
  }), [onChanged]);

  const [removing, setRemoving] = useState<RemoteProjectActionTarget | null>(null);
  const [removeBusy, setRemoveBusy] = useState(false);
  const [removeError, setRemoveError] = useState<PlainError | string | null>(null);

  const onProjectMenuAction = useCallback((target: RemoteProjectActionTarget, action: RemoteProjectAction) => {
    if (action === "add-worktree") {
      onAddWorktree({ machineId: target.machineId, workspaceId: target.workspaceId, machineDisplayName: target.machineLabel });
    } else if (action === "remove") {
      setRemoveError(null);
      setRemoving(target);
    } else if (target.path) {
      void copyTextToClipboard(target.path).then((ok) => {
        if (ok) toast.success("Path copied to clipboard");
        else toast.error(tr("Couldn't copy the path to the clipboard.", "경로를 클립보드에 복사하지 못했습니다."));
      });
    }
  }, [onAddWorktree]);

  const removeProject = async () => {
    if (!removing || removeBusy) return;
    setRemoveBusy(true);
    setRemoveError(null);
    try {
      const listed = await sendRef.current(removing.machineId, "/api/v1/workspace/projects", { method: "GET" });
      const revision = listed?.status === 200 ? parseJson(listed.body)?.revision : undefined;
      const response = revision === undefined ? listed : await sendRef.current(
        removing.machineId,
        `/api/v1/workspace/projects/${encodeURIComponent(removing.workspaceId)}`,
        { method: "DELETE", body: JSON.stringify({ requestId: crypto.randomUUID(), expectedRevision: revision }) },
      );
      if (revision !== undefined && response && response.status >= 200 && response.status < 300) {
        setRemoving(null);
        onChanged(removing.machineId);
        toast.success(`Removed ${removing.label}`);
        return;
      }
      const code = response ? errorCode(response) : undefined;
      console.warn("Project removal refused", response?.status, code);
      const rawError = response ? { status: response.status, ...(code ? { code } : {}) } : new TypeError("unreachable");
      const specific =
        code === "PROJECT_BUSY"
          ? tr("This project has open terminals. Close them before removing it.", "이 프로젝트에 열려 있는 터미널이 있습니다. 제거하기 전에 먼저 닫으세요.")
          : code === "PROJECT_NOT_FOUND"
            ? tr("This project is managed by the desktop app. Remove it there.", "이 프로젝트는 데스크톱 앱에서 관리됩니다. 데스크톱 앱에서 제거하세요.")
            : undefined;
      setRemoveError(
        specific
          ? { text: specific, detail: errorDetail(rawError) }
          : plainError(rawError, tr("Couldn't remove the project.", "프로젝트를 제거하지 못했습니다.")),
      );
    } catch (reason) {
      console.warn("Project removal failed", reason);
      setRemoveError(plainError(reason, tr("Couldn't remove the project.", "프로젝트를 제거하지 못했습니다.")));
    } finally {
      setRemoveBusy(false);
    }
  };

  const element = (
    <MobileSheet
      open={removing !== null}
      onOpenChange={(open) => {
        if (!open && !removeBusy) setRemoving(null);
      }}
      title="Remove project"
      ariaLabel="Remove project"
      testId="remove-project-sheet"
    >
      <div className="space-y-3 px-2 pb-3">
        <p className="text-sm text-chat-foreground">
          Remove <span className="font-medium">{removing?.label}</span> from Ferryx? Its files stay on your computer.
        </p>
        {removeError ? <ErrorNote error={removeError} className="rounded-lg bg-destructive/10 p-3 text-sm text-chat-foreground" /> : null}
        <button
          type="button"
          data-testid="remove-project-confirm"
          disabled={removeBusy}
          onClick={() => void removeProject()}
          className="flex h-11 w-full items-center justify-center rounded-lg bg-chat-danger px-4 text-sm font-medium text-chat-screen disabled:pointer-events-none disabled:opacity-50"
        >
          {removeBusy ? "Removing..." : "Remove Project"}
        </button>
      </div>
    </MobileSheet>
  );

  const actions = useMemo<RemoteWorktreeRowActions>(
    () => ({ capabilitiesOf, onLaneAction, onResetAgentState, onProjectMenuAction }),
    [capabilitiesOf, onLaneAction, onResetAgentState, onProjectMenuAction],
  );

  return { sections: overlaid, actions, capabilitiesOf, restoreAction, element };
}
