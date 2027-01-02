import { act, fireEvent, render, screen, waitFor } from "@testing-library/react-native";
import { BackHandler, Linking } from "react-native";

import { App, fakeHost, goTo, MAC, pressHeader } from "../testing/fakes";
import { webViews } from "../testing/webview";

const mockPicture = jest.fn(async (_base64: string) => undefined);
const mockCopied = jest.fn(async (_text: string) => true);
jest.mock("expo-clipboard", () => ({ setStringAsync: (text: string) => mockCopied(text), setImageAsync: (base64: string) => mockPicture(base64) }));

const READ = "POST /api/v1/workspace/worktree-file-read";
const files: Record<string, string> = { "docs/a.md": "# A", "docs/b.md": "# B", "docs/page.html": "<p>hi</p>", "empty.txt": "" };

async function open(path: string, routes: Parameters<typeof fakeHost>[0] = {}, line?: number) {
  webViews.length = 0;
  const host = fakeHost({
    [READ]: ({ body }) => {
      const wanted = (body as { path: string }).path;
      const text = files[wanted];
      return text === undefined ? { status: 404, json: { error: { code: "FILE_NOT_FOUND", message: "x" } } } : { json: { relPath: wanted, text, eof: true } };
    },
    ...routes,
  });
  await render(<App live={host.connection} screen="FileViewer" params={{ computer: MAC, place: { sessionId: "s1" }, path, line }} />);
  return host;
}
const page = () => webViews.find(({ props }) => props.testID === "viewer-page")!;
const say = (event: object) => act(async () => page().props.onMessage!({ nativeEvent: { data: JSON.stringify(event) } } as never));
const asked = () => page().scripts.join("\n");

test("a document opens with its path, and its links open files beside it", async () => {
  const host = await open("docs/a.md");
  expect(await screen.findByTestId("viewer-page")).toBeOnTheScreen();
  expect(screen.getByTestId("file-path")).toHaveTextContent("docs/a.md");
  await say({ on: "link", href: "b.md" });
  expect(goTo.getCurrentRoute()).toMatchObject({ name: "FileViewer", params: { path: "docs/b.md", place: { sessionId: "s1" } } });
  await waitFor(() => expect(host.of("/api/v1/workspace/worktree-file-read")).toHaveLength(2));
});

test("find steps through the matches and counts them", async () => {
  await open("docs/a.md");
  await screen.findByTestId("viewer-page");
  await say({ on: "ready" });
  await pressHeader("Find in file");
  await fireEvent.changeText(screen.getByTestId("find-input"), "A");
  expect(asked()).toContain('"do":"find"');
  await say({ on: "found", query: "A", count: 3, index: 1, more: false });
  expect(await screen.findByTestId("find-count")).toHaveTextContent("1 of 3");
});

test("back closes a picture that is shown alone before it closes the viewer", async () => {
  let back: (() => boolean | null | undefined) | undefined;
  jest.spyOn(BackHandler, "addEventListener").mockImplementation((_name, handler) => {
    back = () => handler({ type: "hardwareBackPress" } as Parameters<typeof handler>[0]);
    return { remove: () => void (back = undefined) };
  });
  await open("docs/a.md");
  await screen.findByTestId("viewer-page");
  await say({ on: "ready" });
  await say({ on: "overlay", open: true });
  expect(back?.()).toBe(true);
  expect(asked()).toContain('"do":"closeOverlay"');
});

test("copied code is put on the clipboard and said", async () => {
  await open("docs/a.md");
  await screen.findByTestId("viewer-page");
  await say({ on: "copy", text: "let a = 1;", what: "code" });
  expect(mockCopied).toHaveBeenCalledWith("let a = 1;");
  expect(await screen.findByTestId("notice")).toBeOnTheScreen();
});

test("a web page runs in a view of its own, without a way to the app", async () => {
  await open("docs/page.html");
  await screen.findByTestId("viewer-page");
  await say({ on: "ready" });
  await say({ on: "html", html: "<p>hi</p>", skipped: [] });
  expect(screen.getByTestId("sandboxed")).toBeOnTheScreen();
  const stranger = webViews.find(({ props }) => props.testID === "stranger-page")!;
  expect(stranger.props.onMessage).toBeUndefined();
  expect(stranger.props.injectedJavaScript).toBeUndefined();
});

test("a missing file says so and cannot be tried again; an empty one is no error", async () => {
  await open("gone.txt");
  expect(await screen.findByTestId("file-error")).toBeOnTheScreen();
  expect(screen.queryByText("Try again")).toBeNull();
  await fireEvent.press(screen.getByTestId("error-details"));
  expect(screen.getByTestId("error-detail")).toHaveTextContent("FILE_NOT_FOUND, HTTP 404");
});

test("an empty file is no error", async () => {
  await open("empty.txt");
  await waitFor(() => expect(screen.queryByTestId("file-error")).toBeNull());
  expect(await screen.findByText("This file is empty.")).toBeOnTheScreen();
});

test("the path and the text of a file are copied from the menu", async () => {
  await open("docs/a.md");
  await screen.findByTestId("viewer-page");
  await pressHeader("Copy path");
  expect(mockCopied).toHaveBeenLastCalledWith("docs/a.md");
  await pressHeader("Copy contents");
  expect(mockCopied).toHaveBeenLastCalledWith("# A");
});

test("a web page shows its source, which wraps on request, and goes back to the page", async () => {
  await open("docs/page.html");
  await pressHeader("View source");
  await say({ on: "ready" });
  await pressHeader("Wrap lines");
  expect(asked()).toContain('"do":"wrap","on":true');
  await pressHeader("View rendered");
  await expect(pressHeader("Wrap lines")).rejects.toThrow("no");
});

