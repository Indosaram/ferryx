import { useCallback, useMemo, useRef, useState } from "react";

import { strings } from "../../../strings";
import { haptic } from "../../../ui";
import type { Notice } from "../composer/Parts";
import type { ChatLane, TranscriptFacts } from "../transcript/contract";
import { applyControl, type Control, controlsOf } from "./chatControls";
import type { Prompting } from "./usePrompt";

/** Changing the settings of the running agent, one change at a time. */
export function useControls(current: () => ChatLane, { composer }: TranscriptFacts, prompting: Prompting, onNotice: (notice: Notice | null) => void) {
  const say = strings.chatWriting.controls;
  const controls = useMemo(() => controlsOf(composer, say), [composer, say]);
  const [pending, setPending] = useState<string | null>(null);
  const inFlight = useRef(false);
  /** Was sent without an answer: the same value is not sent again, because some agents switch back. */
  const unsure = useRef<string | null>(null);
  const ask = useRef(prompting);
  ask.current = prompting;

  /** Some agents change it only in a list they show themselves. When that is open, its entry is the choice. */
  const inOwnList = useCallback(async (name: string): Promise<Notice> => {
    const { asked, answer } = ask.current;
    const index = asked?.prompt.options.findIndex(({ label }) => label.trim().toLowerCase() === name.toLowerCase()) ?? -1;
    if (!asked || index < 0) return { text: say.picker, problem: true };
    const problem = await answer(asked, { optionIndex: index });
    if (problem === "busy") return { text: say.picker, problem: true };
    return problem ? { text: problem, problem: true } : { text: say.applied(name), problem: false };
  }, [say]);

  const change = useCallback((control: Control, valueId: string) => {
    if (inFlight.current) return;
    const key = `${control.id}\u0000${valueId}`;
    const name = control.values.find(({ id }) => id === valueId)?.label ?? valueId;
    if (unsure.current === key) return onNotice({ text: say.unknown(name), problem: true });
    inFlight.current = true;
    haptic("select");
    setPending(name);
    onNotice({ text: say.applying(name), problem: false });
    void (async () => {
      let notice: Notice;
      try {
        const status = await applyControl(current(), control, valueId);
        unsure.current = status === "unknown" ? key : null;
        notice = status === "picker" ? await inOwnList(name) : { text: { applied: say.applied, rejected: say.rejected, unknown: say.unknown }[status](name), problem: status !== "applied" };
      } catch {
        unsure.current = key;
        notice = { text: say.unknown(name), problem: true };
      }
      inFlight.current = false;
      setPending(null);
      onNotice(notice);
    })();
  }, [current, onNotice, say, inOwnList]);

  const { access } = controls;
  const nextAccess = useCallback(() => {
    if (!access) return;
    const at = access.values.findIndex(({ id }) => id === access.current);
    const next = access.values[(at + 1) % access.values.length];
    if (next) change(access, next.id);
  }, [access, change]);

  return { controls, pending, change, nextAccess };
}
