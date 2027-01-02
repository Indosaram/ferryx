import type { ResponseLike } from "../../connection/types";
import { readAgentCounts } from "./agents";

const ok = (body: unknown): ResponseLike => ({
  status: 200,
  headers: {},
  body: new TextEncoder().encode(JSON.stringify(body)),
});

test("readAgentCounts deduplicates waiting rows and ignores sessions without a string id", async () => {
  const counts = await readAgentCounts({
    async fetch(path) {
      if (path === "/api/v1/sessions") {
        return ok({
          sessions: [
            { running: true, agentType: "claude", sessionId: "s1" },
            { running: true, agentType: "codex" },
          ],
        });
      }
      return ok({
        sessionAttention: [
          { backendSessionId: "s1", state: "waiting" },
          { backendSessionId: "s1", state: "waiting" },
          { state: "waiting" },
        ],
      });
    },
  });
  expect(counts).toEqual({ running: 0, waiting: 1 });
});
