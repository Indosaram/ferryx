import { renderHook, waitFor } from "@testing-library/react-native";

import type { Computer } from "../preview/computer";
import { fakeHost, MAC } from "../testing/fakes";
import { useBrowserTabs } from "./useBrowserTabs";

test.each([
  ["a tab is open", [{ browserId: "tab-1" }], [], true],
  ["the computer can open tabs for the phone", [], ["browserHeadlessV1"], true],
  ["neither", [], [], false],
])("the browser is offered when %s", async (_when, tabs, capabilities, offered) => {
  const host = fakeHost({ "GET /api/v1/browser/sessions": () => ({ json: tabs }), "GET /api/v1/capabilities": () => ({ json: { capabilities } }) });
  const computer = { target: MAC, link: null, live: host.connection, send: host.send } as unknown as Computer;
  const { result } = await renderHook(() => useBrowserTabs(computer));
  await waitFor(() => expect(result.current.tabs).toEqual(tabs));
  expect(result.current.offered).toBe(offered);
});
