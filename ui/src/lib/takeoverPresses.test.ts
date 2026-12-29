import { describe, expect, it } from "vitest";
import type { LocalRecoveryAdmissionResult } from "../state/workspaceStore";
import { createTakeoverPresses, TAKEOVER_PRESS_LIFETIME_MS } from "./takeoverPresses";
import type { RemoteFailure, TerminalSession } from "./types";

const WORKSPACE = `daemon:${"c".repeat(64)}`;

const refusal = (overrides: Partial<RemoteFailure> = {}): RemoteFailure =>
  ({ kind: "disconnected", message: "CONTROL_CONFLICT", holder: "Studio", takeover: true, takenGeneration: 0, ...overrides });
const held = (failure: RemoteFailure): Partial<TerminalSession> => ({
  recoveryState: { phase: "blocked", reason: "CONTROL_CONFLICT" }, remoteConnectionState: "disconnected", remoteFailure: failure,
});
/** What a rebind leaves: the pane reads as connected before anyone attached. */
const bound = (backendSessionId: string): Partial<TerminalSession> => ({
  backendSessionId, recoveryState: null, remoteConnectionState: "connected", remoteFailure: null,
});

function heldPane(failure = refusal()) {
  const clock = { now: 1_000, wall: 5_000 };
  let shown = true;
  let session = { id: "pane", workspaceId: WORKSPACE, backendSessionId: "proxy-old", ownerSessionId: "owner-old",
    daemonEpoch: "1", worktreePath: "/srv/repo", cwd: "/srv/repo", worktree: null, lifecycle: "running",
    ...held(failure) } as TerminalSession;
  const asked: { id: string | null | undefined; takeover: boolean; stopped: boolean; answer: (result: LocalRecoveryAdmissionResult) => void }[] = [];
  const presses = createTakeoverPresses({
    getSession: () => session,
    isShown: () => shown,
    refresh: (_sessionId, takeover, answer) => {
      const request = { id: session.backendSessionId, takeover, answer, stopped: false };
      asked.push(request);
      return () => { request.stopped = true; };
    },
    now: () => clock.now,
    wallNow: () => clock.wall,
  });
  return {
    clock,
    press: () => presses.press(session, () => undefined).onResult,
    pressRequest: () => presses.press(session, () => undefined),
    touch: () => presses.drop(session.workspaceId, session.id),
    hide: () => { shown = false; presses.review(); shown = true; },
    become: (change: Partial<TerminalSession>) => { session = { ...session, ...change }; presses.review(); },
    asked,
    sent: () => asked.map(({ id, takeover }) => ({ id, takeover })),
  };
}

const CONFLICT: LocalRecoveryAdmissionResult = { kind: "blocked", reason: "CONTROL_CONFLICT" };

/** The press named a session the owner replaced; the pane follows and its new session is asked for. */
function pressedOnReplacedSession(failure?: RemoteFailure) {
  const pane = heldPane(failure);
  const answer = pane.press();
  pane.become(bound("proxy-new"));
  expect(pane.sent()).toEqual([]);
  answer({ kind: "rebound" });
  expect(pane.sent()).toEqual([{ id: "proxy-new", takeover: false }]);
  return pane;
}

