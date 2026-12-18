import { act, renderHook } from "@testing-library/react";
import { createElement, type ReactNode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  DECISION_FOCUS_TTL_MS,
  DecisionFocusContext,
  backendSessionId,
  decisionForFocus,
  FOREGROUND_ALERT_MESSAGE,
  NATIVE_OPEN_URL_EVENT,
  NATIVE_PENDING_OPEN_URLS_KEY,
  isSessionRef,
  isSessionRefRendered,
  parseDecisionLink,
  parseForegroundAlert,
  useDecisionDeepLink,
  useFocusedDecision,
  useForegroundAlerts,
  withFocusedRowFirst,
  withoutDecisionParams,
} from "./decisionDeepLink";

const tauriCore = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => tauriCore);

const ORIGIN = "https://phone.example.test";

describe("parseDecisionLink", () => {
  it("reads the card from the exact link the gateway pushes", () => {
    expect(parseDecisionLink("/?panel=decision&session=mac%3As1", ORIGIN)).toEqual({ sessionRef: "mac:s1", panel: "decision" });
    // A backend id may hold ':' itself: only the first colon splits host and session.
    expect(parseDecisionLink("/?panel=decision&session=win%3Aa%3Ab", ORIGIN)).toEqual({ sessionRef: "win:a:b", panel: "decision" });
  });

  it("reads the session link finished and error alerts carry, APNs and Web Push alike", () => {
    expect(parseDecisionLink("/?panel=session&session=mac%3As1", ORIGIN)).toEqual({ sessionRef: "mac:s1", panel: "session" });
    expect(parseDecisionLink("/?panel=session", ORIGIN)).toEqual({ sessionRef: null, panel: "session" });
  });

  it("still reads the legacy supervisor hash an already delivered notification carries", () => {
    expect(parseDecisionLink("/#/supervisor?session=mac%3As1", ORIGIN)).toEqual({ sessionRef: "mac:s1", panel: "decision" });
    // The old fixture named a bare backend id: it opens the panel and never guesses a card.
    expect(parseDecisionLink("/#/supervisor?session=s1", ORIGIN)).toEqual({ sessionRef: null, panel: "decision" });
    expect(parseDecisionLink("/#/supervisor", ORIGIN)).toEqual({ sessionRef: null, panel: "decision" });
    expect(parseDecisionLink("/#/supervisorx?session=mac%3As1", ORIGIN)).toBeNull();
    expect(parseDecisionLink("/#session=mac%3As1", ORIGIN)).toBeNull();
  });

  it("opens the panel alone when no valid session is named, never guessing a card", () => {
    expect(parseDecisionLink("/?panel=decision", ORIGIN)).toEqual({ sessionRef: null, panel: "decision" });
    for (const bad of ["", "nocolon", ":s1", "mac:"]) {
      expect(parseDecisionLink(`/?panel=decision&session=${encodeURIComponent(bad)}`, ORIGIN), bad).toEqual({ sessionRef: null, panel: "decision" });
    }
  });

  it("ignores anything that is not a decision link for this origin", () => {
    expect(parseDecisionLink("/?panel=inbox&session=mac%3As1", ORIGIN)).toBeNull();
    expect(parseDecisionLink("/?session=mac%3As1", ORIGIN)).toBeNull();
    expect(parseDecisionLink("https://evil.example/?panel=decision&session=mac%3As1", ORIGIN)).toBeNull();
    expect(parseDecisionLink("//evil.example/?panel=decision", ORIGIN)).toBeNull();
    expect(parseDecisionLink("http://[bad", ORIGIN)).toBeNull();
  });

  it("splits session refs the way the hub does", () => {
    expect(isSessionRef("mac:s1")).toBe(true);
    expect(isSessionRef("mac:")).toBe(false);
    expect(isSessionRef(":s1")).toBe(false);
    expect(isSessionRef("s1")).toBe(false);
    expect(backendSessionId("win:a:b")).toBe("a:b");
    expect(backendSessionId("nocolon")).toBeNull();
  });

  it("strips only the link parameters from the address bar", () => {
    expect(withoutDecisionParams("?panel=decision&session=mac%3As1&code=1")).toBe("?code=1");
    expect(withoutDecisionParams("?panel=decision&session=mac%3As1")).toBe("");
  });
});

