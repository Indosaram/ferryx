import type { LiveConnection, ResponseLike } from "../../connection/types";

export type AgentCounts = { running: number; waiting: number };

type Json = Record<string, unknown>;
export const recordOf = (value: unknown): Json | null => (typeof value === "object" && value !== null && !Array.isArray(value) ? (value as Json) : null);

export function jsonOf({ body }: ResponseLike): Json | null {
  try {
    return recordOf(JSON.parse(new TextDecoder().decode(body)));
  } catch {
    return null;
  }
}

const rowsOf = (value: unknown): Json[] => (Array.isArray(value) ? value.map(recordOf).filter((row) => row !== null) : []);

/**
 * How many agents of a computer run, and how many of them wait for the person. The session list
 * names the agents; what they wait for is in the workspace state.
 */
export async function readAgentCounts(connection: Pick<LiveConnection, "fetch">): Promise<AgentCounts | null> {
  const [sessions, state] = await Promise.all([connection.fetch("/api/v1/sessions"), connection.fetch("/api/v1/workspace/state")]);
  if (sessions.status !== 200) return null;
  const agents = new Set(
    rowsOf(jsonOf(sessions)?.sessions)
      .filter(({ running, agentType }) => running === true && typeof agentType === "string" && agentType !== "")
      .map(({ sessionId, target }) => recordOf(target)?.sessionId ?? sessionId)
      .filter((id): id is string => typeof id === "string" && id !== ""),
  );
  const waiting = new Set(
    rowsOf(state.status === 200 ? jsonOf(state)?.sessionAttention : null)
      .filter((row) => row.state === "waiting")
      .map((row) => row.backendSessionId)
      .filter((id): id is string => typeof id === "string" && agents.has(id)),
  );
  return { running: Math.max(0, agents.size - waiting.size), waiting: waiting.size };
}
