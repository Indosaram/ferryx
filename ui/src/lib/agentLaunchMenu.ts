import { resolveAgentLogo } from "./agentIcon";
import type { NativeMenuItemSpec } from "./nativeMenu";

export type MenuAgent = {
  readonly name: string;
  readonly enabled?: boolean;
  readonly available?: boolean;
};

export type AgentLaunchMenuItem<Agent extends MenuAgent> = {
  readonly agent: Agent;
  readonly item: { kind: "item" } & NativeMenuItemSpec;
};

/** The agents a launch menu offers (enabled and available, the default first) with their menu rows. */
export function agentLaunchMenuItems<Agent extends MenuAgent>(
  agents: readonly Agent[] | undefined,
  defaultAgentId?: string | null,
): AgentLaunchMenuItem<Agent>[] {
  const launchable = (agents ?? []).filter((agent) => agent.enabled !== false && agent.available !== false);
  const isDefault = (agent: Agent) =>
    Boolean(defaultAgentId && defaultAgentId !== "none" && agent.name === defaultAgentId);
  return [...launchable.filter(isDefault), ...launchable.filter((agent) => !isDefault(agent))].map((agent) => {
    const base = agent.name.charAt(0).toUpperCase() + agent.name.slice(1);
    return {
      agent,
      item: {
        kind: "item",
        id: `agent:${agent.name}`,
        label: isDefault(agent) ? `${base} (Default)` : base,
        icon: resolveAgentLogo(agent.name) ? `agent:${agent.name}` : "terminal",
      },
    };
  });
}
