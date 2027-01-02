import { invoke, isTauri } from "@tauri-apps/api/core";
import { remoteHostStore, type RemoteHostStore } from "../state/remoteHostStore";
import { noteMachineAnswered, pairedMachineKey } from "./machineContact";
import { notePaneContinuitySupport } from "./paneContinuity";
import { isMachineUnreachable } from "./recoveryReasonCopy";
import { decodeMachineJson, decodePairedProject, decodeU64, type DiscoveredRepositories } from "./pairedDaemonContracts";
import { decodeSharedLayout, isValidSharedWorktreeKey, type SharedLayout } from "../state/layoutSync";
import { decodeWorkspaceView, type WorkspaceView } from "./workspaceView";
import type { AgentContinueStartup } from "./tauri";
import type { AgentProviderSession } from "./types";
import type {
  BrowserSessionSummary,
  EngineInstallAnswer,
  EngineInstallFinished,
  EngineInstallStatus,
} from "../remote/headlessBrowserApi";

export interface PairedHostContext { readonly hostId: string; readonly generation: string }
export interface WorktreeIdentity { wsId: string; slug: string }
export interface RegisterProjectRequest { requestId: string; repoPath: string }
export interface UnregisterProjectRequest { requestId: string; expectedRevision: string }
export interface CreateWorktreeRequest { requestId: string; workspaceId: string; worktree: WorktreeIdentity; baseRef?: string }
export interface DeleteWorktreeRequest extends Omit<CreateWorktreeRequest, "baseRef"> { deleteBranch: boolean; expectedRevision: string }
export interface CreateSessionRequest {
  requestId: string; workspaceId: string; worktree: WorktreeIdentity | null; cols: number; rows: number;
  inheritFromSessionId: string | null; cwdRelative: string | null;
  startup: { kind: "shell" } | { kind: "agentResume"; agentType: string; providerSession: AgentProviderSession } | AgentContinueStartup;
}
export interface CloseSessionRequest { requestId: string; daemonEpoch: string }
export type PairedHostOperation =
  | { kind: "capabilities" } | { kind: "directories"; path?: string; includeHidden: boolean }
  | { kind: "discoverRepos"; path?: string; depth?: number; includeHidden: boolean }
  | { kind: "projects" } | { kind: "registerProject"; request: RegisterProjectRequest }
  | { kind: "unregisterProject"; workspaceId: string; request: UnregisterProjectRequest }
  | { kind: "worktrees"; workspaceId: string }
  | { kind: "worktreeStatus"; workspaceId: string; worktree: WorktreeIdentity }
  | { kind: "createWorktree"; request: CreateWorktreeRequest }
  | { kind: "deleteWorktree"; request: DeleteWorktreeRequest }
  | { kind: "sessions"; workspaceId?: string }
  | { kind: "session"; sessionId: string; daemonEpoch: string }
  | { kind: "createSession"; request: CreateSessionRequest }
  | { kind: "closeSession"; sessionId: string; request: CloseSessionRequest }
  | { kind: "restorePane"; sessionId: string }
  | { kind: "operation"; requestId: string }
  | { kind: "layoutGet"; workspaceId: string; worktreeKey?: string; afterRevision?: number }
  | { kind: "layoutPut"; workspaceId: string; worktreeKey?: string; baseRevision: number; tabs: unknown }
  | { kind: "viewGet"; workspaceId: string; afterRevision?: number }
  | { kind: "viewPut"; workspaceId: string; baseRevision: number; worktreeOrder?: string[]; read: { leafId: string; episodeId: string }[] }
  | { kind: "browserSessions" }
  | { kind: "browserOpen"; url: string }
  | { kind: "browserClose"; browserId: string }
  | { kind: "browserEngineStatus" }
  | { kind: "browserEngineInstall" };
