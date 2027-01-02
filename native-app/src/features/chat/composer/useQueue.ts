import { randomUUID } from "expo-crypto";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import type { Clock } from "../../../connection/types";
import type { ChatLane } from "../transcript/contract";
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

  const keyNow = useRef(key);
  keyNow.current = key;

  const ask = useCallback(async (at: ChatLane, params: QueueParams, requestId: string = randomUUID()): Promise<Reply> => {
    const reply = await post(at, "queue", { requestId, params });
    const next = reply.ok ? parseSendQueueRows(reply.data) : null;
    const of = at.target && referenceTargetKey(at.target);
    // An answer about a chat that was left changes nothing here.
    if (next && of === keyNow.current) setShown((now) => (now.key === of && JSON.stringify(now.rows) === JSON.stringify(next) ? now : { key: of, rows: next }));
    return reply;
  }, []);

  const waiting = rows.length > 0 || busy;
  useEffect(() => {
    if (!target || key === null) return;
    const at = { ...current(), target };
    let over = false;
    let cancel = () => {};
    const look = async () => {
      if (link.connection()) {
        // The queue the previous app kept on the phone. The computer takes each message at most once.
        await migrateLegacyFollowUpQueue(target, (_, params, requestId) => ask(at, params, requestId), stores.texts.storage).catch(() => console.warn("Queued messages were not handed over yet"));
        if (!over) await ask(at, { action: "list" });
      }
      if (!over && (waiting || !link.connection())) cancel = clock.after(POLL_MS, () => void look());
    };
    void look();
    return () => {
      over = true;
      cancel();
    };
  }, [key, link, ask, current, clock, stores, waiting]);

  return useMemo(() => ({ able, rows, act: (params: QueueParams) => (target ? ask({ ...current(), target }, params) : null) }), [able, rows, ask, current, target]);
}
