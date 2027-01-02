// What was read, and where the unread part starts.
import type { Entry } from "./entries";
import { advanceVisit, EMPTY_VISIT, type VisitState } from "./shared";

export type Visit = { readonly seen: string | null; /** The first message after the divider. It stays there while the chat is open. */ readonly unread: string | null };

/** `seen` is the last message of the visit before this one. */
export function createVisit(seen: string | null) {
  let state: VisitState = { ...EMPTY_VISIT, lastSeenId: seen };
  let unread: string | null = null;
  let first = true;
  return {
    /** The messages changed, or the person came to the end or left it. */
    look(entries: readonly Entry[], atEnd: boolean): Visit {
      const messages = entries.filter(({ pending }) => !pending);
      if (messages.length > 0) {
        if (first || !atEnd) {
          const before = state.watermarkId;
          // A chat that was never open has nothing new in it.
          state = advanceVisit(state, messages, first && seen === null);
          if (state.watermarkId !== before && state.watermarkId !== null && (first || unread === null || before === null)) unread = state.watermarkId;
        }
        if (atEnd) state = advanceVisit(state, messages, true);
        first = false;
      }
      return { seen: state.lastSeenId, unread };
    },
    /** The person wrote: everything above was read. */
    answered(): void {
      unread = null;
    },
  };
}
