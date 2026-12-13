import { describe, expect, it, vi } from "vitest";

import { desktopSessionTriagePort } from "./desktopTriagePort";
import { inboxAnswerRequest, sessionTriageRequest, type MutationFailedEvent } from "./model";

const NOW = new Date(Date.UTC(2026, 10, 2, 14, 0));
const session = { sessionRef: "mac:one", episodeId: "ep-1", triageRevision: 1 };

describe("desktopSessionTriagePort", () => {
  it("sends the team operation and turns the triage reply into its Undo", async () => {
    const send = vi.fn(async () => ({ session: { sessionId: "one", triage: { state: "done", episode: "ep-1", triageRevision: 2 } } }));
    const onChanged = vi.fn();
    const port = desktopSessionTriagePort({ send, onChanged, subscribe: async () => () => undefined });

    const request = sessionTriageRequest(session, "done", NOW, "req-1");
    const result = await port.send(request);

    // The row is on `mac`: the daemon gets the routing envelope beside the triage fields.
    expect(send).toHaveBeenCalledWith("triage", { ...request.body, hostId: "mac" });
    expect(onChanged).toHaveBeenCalledTimes(1);
    expect(result).toEqual({
      ok: true,
      undo: {
        kind: "sessionTriage",
        payload: { sessionId: "one", expectedEpisode: "ep-1", expectedRevision: 2, previousSettledAtMs: null, previousSnoozeUntilMs: null },
      },
    });
  });

  it("answers an inbox ask without an Undo", async () => {
    const send = vi.fn(async () => ({}));
    const port = desktopSessionTriagePort({ send, subscribe: async () => () => undefined });
    const request = inboxAnswerRequest("ask-1", "", "req-2");

    expect(await port.send(request)).toEqual({ ok: true });
    expect(send).toHaveBeenCalledWith("inboxAnswer", request.body);
  });

  it("keeps the daemon's refusal code and names a build without the command", async () => {
    const refused = desktopSessionTriagePort({
      send: async () => {
        throw { code: "REQUEST_CONFLICT", message: "episode moved" };
      },
      subscribe: async () => () => undefined,
    });
    expect(await refused.send(sessionTriageRequest(session, "done", NOW, "req-3"))).toEqual({
      ok: false,
      code: "REQUEST_CONFLICT",
      message: "episode moved",
    });

    const older = desktopSessionTriagePort({
      send: async () => {
        throw "command cmd_agent_control_team not found";
      },
      subscribe: async () => () => undefined,
    });
    expect(await older.send(sessionTriageRequest(session, "done", NOW, "req-4"))).toMatchObject({ ok: false, code: "UNSUPPORTED" });
  });

  it("forwards only mutation.failed frames and stops on unsubscribe", async () => {
    let emit: ((frame: unknown) => void) | undefined;
    let markSubscribed: () => void = () => undefined;
    const subscribed = new Promise<void>((resolve) => {
      markSubscribed = resolve;
    });
    const dispose = vi.fn();
    const port = desktopSessionTriagePort({
      send: async () => ({}),
      subscribe: async (handler) => {
        emit = handler;
        markSubscribed();
        return dispose;
      },
    });
    const received: MutationFailedEvent[] = [];
    const unsubscribe = port.subscribeMutationFailed!((event) => received.push(event));
    await subscribed;
    for (let turn = 0; turn < 5; turn += 1) await Promise.resolve();

    emit!({ type: "panel.session", sessionRef: "mac:one" });
    emit!({ type: "mutation.failed", requestId: "req-1", kind: "triage", code: "SESSION_EXITED", message: "gone" });
    expect(received).toEqual([{ type: "mutation.failed", requestId: "req-1", kind: "triage", code: "SESSION_EXITED", message: "gone" }]);

    unsubscribe();
    expect(dispose).toHaveBeenCalledTimes(1);
  });
});
