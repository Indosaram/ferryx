import { act, cleanup, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { BrowserTab } from "../lib/types";
import { BrowserPane } from "./BrowserPane";

const eventMocks = vi.hoisted(() => ({
  listen: vi.fn(async () => () => undefined),
}));

const browserMocks = vi.hoisted(() => ({
  setBrowserBounds: vi.fn(async () => undefined),
  setBrowserVisible: vi.fn(async (_browserId: string, _visible: boolean) => undefined),
  onBrowserShortcutRequested: vi.fn(async () => () => undefined),
  onBrowserDownloadRequested: vi.fn(async () => () => undefined),
  findBrowser: vi.fn(async () => ({ matchCount: 0, found: false })),
  clearBrowserFind: vi.fn(async () => undefined),
  downloadBrowserUrl: vi.fn(async () => undefined),
  openExternalUrl: vi.fn(async () => undefined),
  BROWSER_SHORTCUT_EVENT: "ferryx:browser-shortcut",
}));

vi.mock("@tauri-apps/api/event", () => ({ listen: eventMocks.listen }));
vi.mock("./BrowserPermissionPrompt", () => ({ BrowserPermissionPrompts: () => null, BrowserMediaCaptureIndicator: () => null }));
vi.mock("./BrowserVaultBar", () => ({ BrowserVaultBar: () => null }));
vi.mock("./BrowserToolbar", () => ({ BrowserToolbar: () => <div data-testid="browser-toolbar" /> }));
vi.mock("../lib/browserTauri", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../lib/browserTauri")>();
  return { ...actual, ...browserMocks };
});

const tab: BrowserTab = {
  kind: "browser",
  id: "tab-browser",
  label: "Browser",
  browserId: "browser-1",
  url: "http://localhost:3000",
  loading: false,
  canGoBack: false,
  canGoForward: false,
};

function lastVisibleCall(): boolean | undefined {
  const calls = browserMocks.setBrowserVisible.mock.calls;
  return calls[calls.length - 1]?.[1];
}

afterEach(cleanup);

beforeEach(() => {
  browserMocks.setBrowserBounds.mockClear();
  browserMocks.setBrowserVisible.mockClear();
  window.localStorage.clear();
  document.body.querySelectorAll("[role=dialog], [role=search]").forEach((el) => el.remove());
});

