// What an agent does, in the words of a list row.
import { strings } from "../../strings";
import type { StatusProps } from "../../ui";
import type { SessionEntry } from "./shared";

const MINUTE = 60_000;

/** Null for a terminal without an agent, and for an agent that is idle. */
export function statusOfSession({ activityState, activityOutcome }: SessionEntry): StatusProps | null {
  const say = strings.sessions.status;
  if (activityState === "done") return activityOutcome === "error" ? { kind: "failed", label: say.failed } : { kind: "done", label: say.done };
  return activityState && { kind: activityState, label: say[activityState] };
}

export function ageOf({ activityState, activityObservedAt }: SessionEntry, now: number): string | undefined {
  if (!activityState || activityObservedAt === undefined) return undefined;
  const say = strings.sessions;
  const minutes = Math.floor((now - activityObservedAt) / MINUTE);
  if (minutes < 1) return say.now;
  if (minutes < 60) return say.minutes(minutes);
  return minutes < 24 * 60 ? say.hours(Math.floor(minutes / 60)) : say.days(Math.floor(minutes / (24 * 60)));
}
