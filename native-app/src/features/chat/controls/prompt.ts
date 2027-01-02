// The question an agent waits with, as its computer reads it off the session.
import { randomUUID } from "expo-crypto";

import type { Clock } from "../../../connection/types";
import { strings } from "../../../strings";
import { recordOf } from "../../machines/agents";
import { isUnknown, NO_CONNECTION, NO_TARGET, post, read } from "../composer/wire";
import type { ChatLane } from "../transcript/contract";
import { type Answer, type Prompt, referencePromptErrorIsStale } from "./shared";

const POLL_MS = 3_000;
/** A question that the computer still shows this long after it took the answer is asked again. */
const ANSWERED_MS = 10_000;
const KINDS: readonly unknown[] = ["question", "approval", "plan", "menu"] satisfies readonly Prompt["kind"][];

const textOf = (value: unknown): string | null => (typeof value === "string" ? value : null);

function promptOf(body: Record<string, unknown> | null): Prompt | null {
  const raw = body && (body.prompt === undefined ? body : recordOf(body.prompt));
  if (!raw) return null;
  const [id, agent, title, question] = [textOf(raw.promptId) ?? textOf(raw.id), textOf(raw.agent), textOf(raw.title), textOf(raw.question)];
  if (id === null || agent === null || title === null || question === null || !KINDS.includes(raw.kind)) return null;
  const listOf = (value: unknown) => (Array.isArray(value) ? value.map((entry) => recordOf(entry) ?? {}) : []);
  return {
    id, agent, title, question,
    kind: raw.kind as Prompt["kind"],
    body: textOf(raw.body),
    options: listOf(raw.options).map(({ label, description }) => ({ label: textOf(label) ?? "", description: textOf(description) })),
    multiSelect: raw.multiSelect === true,
    customOptionIndex: typeof raw.customOptionIndex === "number" ? raw.customOptionIndex : null,
    steps: listOf(raw.steps).map(({ label, answered, current }, index) => ({ label: textOf(label) ?? `${index + 1}`, answered: answered === true, current: current === true })),
    fallback: raw.fallback === true,
    ...(raw.answerStatus === "outcomeUnknown" || raw.answerStatus === "terminalOnly" ? { answerStatus: raw.answerStatus } : {}),
  };
}

/** What the card shows. `revision` is the state of the session's screen that the answer is for. */
export type Asked = { readonly prompt: Prompt; readonly revision: string | null };

const changesPrompt = (frame: string, sessionId: string): boolean => {
  if (!frame.includes("agentPromptChanged")) return false;
  try {
    const event = recordOf(JSON.parse(frame));
    return event?.type === "agentPromptChanged" && event.sessionId === sessionId;
  } catch {
    return false;
  }
};

/** Follows the question of one session until `close`. */
export function followPrompt(current: () => ChatLane, clock: Clock, onAsked: (asked: Asked | null) => void) {
  let over = false;
  let reading = false;
  let again = false;
  let shown: string | null = null;
  let acknowledged: string | null = null;
  let answeredAt: number | null = null;
  const { onFrame, session: { sessionId } } = current();
  let cancel = () => {};

  async function look(): Promise<void> {
    if (over) return;
    if (reading) return void (again = true);
    reading = true;
    cancel();
    const lane = current();
    const body = await read(lane, "prompt");
    reading = false;
    if (over) return;
    // A read that failed keeps the card the person looks at.
    if (body) {
      const prompt = promptOf(body);
      const revision = textOf(body.screenRevision);
      const key = JSON.stringify([prompt, revision]);
      if (key !== shown || (answeredAt !== null && clock.now() - answeredAt >= ANSWERED_MS)) {
        answeredAt = null;
        shown = key;
        onAsked(prompt && { prompt, revision });
      }
      const state = `${prompt?.id ?? ""}|${revision ?? ""}`;
      if (state !== acknowledged) {
        acknowledged = state;
        void acknowledge(lane);
      }
    }
    if (again) {
      again = false;
      return look();
    }
    cancel = clock.after(POLL_MS, () => void look());
  }

  const unhear = onFrame((frame) => {
    if (changesPrompt(frame, sessionId)) void look();
  });
  void look();
  return {
    look,
    /** The card was put away because the computer took its answer. */
    answered: () => void (answeredAt = clock.now()),
    close() {
      over = true;
      cancel();
      unhear();
    },
  };
}

/** Tells the computer that its last result was seen, so that other devices stop marking it. */
async function acknowledge(lane: ChatLane): Promise<void> {
  const { target } = lane;
  const connection = lane.link.connection();
  if (!target || !connection) return;
  const { ownerId, epoch, backendSessionId } = target.target;
  const query = new URLSearchParams({ ownerId, epoch, backendSessionId, registryId: "" });
  await connection.fetch(`/api/v1/reference-chat/${encodeURIComponent(backendSessionId)}/acknowledge-outcome?${query.toString()}`, { method: "POST" }).catch(() => undefined);
}

/** Null when the computer took the answer, "unknown" when it did not say so; otherwise what to tell the person. Sent once. */
export async function sendAnswer(lane: ChatLane, { prompt, revision }: Asked, answer: Answer): Promise<{ readonly problem: string } | "unknown" | null> {
  const say = strings.chatWriting;
  if (revision === null) return { problem: say.refusals.promptChanged };
  const reply = await post(lane, "answer", { requestId: randomUUID(), params: { promptId: prompt.id, screenRevision: revision, answer } });
  if (reply.ok) return null;
  if (isUnknown(reply)) return "unknown";
  if (referencePromptErrorIsStale(reply)) return { problem: say.refusals.promptChanged };
  if (reply.code === NO_CONNECTION || reply.code === NO_TARGET) return { problem: say.prompt.offline };
  return { problem: reply.code === "FORBIDDEN" ? say.prompt.viewOnly : say.prompt.failed };
}

/** The person looked at what became of an answer that was never confirmed. "none": the computer knows of no such answer. */
export async function resolvePrompt(lane: ChatLane, { prompt, revision }: Asked): Promise<"done" | "none" | "failed"> {
  const reply = await post(lane, "prompt/resolve", { requestId: randomUUID(), params: { promptId: prompt.id, screenRevision: revision ?? "" } });
  if (reply.ok) return "done";
  return reply.code === "REQUEST_CONFLICT" ? "none" : "failed";
}
