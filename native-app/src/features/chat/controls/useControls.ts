import { useCallback, useEffect, useMemo, useRef, useState } from "react";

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
  /** Chosen here, while the agent asks for it in a list of its own. */
  const [wanted, setWanted] = useState<string | null>(null);

  const change = useCallback((control: Control, valueId: string) => {
    if (inFlight.current) return;
    const key = `${control.id}\u0000${valueId}`;
    const name = control.values.find(({ id }) => id === valueId)?.label ?? valueId;
    if (unsure.current === key) return onNotice({ text: say.unknown(name), problem: true });
    inFlight.current = true;
    haptic("select");
    setPending(name);
    onNotice({ text: say.applying(name), problem: false });
    void applyControl(current(), control, valueId).then((status) => {
      inFlight.current = false;
      setPending(null);
      unsure.current = status === "unknown" ? key : null;
      if (status === "picker") setWanted(name);
      onNotice({ text: { applied: say.applied, rejected: say.rejected, unknown: say.unknown, picker: () => say.picker }[status](name), problem: status === "rejected" || status === "unknown" });
    });
  }, [current, onNotice, say]);

  // The agent's own list has the same name in it: that is the choice the person already made.
  const { asked, answer } = prompting;
  useEffect(() => {
    if (wanted === null || asked === null) return;
    setWanted(null);
    const index = asked.prompt.options.findIndex(({ label }) => label.trim().toLowerCase() === wanted.toLowerCase());
    if (index < 0 || asked.prompt.kind !== "menu") return;
    void answer(asked, { optionIndex: index }).then((problem) => onNotice(problem ? { text: problem, problem: true } : { text: say.applied(wanted), problem: false }));
  }, [wanted, asked, answer, onNotice, say]);

  const { access } = controls;
  const nextAccess = useCallback(() => {
    if (!access) return;
    const at = access.values.findIndex(({ id }) => id === access.current);
    const next = access.values[(at + 1) % access.values.length];
    if (next) change(access, next.id);
  }, [access, change]);

  return { controls, pending, change, nextAccess };
}
