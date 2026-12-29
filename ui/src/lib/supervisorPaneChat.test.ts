import { describe, expect, it } from "vitest";

import { createSupervisorChatClient } from "./supervisorChat";
import type { ChatOp, SupervisorChatTransport, SupervisorMessageRecord } from "./supervisorChatTypes";
import { recordsByRow, supervisorPaneIdentity, supervisorPaneTransport } from "./supervisorPaneChat";

const record = (requestId: string, text: string, surface: string): SupervisorMessageRecord => ({
  requestId,
  text,
  origin: { surface },
  state: "finished",
  detail: null,
});

describe("supervisor pane chat", () => {
  it("labels rows by request id only", () => {
    const rows = [{ id: "a", requestId: "1" }, { id: "b" }];
    const found = recordsByRow(rows, [record("1", "status?", "slack")]);
    expect(found.get("a")?.requestId).toBe("1");
    expect(found.has("b")).toBe(false);
  });

  it("files drafts by serving computer and bot", () => {
    expect(supervisorPaneIdentity("mach-1", "work")).not.toEqual(supervisorPaneIdentity("mach-1", undefined));
    expect(supervisorPaneIdentity("mach-1", "work").hostId).toBe("mach-1");
  });

  it("sends a pane request to its session and keeps the refusal code", async () => {
    const ops: ChatOp[] = [];
    const client = createSupervisorChatClient({
      kind: "desktop",
      async run(op: ChatOp) {
        ops.push(op);
        return { ok: true, value: { status: 409, body: { error: { code: "SUPERVISOR_STOP_NOT_ALLOWED", message: "no" } } } };
      },
    } as unknown as SupervisorChatTransport);
    const transport = supervisorPaneTransport(client, "default");
    const result = await transport(
      { kind: "stop", requestId: "r1", target: {} as never, registryId: null, params: {} as never },
      new AbortController().signal,
    );
    expect(ops[0]).toMatchObject({ op: "supervisorPane", session: "default" });
    expect(result).toMatchObject({ ok: false, code: "SUPERVISOR_STOP_NOT_ALLOWED" });
  });
});
