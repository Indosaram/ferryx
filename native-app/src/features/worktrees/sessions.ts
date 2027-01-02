// The sessions of one computer and what their agents do. Rows come with the list, states also with
// single events, which may name a session before the list does.
import { recordOf } from "../machines/agents";
import type { Json } from "./requests";
import { type ActivityObservation, acknowledgeSessionOutcome, applySessionActivity, mergeSessionInventory, observationsFromContextTabs, parseMachineAgentStateFrame, type SessionInventory } from "./shared";

const rowsOf = (value: unknown): Json[] => (Array.isArray(value) ? value.map(recordOf).filter((row) => row !== null) : []);

/** What the workspace state says about agents: the open tabs, and everything that waits for the person. */
export function heardInState(state: Json, now: number): ActivityObservation[] {
  const context = recordOf(state.activeContext);
  const waiting = rowsOf(state.sessionAttention).flatMap(({ backendSessionId, state: doing, agentType }): ActivityObservation[] =>
    typeof backendSessionId === "string" && (doing === "waiting" || doing === "done")
      ? [{ sessionId: backendSessionId, state: doing, source: "context_tabs", observedAt: now, ...(typeof agentType === "string" ? { agentType } : {}) }]
      : [],
  );
  return [...observationsFromContextTabs(context?.terminalTabs, now), ...waiting];
}

export function createSessions(before: SessionInventory | null, now: () => number, onChange: (inventory: SessionInventory | null) => void) {
  let inventory = before;
  /** What was heard of sessions that are not listed yet. */
  const heard = new Map<string, ActivityObservation>();
  const set = (next: SessionInventory | null) => {
    if (next === inventory) return;
    inventory = next;
    onChange(next);
  };
  return {
    current: () => inventory,
    listed(incoming: SessionInventory): void {
      const merged = mergeSessionInventory(inventory, incoming);
      const fresh = merged.entries.flatMap(({ sessionId }) => heard.get(sessionId) ?? []);
      for (const { sessionId } of fresh) heard.delete(sessionId);
      set(applySessionActivity(merged, fresh, now()) ?? merged);
    },
    observe(observations: readonly ActivityObservation[]): void {
      const known = new Set(inventory?.entries.map(({ sessionId }) => sessionId));
      for (const observation of observations) if (!known.has(observation.sessionId)) heard.set(observation.sessionId, observation);
      if (inventory && observations.length > 0) set(applySessionActivity(inventory, observations, now()));
    },
    /** Takes an event that says what an agent does; false for any other event. */
    event(frame: string): boolean {
      const said = parseMachineAgentStateFrame(frame);
      if (!said) return false;
      const { machineId: _machine, agent, ...rest } = said;
      this.observe([{ ...rest, agentType: agent, source: "agent_state", observedAt: now() }]);
      return true;
    },
    /** Gone at once; the next list says the same. */
    ended(sessionId: string): void {
      heard.delete(sessionId);
      if (inventory) set({ ...inventory, entries: inventory.entries.filter((entry) => entry.sessionId !== sessionId) });
    },
    /** The person saw how the agent ended. */
    seen(sessionId: string): void {
      set(acknowledgeSessionOutcome(inventory, sessionId));
    },
  };
}
