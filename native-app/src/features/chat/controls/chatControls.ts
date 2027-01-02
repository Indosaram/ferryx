// The settings of the running agent: what its computer offers, and changing one of them.
import { randomUUID } from "expo-crypto";

import type { ChatLane, ComposerCapabilities } from "../transcript/contract";
import { jsonOf } from "../../machines/agents";
import { applyReferenceControl, type Apply, type ControlResult, REFERENCE_CONTROL_EFFORT_ID, REFERENCE_CONTROL_MODEL_ID } from "./shared";

export type Choice = { readonly id: string; readonly label: string };
/** One setting. `current` is null where the computer does not know it. */
export type Control = { readonly id: string; readonly label: string; readonly values: readonly Choice[]; readonly current: string | null; readonly apply: Apply };
export type Controls = { readonly model: Control | null; readonly effort: Control | null; readonly access: Control | null; readonly others: readonly Control[] };

const ACCESS: readonly string[] = ["supervised", "auto-accept-edits", "auto", "full-access", "plan"];

export function controlsOf(composer: ComposerCapabilities | null, words: { readonly model: string; readonly effort: string; readonly access: string; readonly modes: Readonly<Record<string, string>> }): Controls {
  const models = composer?.models ?? null;
  const efforts = models?.choices.find(({ id }) => id === models.current)?.efforts.filter((effort) => effort !== "") ?? [];
  // What applies only to a new chat is chosen where one is started.
  const options = composer?.options.filter(({ apply, values }) => apply !== "start-only" && values.length > 0) ?? [];
  const controlOf = ({ id, label, values, current, apply }: (typeof options)[number]): Control => ({ id, label, current, apply, values: values.map((value) => ({ id: value, label: words.modes[value] ?? value })) });
  const access = options.find(({ values }) => values.every((value) => ACCESS.includes(value)));
  return {
    model: models && models.choices.length > 0 ? { id: REFERENCE_CONTROL_MODEL_ID, label: words.model, values: models.choices, current: models.current, apply: models.apply } : null,
    effort: models && efforts.length > 0 ? { id: REFERENCE_CONTROL_EFFORT_ID, label: words.effort, values: efforts.map((id) => ({ id, label: id })), current: null, apply: models.apply } : null,
    access: access ? { ...controlOf(access), label: words.access } : null,
    others: options.filter((option) => option !== access).map(controlOf),
  };
}

/** Sent once. "unknown" means it may have been applied. */
export async function applyControl(lane: ChatLane, control: Control, valueId: string): Promise<ControlResult["status"]> {
  const { target, session, link } = lane;
  const connection = link.connection();
  if (!target || !connection) return "rejected";
  const { status } = await applyReferenceControl({
    sessionId: session.sessionId,
    apply: control.apply,
    body: {
      requestId: randomUUID(), target: target.target, controlId: control.id, valueId,
      ...(session.agentType ? { registryId: session.agentType } : {}),
    },
    post: async (path, init) => {
      const answer = await connection.fetch(path, { method: init.method, headers: { ...init.headers, "Content-Type": "application/json" }, body: init.body });
      return { status: answer.status, json: async () => jsonOf(answer) };
    },
  });
  return status;
}