describe("decisionForFocus", () => {
  it("matches the exact sessionRef and never a neighbouring card", () => {
    const cards = ["mac:s1", "mac:s10", "win:s1"];
    expect(decisionForFocus({ sessionRef: "mac:s1", seq: 1 }, cards)).toBe("mac:s1");
    expect(decisionForFocus({ sessionRef: "mac:s", seq: 1 }, cards)).toBeNull();
    expect(decisionForFocus({ sessionRef: "linux:s1", seq: 1 }, cards)).toBeNull();
    expect(decisionForFocus({ sessionRef: null, seq: 1 }, cards)).toBeNull();
    expect(decisionForFocus(null, cards)).toBeNull();
  });
});

type Listener = (event: MessageEvent) => void;

function installWorker() {
  const listeners = new Set<Listener>();
  const worker = {
    addEventListener: (_: string, listener: Listener) => listeners.add(listener),
    removeEventListener: (_: string, listener: Listener) => listeners.delete(listener),
  };
  Object.defineProperty(navigator, "serviceWorker", { configurable: true, value: worker });
  return {
    post: (data: unknown) => act(() => listeners.forEach((listener) => listener({ data } as MessageEvent))),
    count: () => listeners.size,
  };
}

describe("useDecisionDeepLink", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    window.history.replaceState(null, "", "/");
  });
  afterEach(() => {
    vi.useRealTimers();
    Reflect.deleteProperty(navigator, "serviceWorker");
    window.history.replaceState(null, "", "/");
  });

  it("focuses the card a cold start opened on, reports it once and strips the link", () => {
    window.history.replaceState(null, "", "/?panel=decision&session=mac%3As1&keep=1#h");
    const onLink = vi.fn();
    installWorker();
    const { result } = renderHook(() => useDecisionDeepLink(onLink));
    expect(result.current.focus).toEqual({ sessionRef: "mac:s1", seq: 1, panel: "decision" });
    expect(onLink).toHaveBeenCalledTimes(1);
    expect(onLink).toHaveBeenCalledWith({ sessionRef: "mac:s1", seq: 1, panel: "decision" });
    expect(window.location.search).toBe("?keep=1");
    expect(window.location.hash).toBe("#h");
  });

  it("does nothing on a normal start", () => {
    const onLink = vi.fn();
    installWorker();
    const { result } = renderHook(() => useDecisionDeepLink(onLink));
    expect(result.current.focus).toBeNull();
    expect(onLink).not.toHaveBeenCalled();
  });

  it("follows ferryx:open-url from a warm window, newest link wins, same card twice focuses twice", () => {
    const worker = installWorker();
    const onLink = vi.fn();
    const { result } = renderHook(() => useDecisionDeepLink(onLink));
    worker.post({ type: "ferryx:open-url", url: "/?panel=decision&session=mac%3As1" });
    expect(result.current.focus).toEqual({ sessionRef: "mac:s1", seq: 1, panel: "decision" });
    worker.post({ type: "ferryx:open-url", url: "/?panel=decision&session=win%3As2" });
    expect(result.current.focus).toEqual({ sessionRef: "win:s2", seq: 2, panel: "decision" });
    worker.post({ type: "ferryx:open-url", url: "/?panel=decision&session=win%3As2" });
    expect(result.current.focus?.seq).toBe(3);
    expect(onLink).toHaveBeenCalledTimes(3);
  });

  it("ignores foreign, malformed and other message types", () => {
    const worker = installWorker();
    const onLink = vi.fn();
    const { result } = renderHook(() => useDecisionDeepLink(onLink));
    for (const data of [
      { type: "ferryx:open-url", url: "https://evil.example/?panel=decision&session=mac%3As1" },
      { type: "ferryx:open-url", url: "/?panel=inbox" },
      { type: "ferryx:open-url", url: 5 },
      { type: "ferryx:open-session", sessionId: "s1" },
      null,
    ]) {
      worker.post(data);
    }
    expect(result.current.focus).toBeNull();
    expect(onLink).not.toHaveBeenCalled();
  });

  it("spends a focus on acknowledge, but only the focus it was acknowledged for", () => {
    const worker = installWorker();
    const { result } = renderHook(() => useDecisionDeepLink());
    worker.post({ type: "ferryx:open-url", url: "/?panel=decision&session=mac%3As1" });
    const stale = result.current.focus!.seq;
    worker.post({ type: "ferryx:open-url", url: "/?panel=decision&session=mac%3As2" });
    act(() => result.current.acknowledge(stale));
    expect(result.current.focus?.sessionRef).toBe("mac:s2");
    act(() => result.current.acknowledge(result.current.focus!.seq));
    expect(result.current.focus).toBeNull();
  });

  it("drops an unclaimed focus after the ttl and says so once, but not while signed out", () => {
    const worker = installWorker();
    const onExpire = vi.fn();
    const { result, rerender } = renderHook(({ armed }) => useDecisionDeepLink(undefined, onExpire, armed), {
      initialProps: { armed: false },
    });
    worker.post({ type: "ferryx:open-url", url: "/?panel=decision&session=mac%3As1" });
    act(() => void vi.advanceTimersByTime(DECISION_FOCUS_TTL_MS * 3));
    expect(result.current.focus?.sessionRef, "signed out: the link waits for the login").toBe("mac:s1");
    expect(onExpire).not.toHaveBeenCalled();

    rerender({ armed: true });
    act(() => void vi.advanceTimersByTime(DECISION_FOCUS_TTL_MS - 1));
    expect(result.current.focus).not.toBeNull();
    act(() => void vi.advanceTimersByTime(1));
    expect(result.current.focus).toBeNull();
    expect(onExpire).toHaveBeenCalledTimes(1);
    expect(onExpire).toHaveBeenCalledWith({ sessionRef: "mac:s1", seq: 1, panel: "decision" });
  });

  it("restarts the ttl for a newer link instead of expiring it early", () => {
    const worker = installWorker();
    const { result } = renderHook(() => useDecisionDeepLink());
    worker.post({ type: "ferryx:open-url", url: "/?panel=decision&session=mac%3As1" });
    act(() => void vi.advanceTimersByTime(DECISION_FOCUS_TTL_MS - 1000));
    worker.post({ type: "ferryx:open-url", url: "/?panel=decision&session=mac%3As2" });
    act(() => void vi.advanceTimersByTime(2000));
    expect(result.current.focus?.sessionRef).toBe("mac:s2");
  });

  it("stops listening on unmount", () => {
    const worker = installWorker();
    const { unmount } = renderHook(() => useDecisionDeepLink());
    expect(worker.count()).toBe(1);
    unmount();
    expect(worker.count()).toBe(0);
  });
});

