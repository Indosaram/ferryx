import type { PageEvent } from "./protocol";
import { answerPage, type EventPorts } from "./useViewerEvents";

type AssetEvent = Extract<PageEvent, { on: "asset" }>;

test("an aborted asset read does not send a stale answer to the page", async () => {
  const abort = new AbortController();
  const run = jest.fn();
  let failRead!: (error: Error) => void;
  const ports: EventPorts = {
    path: "docs/a.md",
    run,
    readAsset: () => new Promise((_, reject) => {
      failRead = reject;
    }),
    signal: () => abort.signal,
    openFile: jest.fn(),
    notify: jest.fn(),
    fail: jest.fn(),
  };
  const event: AssetEvent = { on: "asset", id: "1" as unknown as AssetEvent["id"], chain: ["img.png"] };
  const pending = answerPage(ports, event);
  abort.abort();
  failRead(new Error("aborted"));
  await pending;
  expect(run).not.toHaveBeenCalled();
});
