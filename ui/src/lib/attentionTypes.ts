/**
 * Canonical attention & notification domain types matching Rust `crates/ferryx-notify`
 * and `src-tauri/src/ipc/notifications.rs` serde wire formats.
 */

import type { AlertLoudness, LoudnessOverrides, PhoneFinishedMode } from "./pushSubscription";

export type { AlertLoudness, LoudnessOverrides, PhoneFinishedMode };

export type SystemNoticeKind =
  | "remoteMicrophone"
  | "mcp"
  | "vaultApproval"
  | "testProbe"
  | "sessionDied";

export type AttentionKey =
  | { readonly type: "session"; readonly hostId: string; readonly backendSessionId: string }
  | { readonly type: "mail"; readonly accountId: string; readonly emailId: string }
  | { readonly type: "browserApproval"; readonly approvalId: string }
  | { readonly type: "browserPage"; readonly origin: string; readonly tag?: string | null }
  | { readonly type: "supervisorChat"; readonly threadId: string }
  | { readonly type: "supervisorGoal"; readonly goalId: string }
  | { readonly type: "system"; readonly kind: SystemNoticeKind; readonly id: string };

export type AttentionKind =
  | "approval"
  | "question"
  | "failed"
  | "completed"
  | "bell"
  | "mail"
  | "system"
  | "sessionDied";

export type AttentionShelf = "stage" | "center";

export type AttentionStatus =
  | { readonly type: "pendingSettle"; readonly firesAtMs: number }
  | { readonly type: "active" }
  | { readonly type: "acknowledged" }
  | { readonly type: "snoozed"; readonly untilMs: number }
  | { readonly type: "settled" };

export type NavigationTarget =
  | {
      readonly type: "session";
      readonly hostId: string;
      readonly backendSessionId: string;
      readonly workspaceHint?: string | null;
    }
  | { readonly type: "mail"; readonly accountId: string; readonly emailId: string }
  | { readonly type: "browserApproval"; readonly approvalId: string; readonly browserId?: string | null }
  | { readonly type: "supervisorChat"; readonly threadId: string }
  | { readonly type: "supervisorDecision"; readonly sessionRef: string; readonly promptId: string };

/** Structured interactive prompt metadata mirroring Rust `ferryx_notify::PromptAction`. */
export type PromptAction =
  | { readonly type: "toolApproval"; readonly toolName: string; readonly summary: string }
  | { readonly type: "permissionOverlay"; readonly scope: string }
  | { readonly type: "askOverlay"; readonly question: string; readonly options: readonly string[] }
  | { readonly type: "questions"; readonly count: number }
  | { readonly type: "planReview"; readonly planTitle: string };

/** Request to respond to a structured `PromptAction` on a specific attention episode. */
export interface RespondPromptAction {
  readonly episodeId: string;
  readonly actionChoice: string;
}

/** Outcome returned when a `RespondPromptAction` is accepted. */
export interface PromptActionOutcome {
  readonly sessionId: string;
  readonly episodeId: string;
  readonly actionChoice: string;
  readonly action?: PromptAction | null;
}

/** Refusal reason mirroring Rust `agent_control::events::PromptActionError`. */
export type PromptActionError =
  | { readonly reason: "episodeSettled" }
  | { readonly reason: "invalidChoice"; readonly choice: string };

/** Signal mirroring Rust `ferryx_notify::ChattyPrompt`. */
export interface ChattyPrompt {
  readonly sessionRef: string;
  readonly count: number;
  readonly muted: boolean;
}

/**
 * Per-episode session keys for dismissed chatty banners. A snapshot's
 * chattyPrompt reappears only while its sessionRef is not in this set, so a
 * new chatty episode (a cleared or re-keyed session) prompts again.
 */
export interface ChattyDismissedState {
  readonly keys: readonly string[];
}

export interface AttentionItem {
  readonly key: AttentionKey;
  readonly kind: AttentionKind;
  readonly shelf: AttentionShelf;
  readonly status: AttentionStatus;
  readonly title: string;
  readonly body: string;
  readonly episodeId?: string | null;
  readonly workspaceLabel?: string | null;
  readonly worktreeLabel?: string | null;
  readonly agentLabel?: string | null;
  readonly target?: NavigationTarget | null;
  readonly promptAction?: PromptAction | null;
  readonly createdAtMs: number;
  readonly updatedAtMs: number;
  readonly turnDurationMs?: number | null;
  readonly bannerShown: boolean;
  readonly muted: boolean;
}

export interface AttentionCounts {
  readonly dockBadge: number;
  readonly trayCount: number;
  readonly inboxStage: number;
  readonly inboxCenter: number;
  readonly supervisorNeedsYou: number;
  readonly worktreesBadge: number;
  readonly mailBadge: number;
}

export interface AttentionSnapshot {
  readonly revision: number;
  readonly items: readonly AttentionItem[];
  readonly stage: readonly AttentionItem[];
  readonly center: readonly AttentionItem[];
  readonly counts: AttentionCounts;
  readonly chattyPrompt?: ChattyPrompt | null;
  readonly mutedSessions: readonly string[];
}

export interface NotificationSettings {
  readonly enabled: boolean;
  readonly agentTaskComplete: boolean;
  readonly terminalBell: boolean;
  readonly oscNotifications: boolean;
  /** Alert when a long shell command ends (needs OSC 133 marks from the shell). */
  readonly notifyOnFinish: boolean;
  readonly attentionFrame: boolean;
  readonly includeMailInDockBadge: boolean;
  readonly customSoundId: "system" | "none" | "custom" | string;
  readonly customSoundPath: string | null;
  readonly customSoundVolume: number;
  readonly privacySilence: boolean;
  readonly phoneNeedsInput: boolean;
  readonly phoneFinishedMode: PhoneFinishedMode;
  readonly phoneErrorEnabled: boolean;
  readonly phoneLoudness: LoudnessOverrides;
}

