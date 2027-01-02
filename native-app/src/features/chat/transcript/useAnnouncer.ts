import { useEffect, useRef } from "react";
import { AccessibilityInfo } from "react-native";

import type { Preferences } from "../../../../modules/ferryx-migration";
import { strings } from "../../../strings";
import type { Entry } from "./entries";
import type { Activity } from "./rows";
import { callLine } from "./work";

const LONGEST = 400;
const say = strings.chat.announce;
export type AnnounceLevel = Preferences["announceLevel"];
type Heard = { readonly activity: Activity | null; readonly entry: string | null; readonly parts: number };

/**
 * What a screen reader says about a change. Something the agent said is read once it is whole, and only
 * between its steps: the answer itself is there to be read, and its thoughts are not meant for anyone.
 */
export function announcementsOf(before: Heard, entries: readonly Entry[], activity: Activity | null, level: AnnounceLevel): { readonly say: readonly string[]; readonly heard: Heard } {
  const newest = entries.at(-1);
  const answer = newest?.role === "assistant" ? newest : undefined;
  // The last part may still grow.
  const whole = answer ? Math.max(0, answer.parts.length - 1) : 0;
  const heard: Heard = { activity, entry: answer?.id ?? null, parts: whole };
  const said: string[] = [];
  if (activity && !before.activity) said.push(say.started);
  if (activity === "waiting" && before.activity !== "waiting") said.push(say.waiting);
  if (answer && level !== "status-only" && activity) {
    for (const part of answer.parts.slice(before.entry === answer.id ? before.parts : 0, whole)) {
      if (part.kind === "text" && part.phase !== "finalAnswer" && part.text.trim()) said.push(say.said(part.text.length > LONGEST ? `${part.text.slice(0, LONGEST)}…` : part.text));
      else if (part.kind === "tool" && level === "everything") said.push(Object.values(callLine(part)).join(" ").trim());
    }
  }
  if (!activity && before.activity) said.push(say.done);
  return { say: said, heard };
}

export function useAnnouncer(entries: readonly Entry[], activity: Activity | null, level: AnnounceLevel, ready: boolean): void {
  const heard = useRef<Heard | null>(null);
  useEffect(() => {
    if (!ready) return;
    const { say: said, heard: next } = announcementsOf(heard.current ?? { activity, entry: entries.at(-1)?.id ?? null, parts: Infinity }, entries, activity, level);
    heard.current = next;
    for (const text of said) AccessibilityInfo.announceForAccessibilityWithOptions(text, { queue: true });
  }, [entries, activity, level, ready]);
}
