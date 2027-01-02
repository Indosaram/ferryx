// A result that the person looks at on this phone counts as read on the computer too.
import { ConnectionError, faultOf } from "../../connection/faults";
import type { Computer } from "./computer";
import { type PaneMark, readRemoteView, sessionLeafIds, type WorkspaceView, writeRemoteViewReads } from "./shared";

export type Viewed = { readonly workspaceId: string; readonly worktreeSlug: string | null; readonly worktreePath: string | null; readonly sessionId: string };

/** How often a write follows a newer view of the computer before it waits for the next event. */
const WRITES = 3;
const nameOf = ({ leafId, episodeId }: PaneMark) => `${leafId}\0${episodeId}`;

function kindOf(frame: string): { readonly type: unknown; readonly workspaceId: unknown } {
  try {
    const parsed = JSON.parse(frame) as { type?: unknown; workspaceId?: unknown } | null;
    return { type: parsed?.type, workspaceId: parsed?.workspaceId };
  } catch {
    return { type: null, workspaceId: null };
  }
}

/**
 * Runs while `viewed` is on the screen. It reads which pane shows the session and marks only that one.
 * When a read fails nothing is written; the next event of the computer starts it again.
 */
export function createReadMarks({ requests, onFrame }: Pick<Computer, "requests" | "onFrame">, viewed: Viewed) {
  const { ask } = requests;
  const { workspaceId, sessionId } = viewed;
  const written = new Set<string>();
  let busy = false;
  let again = false;
  let failed = false;
  let over = false;

  const unreadIn = (view: WorkspaceView) => view.marks.filter((mark) => mark.readAt === undefined && !written.has(nameOf(mark)));

  async function write(first: WorkspaceView, leaves: ReadonlySet<string>): Promise<void> {
    let view = first;
    for (let count = 0; count < WRITES && !over; count += 1) {
      const mine = unreadIn(view).filter(({ leafId }) => leaves.has(leafId));
      if (mine.length === 0) return;
      const answer = await writeRemoteViewReads(ask, workspaceId, view.revision, mine.map(({ leafId, episodeId }) => ({ leafId, episodeId })));
      if (!answer.conflict) return mine.forEach((mark) => written.add(nameOf(mark)));
      view = answer.view;
    }
    failed = true;
  }

  async function lookOnce(): Promise<void> {
    const view = await readRemoteView(ask, workspaceId);
    failed = view === null;
    if (!view || over || unreadIn(view).length === 0) return;
    const leaves = await sessionLeafIds(ask, viewed, sessionId);
    failed = leaves === null;
    if (leaves && !over) await write(view, leaves);
  }

  async function look(): Promise<void> {
    again = true;
    if (busy) return;
    busy = true;
    while (again && !over) {
      again = false;
      try {
        await lookOnce();
      } catch (error) {
        failed = true;
        console.warn("A result could not be marked as read", error instanceof ConnectionError ? error.code : faultOf(error).code);
      }
    }
    busy = false;
  }

  const stop = onFrame((frame) => {
    const event = kindOf(frame);
    if (event.type === "sidebarChanged" && (failed || workspaceId.startsWith("ssh:"))) void look();
    if (event.type === "inventoryInvalidated" && (failed || typeof event.workspaceId !== "string" || event.workspaceId === workspaceId)) void look();
  });
  void look();
  return () => {
    over = true;
    stop();
  };
}
