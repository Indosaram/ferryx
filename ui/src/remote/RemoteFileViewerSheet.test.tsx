import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { useState } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { OVERLAY_HISTORY_KEY } from "./home/usePhoneNavigation";
import {
  FILE_READ_ERROR_COPY,
  RemoteFileViewerSheet,
  type FileReadResponse,
  type FileReadSend,
  type FileViewerTarget,
} from "./RemoteFileViewerSheet";

const SESSION = "sess-main";
const SIXTY_LINES = Array.from({ length: 60 }, (_, index) => `const line${index + 1} = ${index + 1};`).join("\n") + "\n";

function ok(body: Record<string, unknown>): FileReadResponse {
  return { status: 200, body: JSON.stringify({ truncated: false, ...body }) };
}

function refusal(status: number, code: string): FileReadResponse {
  return { status, body: JSON.stringify({ error: { code, message: code, retryable: false } }) };
}

/** Owns the target the way RemoteApp does: closing clears it. */
function Harness({ initial, send, edgeSwipe = false }: { initial: FileViewerTarget | null; send: FileReadSend; edgeSwipe?: boolean }) {
  const [target, setTarget] = useState<FileViewerTarget | null>(initial);
  return (
    <>
      <span data-testid="harness-open">{target ? "open" : "closed"}</span>
      <RemoteFileViewerSheet target={target} send={send} onClose={() => setTarget(null)} edgeSwipe={edgeSwipe} />
    </>
  );
}

function pointer(type: string, clientX: number) {
  const event = new PointerEvent(type, { bubbles: true, cancelable: true, clientX, clientY: 200, button: 0 });
  Object.defineProperty(event, "pointerId", { value: 1 });
  Object.defineProperty(event, "pointerType", { value: "mouse" });
  return event;
}

