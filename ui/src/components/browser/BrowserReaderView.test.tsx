import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { BrowserReaderRead } from "../../lib/browserReader";
import { BrowserReaderView } from "./BrowserReaderView";

const reader = vi.hoisted(() => ({ readBrowserArticle: vi.fn() }));
const native = vi.hoisted(() => ({ focusAppWebview: vi.fn(), order: [] as string[] }));

vi.mock("../../lib/browserReader", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../lib/browserReader")>()),
  readBrowserArticle: reader.readBrowserArticle,
}));
vi.mock("../../lib/browserTauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../lib/browserTauri")>()),
  focusAppWebview: native.focusAppWebview,
}));

const PAGE_URL = "https://blog.test/posts/reader";

const ARTICLE: BrowserReaderRead = {
  url: PAGE_URL,
  title: "Reading without the clutter | Blog",
  content: "# Reading without the clutter\n\nBy Grace Hopper\n\nOne calm column of text.\n\n## Why it matters\n\nSee the [reader guide](https://blog.test/docs/reader) and a [script](javascript:void(0)).",
  truncated: false,
  byline: "By Grace Hopper",
  distilled: true,
  note: null,
};

const DASHBOARD: BrowserReaderRead = {
  url: "https://app.test/",
  title: "Dashboard",
  content: "# Dashboard\n\n3 builds running",
  truncated: false,
  byline: null,
  distilled: false,
  note: "no main article was found",
};

function renderReader() {
  const onClose = vi.fn();
  const onOpenLink = vi.fn();
  render(<BrowserReaderView browserId="b1" pageUrl={PAGE_URL} onClose={onClose} onOpenLink={onOpenLink} />);
  return { onClose, onOpenLink };
}

