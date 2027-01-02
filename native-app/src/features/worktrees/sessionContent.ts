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
  /** Shows the same agent the other way: its terminal from the chat, its chat from the terminal. */
  readonly onSwitch?: () => void;
};
export type SessionContents = { readonly [Kind in "terminal" | "chat"]?: ComponentType<SessionContentProps> };

/** Whether a session can be shown both ways. */
export const canSwitch = ({ terminal, chat }: SessionContents, session: SessionEntry): boolean => Boolean(terminal && chat) && isAgentSession(session);

/** A chat where the session is an agent, unless its terminal is asked for; the terminal shows every session. */
export const contentOf = ({ terminal, chat }: SessionContents, session: SessionEntry, asTerminal: boolean): ComponentType<SessionContentProps> | undefined => (isAgentSession(session) && !(asTerminal && terminal) ? (chat ?? terminal) : terminal);
