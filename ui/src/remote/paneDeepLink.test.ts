import { act, cleanup, renderHook } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";

import { NATIVE_OPEN_URL_EVENT, parseDecisionLink, useDecisionDeepLink } from "./decisionDeepLink";

const origin = "https://ferryx.example";
const LINK = "/?panel=chat&session=default&message=r1";

afterEach(() => {
  cleanup();
  window.history.replaceState(null, "", "/");
});

it("opens a pane reply's session and message, and an old link's thread", () => {
  expect(parseDecisionLink(LINK, origin)).toMatchObject({ panel: "chat", threadId: "pane:default/r1" });
  expect(parseDecisionLink("/?panel=chat&thread=thr-1", origin)).toMatchObject({ panel: "chat", threadId: "thr-1" });
});

it("opens the chat a push cold-launched the page on, and strips the link", () => {
  window.history.replaceState(null, "", LINK);
  const opened = vi.fn();
  renderHook(() => useDecisionDeepLink(opened));
  expect(opened).toHaveBeenCalledWith(expect.objectContaining({ threadId: "pane:default/r1" }));
  expect(window.location.search).toBe("");
});

it("opens the chat the native shell tells a warm window about", () => {
  const opened = vi.fn();
  renderHook(() => useDecisionDeepLink(opened));
  act(() => {
    window.dispatchEvent(new CustomEvent(NATIVE_OPEN_URL_EVENT, { detail: { url: LINK } }));
  });
  expect(opened).toHaveBeenCalledWith(expect.objectContaining({ threadId: "pane:default/r1" }));
});
