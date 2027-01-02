import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import type { Clock } from "../../../connection/types";
import { strings } from "../../../strings";
import { referenceTargetKey } from "../composer/shared";
import type { ChatLane } from "../transcript/contract";
import { type Asked, followPrompt, resolvePrompt, sendAnswer } from "./prompt";
import type { Answer } from "./shared";

/** What became of an answer: null once the computer took it, "busy" while another one is on its way, else what to tell the person. */
export type Answered = string | "busy" | null;

/** The question the agent waits with, and answering it once. */
export function usePrompt(lane: ChatLane, current: () => ChatLane, clock: Clock, onAnswered: () => void) {
  const [read, setRead] = useState<Asked | null>(null);
  /** The question whose answer was never confirmed. The computer may not know of that answer. */
  const [unsure, setUnsure] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const following = useRef<ReturnType<typeof followPrompt> | null>(null);
  const sending = useRef(false);
  const { target, link, onFrame } = lane;
  const key = target && lane.session.agentType ? `${referenceTargetKey(target)}|${target.providerSessionId ?? ""}` : null;

  useEffect(() => {
    if (key === null) return;
    following.current = followPrompt(current, clock, setRead);
    return () => {
      following.current?.close();
      following.current = null;
      setRead(null);
      setUnsure(null);
    };
  }, [key, link, onFrame, current, clock]);

  const asked = useMemo((): Asked | null => (read && read.prompt.id === unsure ? { ...read, prompt: { ...read.prompt, answerStatus: "outcomeUnknown" } } : read), [read, unsure]);

  const once = useCallback(async <Result,>(work: () => Promise<Result>): Promise<Result | "busy"> => {
    if (sending.current) return "busy";
    sending.current = true;
    setBusy(true);
    try {
      return await work();
    } finally {
      sending.current = false;
      setBusy(false);
    }
  }, []);

  const answer = useCallback(async (to: Asked, given: Answer): Promise<Answered> => {
    const result = await once(() => sendAnswer(current(), to, given));
    if (result === "busy") return result;
    if (result === null) {
      setRead((now) => (now?.prompt.id === to.prompt.id ? null : now));
      following.current?.answered();
      onAnswered();
    }
    // The card itself says so, and offers nothing that would send it again.
    if (result === "unknown") setUnsure(to.prompt.id);
    void following.current?.look();
    return result === "unknown" ? strings.chatWriting.prompt.unknown : (result?.problem ?? null);
  }, [once, current, onAnswered]);

  /** The person looked at what became of it. False when the computer did not take note of that. */
  const resolve = useCallback(async (to: Asked): Promise<boolean | "busy"> => {
    const result = await once(() => resolvePrompt(current(), to));
    if (result === "busy") return result;
    // An answer that never arrived: the question is open again.
    const done = result === "done" || (result === "none" && unsure === to.prompt.id);
    if (done) setUnsure(null);
    void following.current?.look();
    return done;
  }, [once, current, unsure]);

  return useMemo(() => ({ asked, busy, answer, resolve }), [asked, busy, answer, resolve]);
}
export type Prompting = ReturnType<typeof usePrompt>;
