import { useCallback, useEffect, useState } from "react";

import type { Computer } from "../preview/computer";
import { useHostEvents, useHostRequest } from "./host";
import { doneBrowserHandoff, getBrowserHandoffStatus, type Handoff, parseBrowserHandoffFrame, supportsBrowserHandoff, type Tab } from "./reference";

export type Handoffs = Readonly<{
  pending: readonly Handoff[];
  /** The tab whose answer is on its way. */
  busy: string | null;
  failed: boolean;
  answer: (browserId: string, outcome: "complete" | "cancel") => void;
}>;

const keep = (known: readonly Handoff[], record: Handoff): readonly Handoff[] => {
  const others = known.filter(({ browserId }) => browserId !== record.browserId);
  return record.status === "pending" ? [record, ...others] : others;
};

/** Requests of agents for a person's help in a browser tab, such as a sign-in. */
export function useHandoffs(computer: Computer, tabs: readonly Tab[], capabilities: readonly string[]): Handoffs {
  const request = useHostRequest(computer);
  const [pending, setPending] = useState<readonly Handoff[]>([]);
  const [busy, setBusy] = useState<string | null>(null);
  const [failed, setFailed] = useState(false);
  useHostEvents(computer, (event) => {
    const record = parseBrowserHandoffFrame(event);
    if (record) setPending((known) => keep(known, record));
  });
  // A request made before this screen opened sent its event then, so each tab is asked once.
  const ids = tabs.map(({ browserId }) => browserId).join("\n");
  const supported = supportsBrowserHandoff(capabilities);
  useEffect(() => {
    if (!supported || ids === "") return;
    let current = true;
    for (const id of ids.split("\n")) {
      getBrowserHandoffStatus(request, id, capabilities).then(
        (record) => current && setPending((known) => keep(known, record)),
        (error: unknown) => console.warn("a browser handoff could not be read", error),
      );
    }
    return () => {
      current = false;
    };
    // `capabilities` only counts through `supported`.
  }, [request, ids, supported]);

  const answer = useCallback(
    (browserId: string, outcome: "complete" | "cancel") => {
      setBusy(browserId);
      setFailed(false);
      doneBrowserHandoff(request, browserId, outcome)
        .then(
          () => setPending((known) => known.filter((record) => record.browserId !== browserId)),
          (error: unknown) => {
            console.warn("the browser handoff was not answered", error);
            setFailed(true);
          },
        )
        .finally(() => setBusy(null));
    },
    [request],
  );
  return { pending, busy, failed, answer };
}