describe("useFocusedDecision", () => {
  function render(focus: { sessionRef: string | null; seq: number } | null, cards: string[], acknowledge = vi.fn()) {
    const wrapper = ({ children }: { children: ReactNode }) =>
      createElement(DecisionFocusContext.Provider, { value: { focus, acknowledge } }, children);
    return { acknowledge, ...renderHook(() => useFocusedDecision(cards), { wrapper }) };
  }

  it("names the card of the exact session once it is on the panel, and spends the focus on done", () => {
    const { result, acknowledge } = render({ sessionRef: "mac:s1", seq: 4 }, ["win:s1", "mac:s1"]);
    expect(result.current?.sessionRef).toBe("mac:s1");
    expect(acknowledge).not.toHaveBeenCalled();
    act(() => result.current!.done());
    expect(acknowledge).toHaveBeenCalledWith(4);
  });

  it("names no card while its card is not there, and keeps the focus for it instead of spending it", () => {
    const { result, acknowledge } = render({ sessionRef: "mac:s1", seq: 4 }, ["win:s1", "mac:s10"]);
    expect(result.current).toBeNull();
    expect(acknowledge).not.toHaveBeenCalled();
  });

  it("spends a panel-only link as soon as the panel shows, without focusing any card", () => {
    const { result, acknowledge } = render({ sessionRef: null, seq: 2 }, ["mac:s1"]);
    expect(result.current).toBeNull();
    expect(acknowledge).toHaveBeenCalledWith(2);
  });

  it("does nothing without a focus", () => {
    const { result, acknowledge } = render(null, ["mac:s1"]);
    expect(result.current).toBeNull();
    expect(acknowledge).not.toHaveBeenCalled();
  });
});

