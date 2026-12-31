import { createPairedDaemonProjectAdapter, PairedOperationError, type PairedDaemonProjectAdapter } from "./pairedDaemonProject";
import { remoteHostStore } from "../state/remoteHostStore";
import { tr } from "../mail/app/i18n/language";
import { errorDetail, userFacingError, type PlainError } from "./userFacingError";
import { safeRandomUUID } from "./uuid";
import { isManagedBranchPrefix, worktreeIdentity, type RegisteredProject, type Worktree } from "./types";

export function pairedCodeMessage(code: string): string | null {
  switch (code) {
    case "PAIRED_HOST_UNAVAILABLE":
      return tr("That computer is offline. Open Ferryx on it and try again.", "그 컴퓨터가 오프라인입니다. 그 컴퓨터에서 Ferryx를 연 뒤 다시 시도하세요.");
    case "PAIRED_OWNER_REQUIRED":
      return tr("This worktree belongs to a paired computer that isn't available here. Reopen the project and try again.", "이 워크트리는 여기에서 사용할 수 없는 연결된 컴퓨터에 속해 있습니다. 프로젝트를 다시 연 뒤 시도하세요.");
    case "STALE_HOST_GENERATION":
      return tr("That computer's pairing changed. Reopen this dialog and try again.", "그 컴퓨터의 연결 정보가 바뀌었습니다. 이 대화 상자를 다시 열고 시도하세요.");
    case "REVISION_CONFLICT":
      return tr("The remote state changed. Review a fresh deletion preview before deleting.", "원격 상태가 바뀌었습니다. 삭제하기 전에 최신 미리보기를 다시 확인하세요.");
    case "WORKSPACE_BUSY":
      return tr("The project still has open sessions. Close them on that computer first.", "이 프로젝트에 열려 있는 세션이 있습니다. 먼저 그 컴퓨터에서 세션을 닫으세요.");
    case "DIRTY_WORKTREE":
      return tr("The remote worktree has uncommitted changes. Safe deletion was refused.", "원격 워크트리에 커밋되지 않은 변경 사항이 있어 안전 삭제가 거부되었습니다.");
    case "UNMERGED_BRANCH":
      return tr("The remote branch is unmerged. Safe deletion was refused.", "원격 브랜치가 병합되지 않아 안전 삭제가 거부되었습니다.");
    case "UNSUPPORTED_CAPABILITY":
      return tr("Update Ferryx on that computer to use this action.", "이 작업을 사용하려면 그 컴퓨터의 Ferryx를 업데이트하세요.");
    case "MUTATION_PENDING":
      return tr("The previous request is still being checked. Try again in a moment.", "이전 요청을 아직 확인하고 있습니다. 잠시 후 다시 시도하세요.");
    case "CROSS_HOST_RESULT":
    case "INVALID_NAMESPACE":
    case "INVALID_RESPONSE":
      return tr("Couldn't verify that computer's response. Reopen this dialog and try again.", "그 컴퓨터의 응답을 확인할 수 없습니다. 이 대화 상자를 다시 열고 시도하세요.");
    default:
      return null;
  }
}

export function pairedActionMessage(cause: unknown): string {
  const lead = tr("Couldn't complete the action on that computer.", "그 컴퓨터에서 작업을 완료하지 못했습니다.");
  if (!(cause instanceof PairedOperationError)) return userFacingError(cause, { lead });
  const message = pairedCodeMessage(cause.code) ?? userFacingError(cause, { lead });
  return cause.ambiguous
    ? `${message} ${tr("Ferryx couldn't confirm whether the change finished. Try again to check its status before repeating it.", "변경이 완료되었는지 확인하지 못했습니다. 다시 시도해 상태를 먼저 확인하세요.")}`
    : message;
}

export function pairedActionPlainError(cause: unknown): PlainError {
  const base = errorDetail(cause);
  const requestId = cause instanceof PairedOperationError && cause.ambiguous && cause.requestId
    ? `request ${cause.requestId}`
    : null;
  const detail = [base, requestId].filter(Boolean).join(" — ") || null;
  return { text: pairedActionMessage(cause), detail };
}