describe("an unanswered Use here press", () => {
  it("takes the replacement session from the holder the user saw, once", () => {
    const pane = pressedOnReplacedSession(refusal({ takenGeneration: 3 }));

    pane.become(held(refusal()));
    pane.asked[0]!.answer(CONFLICT);
    expect(pane.sent().slice(1)).toEqual([{ id: "proxy-new", takeover: true }]);

    pane.asked[1]!.answer({ kind: "ready", session: {} as TerminalSession });
    pane.become(held(refusal()));
    expect(pane.asked).toHaveLength(2);
  });

  it("displaces nobody when this window attaches to the replacement first", () => {
    const pane = pressedOnReplacedSession();

    pane.asked[0]!.answer({ kind: "ready", session: {} as TerminalSession });
    pane.become(held(refusal()));

    expect(pane.asked).toHaveLength(1);
  });

  it("follows a replacement that is only found after the request timed out", () => {
    const pane = heldPane();
    pane.press()({ kind: "cancelled" });
    pane.become({ recoveryState: null, remoteConnectionState: "reconnecting", remoteFailure: null });
    expect(pane.asked).toEqual([]);

    pane.become(bound("proxy-new"));
    expect(pane.sent()).toEqual([{ id: "proxy-new", takeover: false }]);
    pane.become(held(refusal()));
    pane.asked[0]!.answer(CONFLICT);

    expect(pane.sent().at(-1)).toEqual({ id: "proxy-new", takeover: true });
  });

  it("is sent again for the same session only when the owner refuses the pane anew", () => {
    const pane = heldPane();
    pane.press()({ kind: "cancelled" });
    pane.become({});
    pane.become({ remoteConnectionState: "reconnecting", remoteFailure: null });
    expect(pane.asked).toEqual([]);

    pane.become(held(refusal()));
    expect(pane.sent()).toEqual([{ id: "proxy-old", takeover: true }]);
    pane.become(held(refusal()));
    pane.asked[0]!.answer(CONFLICT);
    pane.become(held(refusal()));

    expect(pane.asked).toHaveLength(1);
  });

  it.each([
    ["another device holds the pane", refusal({ holder: "Phone" })],
    ["the holder's user took the pane since", refusal({ takenGeneration: 4 })],
    ["the owner does not offer the takeover", refusal({ takeover: false })],
    ["the owner does not say whether anyone took it", refusal({ takenGeneration: undefined })],
  ])("is dropped when %s", (_why, now) => {
    const pane = pressedOnReplacedSession(refusal({ takenGeneration: 3 }));

    pane.become(held(now));
    pane.asked[0]!.answer(CONFLICT);
    pane.become(held(refusal()));

    expect(pane.asked).toHaveLength(1);
  });

  it("still answers the takeover the user saw on the same session", () => {
    const pane = heldPane(refusal({ takenGeneration: 3 }));
    pane.press()({ kind: "cancelled" });

    pane.become(held(refusal({ takenGeneration: 3 })));

    expect(pane.sent()).toEqual([{ id: "proxy-old", takeover: true }]);
  });

  it("is dropped once the pane is connected again or gone", () => {
    for (const end of [{ recoveryState: null, remoteConnectionState: "connected", remoteFailure: null }, { lifecycle: "exited" }] as const) {
      const pane = heldPane();
      pane.press()({ kind: "cancelled" });
      pane.become(end);
      pane.become({ lifecycle: "running", ...held(refusal()) });
      expect(pane.asked).toEqual([]);
    }
  });

  it("is not sent again after a cut takeover when the owner cannot say who took the pane", () => {
    const pane = heldPane(refusal({ takenGeneration: undefined }));
    pane.press()({ kind: "cancelled" });

    pane.become(held(refusal({ takenGeneration: undefined })));

    expect(pane.asked).toEqual([]);
  });

  it("knows the takeover the user saw after its own daemon restarted on the same session", () => {
    const pane = heldPane(refusal({ takenGeneration: 3 }));
    const answer = pane.press();
    // The rebind lifts the hold before the answer comes; on the same session it leaves no connection state.
    pane.become({ ...bound("proxy-old"), remoteConnectionState: undefined });
    answer({ kind: "rebound" });
    pane.become(held(refusal({ takenGeneration: 3 })));
    pane.asked[0]!.answer(CONFLICT);

    expect(pane.sent()).toEqual([{ id: "proxy-old", takeover: false }, { id: "proxy-old", takeover: true }]);
  });

  it("does not take a restored session for the takeover seen on the old one", () => {
    const pane = pressedOnReplacedSession(refusal({ takenGeneration: 3 }));
    pane.become(held(refusal({ takenGeneration: 3 })));
    pane.asked[0]!.answer(CONFLICT);

    expect(pane.asked).toHaveLength(1);
  });

  it.each([
    ["within its lifetime", TAKEOVER_PRESS_LIFETIME_MS - 1, TAKEOVER_PRESS_LIFETIME_MS - 1, 1],
    ["not after it", TAKEOVER_PRESS_LIFETIME_MS, 0, 0],
    ["not after a sleep that stopped the monotonic clock", 0, TAKEOVER_PRESS_LIFETIME_MS, 0],
  ])("is carried out %s", (_when, elapsed, wallElapsed, requests) => {
    const pane = heldPane();
    pane.press()({ kind: "cancelled" });
    pane.clock.now += elapsed;
    pane.clock.wall += wallElapsed;

    pane.become(held(refusal()));

    expect(pane.asked).toHaveLength(requests);
  });

  it("does not become a takeover when its lifetime ends during the first question", () => {
    const pane = pressedOnReplacedSession();
    pane.become(held(refusal()));
    pane.clock.now += TAKEOVER_PRESS_LIFETIME_MS;
    pane.asked[0]!.answer(CONFLICT);

    expect(pane.asked).toHaveLength(1);
  });

  it.each(["hide", "touch"] as const)("ends with the request sent for it on %s", (end) => {
    const waiting = heldPane();
    waiting.press()({ kind: "cancelled" });
    waiting[end]();
    waiting.become(held(refusal()));
    expect(waiting.asked).toEqual([]);

    const asking = pressedOnReplacedSession();
    asking[end]();
    expect(asking.asked[0]!.stopped).toBe(true);
    asking.become(held(refusal()));
    asking.asked[0]!.answer(CONFLICT);
    expect(asking.asked).toHaveLength(1);
  });

  it("goes on when the pane lets go of its request because the pane moved", () => {
    const pane = heldPane();
    const request = pane.pressRequest();
    pane.become(bound("proxy-new"));
    request.release();

    expect(pane.sent()).toEqual([{ id: "proxy-new", takeover: false }]);
  });

  it("never asks for a pane nobody pressed", () => {
    const pane = heldPane();
    pane.become(bound("proxy-new"));
    pane.become(held(refusal()));
    expect(pane.asked).toEqual([]);
  });
});
