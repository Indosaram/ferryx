import { render } from "@testing-library/react-native";
import { Platform } from "react-native";

import { webViews } from "../testing/webview";
import { StrangerPage } from "./StrangerPage";

// On Android the private mode of a web view empties the cookies of the whole app.
test.each([
  ["ios", true],
  ["android", false],
] as const)("a foreign page on %s leaves the sign-ins of a dev preview alone", async (os, incognito) => {
  jest.replaceProperty(Platform, "OS", os);
  webViews.length = 0;
  await render(<StrangerPage html="<p>hi</p>" />);
  expect(webViews[0]!.props.incognito).toBe(incognito);
  expect(webViews[0]!.props.sharedCookiesEnabled).toBe(false);
  jest.restoreAllMocks();
});