/** Captures ownership at dialog open; switching the selected machine cannot reroute a mutation. */
export function createPairedWorktreeActions(project: RegisteredProject, supplied?: PairedDaemonProjectAdapter) {
  if (project.target?.kind !== "pairedDaemon" || !project.remoteWorkspaceId) throw new PairedOperationError("PAIRED_OWNER_REQUIRED");
  const host = remoteHostStore.getState().hosts[project.target.hostId];
  const adapter = supplied ?? (host?.generation ? createPairedDaemonProjectAdapter({ hostId: project.target.hostId, generation: host.generation }) : null);
  const workspaceId = project.remoteWorkspaceId;
  let pending: { requestId: string; kind: "create" | "delete" } | null = null;
  let revision: string | null = null;
  function ready() {
    if (!adapter) throw new PairedOperationError("PAIRED_HOST_UNAVAILABLE");
    return adapter;
  }
  function owned(row: { workspaceId: string } & Omit<Worktree, "workspaceId">): Worktree {
    if (row.workspaceId !== workspaceId) throw new PairedOperationError("CROSS_HOST_RESULT");
    return { ...row, workspaceId: project.workspaceId };
  }
  async function reconcile(a: PairedDaemonProjectAdapter, kind: "create" | "delete"): Promise<Worktree | null> {
    if (!pending || pending.kind !== kind) throw new PairedOperationError("MUTATION_PENDING");
    const result = await a.operation(pending.requestId);
    if (result.state !== "completed") throw new PairedOperationError("MUTATION_PENDING", false, pending.requestId, {}, true);
    if (result.outcome.kind === "error" && result.outcome.error) {
      pending = null;
      throw new PairedOperationError(result.outcome.error.code);
    }
    if (kind === "create" && result.outcome.kind === "worktree" && result.outcome.worktree) {
      const row = owned(result.outcome.worktree);
      pending = null;
      return row;
    }
    if (kind === "delete" && result.outcome.kind === "noContent") { pending = null; return null; }
    throw new PairedOperationError("INVALID_RESPONSE");
  }
  return {
    async create(slug: string): Promise<Worktree> {
      const a = ready();
      if (pending) return (await reconcile(a, "create"))!;
      const requestId = safeRandomUUID();
      try {
        return owned(await a.createWorktree({ requestId, workspaceId, worktree: { wsId: workspaceId, slug } }));
      } catch (cause) {
        if (cause instanceof PairedOperationError && cause.ambiguous) pending = { requestId, kind: "create" };
        throw cause;
      }
    },
    async previewDelete(worktree: Worktree) {
      const identity = worktreeIdentity(worktree);
      const branchParts = worktree.branch?.replace(/^refs\/heads\//, "").split("/");
      const branchWsId = branchParts && isManagedBranchPrefix(branchParts[0]) ? branchParts[1] : null;
      if (!identity || identity.wsId !== workspaceId || (branchWsId && branchWsId !== workspaceId)) throw new PairedOperationError("INVALID_NAMESPACE");
      const a = ready();
      const status = await a.worktreeStatus(workspaceId, identity);
      if (status.workspaceId !== workspaceId || status.worktree.wsId !== identity.wsId || status.worktree.slug !== identity.slug) throw new PairedOperationError("CROSS_HOST_RESULT");
      if (!status.branchDeletion) throw new PairedOperationError("INVALID_NAMESPACE");
      revision = status.revision;
      return status.branchDeletion;
    },
    async deleteSafe(worktree: Worktree) {
      const a = ready();
      if (pending) { await reconcile(a, "delete"); return; }
      const identity = worktreeIdentity(worktree);
      const branchParts = worktree.branch?.replace(/^refs\/heads\//, "").split("/");
      const branchWsId = branchParts && isManagedBranchPrefix(branchParts[0]) ? branchParts[1] : null;
      if (!identity || identity.wsId !== workspaceId || (branchWsId && branchWsId !== workspaceId) || revision === null) throw new PairedOperationError("INVALID_NAMESPACE");
      const requestId = safeRandomUUID();
      try {
        await a.deleteWorktree({ requestId, workspaceId, worktree: identity, expectedRevision: revision, deleteBranch: true });
      } catch (cause) {
        if (cause instanceof PairedOperationError && cause.ambiguous) pending = { requestId, kind: "delete" };
        throw cause;
      }
    },
    async deleteDestructive(): Promise<void> { throw new PairedOperationError("UNSUPPORTED_CAPABILITY"); },
  };
}