export type AttentionAction =
  | { readonly type: "acknowledge"; readonly key: AttentionKey }
  | { readonly type: "acknowledgeAll" }
  | { readonly type: "snooze"; readonly key: AttentionKey; readonly untilMs: number }
  | { readonly type: "settle"; readonly key: AttentionKey }
  | { readonly type: "muteSession"; readonly sessionRef: string; readonly muted: boolean }
  | {
      readonly type: "respondPromptAction";
      readonly sessionRef: string;
      readonly episodeId: string;
      readonly choice: string;
    };

export interface ObserveAttentionArgs {
  readonly windowLabel?: string | null;
  readonly activityMode: string;
  readonly activeSessionRef?: string | null;
  readonly interactedAtMs?: number | null;
}

export type LocalAttentionInput =
  | {
      readonly type: "mailAlert";
      readonly accountId: string;
      readonly emailId: string;
      readonly source?: string;
      readonly sender?: string;
      readonly subject?: string;
      readonly snippet?: string;
      readonly preview?: string;
      readonly title?: string;
      readonly body?: string;
      readonly sound?: "system" | "silent";
    }
  | {
      readonly type: "mailClear";
      readonly accountId: string;
      readonly emailId: string;
    }
  | {
      readonly type: "systemNotice";
      readonly kind: SystemNoticeKind;
      readonly id: string;
      readonly title: string;
      readonly body: string;
      readonly target?: NavigationTarget | null;
    }
  | {
      readonly type: "browserPage";
      readonly origin: string;
      readonly tag?: string | null;
      readonly title: string;
      readonly body: string;
    };

export interface WindowPresence {
  readonly focused: boolean;
  readonly activityMode: string;
  readonly activeSessionRef?: string | null;
  readonly lastHumanInputMs: number;
}

export interface DiagnosticEvent {
  readonly timestampMs: number;
  readonly kind: string;
  readonly key?: AttentionKey | null;
  readonly outcome: string;
  readonly detail?: string | null;
}

export interface NotificationDiagnostics {
  readonly guiSnapshotPresent: boolean;
  readonly bundleOrAumid?: string | null;
  readonly permissionSummary: string;
  readonly presence: Readonly<Record<string, WindowPresence>>;
  readonly revision: number;
  readonly counts: AttentionCounts;
  readonly events: readonly DiagnosticEvent[];
}

export const EMPTY_ATTENTION_COUNTS: AttentionCounts = {
  dockBadge: 0,
  trayCount: 0,
  inboxStage: 0,
  inboxCenter: 0,
  supervisorNeedsYou: 0,
  worktreesBadge: 0,
  mailBadge: 0,
};

export const EMPTY_ATTENTION_SNAPSHOT: AttentionSnapshot = {
  revision: 0,
  items: [],
  stage: [],
  center: [],
  counts: EMPTY_ATTENTION_COUNTS,
  chattyPrompt: null,
  mutedSessions: [],
};

const SYSTEM_NOTICE_PREFIX: Record<SystemNoticeKind, string> = {
  remoteMicrophone: "mic",
  mcp: "mcp",
  vaultApproval: "vault",
  testProbe: "test",
  sessionDied: "died",
};

/** Injective length-prefixed stable string key matching `AttentionKey::stable_id()` in Rust. */
export function attentionKeyString(key: AttentionKey): string {
  switch (key.type) {
    case "session":
      return `ferryx.s.${key.hostId.length}:${key.hostId}.${key.backendSessionId}`;
    case "mail":
      return `ferryx.m.${key.accountId.length}:${key.accountId}.${key.emailId}`;
    case "browserApproval":
      return `ferryx.ba.${key.approvalId.length}:${key.approvalId}`;
    case "browserPage": {
      const tagStr = key.tag ?? "";
      return `ferryx.bp.${key.origin.length}:${key.origin}.${tagStr.length}:${tagStr}`;
    }
    case "supervisorChat":
      return `ferryx.sc.${key.threadId.length}:${key.threadId}`;
    case "supervisorGoal":
      return `ferryx.sg.${key.goalId.length}:${key.goalId}`;
    case "system": {
      return `ferryx.sys.${SYSTEM_NOTICE_PREFIX[key.kind]}.${key.id.length}:${key.id}`;
    }
  }
}

export function sessionRefOfKey(key: AttentionKey): string | null {
  return key.type === "session" ? `${key.hostId}:${key.backendSessionId}` : null;
}

export function backendSessionIdOfAttentionKey(key: AttentionKey): string | null {
  return key.type === "session" ? key.backendSessionId : null;
}

export function isAttentionItemActive(item: AttentionItem): boolean {
  return item.status.type === "active";
}

export function isAttentionItemUrgent(item: AttentionItem): boolean {
  return (
    item.kind === "approval" ||
    item.kind === "question" ||
    item.kind === "failed"
  );
}

export function attentionKindToTerminalActivityState(
  kind: AttentionKind,
): "waiting" | "done" | null {
  switch (kind) {
    case "approval":
    case "question":
    case "failed":
      return "waiting";
    case "completed":
    case "bell":
      return "done";
    default:
      return null;
  }
}

export function attentionLocationLabel(item: AttentionItem): string {
  if (item.workspaceLabel && item.worktreeLabel && item.workspaceLabel !== item.worktreeLabel) {
    return `${item.workspaceLabel} / ${item.worktreeLabel}`;
  }
  return item.workspaceLabel || item.worktreeLabel || item.body || "";
}