describe("useDecisionDeepLink with session and native links", () => {
  const host = window as unknown as Record<string, unknown>;
  beforeEach(() => {
    vi.useFakeTimers();
    window.history.replaceState(null, "", "/");
  });
  afterEach(() => {
    vi.useRealTimers();
    Reflect.deleteProperty(navigator, "serviceWorker");
    Reflect.deleteProperty(host, NATIVE_PENDING_OPEN_URLS_KEY);
    window.history.replaceState(null, "", "/");
  });

  it("focuses the session row a finished alert opened on and strips the link", () => {
    window.history.replaceState(null, "", "/?panel=session&session=mac%3As1");
    installWorker();
    const { result } = renderHook(() => useDecisionDeepLink());
    expect(result.current.focus).toEqual({ sessionRef: "mac:s1", seq: 1, panel: "session" });
    expect(window.location.search).toBe("");
  });

  it("reads and strips a legacy supervisor hash on a cold start", () => {
    window.history.replaceState(null, "", "/?keep=1#/supervisor?session=mac%3As1");
    installWorker();
    const { result } = renderHook(() => useDecisionDeepLink());
    expect(result.current.focus).toEqual({ sessionRef: "mac:s1", seq: 1, panel: "decision" });
    expect(window.location.search).toBe("?keep=1");
    expect(window.location.hash).toBe("");
  });

  it("follows links the native shell forwards, including ones queued before the page listened", () => {
    host[NATIVE_PENDING_OPEN_URLS_KEY] = ["/?panel=decision&session=mac%3As1", 7, "https://evil.example/?panel=decision"];
    const onLink = vi.fn();
    const { result } = renderHook(() => useDecisionDeepLink(onLink));
    expect(result.current.focus).toEqual({ sessionRef: "mac:s1", seq: 1, panel: "decision" });
    expect(host[NATIVE_PENDING_OPEN_URLS_KEY]).toEqual([]);

    act(() => {
      window.dispatchEvent(new CustomEvent(NATIVE_OPEN_URL_EVENT, { detail: { url: "/?panel=session&session=win%3As2" } }));
    });
    expect(result.current.focus).toEqual({ sessionRef: "win:s2", seq: 2, panel: "session" });
    act(() => {
      window.dispatchEvent(new CustomEvent(NATIVE_OPEN_URL_EVENT, { detail: { url: "/?panel=inbox" } }));
      window.dispatchEvent(new CustomEvent(NATIVE_OPEN_URL_EVENT, { detail: null }));
    });
    expect(result.current.focus?.seq).toBe(2);
    expect(onLink).toHaveBeenCalledTimes(2);
  });

  it("stops listening for native links on unmount", () => {
    const onLink = vi.fn();
    const { unmount } = renderHook(() => useDecisionDeepLink(onLink));
    unmount();
    window.dispatchEvent(new CustomEvent(NATIVE_OPEN_URL_EVENT, { detail: { url: "/?panel=decision&session=mac%3As1" } }));
    expect(onLink).not.toHaveBeenCalled();
  });
});

describe("focused row consumption", () => {
  function render(
    focus: { sessionRef: string | null; seq: number } | null,
    cards: string[],
    options: Parameters<typeof useFocusedDecision>[1] = {},
  ) {
    const acknowledge = vi.fn();
    const wrapper = ({ children }: { children: ReactNode }) =>
      createElement(DecisionFocusContext.Provider, { value: { focus, acknowledge } }, children);
    return { acknowledge, ...renderHook(({ refs }) => useFocusedDecision(refs, options), { wrapper, initialProps: { refs: cards } }) };
  }

  it("does not spend the focus when its row left the list before done", () => {
    const { result, rerender, acknowledge } = render({ sessionRef: "mac:s1", seq: 3 }, ["mac:s1"]);
    const focused = result.current!;
    rerender({ refs: ["win:s1"] });
    let spent = true;
    act(() => {
      spent = focused.done();
    });
    expect(spent).toBe(false);
    expect(acknowledge).not.toHaveBeenCalled();
  });

  it("waits for the exact row in the DOM before spending the focus when asked to", () => {
    const root = document.createElement("div");
    const { result, acknowledge } = render({ sessionRef: "mac:s1", seq: 5 }, ["mac:s1"], { requireRendered: true, root });
    const neighbour = document.createElement("div");
    neighbour.setAttribute("data-session-ref", "mac:s10");
    root.append(neighbour);
    act(() => void result.current!.done());
    expect(acknowledge).not.toHaveBeenCalled();
    expect(isSessionRefRendered("mac:s1", root)).toBe(false);

    const row = document.createElement("div");
    row.setAttribute("data-session-ref", "mac:s1");
    root.append(row);
    expect(isSessionRefRendered("mac:s1", root)).toBe(true);
    act(() => void result.current!.done());
    expect(acknowledge).toHaveBeenCalledWith(5);
  });

  it("moves the targeted row ahead of the held order and leaves other orders alone", () => {
    const rows = [{ sessionRef: "a:1" }, { sessionRef: "b:2" }, { sessionRef: "c:3" }];
    expect(withFocusedRowFirst(rows, "c:3").map((row) => row.sessionRef)).toEqual(["c:3", "a:1", "b:2"]);
    expect(withFocusedRowFirst(rows, "a:1")).toEqual(rows);
    expect(withFocusedRowFirst(rows, "z:9")).toEqual(rows);
    expect(withFocusedRowFirst(rows, null)).toEqual(rows);
  });
});

