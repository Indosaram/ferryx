import { type RefObject, useEffect, useRef, useState, useSyncExternalStore } from "react";

import type { TerminalGeometry } from "../../../modules/ferryx-terminal";
import { useEngine } from "../../connection/ConnectionProvider";
import type { Link } from "../../connection/link";
import type { TerminalTarget } from "../../connection/terminal";
import type { Clock } from "../../connection/types";
import { createTerminalSession, type SessionHandlers, type TerminalSession, type TerminalView } from "./session";

const noChanges = () => () => {};

export type TerminalUse = {
  readonly session: TerminalSession | null;
  readonly view: TerminalView | null;
  readonly fit: (size: TerminalGeometry, borrowed: boolean) => void;
  readonly send: (text: string) => void;
};

/**
 * The session of a terminal while its screen is there. It starts once the size of that screen is known,
 * so that the computer never draws for a size nobody has.
 */
export function useTerminalSession(link: Link, { kind, sessionId, daemonEpoch }: { kind: "account" | "paired"; sessionId: string; daemonEpoch: string }, handlers: RefObject<SessionHandlers>, clock: Clock, followsHost: boolean): TerminalUse {
  const engine = useEngine();
  const [session, setSession] = useState<TerminalSession | null>(null);
  const [size, setSize] = useState<TerminalGeometry | null>(null);
  const first = useRef(size);
  const early = useRef("");
  const known = size !== null;
  useEffect(() => {
    if (!known || !first.current) return;
    const target: TerminalTarget = kind === "account" ? { kind, sessionId, daemonEpoch } : { kind, sessionId, size: followsHost ? undefined : first.current };
    const mine = createTerminalSession(
      link,
      target,
      {
        onGrid: (message) => handlers.current.onGrid(message),
        onSearch: (message) => handlers.current.onSearch(message),
        onReady: () => handlers.current.onReady(),
      },
      { clock, app: engine.app, network: engine.network, random: Math.random, ...engine.input() },
      { followsHost },
    );
    mine.fit(first.current, false);
    if (early.current) mine.send(early.current);
    early.current = "";
    setSession(mine);
    return () => {
      setSession(null);
      mine.close();
    };
  }, [engine, link, kind, sessionId, daemonEpoch, handlers, clock, followsHost, known]);

  return {
    session,
    view: useSyncExternalStore(session?.subscribe ?? noChanges, () => session?.view() ?? null),
    fit(next, borrowed) {
      if (session) return session.fit(next, borrowed);
      first.current = next;
      setSize(next);
    },
    send(text) {
      if (session) session.send(text);
      else early.current += text;
    },
  };
}
