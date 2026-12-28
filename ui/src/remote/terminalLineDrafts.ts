import { ReferenceDraftStore } from "./chat/referenceDraft";
import type { ReferenceTargetRef } from "./chat/referenceTypes";

/**
 * The unsent line of each terminal of one host. It is kept in memory only, unlike a chat draft:
 * a line typed at a terminal can be a password.
 */
export class TerminalLineDrafts {
  private readonly lines = new Map<string, string>();
  private readonly store = new ReferenceDraftStore(() => ({
    getItem: (key) => this.lines.get(key) ?? null,
    setItem: (key, text) => { this.lines.set(key, text); },
    removeItem: (key) => { this.lines.delete(key); },
  }));

  constructor(private readonly hostId: string) {}

  readonly subscribe = this.store.subscribe;

  read(sessionId: string): string {
    return this.store.read(this.target(sessionId)).text;
  }

  set(sessionId: string, line: string): void {
    this.store.set(this.target(sessionId), line);
  }

  /** The pane moved to the session that replaced its own: its line goes with it. */
  move(from: string, to: string): void {
    this.store.move(this.target(from), this.target(to));
  }

  private target(backendSessionId: string): ReferenceTargetRef {
    return { target: { hostId: this.hostId, ownerId: "", epoch: "", backendSessionId } };
  }
}
