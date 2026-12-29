// The phone's side of the supervisor's role panes: which ones the person hid on this phone, and
// the supervisor's own session state when its pane is gone (stopped by the owner, or failing),
// which the daemon inventory cannot show because a stopped supervisor has no pane.
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import { rememberRolePaneTitles, rolePaneKey, type RolePane } from "../lib/rolePanes";
import type { SupervisorSession } from "../lib/supervisorChatTypes";
import { DEFAULT_PANE_SESSION, sessionStatusText } from "../lib/supervisorPaneChat";
import { REMOTE_ROLE_PANES_HIDDEN_STORAGE_KEY } from "../lib/storageKeys";
import { resolveMailLanguage, type MailLanguage } from "../mail/app/i18n/language";
import type { SupervisorFetch } from "./remoteSupervisor";

/** One role pane on one computer: the same pane on two computers is hidden apart. */
export function phoneRolePaneKey(machineId: string, pane: RolePane): string {
  return `${machineId}\u0000${rolePaneKey(pane)}`;
}

function readHidden(): ReadonlySet<string> {
  try {
    const raw = window.localStorage.getItem(REMOTE_ROLE_PANES_HIDDEN_STORAGE_KEY);
    const parsed: unknown = raw ? JSON.parse(raw) : [];
    return new Set(Array.isArray(parsed) ? parsed.filter((key): key is string => typeof key === "string") : []);
  } catch {
    return new Set();
  }
}

function writeHidden(keys: ReadonlySet<string>): void {
  try {
    window.localStorage.setItem(REMOTE_ROLE_PANES_HIDDEN_STORAGE_KEY, JSON.stringify([...keys]));
  } catch {
    // A full or blocked store keeps the choice until the page reloads.
  }
}

/**
 * Role panes hidden on this phone. Hiding is the desktop's closed tab: the pane keeps running
 * and its row leaves the list until the person shows it again.
 */
export function usePhoneHiddenRolePanes(): {
  readonly hidden: ReadonlySet<string>;
  readonly hide: (key: string) => void;
  readonly show: (key: string) => void;
} {
  const [hidden, setHidden] = useState<ReadonlySet<string>>(readHidden);
  const change = useCallback((key: string, hide: boolean) => {
    setHidden((current) => {
      if (current.has(key) === hide) return current;
      const next = new Set(current);
      if (hide) next.add(key);
      else next.delete(key);
      writeHidden(next);
      return next;
    });
  }, []);
  const hide = useCallback((key: string) => change(key, true), [change]);
  const show = useCallback((key: string) => change(key, false), [change]);
  return useMemo(() => ({ hidden, hide, show }), [hidden, hide, show]);
}

/** The supervisor's session while it has no running pane, with what the desktop shows for it. */
export type PhoneStoppedSupervisor = {
  /** "Stopped", "Failed to start, will retry: …", as the session list words it. */
  readonly reason: string;
  /** The holder's last start error in full, for a failing or refused session. */
  readonly detail?: string | null;
  /** When a failing session is started again (ISO 8601), from a holder that sends it. */
  readonly retryAt?: string | null;
};

const NOT_RUNNING: ReadonlySet<SupervisorSession["state"]> = new Set(["stopped", "failing", "refused"]);

/** The stopped or failing default session in a `supervisorSessions` answer; null when it runs. */
export function stoppedSupervisor(
  sessions: readonly SupervisorSession[],
  language: MailLanguage = resolveMailLanguage(),
): PhoneStoppedSupervisor | null {
  const own = sessions.find((session) => session.session === DEFAULT_PANE_SESSION);
  if (!own || !NOT_RUNNING.has(own.state)) return null;
  const status = sessionStatusText(own, language);
  const detail = own.state !== "stopped" ? own.lastError?.trim() || null : null;
  return {
    reason: detail ? `${status}: ${detail}` : status,
    detail,
    retryAt: own.state === "failing" ? (own.retryAt ?? null) : null,
  };
}

/** Reads the hub's session list on the computer that hosts the bot; null when it cannot tell. */
export async function readStoppedSupervisor(
  fetchLike: SupervisorFetch,
  botId: string | null,
): Promise<PhoneStoppedSupervisor | null | "unknown"> {
  const query = botId ? `?supervisorId=${encodeURIComponent(botId)}` : "";
  try {
    const response = await fetchLike(`/api/v1/supervisor/chat/pane${query}`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ op: "supervisorSessions" }),
    });
    if (response.status < 200 || response.status >= 300) return "unknown";
    const data = JSON.parse(typeof response.body === "string" ? response.body : new TextDecoder().decode(response.body)) as {
      sessions?: unknown;
    } | null;
    if (!Array.isArray(data?.sessions)) return "unknown";
    // The same list names channel panes readably on the phone's list.
    rememberRolePaneTitles(data.sessions as SupervisorSession[]);
    return stoppedSupervisor(data.sessions as SupervisorSession[]);
  } catch {
    return "unknown";
  }
}

/**
 * The stopped supervisor of the hosting computer, re-read whenever `trigger` changes (the
 * inventory gaining or losing the supervisor's pane, or the owner's own Stop or Start). An answer
 * that cannot be read keeps what was known.
 */
export function usePhoneStoppedSupervisor(
  machineId: string | null,
  fetchFor: (machineId: string) => SupervisorFetch | null,
  botId: string | null,
  trigger: string,
): PhoneStoppedSupervisor | null {
  const [stopped, setStopped] = useState<PhoneStoppedSupervisor | null>(null);
  const fetchForRef = useRef(fetchFor);
  fetchForRef.current = fetchFor;
  useEffect(() => {
    const fetchLike = machineId ? fetchForRef.current(machineId) : null;
    if (!fetchLike) {
      setStopped(null);
      return;
    }
    let cancelled = false;
    void readStoppedSupervisor(fetchLike, botId).then((read) => {
      if (!cancelled && read !== "unknown") setStopped(read);
    });
    return () => {
      cancelled = true;
    };
  }, [machineId, botId, trigger]);
  return stopped;
}
