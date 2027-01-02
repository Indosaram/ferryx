// Opens a worktree: the session it has, or a new one.
import { strings } from "../../strings";
import type { Fleet } from "./fleet";
import type { Messages } from "./messages";
import { placeOf, titlesOf } from "./places";
import { type Outcome, startSession } from "./sessionActions";
import { isAgentSession, sshOwnerTarget } from "./shared";
import { type Place, placeKey, type SessionTarget, targetOf } from "./target";

export type Opener = ReturnType<typeof createOpener>;

/** An SSH project is used through the computer that hosts it, when this phone reaches that one too. */
export function hostOf(place: Place, { sections }: ReturnType<Fleet["state"]>): Place {
  const { section, node } = place;
  if (!node.workspaceId.startsWith("ssh:")) return place;
  const owner = sshOwnerTarget(sections, section.machineId, node.workspaceId, node.worktreeSlug, node.path);
  return (owner && placeOf(sections.find(({ machineId }) => machineId === owner.machineId), owner.node.key)) ?? place;
}

export function createOpener(fleet: Pick<Fleet, "state" | "computer">, { say }: Pick<Messages, "say">) {
  const listeners = new Set<() => void>();
  let opening: ReadonlySet<string> = new Set();

  function set(next: ReadonlySet<string>): void {
    opening = next;
    for (const listener of [...listeners]) listener();
  }

  async function started(place: Place, agent: string | null): Promise<Outcome<SessionTarget>> {
    const host = hostOf(place, fleet.state());
    const { section, node } = host;
    const computer = fleet.computer(section.key);
    if (!computer) return { ok: false, message: strings.sessions.startFailed.unreachable(section.name) };
    const result = await startSession({ computer, name: section.name, node, agent });
    return result.ok ? { ok: true, value: targetOf(host, result.value) } : result;
  }

  /** Starts a terminal, or a chat with `agent`. A second press while it starts does nothing. */
  async function start(place: Place, agent: string | null): Promise<SessionTarget | null> {
    const places = [place, hostOf(place, fleet.state())];
    const keys = places.map(placeKey);
    if (keys.some((key) => opening.has(key))) return null;
    const locked = places.find((one) => one.locked);
    if (locked) {
      say(locked.node.stale ? strings.worktrees.outOfDateDetail : strings.home.gone(locked.section.name));
      return null;
    }
    set(new Set([...opening, ...keys]));
    try {
      const result = await started(place, agent);
      if (result.ok) return result.value;
      say(result.message);
      return null;
    } finally {
      set(new Set([...opening].filter((other) => !keys.includes(other))));
    }
  }

  return {
    opening: () => opening,
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    start,
    /** The agent that needs the person most, then a terminal that runs, then a new terminal. */
    async open(place: Place): Promise<SessionTarget | null> {
      const session = place.locked ? undefined : (place.sessions.find(isAgentSession) ?? place.sessions[0]);
      return session ? targetOf(place, session, titlesOf(place).get(session.sessionId)) : start(place, null);
    },
  };
}