export interface PairedHostOperationRequest extends PairedHostContext { operation: PairedHostOperation }
export type PairedHostInvoke = (command: "paired_host_operation", args: { request: PairedHostOperationRequest }) => Promise<unknown>;
export class PairedOperationError extends Error {
  constructor(readonly code: string, readonly retryable = false, readonly requestId?: string,
    readonly details: Record<string, unknown> = {}, readonly ambiguous = false) { super(code); this.name = "PairedOperationError"; }
}
function invalid(code = "INVALID_RESPONSE"): never { throw new PairedOperationError(code); }
function object(value: unknown): Record<string, unknown> {
  if (!value || typeof value !== "object" || Array.isArray(value)) return invalid();
  return Object.fromEntries(Object.entries(value));
}
function remoteId(value: unknown): string {
  if (typeof value !== "string" || !/^[A-Za-z0-9][A-Za-z0-9._-]{0,255}$/.test(value) || value === "." || value === "..") return invalid("INVALID_REMOTE_WORKSPACE_ID");
  return value;
}
function desktopId(value: unknown): string {
  if (typeof value !== "string" || !/^daemon:[a-f0-9]{64}$/.test(value)) return invalid();
  return value;
}
function json(kind: string, value: unknown) { return decodeMachineJson(kind, JSON.stringify(value)); }
function capabilities(value: unknown) { const v = json("capabilities", value); if (!("apiVersion" in v) || v.apiVersion === undefined) return invalid(); return v; }
function directories(value: unknown) { const v = json("directories", value); if (!("homePath" in v) || v.homePath === undefined) return invalid(); return v; }
function discoveredRepos(value: unknown, hostId: string): DiscoveredRepositories {
  const v = json("repositories", value);
  if (!("repos" in v) || v.repos === undefined) return invalid();
  for (const row of v.repos) {
    if (row.target.hostId !== hostId) return invalid("CROSS_HOST_RESULT");
    if (row.remoteWorkspaceId !== null) remoteId(row.remoteWorkspaceId);
  }
  return v;
}
function projectMetadata(value: unknown) { const v = json("project", value); if (!("availability" in v) || v.availability === undefined) return invalid(); return v; }
function projectList(value: unknown) { const v = json("projects", value); if (!("projects" in v) || v.projects === undefined) return invalid(); return v; }
function worktrees(value: unknown) { const v = json("worktrees", value); if (!("worktrees" in v) || v.worktrees === undefined) return invalid(); return v; }
function worktree(value: unknown) { const v = json("worktree", value); if (!("managed" in v) || v.managed === undefined) return invalid(); return v; }
function worktreeStatus(value: unknown) { const v = json("worktreeStatus", value); if (!("dirtyCount" in v) || v.dirtyCount === undefined) return invalid(); return v; }
function sessions(value: unknown) { const v = json("sessions", value); if (!("sessions" in v) || v.sessions === undefined) return invalid(); return v; }
function session(value: unknown) { const v = json("session", value); if (!("startSequence" in v) || v.startSequence === undefined) return invalid(); return v; }
function sessionDetail(value: unknown) { const v = json("sessionDetail", value); if (!("status" in v) || v.status === undefined) return invalid(); return v; }
function operation(value: unknown) { const v = json("operation", value); if (!("state" in v) || v.state === undefined) return invalid(); return v; }
function machineError(value: unknown) { const v = json("error", value); if (!("error" in v) || v.error === undefined) return invalid(); return v; }
function pairedProject(value: unknown, hostId: string) {
  const base = decodePairedProject(value);
  if (base.target.hostId !== hostId) return invalid("CROSS_HOST_RESULT");
  remoteId(base.remoteWorkspaceId);
  return { ...projectMetadata(value), ...base };
}
function mappedProjects(value: unknown, hostId: string) {
  const list = projectList(value), raw = object(value);
  if (!Array.isArray(raw.projects)) return invalid();
  return { ...list, projects: raw.projects.map(row => pairedProject(row, hostId)),
    unavailableWorkspaceIds: list.unavailableWorkspaceIds.map(desktopId) };
}
type AdmittedOperation = Exclude<PairedHostOperation, { kind: "capabilities" }>;
const requiredCapability: Record<AdmittedOperation["kind"], string> = {
  directories: "directoryBrowseV1", discoverRepos: "repoDiscoveryV1", projects: "machineWorkspaceV1", registerProject: "machineWorkspaceV1",
  unregisterProject: "machineWorkspaceV1", worktrees: "managedWorktreesV1", worktreeStatus: "managedWorktreesV1",
  createWorktree: "managedWorktreesV1", deleteWorktree: "managedWorktreesV1", sessions: "terminalCreateV1",
  session: "terminalCreateV1", createSession: "terminalCreateV1", closeSession: "terminalCreateV1", restorePane: "paneContinuityV1", operation: "machineWorkspaceV1",
  layoutGet: "layoutSyncV1", layoutPut: "layoutSyncV1",
  viewGet: "workspaceViewV1", viewPut: "workspaceViewV1",
  browserSessions: "browserRemoteV1", browserOpen: "browserHeadlessV1", browserClose: "browserHeadlessV1",
  browserEngineStatus: "browserHeadlessV1", browserEngineInstall: "browserHeadlessV1",
};
function browserSession(value: unknown): BrowserSessionSummary {
  const row = object(value);
  if (typeof row.browserId !== "string" || !row.browserId) return invalid();
  const owner = row.owner === "desktop" || row.owner === "headless" || row.owner === "none" ? row.owner : undefined;
  const state = row.state === "live" || row.state === "asleep" ? row.state : undefined;
  return {
    browserId: row.browserId,
    ...(typeof row.title === "string" ? { title: row.title } : {}),
    ...(typeof row.url === "string" ? { url: row.url } : {}),
    ...(typeof row.visible === "boolean" ? { visible: row.visible } : {}),
    ...(typeof row.tabId === "string" && row.tabId ? { tabId: row.tabId } : {}),
    ...(typeof row.machineId === "string" && row.machineId ? { machineId: row.machineId } : {}),
    ...(typeof row.hostId === "string" && row.hostId ? { hostId: row.hostId } : {}),
    ...(typeof row.hostLabel === "string" && row.hostLabel ? { hostLabel: row.hostLabel } : {}),
    ...(owner ? { owner } : {}),
    ...(state ? { state } : {}),
    ...(typeof row.profileId === "string" && row.profileId ? { profileId: row.profileId } : {}),
    ...(typeof row.isAgentTab === "boolean" ? { isAgentTab: row.isAgentTab } : {}),
  };
}
function browserSessions(value: unknown): BrowserSessionSummary[] {
  return Array.isArray(value) ? value.map(browserSession) : invalid();
}
function browserEngineLastInstall(value: unknown): EngineInstallFinished | null {
  if (value === null || value === undefined) return null;
  const row = object(value);
  if (row.ok === true) return { kind: "finished", ok: true };
  const details = row.details && typeof row.details === "object" && !Array.isArray(row.details)
    ? (row.details as { reason?: unknown })
    : null;
  const reason = typeof details?.reason === "string" ? details.reason : null;
  return {
    kind: "finished",
    ok: false,
    code: typeof row.code === "string" ? row.code : "BROWSER_ENGINE_INSTALL_FAILED",
    message: typeof row.message === "string" ? row.message : "",
    reason,
  };
}
function browserEngineStatus(value: unknown): EngineInstallStatus {
  const row = object(value);
  return {
    ready: row.ready === true,
    installing: row.installing === true,
    lastInstall: browserEngineLastInstall(row.lastInstall),
  };
}
function browserEngineInstall(value: unknown): EngineInstallAnswer {
  const row = object(value);
  return {
    installed: row.installed === true,
    started: row.started === true,
  };
}
function safeError(value: unknown): PairedOperationError {
  try {
    const native = object(value);
    const envelope = "machineError" in native ? { error: native.machineError } : native;
    if ("machineError" in native && native.machineError === null) {
      if (typeof native.code !== "string" || !/^[A-Z][A-Z0-9_]{0,63}$/.test(native.code)
        || typeof native.ambiguous !== "boolean" || !(native.requestId === null || typeof native.requestId === "string")) return invalid();
      if (native.requestId !== null) json("operation", { state: "pending", requestId: native.requestId });
      return new PairedOperationError(native.code, false, native.requestId ?? undefined, {}, native.ambiguous);
    }
    const parsed = machineError(envelope).error;
    if (!/^[A-Z][A-Z0-9_]{0,63}$/.test(parsed.code)) return invalid();
    // Native sanitizes machine details; never expose arbitrary rejection text or body.
    return new PairedOperationError(parsed.code, parsed.retryable, parsed.requestId, parsed.details, native.ambiguous === true);
  } catch { return new PairedOperationError("PAIRED_HOST_UNAVAILABLE"); }
}
/** How long an owner that lacks a capability is taken at its word before it is asked again. */
const UNSUPPORTED_RECHECK_MS = 30_000;
type Capabilities = ReturnType<typeof capabilities>;
/** One question about what the owner supports; `value` is set once it was answered. */
type Asked = { answer: Promise<Capabilities>; at: number; isSettled: boolean; value?: Capabilities };
/**
 * The owner's own final answer about one request, such as a session it does not know. Every other
 * failure may mean the owner went away or was replaced, so what it supports is asked again.
 */
