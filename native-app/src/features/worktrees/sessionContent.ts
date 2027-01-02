// Where an opened session hands over to the screen that shows it: plan todo 14 gives the terminal,
// todo 15 the chat.
import type { ComponentType } from "react";

import type { Link } from "../../connection/link";
import type { Computer } from "./computer";
import { isAgentSession, type SessionEntry } from "./shared";
import type { Place, SessionTarget } from "./target";

export type SessionContentProps = {
  readonly target: SessionTarget;
  /** The session as its computer lists it now. */
  readonly session: SessionEntry;
  readonly place: Place;
  /** The connection that is open to the computer; it stays the same while the session is shown. */
  readonly link: Link;
  readonly computer: Computer;
};
export type SessionContents = { readonly [Kind in "terminal" | "chat"]?: ComponentType<SessionContentProps> };

/** A chat where the session is an agent and its screen is there; the terminal shows every session. */
export const contentOf = ({ terminal, chat }: SessionContents, session: SessionEntry): ComponentType<SessionContentProps> | undefined => (isAgentSession(session) ? (chat ?? terminal) : terminal);
