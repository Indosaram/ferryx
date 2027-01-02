import { answer, openComputer } from "../testing/phone";
import { readAgentCounts } from "./agents";

test("duplicate or missing-id attention rows do not produce negative running counts", async () => {
  const studio = openComputer({
    "/api/v1/sessions": () =>
      answer({
        sessions: [
          { running: true, agentType: "claude", target: { sessionId: "s1" } },
          { running: true, agentType: "codex" },
        ],
      }),
    "/api/v1/workspace/state": () =>
      answer({
        sessionAttention: [
          { backendSessionId: "s1", state: "waiting" },
          { backendSessionId: "s1", state: "waiting" },
          { state: "waiting" },
        ],
      }),
  });
  await expect(readAgentCounts(studio.connection)).resolves.toEqual({ running: 0, waiting: 1 });
});
