import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import type { Target } from "../../connection/types";
import { type Computer, useComputer } from "../preview/computer";
import { type FilePlace, loadFile, type Outcome, requestFor, sender } from "./load";
import { type MediaCore, rustMedia } from "./media";
import { type ReadAsset, remoteAssetReader } from "./reference";

export type FileTarget = Readonly<{ computer: Target; place: FilePlace; path: string; line?: number }>;
export type FileView = Readonly<{ kind: "loading"; percent: number | null }> | Outcome;

export type FileState = Readonly<{
  computer: Computer;
  view: FileView;
  /** Reads the file again. */
  reload: () => void;
  /** Reads what the open document names, as seen from the document. */
  readAsset: ReadAsset;
}>;

export function useFile({ computer: target, place, path, line }: FileTarget, core: () => MediaCore = rustMedia): FileState {
  const computer = useComputer(target);
  const { send, proxyRoute } = computer;
  const [attempt, setAttempt] = useState(0);
  const [view, setView] = useState<FileView>({ kind: "loading", percent: null });
  // Route params are new objects with every render of a navigator, so what they say is compared.
  const key = JSON.stringify(place);
  const request = useMemo(() => requestFor(JSON.parse(key) as FilePlace, path), [key, path]);
  const makeCore = useRef(core);

  useEffect(() => {
    const abort = new AbortController();
    setView({ kind: "loading", percent: null });
    const opening = loadFile({ send, proxyRoute, core: makeCore.current }, { ...request, path }, {
      signal: abort.signal,
      line,
      onProgress: (percent) => !abort.signal.aborted && setView({ kind: "loading", percent }),
    });
    opening.then(
      (outcome) => {
        if (abort.signal.aborted) {
          if (outcome.kind === "opened") void outcome.file.close();
        } else setView(outcome);
      },
      (error: unknown) => {
        if (!abort.signal.aborted) throw error;
      },
    );
    return () => {
      abort.abort();
      // An opened file is closed by the same promise that opened it, so it cannot be missed.
      opening.then(
        (outcome) => {
          if (outcome.kind === "opened") void outcome.file.close();
        },
        () => {},
      );
    };
  }, [send, proxyRoute, request, path, line, attempt]);

  const readAsset = useMemo(() => remoteAssetReader(sender(send), request), [send, request]);
  return { computer, view, reload: useCallback(() => setAttempt((count) => count + 1), []), readAsset };
}
