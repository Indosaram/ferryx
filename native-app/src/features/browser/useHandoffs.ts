import { useCallback, useEffect, useRef, useState } from "react";

import type { Computer } from "../preview/computer";
import { useHostEvents, useHostRequest } from "./host";
import { doneBrowserHandoff, getBrowserHandoffStatus, type Handoff, parseBrowserHandoffFrame, supportsBrowserHandoff, type Tab } from "./reference";

export type Outcome = "complete" | "cancel";
export type Handoffs = Readonly<{
  pending: readonly Handoff[];
  /** The request whose answer is on its way. */
  busy: string | null;
  failed: boolean;
  answer: (requestId: string, outcome: Outcome) => void;
}>;

/** A tab has one request at a time: a newer one takes the place of the one before. */
const keep = (known: readonly Handoff[], record: Handoff): readonly Handoff[] => {
  if (record.status !== "pending") return known.filter(({ requestId }) => requestId !== record.requestId);
  return [record, ...known.filter(({ browserId }) => browserId !== record.browserId)];
};

/** Requests of agents for a person's help in a browser tab, such as a sign-in. */
export function useHandoffs(computer: Computer, tabs: readonly Tab[], capabilities: readonly string[]): Handoffs {
  const request = useHostRequest(computer);
  const [pending, setPending] = useState<readonly Handoff[]>([]);
  const [busy, setBusy] = useState<string | null>(null);
  const [failed, setFailed] = useState(false);
  const [missed, setMissed] = useState(0);
  const latest = useRef(pending);
  latest.current = pending;
  /** How many events each tab had: an answer that was asked for before the last one is out of date. */
  const heard = useRef(new Map<string, number>()).current;
  useHostEvents(
    computer,
    (event) => {
      const record = parseBrowserHandoffFrame(event);
      if (!record) return;
      heard.set(record.browserId, (heard.get(record.browserId) ?? 0) + 1);
      setPending((known) => keep(known, record));
    },
    () => setMissed((times) => times + 1),
  );
  // What happened before this screen opened, or while the connection was gone, sent its event then.
  const ids = tabs.map(({ browserId }) => browserId).join("\n");
  const supported = supportsBrowserHandoff(capabilities);
  const { live } = computer;
  useEffect(() => {
    if (!live || !supported || ids === "") return;
    let current = true;
    for (const id of ids.split("\n")) {
      const before = heard.get(id);
      getBrowserHandoffStatus(request, id, capabilities).then(
        (record) => {
          if (!current || heard.get(id) !== before) return;
          setPending((known) => (record.status === "pending" ? keep(known, record) : known.filter(({ browserId }) => browserId !== id)));
        },
        (error: unknown) => current && console.warn("a browser handoff could not be read", error),
      );
    }
    return () => {
      current = false;
    };
    // `capabilities` only counts through `supported`.
  }, [live, missed, request, ids, supported]);

  const answer = useCallback(
    (requestId: string, outcome: Outcome) => {
      // The computer answers by tab, so an answer to a request that is gone would end the next one.
      const asked = latest.current.find((record) => record.requestId === requestId);
      if (!asked) return;
      setBusy(requestId);
      setFailed(false);
      doneBrowserHandoff(request, asked.browserId, outcome)
        .then(
          () => setPending((known) => known.filter((record) => record.requestId !== requestId)),
          (error: unknown) => {
            console.warn("the browser handoff was not answered", error);
            setFailed(true);
          },
        )
        .finally(() => setBusy((now) => (now === requestId ? null : now)));
    },
    [request],
  );
  return { pending, busy, failed, answer };
}