function isOwnerVerdict(error: unknown): boolean {
  return error instanceof PairedOperationError && error.requestId !== undefined && !error.retryable
    && !error.ambiguous && error.code !== "UNSUPPORTED_CAPABILITY";
}
/** Whether the owner's daemon itself refused: a failure made on the way there names no request. */
function isOwnerReply(error: PairedOperationError): boolean {
  return Boolean(error.requestId) && !error.ambiguous && !isMachineUnreachable(error);
}
/**
 * Captured owner only. No active-host routing, credential access, retries, or UI feature enablement.
 * The adapter itself asks the owner what it supports before the first operation; callers need not.
 */
export function createPairedDaemonProjectAdapter(
  context: PairedHostContext,
  dependencies: { store?: RemoteHostStore; invoke?: PairedHostInvoke; isNative?: () => boolean } = {},
) {
  const hostId = context.hostId, generation = decodeU64(context.generation);
  const store = dependencies.store ?? remoteHostStore;
  const native = dependencies.isNative ?? isTauri;
  const call = dependencies.invoke ?? ((command, args) => invoke<unknown>(command, args));
  let asked: Asked | undefined;
  function current() {
    if (!native() || store.getState().nativeStatus !== "ready") return invalid("NATIVE_CONTEXT_REQUIRED");
    const host = store.getState().hosts[hostId];
    if (!host || host.generation !== generation) return invalid("STALE_HOST_GENERATION");
    if (host.authStatus !== "paired" || host.grantScope !== "machine") return invalid("MACHINE_GRANT_REQUIRED");
    if (!host.machineId) return invalid("NATIVE_CONTEXT_REQUIRED");
    return host;
  }
  /** Asks the owner now; every operation started from here on waits for this answer. */
  function ask(): Asked {
    const answer = perform({ kind: "capabilities" }, value => {
      const result = capabilities(value);
      // Unknown capabilities are additive host features; admission is enforced per operation below.
      if (result.accessScope !== "machine" || result.permission !== "control") return invalid("UNSUPPORTED_CAPABILITY");
      return result;
    });
    const asking: Asked = { answer, at: Date.now(), isSettled: false };
    asked = asking;
    answer.then(value => {
      Object.assign(asking, { value, at: Date.now(), isSettled: true });
      notePaneContinuitySupport(hostId, value.capabilities);
    }, (error: unknown) => {
      asking.isSettled = true;
      const isRefusal = error instanceof PairedOperationError && error.code === "UNSUPPORTED_CAPABILITY";
      if (!isRefusal && asked === asking) asked = undefined;
    });
    return asking;
  }
  /** The answer that allows `needed`; throws when the owner does not offer all of it. */
  async function admit(needed: readonly string[]): Promise<Asked> {
    const allows = (value: Capabilities | undefined) => needed.every(name => value?.capabilities.includes(name));
    if (asked?.isSettled && !allows(asked.value) && Date.now() - asked.at >= UNSUPPORTED_RECHECK_MS) asked = undefined;
    const asking = asked ?? ask();
    if (!allows(asking.value ?? await asking.answer)) return invalid("UNSUPPORTED_CAPABILITY");
    return asking;
  }
  async function execute<T>(operation: AdmittedOperation, parse: (value: unknown, kind: string) => T): Promise<T> {
    const isContinue = operation.kind === "createSession" && operation.request.startup.kind === "agentContinue";
    const asking = await admit([requiredCapability[operation.kind], ...(isContinue ? ["terminalContinueV1"] : [])]);
    try {
      return await perform(operation, parse);
    } catch (error) {
      if (asked === asking && !isOwnerVerdict(error)) asked = undefined;
      throw error;
    }
  }
  async function perform<T>(operation: PairedHostOperation, parse: (value: unknown, kind: string) => T): Promise<T> {
    const host = current();
    if (operation.kind === "operation") json("operation", { state: "pending", requestId: operation.requestId });
    if ("workspaceId" in operation && operation.workspaceId !== undefined) remoteId(operation.workspaceId);
    // The host reads revisions as JSON numbers; a decimal string is refused before it leaves the desktop.
    const revision = "baseRevision" in operation ? operation.baseRevision : "afterRevision" in operation ? operation.afterRevision : undefined;
    if (revision !== undefined && !(Number.isSafeInteger(revision) && revision >= 0)) return invalid("INVALID_REQUEST");
    // The host accepts `main`, `wt:<slug>` or `ext:<hex>`; a raw path must never be sent as a key.
    if ((operation.kind === "layoutGet" || operation.kind === "layoutPut") && operation.worktreeKey !== undefined
      && !isValidSharedWorktreeKey(operation.worktreeKey)) return invalid("INVALID_REQUEST");
    if ("request" in operation) {
      const kinds = { registerProject: "registerRequest", unregisterProject: "unregisterRequest", createWorktree: "createWorktreeRequest", deleteWorktree: "deleteWorktreeRequest", createSession: "createSessionRequest", closeSession: "closeSessionRequest" };
      json(kinds[operation.kind], operation.request);
      if ("workspaceId" in operation.request) remoteId(operation.request.workspaceId);
    }
    let raw: unknown;
    try { raw = await call("paired_host_operation", { request: { hostId, generation, operation } }); }
    catch (error) {
      current();
      const failure = safeError(error);
      if (isOwnerReply(failure)) noteMachineAnswered(pairedMachineKey(hostId));
      throw failure;
    }
    current();
    const envelope = object(raw);
    if (envelope.hostId !== hostId || envelope.generation !== generation) return invalid("CROSS_HOST_RESULT");
    noteMachineAnswered(pairedMachineKey(hostId));
    const result = object(envelope.result);
    if (typeof result.kind !== "string" || !acceptedKinds(operation).includes(result.kind)) return invalid();
    // Check every remote session target, including journal outcomes, before parsing/adoption.
    function provenance(value: unknown): void {
      if (Array.isArray(value)) {
        value.forEach(provenance);
        return;
      }
      if (!value || typeof value !== "object") return;
      const row = object(value);
      if ("machineId" in row && row.machineId !== host.machineId) return invalid("CROSS_HOST_RESULT");
      if ("remoteWorkspaceId" in row) remoteId(row.remoteWorkspaceId);
      Object.values(row).forEach(provenance);
    }
    provenance(result.data);
    if (operation.kind === "session") {
      const detail = object(result.data);
      const target = object(detail.status === "expired" ? detail.target : object(detail.session).target);
      // Epoch "0" asks about the session under whatever epoch its owner knows it.
      if (target.sessionId !== operation.sessionId
        || (operation.daemonEpoch !== "0" && target.daemonEpoch !== operation.daemonEpoch)) return invalid("CROSS_HOST_RESULT");
    }
    return parse(result.data, String(result.kind));
  }
  return {
    context: Object.freeze({ hostId, generation }),
    /** The owner's current answer, for a caller that reads it; a question already under way is shared. */
    capabilities: () => (asked && !asked.isSettled ? asked : ask()).answer,
    directories: (path?: string, includeHidden = false) => execute({ kind: "directories", path, includeHidden }, directories),
    discoverRepos: (path?: string, options: { depth?: number; includeHidden?: boolean } = {}) => {
      if (options.depth !== undefined && (!Number.isInteger(options.depth) || options.depth < 1 || options.depth > 4)) return Promise.reject(new PairedOperationError("INVALID_REQUEST"));
      return execute({ kind: "discoverRepos", path, depth: options.depth, includeHidden: options.includeHidden ?? false }, value => discoveredRepos(value, hostId));
    },
    projects: () => execute({ kind: "projects" }, value => mappedProjects(value, hostId)),
    registerProject: (request: RegisterProjectRequest) => execute({ kind: "registerProject", request }, value => pairedProject(value, hostId)),
    unregisterProject: (workspaceId: string, request: UnregisterProjectRequest) => execute({ kind: "unregisterProject", workspaceId, request }, noContent),
    worktrees: (workspaceId: string) => execute({ kind: "worktrees", workspaceId }, worktrees),
    worktreeStatus: (workspaceId: string, worktree: WorktreeIdentity) => execute({ kind: "worktreeStatus", workspaceId, worktree }, worktreeStatus),
    createWorktree: (request: CreateWorktreeRequest) => execute({ kind: "createWorktree", request }, worktree),
    deleteWorktree: (request: DeleteWorktreeRequest) => execute({ kind: "deleteWorktree", request }, noContent),
    sessions: (workspaceId?: string) => execute({ kind: "sessions", workspaceId }, sessions),
    session: (sessionId: string, daemonEpoch: string) => execute({ kind: "session", sessionId, daemonEpoch: decodeU64(daemonEpoch) }, sessionDetail),
    createSession: (request: CreateSessionRequest) => execute({ kind: "createSession", request }, session),
    closeSession: (sessionId: string, request: CloseSessionRequest) => execute({ kind: "closeSession", sessionId, request }, noContent),
    restorePane: (sessionId: string) => execute({ kind: "restorePane", sessionId }, noContent),
    operation: (requestId: string) => execute({ kind: "operation", requestId }, value => {
      const parsed = operation(value);
      if (parsed.requestId !== requestId) return invalid();
      // Journal outcomes are remote machine DTOs, not registered desktop references.
      // Only registerProject/projects return Rust-mapped desktop project IDs.
      return parsed;
    }),
    /** One workspace's shared layout document; `afterRevision` parks until it is newer. */
    layoutGet: (workspaceId: string, afterRevision?: number, worktreeKey?: string) =>
      execute({ kind: "layoutGet", workspaceId, ...(worktreeKey === undefined ? {} : { worktreeKey }), ...(afterRevision === undefined ? {} : { afterRevision }) },
        (value, kind) => layoutDocument(value, kind)),
    /** Publishes against `baseRevision`; a stale base answers the current document as a conflict. */
    layoutPut: (workspaceId: string, baseRevision: number, tabs: unknown, worktreeKey?: string) =>
      execute({ kind: "layoutPut", workspaceId, ...(worktreeKey === undefined ? {} : { worktreeKey }), baseRevision, tabs },
        (value, kind) => layoutDocument(value, kind)),
    /** One workspace's worktree order and pane marks; `afterRevision` parks until it changes. */
    viewGet: (workspaceId: string, afterRevision?: number) =>
      execute({ kind: "viewGet", workspaceId, ...(afterRevision === undefined ? {} : { afterRevision }) },
        (value, kind) => viewDocument(value, kind).view),
    /** Writes order and reads against `baseRevision`; a stale base answers the current document. */
    viewPut: (workspaceId: string, baseRevision: number, change: { worktreeOrder?: string[]; read: { leafId: string; episodeId: string }[] }) =>
      execute({ kind: "viewPut", workspaceId, baseRevision, ...change }, viewDocument),
    /** The browser tabs this host shares right now. */
    browserSessions: () => execute({ kind: "browserSessions" }, browserSessions),
    /** Opens a tab in the host's own background browser. */
    browserOpen: (url: string) => execute({ kind: "browserOpen", url }, browserSession),
    /** Closes a tab `browserOpen` opened. */
    browserClose: (browserId: string) => execute({ kind: "browserClose", browserId }, noContent),
    /** Reads the paired host's headless Chromium engine install status. */
    browserEngineStatus: () => execute({ kind: "browserEngineStatus" }, browserEngineStatus),
    /** Starts installing the headless Chromium engine on the paired host. */
    browserEngineInstall: () => execute({ kind: "browserEngineInstall" }, browserEngineInstall),
  };
}
function noContent(value: unknown): null { if (value !== null) return invalid(); return null; }
/**
 * Layout operations answer `layout` (a read, or a write that won) and `layoutConflict` (a write
 * that lost). Both carry the current document; everything else keeps replying with its own kind.
 */
