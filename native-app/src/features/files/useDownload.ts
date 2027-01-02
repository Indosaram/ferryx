import { useCallback, useEffect, useRef, useState } from "react";

import { strings } from "../../strings";
import type { Send } from "../preview/computer";
import { clearHandedOut, discard, downloadStream, handOver, saveOpened } from "./download";
import type { Opened } from "./load";
import type { OpenedStream } from "./reference";

export type Download = Readonly<{
  /** Null while nothing is being saved. */
  percent: number | null;
  failed: boolean;
  /** Saves the file and opens the system's share sheet with it. */
  start: (what: Opened | OpenedStream) => void;
  cancel: () => void;
}>;

export function useDownload(send: Send, notify: (message: string) => void): Download {
  const [percent, setPercent] = useState<number | null>(null);
  const [failed, setFailed] = useState(false);
  const running = useRef<AbortController | null>(null);
  const cancel = useCallback(() => {
    running.current?.abort();
    running.current = null;
    setPercent(null);
  }, []);
  useEffect(() => {
    clearHandedOut();
    return () => running.current?.abort();
  }, []);

  const start = useCallback(
    (what: Opened | OpenedStream) => {
      if (running.current) return;
      const mine = new AbortController();
      running.current = mine;
      setFailed(false);
      setPercent(0);
      const options = { signal: mine.signal, onProgress: (value: number) => !mine.signal.aborted && setPercent(value) };
      const saving = "streamToken" in what ? downloadStream(send, what, options) : saveOpened(send, what, options);
      saving
        .then((file) => (mine.signal.aborted ? discard(file) : handOver(file)))
        .catch((error: unknown) => {
          if (mine.signal.aborted) return;
          console.warn("the file could not be handed over", error);
          setFailed(true);
          notify(strings.files.downloadFailed);
        })
        .finally(() => {
          if (running.current !== mine) return;
          running.current = null;
          setPercent(null);
        });
    },
    [send, notify],
  );
  return { percent, failed, start, cancel };
}
