import { Channel, invoke, isTauri } from "@tauri-apps/api/core";
import { findListedProject } from "./effectiveProjects";
import type { RegisteredProject, SpawnTerminalRequest } from "./tauri";
import type { BranchDeletionPreview, Worktree } from "./types";

export interface RegisterRemoteProjectRequest {
  workspaceId: string;
  hostId: string;
  repoPath: string;
}

export interface RegisteredRemoteProject {
  workspaceId: string;
  repoRoot: string;
  gitRoot: string | null;
  gitRemote?: string | null;
  gitCommonDir?: string | null;
  gitBranch?: string | null;
  gitHead?: string | null;
  hostId: string;
  hostLabel: string;
}

export interface RemoteClipboardImagePaste {
  remotePath: string;
  byteLength: number;
}

export interface LocalClipboardImagePaste {
  localPath: string;
  byteLength: number;
}

export function isPairedWorkspaceId(workspaceId: string | null | undefined): boolean {
  return typeof workspaceId === "string" && workspaceId.startsWith("daemon:");
}

export function isRemoteWorkspaceId(workspaceId: string | null | undefined): boolean {
  return typeof workspaceId === "string" && workspaceId.startsWith("ssh:");
}

type ProjectTargetShape = { target?: { kind?: string } | null; workspaceId?: string | null };

/** True when the project's terminals run on another machine, reached over SSH or a paired daemon. */
export function isRemoteProject(project: ProjectTargetShape): boolean {
  const kind = project.target?.kind;
  return kind === "ssh" || kind === "pairedDaemon" ||
    isRemoteWorkspaceId(project.workspaceId) || isPairedWorkspaceId(project.workspaceId);
}

/**
 * Whether this computer's daemon proxies the pane for the machine that owns it (a `daemon-session:`
 * backend id): the UI mirror of `paired_runtime::Runtime::owns`. The daemon forwards such a pane's
 * chat, files and structured chat to its owner.
 */
export function isPairedProxySessionId(backendSessionId: string | null | undefined): boolean {
  return backendSessionId?.startsWith("daemon-session:") === true;
}

/**
 * Whether a pane of an SSH document only names a session on its machine that this computer's daemon
 * has not attached to. The daemon keeps no session under such an id, so not knowing it says nothing
 * about the terminal.
 */
export function isPendingSshSessionId(backendSessionId: string | null | undefined): boolean {
  return backendSessionId?.startsWith("ssh-pending:") === true;
}

/** The machine's own id in an `ssh-pending:<length of host id>:<host id><session id>`. */
export function pendingSshOwnerSessionId(backendSessionId: string): string | null {
  const prefix = /^ssh-pending:(\d+):/.exec(backendSessionId);
  return prefix && (backendSessionId.slice(prefix[0].length + Number(prefix[1])) || null);
}

/**
 * The per-pane chat rule. A pane in a local project always serves chat. A pane in a remote project
 * serves it only when this computer's daemon proxies it to the machine that owns it.
 */
export function isChatCapableBinding(remoteProject: boolean, backendSessionId: string | null | undefined): boolean {
  return !remoteProject || isPairedProxySessionId(backendSessionId);
}

export function isChatCapablePane(project: ProjectTargetShape, backendSessionId: string | null | undefined): boolean {
  return isChatCapableBinding(isRemoteProject(project), backendSessionId);
}

export function resolvePairedStartup(workspaceId: string): SpawnTerminalRequest["startup"] {
  if (workspaceId.startsWith("daemon:")) {
    const found = findListedProject(workspaceId);
    if (found?.target?.kind === "pairedDaemon" && found.remoteWorkspaceId) {
      return {
        kind: "pairedDaemon",
        hostId: found.target.hostId,
        remoteWorkspaceId: found.remoteWorkspaceId,
      };
    }
  }
  return null;
}

/**
 * Saves the clipboard image for the pane's terminal and resolves to the path its foreground
 * process can open. `sessionId` is the daemon backend session ID; the backend uses it to detect a
 * manually typed SSH session and upload there, so `localPath` may be a path on that remote host.
 * `null` means the clipboard held no image, or — with `agentPaste` — that the pane's agent reads
 * this machine's clipboard itself and should get the paste chord instead of a path.
 */
export async function pasteClipboardImageLocally(
  sessionId: string | null,
  agentPaste = false,
): Promise<LocalClipboardImagePaste | null> {
  if (!isTauri()) {
    return null;
  }
  const result = await invoke<LocalClipboardImagePaste | null>("cmd_local_paste_clipboard_image", {
    sessionId,
    ...(agentPaste ? { agentPaste } : {}),
  });
  return result ?? null;
}