test("reload reads the file again", async () => {
  const host = await open("docs/a.md");
  await screen.findByTestId("viewer-page");
  await pressHeader("Reload");
  await waitFor(() => expect(host.of("/api/v1/workspace/worktree-file-read")).toHaveLength(2));
});

test("a link to a line names the line beside the path", async () => {
  await open("docs/a.md", {}, 7);
  await screen.findByTestId("viewer-page");
  expect(screen.getByTestId("file-path")).toHaveTextContent(/docs\/a\.md.*7/);
});

test("a failure that may pass can be tried again", async () => {
  let answers = 0;
  await open("docs/a.md", { [READ]: () => ((answers += 1) === 1 ? { status: 503, json: { error: { code: "MACHINE_OFFLINE", message: "x" } } } : { json: { relPath: "docs/a.md", text: "# A", eof: true } }) });
  await fireEvent.press(await screen.findByText("Try again"));
  expect(await screen.findByTestId("viewer-page")).toBeOnTheScreen();
  expect(answers).toBe(2);
});

test("the details of a failure open and close", async () => {
  await open("docs/missing.md");
  await fireEvent.press(await screen.findByTestId("error-details"));
  expect(screen.getByTestId("error-detail")).toHaveTextContent("FILE_NOT_FOUND, HTTP 404");
  await fireEvent.press(screen.getByTestId("error-details"));
  expect(screen.queryByTestId("error-detail")).toBeNull();
});

test("the source of a web page is copied from the menu", async () => {
  await open("docs/page.html");
  await screen.findByTestId("viewer-page");
  await pressHeader("Copy contents");
  expect(mockCopied).toHaveBeenLastCalledWith("<p>hi</p>");
});

test("a copied row is put on the clipboard and said", async () => {
  await open("docs/a.md");
  await screen.findByTestId("viewer-page");
  await say({ on: "copy", what: "row", text: "1\t2" });
  expect(mockCopied).toHaveBeenLastCalledWith("1\t2");
  expect(await screen.findByText("Row copied")).toBeOnTheScreen();
});

test("a frame of a video is put on the clipboard as a picture and said", async () => {
  await open("docs/a.md");
  await screen.findByTestId("viewer-page");
  await say({ on: "picture", what: "frame", base64: "AQID" });
  expect(mockPicture).toHaveBeenLastCalledWith("AQID");
  expect(await screen.findByText("Frame copied")).toBeOnTheScreen();
});

describe("links that leave the viewer", () => {
  const openUrl = jest.spyOn(Linking, "openURL");
  beforeEach(() => openUrl.mockReset().mockResolvedValue(undefined));

  test("a web address opens outside the app", async () => {
    await open("docs/a.md");
    await screen.findByTestId("viewer-page");
    await say({ on: "link", href: "https://example.com/a" });
    expect(openUrl).toHaveBeenCalledWith("https://example.com/a");
    expect(goTo.getCurrentRoute()).toMatchObject({ params: { path: "docs/a.md" } });
  });

  test("an address of the phone itself is refused and explained", async () => {
    await open("docs/a.md");
    await screen.findByTestId("viewer-page");
    await say({ on: "link", href: "http://127.0.0.1:4100/secret" });
    expect(openUrl).not.toHaveBeenCalled();
    expect(await screen.findByTestId("notice")).toBeOnTheScreen();
  });

  test.each(["http://localhost.:8080/secret", "https://www.google.com/search?q=http://%5B::ffff:127.0.0.1%5D:8080/secret"])(
    "trailing-dot localhost and IPv4-mapped IPv6 loopback links are refused: %s",
    async (href) => {
      await open("docs/a.md");
      await screen.findByTestId("viewer-page");
      await say({ on: "link", href });
      expect(openUrl).not.toHaveBeenCalled();
      expect(await screen.findByTestId("notice")).toBeOnTheScreen();
    },
  );
});

describe("a film without the proxy", () => {
  const STREAM = "/api/v1/workspace/worktree-file-stream/tok_1234567890abcdef";
  const routes = (bytes: () => Promise<Uint8Array>) => ({
    "POST /api/v1/workspace/worktree-file-stream-open": () => ({ json: { streamToken: "tok_1234567890abcdef", relPath: "a.mp4", kind: "video", mediaType: "video/mp4", size: 4, version: "v1" } }),
    [`GET ${STREAM}`]: async () => ({ status: 206, bytes: await bytes() }),
    [`DELETE ${STREAM}`]: () => ({ status: 204 }),
  });

  test("how much of it has arrived is shown until it opens", async () => {
    let arrive!: (bytes: Uint8Array) => void;
    const bytes = [Promise.resolve(new Uint8Array([1])), new Promise<Uint8Array>((resolve) => (arrive = resolve))];
    await open("a.mp4", routes(() => bytes.shift()!));
    expect(await screen.findByTestId("file-progress")).toHaveTextContent(/25/);
    await act(async () => arrive(new Uint8Array([2, 3, 4])));
    expect(await screen.findByTestId("viewer-page")).toBeOnTheScreen();
  });

  test("reload opens the film anew", async () => {
    const host = await open("a.mp4", routes(async () => new Uint8Array([1, 2, 3, 4])));
    await screen.findByTestId("viewer-page");
    await pressHeader("Reload");
    await waitFor(() => expect(host.of("/api/v1/workspace/worktree-file-stream-open")).toHaveLength(2));
  });
});