describe("foreground alerts", () => {
  afterEach(() => {
    Reflect.deleteProperty(navigator, "serviceWorker");
  });

  it("reads only well-formed chip messages and drops foreign links", () => {
    expect(
      parseForegroundAlert({ type: FOREGROUND_ALERT_MESSAGE, title: "Turn finished", body: "Claude", state: "finished", url: "/?panel=session&session=mac%3As1" }),
    ).toEqual({ title: "Turn finished", body: "Claude", state: "finished", url: "/?panel=session&session=mac%3As1" });
    expect(parseForegroundAlert({ type: FOREGROUND_ALERT_MESSAGE, url: "https://evil.example/?panel=decision" })).toEqual({
      title: "",
      body: "",
      state: "",
      url: null,
    });
    expect(parseForegroundAlert({ type: "ferryx:open-url", url: "/?panel=decision" })).toBeNull();
    expect(parseForegroundAlert(null)).toBeNull();
  });

  it("hands each chip message to the listener", () => {
    const worker = installWorker();
    const onAlert = vi.fn();
    renderHook(() => useForegroundAlerts(onAlert));
    worker.post({ type: FOREGROUND_ALERT_MESSAGE, title: "t", body: "b", state: "error", url: "/?panel=session&session=mac%3As1" });
    worker.post({ type: "ferryx:open-url", url: "/?panel=decision" });
    expect(onAlert).toHaveBeenCalledTimes(1);
    expect(onAlert).toHaveBeenCalledWith({ title: "t", body: "b", state: "error", url: "/?panel=session&session=mac%3As1" });
  });
});