describe("BrowserReaderView", () => {
  beforeEach(() => {
    reader.readBrowserArticle.mockReset();
    native.order = [];
    native.focusAppWebview.mockReset();
    native.focusAppWebview.mockResolvedValue(undefined);
  });
  afterEach(cleanup);

  // Todo 48: Mod+Alt+R from a focused page opens the reader while the page view keeps the OS
  // keyboard; unless the app webview takes it back, the same chord (and Esc) never reaches Ferryx.
  it("takes the keyboard back from the page view, then focuses itself, so the opening chord can close it", async () => {
    reader.readBrowserArticle.mockReturnValue(new Promise(() => undefined));
    let release: () => void = () => undefined;
    native.focusAppWebview.mockImplementation(() => {
      native.order.push("native");
      return new Promise<void>((resolve) => {
        release = resolve;
      });
    });
    const focus = HTMLElement.prototype.focus;
    const spy = vi.spyOn(HTMLElement.prototype, "focus").mockImplementation(function (this: HTMLElement, options?: FocusOptions) {
      if (this.dataset.testid === "browser-reader") native.order.push("reader");
      focus.call(this, options);
    });
    try {
      renderReader();

      expect(native.focusAppWebview).toHaveBeenCalledOnce();
      expect(native.order).toEqual(["native", "reader"]);
      await act(async () => release());
      expect(native.order).toEqual(["native", "reader", "reader"]);
      expect(document.activeElement).toBe(screen.getByTestId("browser-reader"));
    } finally {
      spy.mockRestore();
    }
  });

  it("still focuses itself when the app webview cannot take the keyboard", async () => {
    reader.readBrowserArticle.mockReturnValue(new Promise(() => undefined));
    native.focusAppWebview.mockRejectedValue({ code: "WEBVIEW_NOT_FOUND", message: "main" });

    renderReader();
    await act(async () => undefined);

    expect(document.activeElement).toBe(screen.getByTestId("browser-reader"));
  });

  it("shows an article's title, byline and content once the read lands", async () => {
    reader.readBrowserArticle.mockResolvedValue(ARTICLE);
    renderReader();
    expect(screen.getByTestId("browser-reader")).toHaveAttribute("data-reader-state", "loading");
    expect(await screen.findByRole("heading", { level: 1, name: "Reading without the clutter" })).toBeInTheDocument();
    expect(reader.readBrowserArticle).toHaveBeenCalledWith("b1");
    expect(screen.getByTestId("browser-reader-byline")).toHaveTextContent("By Grace Hopper");
    expect(screen.getByRole("heading", { level: 2, name: "Why it matters" })).toBeInTheDocument();
    expect(screen.getByText("One calm column of text.")).toBeInTheDocument();
    expect(screen.getAllByText("By Grace Hopper")).toHaveLength(1);
    expect(screen.getByTestId("browser-reader")).toHaveAttribute("data-reader-state", "article");
  });

  it("opens a web link through the tab and leaves a script link inert", async () => {
    reader.readBrowserArticle.mockResolvedValue(ARTICLE);
    const { onOpenLink } = renderReader();
    fireEvent.click(await screen.findByRole("link", { name: "reader guide" }));
    expect(onOpenLink).toHaveBeenCalledWith("https://blog.test/docs/reader");
    expect(screen.queryByRole("link", { name: "script" })).toBeNull();
  });

  it("shows the no-readable-content state on a page without an article, with its text on request", async () => {
    reader.readBrowserArticle.mockResolvedValue(DASHBOARD);
    const { onClose } = renderReader();
    expect(await screen.findByTestId("browser-reader-empty")).toHaveTextContent("No readable article on this page");
    expect(screen.getByTestId("browser-reader")).toHaveAttribute("data-reader-state", "no-readable-content");
    expect(screen.queryByTestId("browser-reader-page-text")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Show page text" }));
    expect(screen.getByTestId("browser-reader-page-text")).toHaveTextContent("3 builds running");
    fireEvent.click(screen.getByRole("button", { name: "Back to page" }));
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("names the backend's error code when the read fails and reads again on retry", async () => {
    reader.readBrowserArticle.mockRejectedValueOnce({ code: "BROWSER_NOT_FOUND", message: "gone" });
    reader.readBrowserArticle.mockResolvedValueOnce(ARTICLE);
    renderReader();
    const notice = await screen.findByTestId("browser-reader-error");
    expect(notice).toHaveAttribute("data-error-code", "BROWSER_NOT_FOUND");
    const alert = screen.getByRole("alert");
    expect(alert.querySelector(":scope > span")).not.toHaveTextContent("BROWSER_NOT_FOUND");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("BROWSER_NOT_FOUND: gone");
    expect(screen.getByTestId("error-detail").closest("details")).not.toHaveAttribute("open");
    fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    expect(await screen.findByRole("heading", { level: 1, name: "Reading without the clutter" })).toBeInTheDocument();
    expect(reader.readBrowserArticle).toHaveBeenCalledTimes(2);
  });

  it("hides raw error messages behind Details when a read fails without a known code", async () => {
    reader.readBrowserArticle.mockRejectedValueOnce(new Error("raw backend failure"));
    renderReader();
    const alert = await screen.findByRole("alert");
    expect(alert.querySelector(":scope > span")).toHaveTextContent("Couldn't read this page.");
    expect(alert.querySelector(":scope > span")).not.toHaveTextContent("raw backend failure");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("raw backend failure");
    expect(screen.getByTestId("error-detail").closest("details")).not.toHaveAttribute("open");
  });

  it("closes on Escape and from its close button", async () => {
    reader.readBrowserArticle.mockResolvedValue(ARTICLE);
    const { onClose } = renderReader();
    await screen.findByRole("heading", { level: 1 });
    fireEvent.keyDown(screen.getByTestId("browser-reader"), { key: "Escape" });
    fireEvent.click(screen.getByRole("button", { name: "Close reader view" }));
    expect(onClose).toHaveBeenCalledTimes(2);
  });

  it("draws with the active theme's tokens rather than fixed colors", async () => {
    reader.readBrowserArticle.mockResolvedValue(ARTICLE);
    renderReader();
    await screen.findByRole("heading", { level: 1 });
    const root = screen.getByTestId("browser-reader");
    expect(root).toHaveClass("bg-background", "text-foreground");
    expect(root.outerHTML).not.toMatch(/#[0-9a-f]{3,8}\b|rgb\(/i);
  });
});
