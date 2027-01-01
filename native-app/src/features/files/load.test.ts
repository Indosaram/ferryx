import { fakeHost } from "../testing/fakes";
import { INLINE_BYTES, loadFile, requestFor } from "./load";
import type { MediaCore } from "./media";

const READ = "POST /api/v1/workspace/worktree-file-read";
const OPEN = "POST /api/v1/workspace/worktree-file-stream-open";
const ROUTE = { machineId: "m", sessionId: "s", enrollmentEpoch: "1", pinnedMachineAttachPublicKey: "k", relayOrigin: "https://relay.test", directWsUrl: undefined };

const text = (relPath: string, body: string, more: object = {}) => ({ json: { relPath, text: body, eof: true, ...more } });
const stream = (size: number, relPath = "clips/demo.mp4") => ({ json: { streamToken: "tok_1234567890abcdef", relPath, kind: "video", mediaType: "video/mp4", size, version: "v1" } });

function setUp(routes: Parameters<typeof fakeHost>[0], startMediaStream: MediaCore["startMediaStream"] = async () => ({ streamId: "1", url: "http://127.0.0.1:4100/secret/media" })) {
  const host = fakeHost(routes);
  const core = { startMediaStream: jest.fn(startMediaStream), stopMediaStream: jest.fn(async () => undefined) };
  const load = (path: string, line?: number, signal = new AbortController().signal) =>
    loadFile({ send: host.send, proxyRoute: async () => ROUTE, core: () => core }, { ...requestFor({ sessionId: "s1" }, path), path }, { signal, line, onProgress() {} });
  return { host, core, load };
}

test.each([
  ["notes.md", "markdown"],
  ["page.html", "html"],
  ["table.csv", "csv"],
  ["work.ipynb", "notebook"],
  ["main.rs", "text"],
])("%s opens as %s", async (path, kind) => {
  const { load, host } = setUp({ [READ]: () => text(path, "content") });
  expect(await load(path)).toMatchObject({ kind: "opened", file: { path, document: { kind, text: "content" } } });
  expect(host.asked[0]?.body).toMatchObject({ sessionId: "s1", path });
});

test("a link to a line opens the source of a document that is otherwise drawn", async () => {
  const { load, host } = setUp({ [READ]: () => text("notes.md", "# a", { line: 7 }) });
  expect(await load("notes.md", 7)).toMatchObject({ kind: "opened", file: { line: 7, document: { kind: "text", line: 7 } } });
  expect(host.asked[0]?.body).toMatchObject({ line: 7 });
});

test("an empty file says so", async () => {
  const { load } = setUp({ [READ]: () => text("a.txt", "") });
  expect(await load("a.txt")).toMatchObject({ kind: "empty" });
});

test("a video plays from the loopback proxy, whatever its size", async () => {
  const { load, core, host } = setUp({ [OPEN]: () => stream(200 * 1024 * 1024) });
  const outcome = await load("clips/demo.mp4");
  expect(outcome).toMatchObject({ kind: "opened", file: { origin: "http://127.0.0.1:4100/", document: { kind: "video", source: { url: "http://127.0.0.1:4100/secret/media" } } } });
  expect(core.startMediaStream).toHaveBeenCalledWith(ROUTE, "tok_1234567890abcdef", expect.anything());
  // The phone itself reads none of it.
  expect(host.of("/api/v1/workspace/worktree-file-stream/")).toEqual([]);
  if (outcome.kind === "opened") await outcome.file.close();
  expect(core.stopMediaStream).toHaveBeenCalledTimes(1);
});

test("closing a film ends its stream in the proxy", async () => {
  const { load, core } = setUp({ [OPEN]: () => stream(4) });
  const outcome = await load("clips/demo.mp4");
  if (outcome.kind !== "opened") throw new Error(outcome.kind);
  await outcome.file.close();
  expect(core.stopMediaStream.mock.calls).toEqual([["1"]]);
});

test("without a proxy a large video is offered as a download instead of being read", async () => {
  const noProxy = async () => Promise.reject(new Error("no port"));
  const { load, host } = setUp({ [OPEN]: () => stream(INLINE_BYTES + 1) }, noProxy);
  expect(await load("clips/demo.mp4")).toMatchObject({ kind: "large", stream: { size: INLINE_BYTES + 1 } });
  expect(host.of("/api/v1/workspace/worktree-file-stream/")).toEqual([]);
});

test("without a proxy a small video is read whole, and its stream is closed on the computer", async () => {
  const bytes = new Uint8Array([1, 2, 3, 4]);
  const path = "/api/v1/workspace/worktree-file-stream/tok_1234567890abcdef";
  const { load, host } = setUp({ [OPEN]: () => stream(4), [`GET ${path}`]: () => ({ status: 206, bytes }), [`DELETE ${path}`]: () => ({ status: 204 }) }, async () => Promise.reject(new Error("no port")));
  expect(await load("clips/demo.mp4")).toMatchObject({ kind: "opened", file: { origin: null, document: { source: { base64: "AQIDBA==", mediaType: "video/mp4" } } } });
  expect(host.of(path).map(({ method }) => method)).toEqual(["GET", "DELETE"]);
});

test("a computer without streams sends the file the older way", async () => {
  const { load } = setUp({ [READ]: () => ({ json: { relPath: "a.png", text: "", kind: "image", mediaType: "image/png", size: 3, dataBase64: "AQID", offset: 0, eof: true } }) });
  expect(await load("a.png")).toMatchObject({ kind: "opened", file: { document: { kind: "image", source: { base64: "AQID", mediaType: "image/png" } } } });
});

test("a refusal names its reason, and no answer can be tried again", async () => {
  const refused = setUp({ [READ]: () => ({ status: 403, json: { error: { code: "FILE_OUTSIDE_WORKTREE", message: "x" } } }) });
  expect(await refused.load("../a")).toMatchObject({ kind: "failed", failure: { retryable: false, detail: "FILE_OUTSIDE_WORKTREE, HTTP 403" } });
  const silent = setUp({ [READ]: () => Promise.reject(new Error("tunnel closed")) });
  expect(await silent.load("a.txt")).toMatchObject({ kind: "failed", failure: { retryable: true, detail: "tunnel closed" } });
});

test("leaving while the proxy starts ends the proxy and the stream", async () => {
  const leave = new AbortController();
  const path = "/api/v1/workspace/worktree-file-stream/tok_1234567890abcdef";
  const { load, core, host } = setUp({ [OPEN]: () => stream(4), [`DELETE ${path}`]: () => ({ status: 204 }) }, async () => {
    leave.abort();
    return { streamId: "1", url: "http://127.0.0.1:4100/secret/media" };
  });
  await expect(load("clips/demo.mp4", undefined, leave.signal)).rejects.toThrow();
  expect(core.stopMediaStream).toHaveBeenCalledWith("1");
  expect(host.of(path).some(({ method }) => method === "DELETE")).toBe(true);
});
