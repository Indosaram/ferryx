import { expect, it } from "vitest";

import { parseDecisionLink } from "./decisionDeepLink";

const origin = "https://ferryx.example";

it("opens a pane reply's session and message, and an old link's thread", () => {
  expect(parseDecisionLink("/?panel=chat&session=default&message=r1", origin)).toMatchObject({ panel: "chat", threadId: "pane:default/r1" });
  expect(parseDecisionLink("/?panel=chat&thread=thr-1", origin)).toMatchObject({ panel: "chat", threadId: "thr-1" });
});
