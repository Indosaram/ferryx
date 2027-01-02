import { randomUUID } from "expo-crypto";
import { useCallback, useEffect, useMemo, useState } from "react";

import type { Clock } from "../../../connection/types";
import type { ChatLane, ReferenceTargetRef } from "../transcript/contract";
import { migrateLegacyFollowUpQueue, parseSendQueueRows, type QueuedRow, type QueueParams, referenceTargetKey, type Reply, SEND_QUEUE_CAPABILITY } from "./shared";
import type { Stores } from "./stores";
import { post } from "./wire";

const POLL_MS = 2_000;
const NONE: readonly QueuedRow[] = [];

/** The messages that wait on the computer for the end of the turn. */
export function useQueue(lane: ChatLane, current: () => ChatLane, stores: Stores, clock: Clock, busy: boolean) {
  const { target, link, capabilities } = lane;
  const able = capabilities.includes(SEND_QUEUE_CAPABILITY);
  const key = target && able ? referenceTargetKey(target) : null;
  const [shown, setShown] = useState<{ key: string | null; rows: readonly QueuedRow[] }>({ key: null, rows: NONE });
  const rows = shown.key === key ? shown.rows : NONE;

  const ask = useCallback(async (at: ReferenceTargetRef, params: QueueParams, requestId: string = randomUUID()): Promise<Reply> => {
    const reply = await post({ ...current(), target: at }, "queue", { requestId, params });
    const next = reply.ok ? parseSendQueueRows(reply.data) : null;
    if (next) setShown((now) => (now.key === referenceTargetKey(at) && JSON.stringify(now.rows) === JSON.stringify(next) ? now : { key: referenceTargetKey(at), rows: next }));
    return reply;
  }, [current]);

  const waiting = rows.length > 0 || busy;
  useEffect(() => {
    if (!target || key === null) return;
    let over = false;
    let cancel = () => {};
    const look = async () => {
      if (link.connection()) {
        // The queue the previous app kept on the phone. The computer takes each message at most once.
        await migrateLegacyFollowUpQueue(target, ask, stores.texts.storage).catch(() => console.warn("Queued messages were not handed over yet"));
        await ask(target, { action: "list" });
      }
      if (!over && waiting) cancel = clock.after(POLL_MS, () => void look());
    };
    void look();
    return () => {
      over = true;
      cancel();
    };
  }, [key, link, ask, clock, stores, waiting]);

  return useMemo(() => ({ able, rows, act: (params: QueueParams) => (target ? ask(target, params) : null) }), [able, rows, ask, target]);
}
