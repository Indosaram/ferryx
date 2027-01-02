// What the message screen needs from the other parts of mail. Each part is optional: an action
// that nobody carries out is not offered.
import { createContext, type ReactElement, useContext } from "react";

import type { Wire } from "../data";

export type ComposeStart =
  | { kind: "new"; accountId: string; to: string }
  | { kind: "reply"; email: Wire.Email; all: boolean; /** Already written, such as an AI draft. */ body?: string }
  | { kind: "forward"; email: Wire.Email };

export interface ReaderPorts {
  /** Opens the composer (todo 24). Rejects when it cannot start. */
  compose?(start: ComposeStart): void | Promise<void>;
  /** Sends with the delay that can be undone (todo 24). Without it a quick reply is sent at once. */
  send?(request: Wire.ComposeEmailRequest): Promise<void>;
  /** The pickers of the lists (todo 22). */
  snooze?(emailId: string): void;
  remind?(emailId: string): void;
  search?(query: string): void;
  /** Called while a message is open, for marking it read (todo 22). Returns what to do when it closes. */
  opened?(email: Wire.Email): () => void;
  /** The card of an invitation, or nothing (todo 25). */
  invite?(detail: Wire.EmailDetail): ReactElement | null;
  assistantSettings?(): void;
  /** Signs an account in again (todo 21). */
  signIn?(accountId: string): void;
}

const Ports = createContext<ReaderPorts>({});
export const ReaderPortsProvider = Ports.Provider;
export const usePorts = (): ReaderPorts => useContext(Ports);
