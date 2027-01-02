import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import type { Clock } from "../../../connection/types";
import { referenceTargetKey } from "../composer/shared";
import type { ChatLane } from "../transcript/contract";
import { type Asked, followPrompt, resolvePrompt, sendAnswer } from "./prompt";
import type { Answer } from "./shared";

/** The question the agent waits with, and answering it once. */
export function usePrompt(lane: ChatLane, current: () => ChatLane, clock: Clock, onAnswered: () => void) {
  const [asked, setAsked] = useState<Asked | null>(null);
  const [busy, setBusy] = useState(false);
  const following = useRef<ReturnType<typeof followPrompt> | null>(null);
  const sending = useRef(false);
  const key = lane.target && lane.session.agentType ? `${referenceTargetKey(lane.target)}|${lane.target.providerSessionId ?? ""}` : null;

  useEffect(() => {
    if (key === null) return;
    following.current = followPrompt(current(), clock, setAsked);
    return () => {
      following.current?.close();
      following.current = null;
      setAsked(null);
    };
  }, [key, current, clock]);

  /** Null once the computer took it, else what to tell the person. */
  const answer = useCallback(async (to: Asked, given: Answer): Promise<string | null> => {
    if (sending.current) return null;
    sending.current = true;
    setBusy(true);
    const problem = await sendAnswer(current(), to, given);
    sending.current = false;
    setBusy(false);
    if (problem === null) {
      setAsked((now) => (now?.prompt.id === to.prompt.id ? null : now));
      onAnswered();
    }
    void following.current?.look();
    return problem;
  }, [current, onAnswered]);

  const resolve = useCallback(async (to: Asked): Promise<boolean> => {
    const done = await resolvePrompt(current(), to);
    void following.current?.look();
    return done;
  }, [current]);

  return useMemo(() => ({ asked, busy, answer, resolve }), [asked, busy, answer, resolve]);
}
export type Prompting = ReturnType<typeof usePrompt>;
