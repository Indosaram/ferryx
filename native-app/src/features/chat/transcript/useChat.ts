// Opens the chat of a session: its history, and the phone's own copy of it.
import { useEffect, useRef, useState, useSyncExternalStore } from "react";

import type { PhoneData } from "../../../../modules/ferryx-migration";
import { useEngine } from "../../../connection/ConnectionProvider";
import { useAccount } from "../../account/AccountProvider";
import type { SessionContentProps } from "../../worktrees/sessionContent";
import { useWorktrees } from "../../worktrees/WorktreesProvider";
import { type ChatCache, createChatCache } from "./cache";
import { type ChatHistory, type ChatState, createChatHistory } from "./history";
import { createVisit } from "./visit";

/** One for the app: it hears of a sign-out also while no chat is open. */
const caches = new WeakMap<PhoneData, ChatCache>();

const NOTHING: ChatState = { phase: "opening", entries: [], page: null, stored: false, older: "none", loadedOlder: false, cut: false, problem: null, identity: null, target: null };
const silent = () => () => {};

export type OpenChat = {
  readonly history: ChatHistory;
  readonly visit: ReturnType<typeof createVisit>;
  /** Keeps what was read last on the phone. */
  keep(seen: string | null): void;
};

export function useChat({ target, session, link, computer }: SessionContentProps): readonly [OpenChat | null, ChatState] {
  const { data } = useAccount();
  const { app } = useEngine();
  const { clock } = useWorktrees();
  const [open, setOpen] = useState<OpenChat | null>(null);
  const latest = useRef(session);
  latest.current = session;
  const { machine } = target;
  const { sessionId, agentType } = session;
  useEffect(() => {
    const cache = caches.get(data) ?? createChatCache(data, clock);
    caches.set(data, cache);
    const name = `${machine}/${sessionId}/${agentType ?? ""}`;
    const history = createChatHistory({ link, clock, app, session: latest.current });
    let over = false;
    const stops = [computer.onFrame(history.onFrame), app.subscribe((visible) => !visible && void cache.flush())];
    // A chat that cannot be read from the phone comes from the computer.
    void cache.read(name).catch(() => null).then((stored) => {
      if (over) return;
      if (stored) history.restore(stored.page);
      setOpen({
        history,
        visit: createVisit(stored?.seen ?? null),
        keep(seen) {
          const { page, stored: old } = history.state();
          if (page && !old) cache.keep(name, { page, seen });
        },
      });
    });
    return () => {
      over = true;
      for (const stop of stops) stop();
      history.dispose();
      void cache.flush();
      setOpen(null);
    };
  }, [data, app, clock, link, computer, machine, sessionId, agentType]);
  return [open, useSyncExternalStore(open?.history.subscribe ?? silent, open?.history.state ?? (() => NOTHING))];
}
