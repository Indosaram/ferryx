// Panes the supervisor's hub launched (its own session, a channel's, a worker's or a job's), as the
// daemon names them in its session listings (`rolePane`). Such a pane belongs to the hub: a client
// shows it, and closing its tab only hides it; only the hub, or the owner's "Stop supervisor",
// ends its process.
import { useSyncExternalStore } from "react";

import { resolveMailLanguage, type MailLanguage } from "../mail/app/i18n/language";
import { ROLE_PANES_HIDDEN_STORAGE_KEY } from "./storageKeys";

export type PaneRole = "supervisor" | "channel" | "worker" | "job";

export type RolePane = {
  readonly role: PaneRole;
  /** The name it was launched with: a channel's address, a worker's or job's task. */
  readonly name?: string;
};

const ROLES: readonly PaneRole[] = ["supervisor", "channel", "worker", "job"];

/** The wire `rolePane`; anything else (an older host sends none) is no role pane. */
export function parseRolePane(value: unknown): RolePane | null {
  if (!value || typeof value !== "object" || Array.isArray(value)) return null;
  const { role, name } = value as { role?: unknown; name?: unknown };
  if (typeof role !== "string" || !ROLES.includes(role as PaneRole)) return null;
  const trimmed = typeof name === "string" ? name.trim() : "";
  return trimmed ? { role: role as PaneRole, name: trimmed } : { role: role as PaneRole };
}

const ROLE_FALLBACK: Record<MailLanguage, Record<PaneRole, string>> = {
  en: { supervisor: "Supervisor", channel: "Channel", worker: "Worker", job: "Job" },
  ko: { supervisor: "수퍼바이저", channel: "채널", worker: "워커", job: "작업" },
};

/**
 * Readable names of channel and person sessions by their address, from the hub's session list (the
 * one the supervisor chat lists): a role pane launched with an address shows that name instead.
 */
const titles = new Map<string, string>();
const titleListeners = new Set<() => void>();
let titleVersion = 0;

export function rememberRolePaneTitles(
  sessions: readonly { readonly session?: string; readonly address?: string | null; readonly title?: string | null }[],
): void {
  let changed = false;
  for (const session of sessions) {
    const title = session.title?.trim();
    if (!title) continue;
    // A pane is launched under its channel's address; older hubs named it by the session.
    for (const key of [session.address?.trim(), session.session?.trim()]) {
      if (!key || key === title || titles.get(key) === title) continue;
      titles.set(key, title);
      changed = true;
    }
  }
  if (!changed) return;
  titleVersion += 1;
  for (const listener of [...titleListeners]) listener();
}

/** Redraws the caller when a readable name arrives; the value only changes then. */
export function useRolePaneTitles(): number {
  return useSyncExternalStore(
    (listener) => {
      titleListeners.add(listener);
      return () => void titleListeners.delete(listener);
    },
    () => titleVersion,
  );
}

/** Forgets the names learned so far; tests start empty. */
export function resetRolePaneTitlesForTest(): void {
  titles.clear();
  titleVersion += 1;
}

/**
 * The row and tab name: "Supervisor" for the supervisor, else the name it was launched with (a
 * channel by its address). `computer` names the machine of a role pane another computer runs.
 */
export function rolePaneLabel(pane: RolePane, computer?: string | null, language: MailLanguage = resolveMailLanguage()): string {
  const fallback = ROLE_FALLBACK[language];
  const own = pane.role === "supervisor" ? fallback.supervisor : pane.name ? (titles.get(pane.name) ?? pane.name) : fallback[pane.role];
  const where = computer?.trim();
  return where ? `${own} · ${where}` : own;
}

/**
 * Which pane this is across restarts: a resumed or restarted supervisor (or the same channel's,
 * worker's or job's pane) gets a new terminal session but keeps this key, so it replaces its old
 * row instead of adding one, and stays hidden when its tab was closed.
 */
export function rolePaneKey(pane: RolePane): string {
  return pane.role === "supervisor" ? "supervisor" : `${pane.role}:${pane.name ?? ""}`;
}

export function readHiddenRolePanes(): Set<string> {
  try {
    const raw = window.localStorage.getItem(ROLE_PANES_HIDDEN_STORAGE_KEY);
    const parsed: unknown = raw ? JSON.parse(raw) : [];
    return new Set(Array.isArray(parsed) ? parsed.filter((key): key is string => typeof key === "string") : []);
  } catch {
    return new Set();
  }
}

function writeHiddenRolePanes(keys: ReadonlySet<string>): void {
  try {
    window.localStorage.setItem(ROLE_PANES_HIDDEN_STORAGE_KEY, JSON.stringify([...keys]));
  } catch {
    // A full or blocked store keeps the choice for this window only.
  }
}

/** Closing a role pane's tab: the pane stays hidden until it is opened again. */
export function hideRolePane(pane: RolePane): void {
  const hidden = readHiddenRolePanes();
  hidden.add(rolePaneKey(pane));
  writeHiddenRolePanes(hidden);
}

export function showRolePane(pane: RolePane): void {
  const hidden = readHiddenRolePanes();
  if (hidden.delete(rolePaneKey(pane))) writeHiddenRolePanes(hidden);
}

function named(labels: readonly string[]): { readonly names: string; readonly one: boolean } {
  return { names: labels.join(", "), one: labels.length === 1 };
}

/**
 * Told when a worktree is archived, settled or snoozed while role panes run in it: nothing
 * stops them, and what they finish still reaches the owner. Null without one.
 */
/** The daemon's refusal to resume a supervisor, channel or job conversation anywhere but in its hub. */
export const LAUNCH_PROFILE_HUB_ONLY = "LAUNCH_PROFILE_HUB_ONLY";

/** Roles whose conversation only the hub starts again (worker panes resume like any pane). */
export function resumesOnlyInHub(pane: RolePane | null | undefined): boolean {
  return pane?.role === "supervisor" || pane?.role === "channel" || pane?.role === "job";
}

const HUB_ONLY_COPY: Record<MailLanguage, string> = {
  en: "This conversation belongs to the supervisor, and only its hub starts it again. Open the supervisor, or its row in the list, to go on.",
  ko: "이 대화는 수퍼바이저의 것이라 허브만 다시 시작할 수 있습니다. 이어가려면 수퍼바이저를 열거나 목록에서 그 항목을 여세요.",
};

export function hubOnlyResumeText(language: MailLanguage = resolveMailLanguage()): string {
  return HUB_ONLY_COPY[language];
}

export function rolePanesKeepWorking(labels: readonly string[], language: MailLanguage = resolveMailLanguage()): string | null {
  if (labels.length === 0) return null;
  const { names, one } = named(labels);
  if (language === "ko") return `${names}: 아직 여기서 작업 중이며 계속 실행됩니다. 결과는 그대로 전달됩니다.`;
  return `${names} ${one ? "is" : "are"} still working here and ${one ? "keeps" : "keep"} running; the result still reaches you.`;
}

/** Why a worktree with role panes running in it cannot be deleted. Null without one. */
export function rolePanesBlockDelete(labels: readonly string[], language: MailLanguage = resolveMailLanguage()): string | null {
  if (labels.length === 0) return null;
  const { names, one } = named(labels);
  if (language === "ko") return `${names}: 수퍼바이저를 위해 이 워크트리에서 아직 작업 중입니다. 작업이 끝난 뒤 삭제하세요.`;
  return `${names} ${one ? "is" : "are"} still working in this worktree for the supervisor. Delete it once that work has ended.`;
}