describe("BrowserPane global surface masking", () => {
  // The reveal now waits for the bounds acknowledgement, so every "visible" expectation is
  // asynchronous; "hidden" stays synchronous because hiding must never wait on geometry.
  it("hides the child webview while a role=dialog surface is mounted and restores it on dismissal", async () => {
    render(<BrowserPane tab={tab} onNavigate={() => undefined} onReload={() => undefined} />);

    await waitFor(() => expect(lastVisibleCall()).toBe(true));

    const dialog = document.createElement("div");
    dialog.setAttribute("role", "dialog");
    await act(async () => {
      document.body.appendChild(dialog);
    });

    expect(lastVisibleCall()).toBe(false);

    await act(async () => {
      dialog.remove();
    });

    await waitFor(() => expect(lastVisibleCall()).toBe(true));
  });

  it("keeps the child webview visible under a popover that does not overlap the pane", async () => {
    const { getByTestId } = render(<BrowserPane tab={tab} onNavigate={() => undefined} onReload={() => undefined} />);
    await waitFor(() => expect(lastVisibleCall()).toBe(true));
    const pane = getByTestId("browser-viewport");
    vi.spyOn(pane, "getBoundingClientRect").mockReturnValue(DOMRect.fromRect({ x: 400, y: 0, width: 600, height: 500 }));
    const callsBefore = browserMocks.setBrowserVisible.mock.calls.length;

    const wrapper = document.createElement("div");
    wrapper.setAttribute("data-radix-popper-content-wrapper", "");
    vi.spyOn(wrapper, "getBoundingClientRect").mockReturnValue(DOMRect.fromRect({ x: 10, y: 10, width: 200, height: 300 }));
    const popover = document.createElement("div");
    popover.setAttribute("role", "dialog");
    wrapper.appendChild(popover);
    await act(async () => {
      document.body.appendChild(wrapper);
    });

    expect(browserMocks.setBrowserVisible.mock.calls.slice(callsBefore)).not.toContainEqual(["browser-1", false]);
    wrapper.remove();
  });

  it("hides the child webview under a popover that overlaps the pane", async () => {
    const { getByTestId } = render(<BrowserPane tab={tab} onNavigate={() => undefined} onReload={() => undefined} />);
    await waitFor(() => expect(lastVisibleCall()).toBe(true));
    const pane = getByTestId("browser-viewport");
    vi.spyOn(pane, "getBoundingClientRect").mockReturnValue(DOMRect.fromRect({ x: 100, y: 0, width: 600, height: 500 }));

    const wrapper = document.createElement("div");
    wrapper.setAttribute("data-radix-popper-content-wrapper", "");
    vi.spyOn(wrapper, "getBoundingClientRect").mockReturnValue(DOMRect.fromRect({ x: 10, y: 10, width: 200, height: 300 }));
    const popover = document.createElement("div");
    popover.setAttribute("role", "dialog");
    wrapper.appendChild(popover);
    await act(async () => {
      document.body.appendChild(wrapper);
    });

    expect(lastVisibleCall()).toBe(false);
    wrapper.remove();
  });

  it("makes room for a toast that stays until dismissed instead of masking the page", async () => {
    const { getByTestId } = render(<BrowserPane tab={tab} onNavigate={() => undefined} onReload={() => undefined} />);
    await waitFor(() => expect(lastVisibleCall()).toBe(true));
    const page = getByTestId("browser-viewport");
    const gutterHeight = () => Number.parseInt(page.parentElement!.style.paddingBottom, 10);
    vi.spyOn(page.parentElement!, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 1000, 800));
    vi.spyOn(page, "getBoundingClientRect").mockImplementation(() => new DOMRect(0, 0, 1000, 800 - gutterHeight()));

    const toaster = document.createElement("div");
    const toast = document.createElement("li");
    toast.setAttribute("data-sonner-toast", "");
    toast.getBoundingClientRect = () => new DOMRect(600, 690, 380, 50);
    toaster.appendChild(toast);

    // A toast that times out only masks the page for that time.
    await act(async () => {
      document.body.appendChild(toaster);
    });
    expect(gutterHeight()).toBe(0);
    await waitFor(() => expect(lastVisibleCall()).toBe(false));
    await act(async () => {
      toaster.remove();
    });

    toaster.setAttribute("data-persistent-toasts", "true");
    await act(async () => {
      document.body.appendChild(toaster);
    });
    expect(gutterHeight()).toBeGreaterThanOrEqual(110);
    await waitFor(() => {
      expect(lastVisibleCall()).toBe(true);
      expect(browserMocks.setBrowserBounds).toHaveBeenLastCalledWith("browser-1", {
        x: 0, y: 0, width: 1000, height: 800 - gutterHeight(),
      });
    });

    await act(async () => {
      toaster.remove();
    });
    expect(gutterHeight()).toBe(0);
  });

  it.each([
    // The lower half of a top/bottom split in a window at its 600 px minimum height.
    { name: "above the toast", pane: new DOMRect(250, 340, 550, 260), page: { x: 250, y: 340, width: 550, height: 112 } },
    { name: "beside the toast when too little is left above", pane: new DOMRect(0, 400, 1000, 200), page: { x: 0, y: 400, width: 352, height: 200 } },
  ])("keeps the page of a short pane live $name", async ({ pane, page: expected }) => {
    const { getByTestId } = render(<BrowserPane tab={tab} onNavigate={() => undefined} onReload={() => undefined} />);
    await waitFor(() => expect(lastVisibleCall()).toBe(true));
    const page = getByTestId("browser-viewport");
    const paneElement = page.parentElement!;
    vi.spyOn(paneElement, "getBoundingClientRect").mockReturnValue(pane);
    vi.spyOn(page, "getBoundingClientRect").mockImplementation(() => new DOMRect(
      pane.x,
      pane.y,
      pane.width - Number.parseInt(paneElement.style.paddingRight, 10),
      pane.height - Number.parseInt(paneElement.style.paddingBottom, 10),
    ));

    const toaster = document.createElement("div");
    toaster.setAttribute("data-persistent-toasts", "true");
    const toast = document.createElement("li");
    toast.setAttribute("data-sonner-toast", "");
    toast.getBoundingClientRect = () => new DOMRect(360, 460, 416, 80);
    toaster.appendChild(toast);
    await act(async () => {
      document.body.appendChild(toaster);
    });

    await waitFor(() => {
      expect(lastVisibleCall()).toBe(true);
      expect(browserMocks.setBrowserBounds).toHaveBeenLastCalledWith("browser-1", expected);
    });
    toaster.remove();
  });

  it("keeps a role=search surface masking the child webview", async () => {
    render(<BrowserPane tab={tab} onNavigate={() => undefined} onReload={() => undefined} />);
    await waitFor(() => expect(lastVisibleCall()).toBe(true));

    const search = document.createElement("div");
    search.setAttribute("role", "search");
    await act(async () => {
      document.body.appendChild(search);
    });

    expect(lastVisibleCall()).toBe(false);
  });

  it("stays hidden when owner visibility is false even after a dialog is dismissed", async () => {
    render(<BrowserPane tab={tab} visible={false} onNavigate={() => undefined} onReload={() => undefined} />);
    expect(lastVisibleCall()).toBe(false);

    const dialog = document.createElement("div");
    dialog.setAttribute("role", "dialog");
    await act(async () => {
      document.body.appendChild(dialog);
    });
    expect(lastVisibleCall()).toBe(false);

    await act(async () => {
      dialog.remove();
    });
    expect(lastVisibleCall()).toBe(false);
  });
});

describe("BrowserPane reveal ordering", () => {
  it("does not show the child webview until its bounds update is acknowledged", async () => {
    let releaseBounds: (() => void) | undefined;
    browserMocks.setBrowserBounds.mockImplementationOnce(
      () =>
        new Promise<undefined>((resolve) => {
          releaseBounds = () => resolve(undefined);
        }),
    );

    render(<BrowserPane tab={tab} onNavigate={() => undefined} onReload={() => undefined} />);

    await waitFor(() => expect(browserMocks.setBrowserBounds).toHaveBeenCalled());
    // The opaque child webview sits above the app webview and the native terminal surface, so a
    // show issued before the backend applied the new frame would paint over unrelated panes.
    expect(browserMocks.setBrowserVisible).not.toHaveBeenCalledWith("browser-1", true);

    await act(async () => {
      releaseBounds?.();
    });

    await waitFor(() => expect(lastVisibleCall()).toBe(true));
  });

  it("never shows a webview whose bounds update failed", async () => {
    browserMocks.setBrowserBounds.mockImplementationOnce(async () => {
      throw new Error("WEBVIEW_NOT_FOUND");
    });

    render(<BrowserPane tab={tab} onNavigate={() => undefined} onReload={() => undefined} />);

    await waitFor(() => expect(browserMocks.setBrowserBounds).toHaveBeenCalled());
    await act(async () => undefined);

    expect(browserMocks.setBrowserVisible).not.toHaveBeenCalledWith("browser-1", true);
  });
});