/**
 * Copies the clipboard image to the SSH host owning this workspace and resolves to the path the
 * remote agent can open. `null` means the clipboard held no image to send.
 */
export async function pasteClipboardImageToRemote(
  workspaceId: string,
): Promise<RemoteClipboardImagePaste | null> {
  let command: string | null = null;
  if (typeof workspaceId === "string") {
    if (workspaceId.startsWith("ssh:")) {
      command = "cmd_ssh_paste_clipboard_image";
    } else if (workspaceId.startsWith("daemon:")) {
      command = "cmd_daemon_paste_clipboard_image";
    }
  }
  if (!command) {
    throw { code: "UNSUPPORTED_CAPABILITY", message: "Clipboard image upload is not supported for this target." };
  }
  if (!isTauri()) {
    return null;
  }
  const result = await invoke<RemoteClipboardImagePaste | null>(command, {
    workspaceId,
  });
  return result ?? null;
}

export function toRegisteredProject(remote: RegisteredRemoteProject): RegisteredProject {
  return {
    workspaceId: remote.workspaceId,
    repoRoot: remote.repoRoot,
    gitRoot: remote.gitRoot ?? null,
    ...(remote.gitRemote ? { gitRemote: remote.gitRemote } : {}),
    ...(remote.gitCommonDir ? { gitCommonDir: remote.gitCommonDir } : {}),
    gitBranch: remote.gitBranch ?? null,
    gitHead: remote.gitHead ?? null,
    hostLabel: remote.hostLabel,
    target: {
      kind: "ssh",
      hostId: remote.hostId,
    },
  };
}

export async function registerRemoteProject(
  request: RegisterRemoteProjectRequest,
): Promise<RegisteredRemoteProject> {
  if (!isTauri()) {
    throw new Error("Remote project registration is available only in the Ferryx desktop runtime");
  }
  return invoke<RegisteredRemoteProject>("cmd_project_register_remote", { request });
}

/** Reads enabled SSH remote projects persisted in `remote_projects.json` on this desktop. */
export async function listRemoteProjects(): Promise<RegisteredRemoteProject[]> {
  if (!isTauri()) {
    return [];
  }
  try {
    return await invoke<RegisteredRemoteProject[]>("cmd_project_list_remote");
  } catch {
    return [];
  }
}

export interface RemoteDropUploadProgress {
  uploadId: string;
  fileIndex: number;
  totalFiles: number;
  fileSentBytes: number;
  fileTotalBytes: number;
  aggregateSentBytes: number;
  aggregateTotalBytes: number;
}

export interface RemoteDroppedFile {
  localPath: string;
  remotePath: string;
  byteLength: number;
}

export interface RemoteDropUploadResult {
  platform: "posix" | "windows" | string;
  files: RemoteDroppedFile[];
}

export async function uploadDroppedFilesToRemote(
  workspaceId: string,
  paths: string[],
  uploadId: string,
  onProgress?: (progress: RemoteDropUploadProgress) => void,
): Promise<RemoteDropUploadResult | null> {
  if (!isTauri()) {
    return null;
  }
  const channel = new Channel<RemoteDropUploadProgress>((progress) => {
    onProgress?.(progress);
  });
  return invoke<RemoteDropUploadResult | null>("cmd_remote_upload_dropped_files", {
    workspaceId,
    uploadId,
    paths,
    progress: channel,
  });
}

export async function cancelRemoteDropUpload(uploadId: string): Promise<boolean> {
  if (!isTauri()) {
    return false;
  }
  return invoke<boolean>("cmd_remote_upload_cancel", { uploadId });
}