describe("supervisor chat links", () => {
  const CHAT = "/?panel=chat&thread=thr-123";
  const host = window as unknown as Record<string, unknown>;
  beforeEach(() => {
    window.history.replaceState(null, "", "/");
  });
  afterEach(() => {
    Reflect.deleteProperty(navigator, "serviceWorker");
    Reflect.deleteProperty(host, NATIVE_PENDING_OPEN_URLS_KEY);
    Reflect.deleteProperty(host, "__TAURI_INTERNALS__");
    tauriCore.invoke.mockReset();
    vi.restoreAllMocks();
    window.history.replaceState(null, "", "/");
  });

  it("reads the thread the hub's chat push names, and nothing else", () => {
    expect(parseDecisionLink(CHAT, ORIGIN)).toEqual({ sessionRef: null, panel: "chat", threadId: "thr-123" });
    // push_policy::supervisor_chat_deep_link form-encodes a caller-chosen id.
    expect(parseDecisionLink("/?panel=chat&thread=thr+a%2Fb", ORIGIN)).toEqual({ sessionRef: null, panel: "chat", threadId: "thr a/b" });
    for (const bad of [
      "/?panel=chat",
      "/?panel=chat&thread=",
      "/?panel=chat&session=mac%3As1",
      "/?panel=chat&thread=%20thr-1",
      "/?panel=chat&thread=thr%0A1",
      "/?panel=chat&thread=thr%E2%80%AE1",
      "https://evil.example/?panel=chat&thread=thr-123",
      "//evil.example/?panel=chat&thread=thr-123",
    ]) {
      expect(parseDecisionLink(bad, ORIGIN), bad).toBeNull();
    }
  });

  it("strips the thread only from a chat link", () => {
    expect(withoutDecisionParams("?panel=chat&thread=thr-123&keep=1")).toBe("?keep=1");
    expect(withoutDecisionParams("?panel=decision&session=mac%3As1&thread=keep")).toBe("?thread=keep");
  });

  it("opens the thread a cold start was launched on from the tapped URL and strips the link", () => {
    window.history.replaceState(null, "", `${CHAT}&keep=1`);
    installWorker();
    const onLink = vi.fn();
    const { result } = renderHook(() => useDecisionDeepLink(onLink));
    const focus = { sessionRef: null, seq: 1, panel: "chat", threadId: "thr-123" };
    expect(result.current.focus).toEqual(focus);
    expect(onLink).toHaveBeenCalledTimes(1);
    expect(onLink).toHaveBeenCalledWith(focus);
    expect(window.location.search).toBe("?keep=1");
  });

  it("opens the thread a cold-launch tap queued for the page before it listened", () => {
    host[NATIVE_PENDING_OPEN_URLS_KEY] = [CHAT];
    const { result } = renderHook(() => useDecisionDeepLink());
    expect(result.current.focus).toEqual({ sessionRef: null, seq: 1, panel: "chat", threadId: "thr-123" });
    expect(host[NATIVE_PENDING_OPEN_URLS_KEY]).toEqual([]);
  });

  it("opens the thread the native shell kept for a cold launch (take_pending_notification_url)", async () => {
    host.__TAURI_INTERNALS__ = {};
    tauriCore.invoke.mockResolvedValueOnce(CHAT);
    let linked: (focus: unknown) => void = () => {};
    const followed = new Promise((resolve) => {
      linked = resolve;
    });
    const { result } = renderHook(() => useDecisionDeepLink((focus) => linked(focus)));
    let timer: ReturnType<typeof setTimeout> | undefined;
    const focus = await act(() =>
      Promise.race([
        followed,
        new Promise((_, reject) => {
          timer = setTimeout(() => reject(new Error("no link followed")), 5_000);
        }),
      ]),
    );
    clearTimeout(timer);
    expect(tauriCore.invoke).toHaveBeenCalledWith("take_pending_notification_url");
    expect(focus).toEqual({ sessionRef: null, seq: 1, panel: "chat", threadId: "thr-123" });
    expect(result.current.focus).toEqual(focus);
  });

  it("follows a warm tap from the native shell and the service worker through the one listener", () => {
    const added = vi.spyOn(window, "addEventListener");
    const worker = installWorker();
    const onLink = vi.fn();
    const { result } = renderHook(() => useDecisionDeepLink(onLink));
    expect(added.mock.calls.filter(([type]) => type === NATIVE_OPEN_URL_EVENT)).toHaveLength(1);

    act(() => {
      window.dispatchEvent(new CustomEvent(NATIVE_OPEN_URL_EVENT, { detail: { url: CHAT } }));
    });
    expect(result.current.focus).toEqual({ sessionRef: null, seq: 1, panel: "chat", threadId: "thr-123" });
    worker.post({ type: "ferryx:open-url", url: "/?panel=chat&thread=thr-456" });
    expect(result.current.focus).toEqual({ sessionRef: null, seq: 2, panel: "chat", threadId: "thr-456" });
    expect(onLink).toHaveBeenCalledTimes(2);
  });

  it("is never spent by the decision panel, which names no card for it", () => {
    const acknowledge = vi.fn();
    const focus = { sessionRef: null, seq: 3, panel: "chat" as const, threadId: "thr-123" };
    const wrapper = ({ children }: { children: ReactNode }) =>
      createElement(DecisionFocusContext.Provider, { value: { focus, acknowledge } }, children);
    const { result } = renderHook(() => useFocusedDecision(["mac:s1"]), { wrapper });
    expect(result.current).toBeNull();
    expect(acknowledge).not.toHaveBeenCalled();
  });

  it("keeps a chat link on an in-app alert chip", () => {
    expect(parseForegroundAlert({ type: FOREGROUND_ALERT_MESSAGE, title: "Supervisor replied", body: "b", state: "finished", url: CHAT })?.url).toBe(CHAT);
  });
});
