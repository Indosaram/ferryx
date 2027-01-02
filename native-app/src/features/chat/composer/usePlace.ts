import { useEffect, useMemo } from "react";

import type { ChatLane, ReferenceTargetRef } from "../transcript/contract";
import type { Stores } from "./stores";

const PREFIXES = ["ferryx.referenceChat.draft:", "ferryx.referenceChat.queue:", "ferryx.native.chatOutbox:"] as const;
const named = (hostId: string, backendSessionId: string): ReferenceTargetRef => ({ target: { hostId, ownerId: "", epoch: "", backendSessionId } });

/** Texts are stored under the host id that only the computer tells. Until it did, one that was used before names the chat. */
function beforeHello(stores: Stores, machine: string, sessionId: string): ReferenceTargetRef {
  for (const prefix of PREFIXES) {
    for (const key of stores.texts.keys(prefix)) {
      const [hostId, session, ...more] = key.slice(prefix.length).split("|");
      if (hostId && session === sessionId && more.length === 0) return named(hostId, sessionId);
    }
  }
  return named(`machine-${machine.replace(/\|/g, "-")}`, sessionId);
}

/** What the texts of this chat are stored under, also while its computer is away. */
export function usePlace({ target, machine, session: { sessionId } }: ChatLane, stores: Stores): ReferenceTargetRef {
  const before = useMemo(() => beforeHello(stores, machine, sessionId), [stores, machine, sessionId]);
  const hostId = target?.target.hostId;
  const place = useMemo(() => (hostId === undefined ? before : named(hostId, sessionId)), [hostId, before, sessionId]);
  useEffect(() => {
    // Another message box may have changed them, and signing out removes them.
    stores.drafts.refresh(place);
    stores.held.refresh(place);
    if (hostId === undefined || before.target.hostId === hostId) return;
    void stores.texts.together(() => {
      stores.held.move(before, place);
      stores.drafts.move(before, place);
      stores.outbox.move(before, place);
    }).catch(() => console.warn("An unsent text could not be stored"));
    stores.changed();
  }, [stores, before, place, hostId]);
  return place;
}