function acceptedKinds(operation: PairedHostOperation): string[] {
  // A read never conflicts, so a conflict answer to one is a host bug worth rejecting.
  if (operation.kind === "layoutGet") return ["layout"];
  if (operation.kind === "layoutPut") return ["layout", "layoutConflict"];
  if (operation.kind === "viewGet") return ["view"];
  if (operation.kind === "viewPut") return ["view", "viewConflict"];
  if (
    operation.kind === "browserSessions" ||
    operation.kind === "browserOpen" ||
    operation.kind === "browserClose" ||
    operation.kind === "browserEngineStatus" ||
    operation.kind === "browserEngineInstall"
  ) {
    return ["browser"];
  }
  return [operation.kind];
}
function viewDocument(value: unknown, kind: string): { view: WorkspaceView; conflict: boolean } {
  const view = decodeWorkspaceView(value);
  if (!view) return invalid();
  return { view, conflict: kind === "viewConflict" };
}
/**
 * A layout answer carries the document itself; `layoutConflict` is the host saying the caller's
 * base revision lost and this document is the one it kept.
 */
function layoutDocument(value: unknown, kind: string): { layout: SharedLayout; conflict: boolean } {
  if (kind !== "layout" && kind !== "layoutConflict") return invalid();
  let layout: SharedLayout;
  try { layout = decodeSharedLayout(value); } catch { return invalid(); }
  return { layout, conflict: kind === "layoutConflict" };
}
export type PairedDaemonProjectAdapter = ReturnType<typeof createPairedDaemonProjectAdapter>;
