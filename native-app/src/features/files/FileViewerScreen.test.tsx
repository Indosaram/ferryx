import { act, fireEvent, render, screen, waitFor } from "@testing-library/react-native";
import { BackHandler } from "react-native";

import { App, fakeHost, goTo, MAC, pressHeader } from "../testing/fakes";
import { webViews } from "../testing/webview";

const mockCopied = jest.fn(async (_text: string) => true);
jest.mock("expo-clipboard", () => ({ setStringAsync: (text: string) => mockCopied(text), setImageAsync: async () => undefined }));

const READ = "POST /api/v1/workspace/worktree-file-read";
const files: Record<string, string> = { "docs/a.md": "# A", "docs/b.md": "# B", "docs/page.html": "<p>hi</p>", "empty.txt": "" };

async function open(path: string, routes: Parameters<typeof fakeHost>[0] = {}) {
  webViews.length = 0;
  const host = fakeHost({
    [READ]: ({ body }) => {
      const wanted = (body as { path: string }).path;
      const text = files[wanted];
      return text === undefined ? { status: 404, json: { error: { code: "FILE_NOT_FOUND", message: "x" } } } : { json: { relPath: wanted, text, eof: true } };
    },
    ...routes,
  });
  await render(<App live={host.connection} screen="FileViewer" params={{ computer: MAC, place: { sessionId: "s1" }, path }} />);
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
