// What a new chat starts with: chosen once and kept for the next one.
import type { PhoneData } from "../../../../modules/ferryx-migration";
import type { ComposerCapabilities } from "../transcript/contract";
import { recordOf } from "../../machines/agents";
import type { ChatOptions } from "./launch";
import { LAUNCHABLE_CHAT_AGENTS, type PermissionMode } from "./shared";

export const EFFORTS = ["low", "standard", "high", "max"] as const;
const MODES: readonly string[] = ["supervised", "auto-accept-edits", "auto", "full-access"] satisfies readonly PermissionMode[];
export type Model = { readonly id: string; readonly label: string };

const objectOf = (stored: string | null): Record<string, unknown> => {
  try {
    return recordOf(JSON.parse(stored ?? "{}")) ?? {};
  } catch {
    return {};
  }
};
const isModel = (value: unknown): value is Model => typeof recordOf(value)?.id === "string" && typeof recordOf(value)?.label === "string";

export function nextChat(data: PhoneData, chosen: string | null = data.preference("preferredHarness")): ChatOptions {
  const agent = chosen !== null && LAUNCHABLE_CHAT_AGENTS.has(chosen) ? chosen : "omo";
  const [effort, access, model] = [data.preference("preferredEffort"), data.preference("preferredPermissionMode"), objectOf(data.preference("preferredModels"))[agent]];
  return {
    agent,
    model: typeof model === "string" ? model : null,
    effort: (EFFORTS as readonly (string | null)[]).includes(effort) ? effort : "standard",
    access: access !== null && MODES.includes(access) ? (access as PermissionMode) : "full-access",
  };
}

export async function keepNextChat(data: PhoneData, { agent, model, effort, access }: ChatOptions): Promise<void> {
  const { [agent]: _, ...others } = objectOf(data.preference("preferredModels"));
  await Promise.all([
    data.setPreference("preferredHarness", agent),
    data.setPreference("preferredEffort", effort),
    data.setPreference("preferredPermissionMode", access),
    data.setPreference("preferredModels", JSON.stringify(model === null ? others : { ...others, [agent]: model })),
  ]);
}

/** The models that chats with this agent offered before: a computer names them only for a running one. */
export function knownModels(data: PhoneData, agent: string): readonly Model[] {
  const stored = objectOf(data.preference("knownModels"))[agent];
  return Array.isArray(stored) ? stored.filter(isModel) : [];
}

export function rememberModels(data: PhoneData, agent: string, models: ComposerCapabilities["models"]): void {
  if (!models || models.choices.length === 0) return;
  const all = objectOf(data.preference("knownModels"));
  const next = JSON.stringify({ ...all, [agent]: models.choices.map(({ id, label }) => ({ id, label })) });
  if (next !== data.preference("knownModels")) data.setPreference("knownModels", next).catch(() => console.warn("The models of an agent could not be kept"));
}
