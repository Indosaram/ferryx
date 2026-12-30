// Panes the supervisor's hub launched (its own session, a channel's, a worker's or a job's) live in
// the hub's own workspace: the daemon leaves them out of every listing a person reads, so no client
// shows or adopts them. The supervisor screen's "Open terminal" is the one way to look at its pane.
import { resolveMailLanguage, type MailLanguage } from "../mail/app/i18n/language";

/**
 * Whether a saved pane record names a pane the hub launched. Builds that adopted such panes saved
 * `rolePane: { role, name? }` with them; any role counts, one this client does not know included,
 * so such a tab is dropped on restore (its process keeps running) and never shown.
 */
export function isHubPane(rolePane: unknown): boolean {
  return Boolean(rolePane) && typeof rolePane === "object" && !Array.isArray(rolePane)
    && typeof (rolePane as { role?: unknown }).role === "string";
}

/** The daemon's refusal to resume a supervisor, channel or job conversation anywhere but in its hub. */
export const LAUNCH_PROFILE_HUB_ONLY = "LAUNCH_PROFILE_HUB_ONLY";

const HUB_ONLY_COPY: Record<MailLanguage, string> = {
  en: "This conversation belongs to the supervisor, and only its hub starts it again. Open the supervisor to go on.",
  ko: "이 대화는 수퍼바이저의 것이라 허브만 다시 시작할 수 있습니다. 이어가려면 수퍼바이저를 여세요.",
};

export function hubOnlyResumeText(language: MailLanguage = resolveMailLanguage()): string {
  return HUB_ONLY_COPY[language];
}

export const WORKTREE_SUPERVISOR_WORK = "WORKTREE_SUPERVISOR_WORK";

const SUPERVISOR_WORK_COPY: Record<MailLanguage, string> = {
  en: "The supervisor's work is still running in this worktree. Delete it once that work has ended.",
  ko: "수퍼바이저의 작업이 아직 이 워크트리에서 실행 중입니다. 작업이 끝난 뒤 삭제하세요.",
};

export function supervisorWorkBlocksDelete(language: MailLanguage = resolveMailLanguage()): string {
  return SUPERVISOR_WORK_COPY[language];
}