export function quoteRemotePath(path: string, platform: "posix" | "windows" | string): string {
  if (platform === "windows") {
    if (/[\s]/.test(path)) {
      return `"${path}"`;
    }
    return path;
  }
  if (/[\s'"\\$`!*?[\]();&|<>]/.test(path)) {
    return `'${path.replace(/'/g, `'\\''`)}'`;
  }
  return path;
}

export interface RemoteWorktree {
  /** Absolute worktree path returned by cmd_ssh_create_remote_worktree (RemoteWorktree DTO). */
  path: string;
  head: string | null;
  branch: string | null;
  bare: boolean;
  detached: boolean;
}

export async function listRemoteWorktrees(workspaceId: string): Promise<RemoteWorktree[]> {
  if (!isTauri()) {
    return [];
  }
  return invoke<RemoteWorktree[]>("cmd_ssh_list_remote_worktrees", { workspaceId });
}

export async function createRemoteWorktree(options: {
  workspaceId: string;
  slug: string;
  baseRef?: string | null;
}): Promise<RemoteWorktree> {
  if (!isTauri()) {
    throw new Error("Remote worktree creation is available only in the Ferryx desktop runtime");
  }
  return invoke<RemoteWorktree>("cmd_ssh_create_remote_worktree", {
    workspaceId: options.workspaceId,
    slug: options.slug,
    baseRef: options.baseRef ?? null,
  });
}

export async function deleteRemoteWorktree(options: {
  workspaceId: string;
  path: string;
  force?: boolean;
}): Promise<void> {
  if (!isTauri()) {
    throw new Error("Remote worktree deletion is available only in the Ferryx desktop runtime");
  }
  return invoke<void>("cmd_ssh_delete_remote_worktree", {
    workspaceId: options.workspaceId,
    path: options.path,
    force: options.force ?? false,
  });
}

export type WorktreeDeleteServices = {
  previewDelete: (worktree: Worktree) => Promise<BranchDeletionPreview>;
  deleteSafe: (worktree: Worktree) => Promise<void>;
  deleteDestructive: (worktree: Worktree) => Promise<void>;
};

/** The owner's daemon releases its lock just after the pane's process ended. */
const LOCK_RELEASE_ATTEMPTS = 10;
const LOCK_RELEASE_DELAY_MS = 500;

type LockRefusal = { code: "WORKTREE_LOCKED"; details: { sessionHeld: true; lockHolder?: string | null } };

function heldBySession(cause: unknown): cause is LockRefusal {
  const error = cause as { code?: string; details?: { sessionHeld?: boolean } } | null;
  return error?.code === "WORKTREE_LOCKED" && error.details?.sessionHeld === true;
}

/** A session this window cannot end holds the lock; the owner's session list is not known here. */
function heldElsewhere(cause: unknown) {
  return {
    ...(cause as object),
    message: "Another desktop or window still uses this worktree. Close its panes there, then try again.",
  };
}

/**
 * `endPanes` ends this window's panes in the worktree and answers whether that can release the lock
 * of `lockHolder`, the owner's session git named. It closes nothing when it cannot.
 */
export function createRemoteWorktreeDeleteServices(
  workspaceId: string,
  endPanes?: (worktree: Worktree, lockHolder?: string | null) => Promise<boolean>,
): WorktreeDeleteServices {
  const remove = async (worktree: Worktree, force: boolean) => {
    const attempt = () => deleteRemoteWorktree({ workspaceId, path: worktree.path, force });
    try {
      return await attempt();
    } catch (cause) {
      if (!endPanes || !heldBySession(cause)) throw cause;
      if (!force) {
        // Git names the lock before the changes: a deletion it would still refuse ends no pane.
        const preview = await invoke<BranchDeletionPreview>("cmd_ssh_preview_remote_worktree_delete", {
          workspaceId,
          path: worktree.path,
        });
        if (preview.dirtyState.isDirty) {
          throw { code: "DIRTY_WORKTREE", message: "The worktree contains modified or untracked files" };
        }
      }
      if (!(await endPanes(worktree, cause.details.lockHolder))) throw heldElsewhere(cause);
    }
    for (let left = LOCK_RELEASE_ATTEMPTS; ; left -= 1) {
      try {
        return await attempt();
      } catch (cause) {
        if (!heldBySession(cause)) throw cause;
        if (left <= 1) throw heldElsewhere(cause);
        await new Promise((resolve) => setTimeout(resolve, LOCK_RELEASE_DELAY_MS));
      }
    }
  };
  return {
    // The remote host owns the truth: dirty files, upstream, and HEAD-merge state come from
    // real Git state on that machine. Never fabricate a clean/merged preview here — a guessed
    // `merged: true` is exactly what tells a user to discard work they still need.
    previewDelete: async (worktree) => {
      if (!isTauri()) {
        throw new Error("Remote worktree inspection is available only in the Ferryx desktop runtime");
      }
      return invoke<BranchDeletionPreview>("cmd_ssh_preview_remote_worktree_delete", {
        workspaceId,
        path: worktree.path,
      });
    },
    deleteSafe: (worktree) => remove(worktree, false),
    deleteDestructive: (worktree) => remove(worktree, true),
  };
}