beforeEach(() => {
  window.history.replaceState(null, "");
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("RemoteFileViewerSheet", () => {
  it("reads the linked file under the chat's session and marks and scrolls to the linked line", async () => {
    const scrolled: Element[] = [];
    vi.spyOn(Element.prototype, "scrollIntoView").mockImplementation(function (this: Element) {
      scrolled.push(this);
    });
    const send = vi.fn<FileReadSend>(async () => ok({ relPath: "src/app.ts", text: SIXTY_LINES, language: "ts", line: 42 }));
    render(<Harness initial={{ sessionId: SESSION, path: "/home/me/wt/src/app.ts", line: 42 }} send={send} />);

    const current = await screen.findByTestId("file-viewer-current-line");
    expect(JSON.parse(send.mock.calls[0]![0])).toEqual({ sessionId: SESSION, path: "/home/me/wt/src/app.ts", includeBinary: true, line: 42 });
    expect(current).toHaveAttribute("data-line", "42");
    expect(current).toHaveAttribute("aria-current", "location");
    expect(current).toHaveTextContent("const line42 = 42;");
    expect(scrolled).toEqual([current]);
    // A trailing line break ends line 60; it does not render a 61st row.
    expect(document.querySelectorAll("[data-line]")).toHaveLength(60);
    // The header names the worktree-relative path the computer answered, never the host path.
    expect(screen.getByTestId("file-viewer-path")).toHaveTextContent("src/app.ts:42");
    expect(screen.getByTestId("file-viewer-path")).not.toHaveTextContent("/home/me");
    expect(screen.getByRole("dialog", { name: "File viewer" })).toHaveTextContent("app.ts");
    await waitFor(() => expect(screen.getByTestId("file-viewer-code")).toHaveAttribute("data-highlighted", "true"));
    expect(screen.getByTestId("file-viewer-current-line")).toHaveAttribute("data-line", "42");
  });

  it("marks no line when the link names none", async () => {
    const send = vi.fn<FileReadSend>(async () => ok({ relPath: "README", text: "hello\n", language: null, line: null }));
    render(<Harness initial={{ sessionId: SESSION, path: "README" }} send={send} />);
    expect(await screen.findByText("hello")).toBeInTheDocument();
    expect(JSON.parse(send.mock.calls[0]![0])).toEqual({ sessionId: SESSION, path: "README", includeBinary: true });
    expect(screen.queryByTestId("file-viewer-current-line")).toBeNull();
    expect(screen.getByTestId("file-viewer-code")).toHaveAttribute("data-highlighted", "false");
  });

  it.each([
    [403, "FILE_OUTSIDE_WORKTREE"],
    [404, "FILE_NOT_FOUND"],
    [415, "FILE_BINARY"],
    [413, "FILE_TOO_LARGE"],
    [400, "UNSUPPORTED_REMOTE_FILE"],
    [404, "SESSION_NOT_FOUND"],
    [404, "WORKTREE_NOT_FOUND"],
    [403, "PERMISSION_DENIED"],
    [400, "INVALID_REQUEST"],
  ])("shows the %i %s refusal as its own copy and no file", async (status, code) => {
    const send = vi.fn<FileReadSend>(async () => refusal(status, code));
    render(<Harness initial={{ sessionId: SESSION, path: "../../etc/passwd", line: 3 }} send={send} />);
    const alert = await screen.findByTestId("file-viewer-error");
    expect(alert).toHaveAttribute("data-code", code);
    expect(alert).toHaveTextContent(FILE_READ_ERROR_COPY[code]!);
    expect(screen.queryByTestId("file-viewer-code")).toBeNull();
  });

  it("says the computer is unreachable when there is no link to it", async () => {
    render(<Harness initial={{ sessionId: SESSION, path: "a.ts" }} send={async () => null} />);
    expect(await screen.findByTestId("file-viewer-error")).toHaveTextContent("Couldn't reach that computer");
  });

  it("falls back to the shared copy for a code the viewer does not name", async () => {
    render(<Harness initial={{ sessionId: SESSION, path: "a.ts" }} send={async () => refusal(504, "TIMEOUT")} />);
    expect(await screen.findByTestId("file-viewer-error")).toHaveTextContent("Couldn't open the file. Your computer took too long to answer.");
  });

  it("copies the worktree-relative path", async () => {
    const writeText = vi.fn(async () => {});
    vi.stubGlobal("navigator", { ...navigator, clipboard: { writeText } });
    const send = vi.fn<FileReadSend>(async () => ok({ relPath: "src/app.ts", text: "x\n", language: "ts", line: 1 }));
    render(<Harness initial={{ sessionId: SESSION, path: "/home/me/wt/src/app.ts", line: 1 }} send={send} />);
    await screen.findByTestId("file-viewer-current-line");
    await act(async () => {
      fireEvent.click(screen.getByTestId("file-viewer-copy-path"));
    });
    expect(writeText).toHaveBeenCalledWith("src/app.ts");
    expect(screen.getByTestId("file-viewer-copy-path")).toHaveAccessibleName("Path copied");
  });

  it("owns one history entry, so the platform back closes the sheet and not the page", async () => {
    const send = vi.fn<FileReadSend>(async () => ok({ relPath: "a.ts", text: "a\n", language: "ts", line: null }));
    render(<Harness initial={{ sessionId: SESSION, path: "a.ts" }} send={send} />);
    await screen.findByText("a");
    expect((window.history.state as Record<string, unknown>)[OVERLAY_HISTORY_KEY]).toBeTruthy();

    // What Android back or a browser back delivers: the entry under the sheet's own.
    act(() => {
      window.dispatchEvent(new PopStateEvent("popstate", { state: null }));
    });
    expect(screen.getByTestId("harness-open")).toHaveTextContent("closed");
  });

  it("pops its history entry when closed from its own button", async () => {
    const back = vi.spyOn(window.history, "back").mockImplementation(() => {});
    const send = vi.fn<FileReadSend>(async () => ok({ relPath: "a.ts", text: "a\n", language: "ts", line: null }));
    render(<Harness initial={{ sessionId: SESSION, path: "a.ts" }} send={send} />);
    await screen.findByText("a");
    // The entry is popped a microtask after the sheet unmounts, so a sheet that replaces it can
    // take the entry over instead; act() flushes that microtask.
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Close file" }));
    });
    expect(screen.getByTestId("harness-open")).toHaveTextContent("closed");
    expect(back).toHaveBeenCalledTimes(1);
  });

  it("closes on a left-edge swipe inside the sheet where the app owns that edge", async () => {
    const send = vi.fn<FileReadSend>(async () => ok({ relPath: "a.ts", text: "a\n", language: "ts", line: null }));
    render(<Harness initial={{ sessionId: SESSION, path: "a.ts" }} send={send} edgeSwipe />);
    const line = await screen.findByText("a");
    // The gesture is installed by an effect; let React finish the commit before swiping.
    await act(async () => {});
    act(() => {
      line.dispatchEvent(pointer("pointerdown", 10));
      for (let x = 30; x <= 150; x += 20) line.dispatchEvent(pointer("pointermove", x));
      line.dispatchEvent(pointer("pointerup", 150));
    });
    expect(screen.getByTestId("harness-open")).toHaveTextContent("closed");
  });

  it("leaves the left edge to the browser where it owns the back swipe", async () => {
    const send = vi.fn<FileReadSend>(async () => ok({ relPath: "a.ts", text: "a\n", language: "ts", line: null }));
    render(<Harness initial={{ sessionId: SESSION, path: "a.ts" }} send={send} />);
    const line = await screen.findByText("a");
    // The gesture is installed by an effect; let React finish the commit before swiping.
    await act(async () => {});
    act(() => {
      line.dispatchEvent(pointer("pointerdown", 10));
      for (let x = 30; x <= 150; x += 20) line.dispatchEvent(pointer("pointermove", x));
      line.dispatchEvent(pointer("pointerup", 150));
    });
    expect(screen.getByTestId("harness-open")).toHaveTextContent("open");
  });

  it("drops a late answer for a file that was closed", async () => {
    let answer: (response: FileReadResponse) => void = () => {};
    const send = vi.fn<FileReadSend>(() => new Promise((resolve) => { answer = resolve; }));
    render(<Harness initial={{ sessionId: SESSION, path: "a.ts" }} send={send} />);
    expect(screen.getByRole("status")).toHaveTextContent("Opening file");
    fireEvent.click(screen.getByRole("button", { name: "Close file" }));
    await act(async () => {
      answer(ok({ relPath: "a.ts", text: "late\n", language: "ts", line: null }));
    });
    expect(screen.queryByText("late")).toBeNull();
  });

  it("aborts an in-flight read when closed and passes the target machineId", async () => {
    let capturedSignal: AbortSignal | undefined;
    let capturedMachineId: string | null | undefined;
    const send = vi.fn<FileReadSend>((_body, options) => {
      capturedSignal = options?.signal;
      capturedMachineId = options?.machineId;
      return new Promise(() => {});
    });
    render(<Harness initial={{ sessionId: SESSION, path: "slow.ts", machineId: "mach-42" }} send={send} />);
    expect(capturedMachineId).toBe("mach-42");
    expect(capturedSignal?.aborted).toBe(false);
    fireEvent.click(screen.getByRole("button", { name: "Close file" }));
    expect(capturedSignal?.aborted).toBe(true);
  });

  it("supports worktreeId targets and drops overflow line numbers before sending", async () => {
    const send = vi.fn<FileReadSend>(async () => ok({ relPath: "README.md", text: "hi\n", language: "md", line: null }));
    render(<Harness initial={{ worktreeId: "ws1/feat", path: "README.md", line: 99_999_999_999 }} send={send} />);
    expect(await screen.findByText("hi")).toBeInTheDocument();
    expect(JSON.parse(send.mock.calls[0]![0])).toEqual({ worktreeId: "ws1/feat", path: "README.md", includeBinary: true });
  });

  it("never flashes a previous file when switched directly to a new target", async () => {
    let resolveSecond: (response: FileReadResponse) => void = () => {};
    const send = vi.fn<FileReadSend>()
      .mockResolvedValueOnce(ok({ relPath: "first.ts", text: "FIRST_BODY\n", language: "ts", line: null }))
      .mockImplementationOnce(() => new Promise((resolve) => { resolveSecond = resolve; }));
    const { rerender } = render(
      <RemoteFileViewerSheet target={{ sessionId: SESSION, path: "first.ts" }} send={send} onClose={vi.fn()} edgeSwipe={false} />,
    );
    expect(await screen.findByText("FIRST_BODY")).toBeInTheDocument();

    rerender(
      <RemoteFileViewerSheet target={{ sessionId: SESSION, path: "second.ts" }} send={send} onClose={vi.fn()} edgeSwipe={false} />,
    );
    // Synchronously on the very first render for second.ts, loading is shown and first.ts is gone.
    expect(screen.getByRole("status")).toHaveTextContent("Opening file");
    expect(screen.queryByText("FIRST_BODY")).toBeNull();
    expect(screen.getByTestId("file-viewer-path")).toHaveTextContent("second.ts");

    await act(async () => {
      resolveSecond(ok({ relPath: "second.ts", text: "SECOND_BODY\n", language: "ts", line: null }));
    });
    expect(await screen.findByText("SECOND_BODY")).toBeInTheDocument();
  });

  it("offers Retry on transient failures and recovers when retried, but omits Retry on permanent refusals", async () => {
    const send = vi.fn<FileReadSend>()
      .mockResolvedValueOnce(null)
      .mockResolvedValueOnce(ok({ relPath: "a.ts", text: "RECOVERED\n", language: "ts", line: null }));
    render(<Harness initial={{ sessionId: SESSION, path: "a.ts" }} send={send} />);
    const retry = await screen.findByTestId("file-viewer-retry");
    fireEvent.click(retry);
    expect(await screen.findByText("RECOVERED")).toBeInTheDocument();
    expect(send).toHaveBeenCalledTimes(2);

    cleanup();
    const permanent = vi.fn<FileReadSend>(async () => refusal(404, "FILE_NOT_FOUND"));
    render(<Harness initial={{ sessionId: SESSION, path: "missing.ts" }} send={permanent} />);
    await screen.findByTestId("file-viewer-error");
    expect(screen.queryByTestId("file-viewer-retry")).toBeNull();
  });

  it("explains plaintext relay 403 refusals instead of blaming the account", async () => {
    render(<Harness initial={{ sessionId: SESSION, path: "a.ts" }} send={async () => ({ status: 403, body: "" })} />);
    const alert = await screen.findByTestId("file-viewer-error");
    expect(alert).toHaveTextContent(/encrypted connection/i);
    expect(screen.queryByTestId("file-viewer-retry")).toBeNull();
  });

  it("renders a dedicated empty state for 0-byte files", async () => {
    const send = vi.fn<FileReadSend>(async () => ok({ relPath: "empty.txt", text: "", language: "txt", line: null }));
    render(<Harness initial={{ sessionId: SESSION, path: "empty.txt" }} send={send} />);
    expect(await screen.findByTestId("file-viewer-empty")).toHaveTextContent("This file is empty.");
    expect(screen.queryByTestId("file-viewer-code")).toBeNull();
  });

  it("allows horizontal panning on the sheet body and does not close on left-edge swipe when code is scrolled right", async () => {
    const send = vi.fn<FileReadSend>(async () => ok({ relPath: "a.ts", text: "const veryLongLine = 1;\n", language: "ts", line: 1 }));
    render(<Harness initial={{ sessionId: SESSION, path: "a.ts", line: 1 }} send={send} edgeSwipe />);
    const code = await screen.findByTestId("file-viewer-code");
    const body = screen.getByTestId("file-viewer-sheet-body");
    expect(body.style.touchAction).toBe("pan-x pan-y");
    // Sticky gutter keeps an opaque surface background behind the highlighted tint.
    const current = screen.getByTestId("file-viewer-current-line");
    const gutter = current.querySelector("span.sticky");
    expect(gutter).toHaveClass("bg-chat-surface");
    expect(code.firstElementChild).toHaveClass("min-w-full", "w-max");

    // When scrolled right, a rightward swipe from the left edge scrolls back instead of closing.
    await act(async () => {});
    code.scrollLeft = 60;
    act(() => {
      current.dispatchEvent(pointer("pointerdown", 10));
      for (let x = 30; x <= 150; x += 20) current.dispatchEvent(pointer("pointermove", x));
      current.dispatchEvent(pointer("pointerup", 150));
    });
    expect(screen.getByTestId("harness-open")).toHaveTextContent("open");
  });

  it("highlights dotfiles and Dockerfile variants via path fallback when the host sends language null or an unrecognized raw extension", async () => {
    const send = vi.fn<FileReadSend>()
      .mockResolvedValueOnce(ok({ relPath: "Dockerfile.dev", text: "FROM alpine:3.20\n", language: null, line: null }))
      .mockResolvedValueOnce(ok({ relPath: "Dockerfile.prod", text: "FROM alpine:3.20\n", language: "prod", line: null }));
    const { rerender } = render(
      <RemoteFileViewerSheet target={{ sessionId: SESSION, path: "Dockerfile.dev" }} send={send} onClose={vi.fn()} edgeSwipe={false} />,
    );
    await waitFor(() => expect(screen.getByTestId("file-viewer-code")).toHaveAttribute("data-highlighted", "true"));

    rerender(
      <RemoteFileViewerSheet target={{ sessionId: SESSION, path: "Dockerfile.prod" }} send={send} onClose={vi.fn()} edgeSwipe={false} />,
    );
    await waitFor(() => expect(screen.getByTestId("file-viewer-code")).toHaveAttribute("data-highlighted", "true"));
  });

  it("offers Retry when a 200 response carries an unreadable payload and recovers on retry", async () => {
    const send = vi.fn<FileReadSend>()
      .mockResolvedValueOnce({ status: 200, body: "not-json" })
      .mockResolvedValueOnce(ok({ relPath: "a.ts", text: "VALID\n", language: "ts", line: null }));
    render(<Harness initial={{ sessionId: SESSION, path: "a.ts" }} send={send} />);
    const retry = await screen.findByTestId("file-viewer-retry");
    fireEvent.click(retry);
    expect(await screen.findByText("VALID")).toBeInTheDocument();
  });

  it("resets sheet scrollTop when switching from a scrolled file to an empty file", async () => {
    const send = vi.fn<FileReadSend>()
      .mockResolvedValueOnce(ok({ relPath: "a.ts", text: "line 1\nline 2\n", language: "ts", line: null }))
      .mockResolvedValueOnce(ok({ relPath: "empty.txt", text: "", language: "txt", line: null }));
    const { rerender } = render(
      <RemoteFileViewerSheet target={{ sessionId: SESSION, path: "a.ts" }} send={send} onClose={vi.fn()} edgeSwipe={false} />,
    );
    await screen.findByTestId("file-viewer-code");
    const body = screen.getByTestId("file-viewer-sheet-body");
    body.scrollTop = 240;

    rerender(
      <RemoteFileViewerSheet target={{ sessionId: SESSION, path: "empty.txt" }} send={send} onClose={vi.fn()} edgeSwipe={false} />,
    );
    await screen.findByTestId("file-viewer-empty");
    expect(body.scrollTop).toBe(0);
  });

  it("never flashes a previously viewed file when closed while a new target is still loading, and preserves :line during exit", async () => {
    // Keep MobileSheet mounted during its close animation so the exit frame is actually rendered.
    const realGetComputedStyle = window.getComputedStyle.bind(window);
    vi.spyOn(window, "getComputedStyle").mockImplementation((el, pseudo) => {
      const style = realGetComputedStyle(el, pseudo);
      if (el instanceof HTMLElement && el.getAttribute("role") === "dialog") {
        return new Proxy(style, {
          get(target, prop, receiver) {
            if (prop === "animationName") return "sheet-out";
            if (prop === "animationDuration") return "150ms";
            if (prop === "animationDelay") return "0ms";
            const value = Reflect.get(target, prop, receiver);
            return typeof value === "function" ? value.bind(target) : value;
          },
        });
      }
      return style;
    });
    const send = vi.fn<FileReadSend>()
      .mockResolvedValueOnce(ok({ relPath: "secret.ts", text: "TOP_SECRET_LINE\n", language: "ts", line: null }))
      .mockImplementationOnce(() => new Promise(() => {}));
    const { rerender } = render(
      <RemoteFileViewerSheet target={{ sessionId: SESSION, path: "secret.ts" }} send={send} onClose={vi.fn()} edgeSwipe={false} />,
    );
    expect(await screen.findByText("TOP_SECRET_LINE")).toBeInTheDocument();

    // Switch to a slow target, then close while still loading.
    rerender(
      <RemoteFileViewerSheet target={{ sessionId: SESSION, path: "public.ts", line: 42 }} send={send} onClose={vi.fn()} edgeSwipe={false} />,
    );
    expect(screen.getByRole("status")).toHaveTextContent("Opening file");
    expect(screen.getByTestId("file-viewer-path")).toHaveTextContent("public.ts:42");

    // Closing mid-load keeps the loading state and public.ts:42 during the exit animation;
    // the previously settled secret.ts must never flash back into the DOM.
    rerender(
      <RemoteFileViewerSheet target={null} send={send} onClose={vi.fn()} edgeSwipe={false} />,
    );
    expect(screen.getByRole("status", { hidden: true })).toHaveTextContent("Opening file");
    expect(screen.getByTestId("file-viewer-path")).toHaveTextContent("public.ts:42");
    expect(screen.queryByText("TOP_SECRET_LINE")).toBeNull();
    expect(screen.queryByText("secret.ts")).toBeNull();
  });

  it("shows loading on frame 1 when re-opened with the exact same target object reference", async () => {
    let resolveSecond: (response: FileReadResponse) => void = () => {};
    const target = { sessionId: SESSION, path: "same.ts" } as const;
    const send = vi.fn<FileReadSend>()
      .mockResolvedValueOnce(ok({ relPath: "same.ts", text: "OLD_CONTENT\n", language: "ts", line: null }))
      .mockImplementationOnce(() => new Promise((resolve) => { resolveSecond = resolve; }));
    const { rerender } = render(
      <RemoteFileViewerSheet target={target} send={send} onClose={vi.fn()} edgeSwipe={false} />,
    );
    expect(await screen.findByText("OLD_CONTENT")).toBeInTheDocument();

    rerender(<RemoteFileViewerSheet target={null} send={send} onClose={vi.fn()} edgeSwipe={false} />);
    rerender(<RemoteFileViewerSheet target={target} send={send} onClose={vi.fn()} edgeSwipe={false} />);
    expect(screen.getByRole("status")).toHaveTextContent("Opening file");
    expect(screen.queryByText("OLD_CONTENT")).toBeNull();

    await act(async () => {
      resolveSecond(ok({ relPath: "same.ts", text: "FRESH_CONTENT\n", language: "ts", line: null }));
    });
    expect(await screen.findByText("FRESH_CONTENT")).toBeInTheDocument();
  });

  it("offers Retry on TunnelError HTTP_TIMEOUT and MACHINE_OFFLINE, and ignores HTTP_ABORTED", async () => {
    const httpTimeout = Object.assign(new Error("timed out"), { name: "TunnelError", code: "HTTP_TIMEOUT" });
    const machineOffline = Object.assign(new Error("offline"), { name: "TunnelError", code: "MACHINE_OFFLINE" });
    const httpAborted = Object.assign(new Error("aborted"), { name: "TunnelError", code: "HTTP_ABORTED" });
    const send = vi.fn<FileReadSend>()
      .mockRejectedValueOnce(httpTimeout)
      .mockRejectedValueOnce(machineOffline)
      .mockResolvedValueOnce(ok({ relPath: "a.ts", text: "RECOVERED\n", language: "ts", line: null }));
    render(<Harness initial={{ sessionId: SESSION, path: "a.ts" }} send={send} />);

    fireEvent.click(await screen.findByTestId("file-viewer-retry"));
    fireEvent.click(await screen.findByTestId("file-viewer-retry"));
    expect(await screen.findByText("RECOVERED")).toBeInTheDocument();

    cleanup();
    let rejectAborted: (reason: unknown) => void = () => {};
    const abortSend = vi.fn<FileReadSend>(() => new Promise((_resolve, reject) => { rejectAborted = reject; }));
    render(<Harness initial={{ sessionId: SESSION, path: "b.ts" }} send={abortSend} />);
    await act(async () => {
      rejectAborted(httpAborted);
    });
    expect(screen.queryByTestId("file-viewer-error")).toBeNull();
  });

  it("renders markdown with rendered/source toggle, TOC, find-in-file, and opens source when line is given", async () => {
    const md = "# Title\n\n## Section\n\nHello world\n";
    const send = vi.fn<FileReadSend>(async () => ok({ relPath: "README.md", text: md, language: "markdown", line: null }));
    render(<Harness initial={{ sessionId: SESSION, path: "README.md" }} send={send} />);

    expect(await screen.findByTestId("file-viewer-markdown")).toBeInTheDocument();
    fireEvent.click(screen.getByTestId("file-viewer-toc-toggle"));
    expect(screen.getByTestId("file-viewer-toc")).toHaveTextContent("Section");

    fireEvent.click(screen.getByTestId("file-viewer-find-toggle"));
    fireEvent.change(screen.getByLabelText("Find in file", { selector: "input" }), { target: { value: "Hello" } });
    expect(screen.getByTestId("file-viewer-find-bar")).toHaveTextContent("1 match");

    fireEvent.click(screen.getByTestId("file-viewer-toggle-source"));
    expect(await screen.findByTestId("file-viewer-code")).toBeInTheDocument();
  });

  it("renders binary image preview when v2 payload returns kind and dataBase64", async () => {
    const send = vi.fn<FileReadSend>(async () =>
      ok({
        relPath: "logo.png",
        text: "",
        language: null,
        line: null,
        kind: "image",
        mediaType: "image/png",
        size: 4,
        offset: 0,
        bytesRead: 4,
        eof: true,
        dataBase64: "AQIDBA==",
      }),
    );
    render(<Harness initial={{ sessionId: SESSION, path: "logo.png" }} send={send} />);
    expect(await screen.findByRole("img")).toBeInTheDocument();
  });

  it("shows clear copy for FILE_NOT_SHOWN_IN_SESSION", async () => {
    const send = vi.fn<FileReadSend>(async () => refusal(403, "FILE_NOT_SHOWN_IN_SESSION"));
    render(<Harness initial={{ sessionId: SESSION, path: "/etc/hosts" }} send={send} />);
    const alert = await screen.findByTestId("file-viewer-error");
    expect(alert).toHaveAttribute("data-code", "FILE_NOT_SHOWN_IN_SESSION");
    expect(alert).toHaveTextContent(FILE_READ_ERROR_COPY.FILE_NOT_SHOWN_IN_SESSION!);
  });

  it("streams large videos over HTTP Range without calling readWholeFile when streamMedia resolves a direct URL", async () => {
    const send = vi.fn<FileReadSend>(async () => {
      throw new Error("readWholeFile must not run when streamMedia succeeds");
    });
    const openStream = vi.fn<FileReadSend>(async () =>
      ok({
        streamToken: "tok-video-1",
        relPath: "clips/demo.mp4",
        kind: "video",
        mediaType: "video/mp4",
        size: 120 * 1024 * 1024,
        version: "v1",
      }),
    );
    const closeStream = vi.fn();
    const { unmount } = render(
      <RemoteFileViewerSheet
        target={{ sessionId: SESSION, path: "clips/demo.mp4" }}
        send={send}
        streamMedia={{
          openStream,
          closeStream,
          resolveDirectUrl: (token) => `https://mac.local:8899/api/v1/workspace/worktree-file-stream/${token}`,
        }}
        onClose={vi.fn()}
        edgeSwipe={false}
      />,
    );
    const video = (await screen.findByTestId("file-preview-video-element")) as HTMLVideoElement;
    expect(video.getAttribute("src")).toBe(
      "https://mac.local:8899/api/v1/workspace/worktree-file-stream/tok-video-1",
    );
    expect(send).not.toHaveBeenCalled();
    unmount();
    expect(closeStream).toHaveBeenCalledWith("tok-video-1", undefined);
  });

  it("streams large videos via native mobile E2E loopback proxy and stops proxy on close", async () => {
    const send = vi.fn<FileReadSend>(async () => {
      throw new Error("readWholeFile must not run");
    });
    const openStream = vi.fn<FileReadSend>(async () =>
      ok({
        streamToken: "tok-video-e2e",
        relPath: "clips/huge.mov",
        kind: "video",
        mediaType: "video/quicktime",
        size: 250 * 1024 * 1024,
        version: "v1",
      }),
    );
    const stopNativeProxy = vi.fn();
    const { unmount } = render(
      <RemoteFileViewerSheet
        target={{ sessionId: SESSION, path: "clips/huge.mov" }}
        send={send}
        streamMedia={{
          openStream,
          resolveDirectUrl: () => null,
          startNativeProxy: async () => ({
            streamId: "proxy-1",
            url: "http://127.0.0.1:54321/local-cap",
          }),
          stopNativeProxy,
        }}
        onClose={vi.fn()}
        edgeSwipe={false}
      />,
    );
    const video = (await screen.findByTestId("file-preview-video-element")) as HTMLVideoElement;
    expect(video.getAttribute("src")).toBe("http://127.0.0.1:54321/local-cap");
    unmount();
    expect(stopNativeProxy).toHaveBeenCalledWith("proxy-1");
  });

  it("offers download card on Relay PWA for videos above the browser inline Blob cap", async () => {
    const send = vi.fn<FileReadSend>(async () => {
      throw new Error("readWholeFile must not run");
    });
    const openStream = vi.fn<FileReadSend>(async () =>
      ok({
        streamToken: "tok-video-pwa",
        relPath: "clips/4k.mp4",
        kind: "video",
        mediaType: "video/mp4",
        size: 100 * 1024 * 1024,
        version: "v1",
      }),
    );
    render(
      <RemoteFileViewerSheet
        target={{ sessionId: SESSION, path: "clips/4k.mp4" }}
        send={send}
        streamMedia={{
          openStream,
          resolveDirectUrl: () => null,
          fetchStreamRange: async () => ({ status: 206, body: new Uint8Array([1, 2, 3]) }),
        }}
        onClose={vi.fn()}
        edgeSwipe={false}
      />,
    );
    expect(await screen.findByTestId("file-viewer-large-media")).toHaveTextContent("4k.mp4");
    expect(screen.getByTestId("file-viewer-large-media-download")).toBeInTheDocument();
  });

  it("falls back transparently to readWholeFile when an older host answers 404 on stream-open", async () => {
    const send = vi.fn<FileReadSend>(async () =>
      ok({
        relPath: "small.mp3",
        text: "",
        language: null,
        line: null,
        kind: "audio",
        mediaType: "audio/mpeg",
        size: 4,
        offset: 0,
        bytesRead: 4,
        eof: true,
        dataBase64: "AQIDBA==",
      }),
    );
    const openStream = vi.fn<FileReadSend>(async () => ({
      status: 404,
      body: JSON.stringify({ error: { code: "NOT_FOUND", message: "route not found" } }),
    }));
    render(
      <RemoteFileViewerSheet
        target={{ sessionId: SESSION, path: "small.mp3" }}
        send={send}
        streamMedia={{
          openStream,
          resolveDirectUrl: () => null,
        }}
        onClose={vi.fn()}
        edgeSwipe={false}
      />,
    );
    expect(await screen.findByTestId("file-preview-audio-element")).toBeInTheDocument();
    expect(send).toHaveBeenCalledTimes(1);
  });

  it("closes a stream token leaked by an in-flight stream-open that resolves after unmount", async () => {
    let resolveOpen: (res: FileReadResponse) => void = () => {};
    const openStream = vi.fn<FileReadSend>(
      () => new Promise<FileReadResponse>((resolve) => { resolveOpen = resolve; }),
    );
    const closeStream = vi.fn();
    const { unmount } = render(
      <RemoteFileViewerSheet
        target={{ sessionId: SESSION, path: "clips/race.mp4", machineId: "mac-1" }}
        send={vi.fn()}
        streamMedia={{ openStream, closeStream, resolveDirectUrl: () => null }}
        onClose={vi.fn()}
        edgeSwipe={false}
      />,
    );
    unmount();
    await act(async () => {
      resolveOpen(
        ok({
          streamToken: "tok-late-open",
          relPath: "clips/race.mp4",
          kind: "video",
          mediaType: "video/mp4",
          size: 1024,
          version: "v1",
        }),
      );
    });
    expect(closeStream).toHaveBeenCalledWith("tok-late-open", "mac-1");
  });

  it("buffers <=64 MiB PWA relay streams via withStreamLink, eagerly closes token, and never falls back to readWholeFile on error", async () => {
    const send = vi.fn<FileReadSend>(async () => {
      throw new Error("readWholeFile must not run after stream-open succeeded");
    });
    const openStream = vi.fn<FileReadSend>(async () =>
      ok({
        streamToken: "tok-pwa-inline",
        relPath: "clips/short.mp4",
        kind: "video",
        mediaType: "video/mp4",
        size: 6,
        version: "v1",
      }),
    );
    const closeStream = vi.fn();
    const withStreamLink = vi.fn(async (_machineId, _signal, run) =>
      run(async () => ({ status: 206, body: new Uint8Array([0, 0, 0, 1, 2, 3]) })),
    );
    const { rerender } = render(
      <RemoteFileViewerSheet
        target={{ sessionId: SESSION, path: "clips/short.mp4" }}
        send={send}
        streamMedia={{
          openStream,
          closeStream,
          resolveDirectUrl: () => null,
          fetchStreamRange: async () => null,
          withStreamLink,
        }}
        onClose={vi.fn()}
        edgeSwipe={false}
      />,
    );
    expect(await screen.findByTestId("file-preview-video-element")).toBeInTheDocument();
    expect(withStreamLink).toHaveBeenCalledTimes(1);
    expect(closeStream).toHaveBeenCalledWith("tok-pwa-inline", undefined);
    expect(send).not.toHaveBeenCalled();

    // When a subsequent stream fails mid-read (e.g. proxy returns 200 for offset > 0), show retryable error.
    let calls = 0;
    rerender(
      <RemoteFileViewerSheet
        target={{ sessionId: SESSION, path: "clips/bad-range.mp4" }}
        send={send}
        streamMedia={{
          openStream: async () =>
            ok({
              streamToken: "tok-bad-range",
              relPath: "clips/bad-range.mp4",
              kind: "video",
              mediaType: "video/mp4",
              size: 2 * 1024 * 1024,
              version: "v1",
            }),
          closeStream,
          resolveDirectUrl: () => null,
          fetchStreamRange: async () => {
            calls += 1;
            if (calls === 1) return { status: 206, body: new Uint8Array(1024 * 1024) };
            // Misbehaving proxy returning 200 OK for offset > 0 must fail instead of repeating byte 0.
            return { status: 200, body: new Uint8Array(1024 * 1024) };
          },
        }}
        onClose={vi.fn()}
        edgeSwipe={false}
      />,
    );
    expect(await screen.findByTestId("file-viewer-error")).toBeInTheDocument();
    expect(send).not.toHaveBeenCalled();
  });

  it("cancels an in-flight largeMedia download cleanly and prevents stale progress from clobbering a switched file", async () => {
    let rangeAbortSignal: AbortSignal | undefined;
    let resolveFirstChunk: (res: { status: number; body: Uint8Array }) => void = () => {};
    const openStream = vi.fn<FileReadSend>(async () =>
      ok({
        streamToken: "tok-big-1",
        relPath: "clips/4k.mp4",
        kind: "video",
        mediaType: "video/mp4",
        size: 100 * 1024 * 1024,
        version: "v1",
      }),
    );
    const send = vi.fn<FileReadSend>(async () =>
      ok({ relPath: "notes.txt", text: "second file", language: "plaintext", line: null }),
    );
    const fetchStreamRange = vi.fn(
      (_tok: string, _range: string, opts?: FileReadSendOptions) => {
        rangeAbortSignal = opts?.signal;
        return new Promise<{ status: number; body: Uint8Array }>((resolve) => {
          resolveFirstChunk = resolve;
        });
      },
    );
    const streamMedia = {
      openStream,
      resolveDirectUrl: () => null,
      fetchStreamRange,
    };
    const { rerender } = render(
      <RemoteFileViewerSheet
        target={{ sessionId: SESSION, path: "clips/4k.mp4" }}
        send={send}
        streamMedia={streamMedia}
        onClose={vi.fn()}
        edgeSwipe={false}
      />,
    );
    fireEvent.click(await screen.findByTestId("file-viewer-large-media-download"));
    expect(await screen.findByTestId("file-viewer-large-media-cancel")).toBeInTheDocument();
    expect(rangeAbortSignal?.aborted).toBe(false);

    // Switch to another file while the download is still in flight.
    rerender(
      <RemoteFileViewerSheet
        target={{ sessionId: SESSION, path: "notes.txt" }}
        send={send}
        streamMedia={streamMedia}
        onClose={vi.fn()}
        edgeSwipe={false}
      />,
    );
    expect(rangeAbortSignal?.aborted).toBe(true);
    await act(async () => {
      resolveFirstChunk({ status: 206, body: new Uint8Array([1, 2, 3]) });
    });
    expect(await screen.findByTestId("file-viewer-code")).toHaveTextContent("second file");
  });
});
