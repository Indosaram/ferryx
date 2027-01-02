import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { PageTranslationRequest, PageTranslationSnapshot } from "../lib/browserPageTranslation";
import { BrowserTranslateBar, PAGE_TRANSLATION_POLL_MS } from "./BrowserTranslateBar";

const page = vi.hoisted(() => ({
  runPageTranslation: vi.fn<(browserId: string, request: PageTranslationRequest) => Promise<PageTranslationSnapshot>>(),
}));

vi.mock("../lib/browserPageTranslation", () => ({ runPageTranslation: page.runPageTranslation }));

const hydration = vi.hoisted(() => ({
  browserSessionOpening: vi.fn<(browserId: string) => Promise<unknown> | undefined>(() => undefined),
}));

vi.mock("../state/browserSessionHydration", () => ({ browserSessionOpening: hydration.browserSessionOpening }));

function answer(replies: Partial<Record<PageTranslationRequest["op"], PageTranslationSnapshot[]>>) {
  page.runPageTranslation.mockImplementation(async (_browserId, request) => {
    const queue = replies[request.op] ?? [];
    const next = queue.length > 1 ? queue.shift() : queue[0];
    if (!next) throw new Error(`unexpected ${request.op}`);
    return next;
  });
}

async function renderBar() {
  const onClose = vi.fn();
  render(<BrowserTranslateBar browserId="b1" url="https://example.de/artikel" loading={false} sessionReady onClose={onClose} />);
  await act(async () => {});
  return { onClose };
}

/** A tab whose session the host does not have yet answers every step BROWSER_NOT_FOUND. */
function answerOnceSessionExists(session: { exists: boolean }) {
  page.runPageTranslation.mockImplementation(async (_browserId, request) => {
    if (!session.exists) throw Object.assign(new Error("browser session not found: b1"), { code: "BROWSER_NOT_FOUND" });
    if (request.op !== "detect") throw new Error(`unexpected ${request.op}`);
    return { phase: "idle", sourceLang: "de" };
  });
}

function ops(): string[] {
  return page.runPageTranslation.mock.calls.map(([, request]) => request.op);
}

describe("BrowserTranslateBar", () => {
  let fetchSpy: ReturnType<typeof vi.fn>;

  beforeEach(() => {
    fetchSpy = vi.fn();
    vi.stubGlobal("fetch", fetchSpy);
    localStorage.clear();
  });

  afterEach(() => {
    cleanup();
    hydration.browserSessionOpening.mockReset();
    hydration.browserSessionOpening.mockReturnValue(undefined);
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it("detects the page language, translates to the picked target and shows the original again", async () => {
    answer({
      detect: [{ phase: "idle", sourceLang: "de" }],
      translate: [{ phase: "translated", sourceLang: "de", targetLang: "ko", total: 3 }],
      restore: [{ phase: "idle", sourceLang: "de" }],
    });
    await renderBar();
    expect(screen.getByTestId("browser-translate-status")).toHaveTextContent("This page is in German.");

    fireEvent.change(screen.getByRole("combobox", { name: "Target language" }), { target: { value: "ko" } });
    fireEvent.click(screen.getByRole("button", { name: "Translate" }));
    await act(async () => {});

    expect(page.runPageTranslation).toHaveBeenCalledWith("b1", { op: "translate", targetLang: "ko" });
    expect(screen.getByTestId("browser-translate-bar")).toHaveAttribute("data-phase", "translated");
    fireEvent.click(screen.getByRole("button", { name: "Show original" }));
    await act(async () => {});

    expect(ops()).toEqual(["detect", "translate", "restore"]);
    expect(screen.getByRole("button", { name: "Translate" })).toBeEnabled();
  });

  it("shows the typed unavailable state for an unsupported pair, with no network call", async () => {
    answer({
      detect: [{ phase: "idle", sourceLang: "de" }],
      translate: [{ phase: "unavailable", reason: "pair", sourceLang: "de", targetLang: "hi" }],
    });
    await renderBar();

    fireEvent.change(screen.getByRole("combobox", { name: "Target language" }), { target: { value: "hi" } });
    fireEvent.click(screen.getByRole("button", { name: "Translate" }));
    await act(async () => {});

    const bar = screen.getByTestId("browser-translate-bar");
    expect(bar).toHaveAttribute("data-phase", "unavailable");
    expect(bar).toHaveAttribute("data-reason", "pair");
    expect(screen.getByTestId("browser-translate-status")).toHaveTextContent("doesn't support this language pair");
    expect(fetchSpy).not.toHaveBeenCalled();
  });

  it("disables Translate when the tab's engine has no on-device translator", async () => {
    answer({ detect: [{ phase: "unavailable", reason: "engine", sourceLang: null, targetLang: null }] });
    await renderBar();

    expect(screen.getByTestId("browser-translate-bar")).toHaveAttribute("data-reason", "engine");
    expect(screen.getByRole("button", { name: "Translate" })).toBeDisabled();
  });

  it("shows model download progress while a downloadable pair is fetched on-device", async () => {
    vi.useFakeTimers();
    answer({
      detect: [{ phase: "idle", sourceLang: "de" }],
      translate: [{ phase: "downloading", sourceLang: "de", targetLang: "en", progress: null }],
      status: [
        { phase: "downloading", sourceLang: "de", targetLang: "en", progress: 0.4 },
        { phase: "translated", sourceLang: "de", targetLang: "en", total: 2 },
      ],
    });
    await renderBar();

    fireEvent.click(screen.getByRole("button", { name: "Translate" }));
    await act(async () => {});
    expect(screen.getByRole("progressbar", { name: "Translation model download" })).not.toHaveAttribute("aria-valuenow");

    await act(async () => {
      await vi.advanceTimersByTimeAsync(PAGE_TRANSLATION_POLL_MS);
    });
    expect(screen.getByRole("progressbar", { name: "Translation model download" })).toHaveAttribute("aria-valuenow", "40");

    await act(async () => {
      await vi.advanceTimersByTimeAsync(PAGE_TRANSLATION_POLL_MS);
    });
    expect(screen.queryByRole("progressbar")).toBeNull();
    expect(screen.getByTestId("browser-translate-bar")).toHaveAttribute("data-phase", "translated");
    expect(ops()).toEqual(["detect", "translate", "status", "status"]);
  });

  it("shows the typed model state, not the engine's message, when the pair's translator cannot be created", async () => {
    answer({
      detect: [{ phase: "idle", sourceLang: "de" }],
      translate: [{ phase: "unavailable", reason: "model", sourceLang: "de", targetLang: "en" }],
    });
    await renderBar();

    fireEvent.click(screen.getByRole("button", { name: "Translate" }));
    await act(async () => {});

    expect(screen.getByTestId("browser-translate-bar")).toHaveAttribute("data-reason", "model");
    expect(screen.getByTestId("browser-translate-status")).not.toHaveTextContent("Unable to create translator");
    expect(fetchSpy).not.toHaveBeenCalled();
  });

  it("offers the original page again when a translation stops partway", async () => {
    answer({
      detect: [{ phase: "idle", sourceLang: "de" }],
      translate: [{ phase: "failed", sourceLang: "de", restorable: true, message: "engine detail" }],
      restore: [{ phase: "idle", sourceLang: "de" }],
    });
    await renderBar();

    fireEvent.click(screen.getByRole("button", { name: "Translate" }));
    await act(async () => {});
    const status = screen.getByTestId("browser-translate-status");
    expect(status.querySelector(":scope > span")).toHaveTextContent("Translation stopped before the whole page was translated.");
    expect(status.querySelector(":scope > span")).not.toHaveTextContent("engine detail");
    expect(within(status).getByTestId("error-detail")).toHaveTextContent("engine detail");
    fireEvent.click(screen.getByRole("button", { name: "Show original" }));
    await act(async () => {});

    expect(ops()).toEqual(["detect", "translate", "restore"]);
  });

  it("waits for a restored tab's session and then detects, instead of failing BROWSER_NOT_FOUND for good", async () => {
    // A tab restored after a restart gets its session only when it is first shown; a bar opened
    // before that used to ask the missing session once and stay failed with Translate disabled.
    const session = { exists: false };
    answerOnceSessionExists(session);
    const props = { browserId: "b1", url: "https://de.example/katze", loading: false, onClose: vi.fn() };
    const { rerender } = render(<BrowserTranslateBar {...props} sessionReady={false} />);
    await act(async () => {});
    expect(page.runPageTranslation).not.toHaveBeenCalled();
    expect(screen.getByRole("button", { name: "Translate" })).toBeDisabled();

    session.exists = true;
    rerender(<BrowserTranslateBar {...props} sessionReady />);
    await act(async () => {});

    expect(ops()).toEqual(["detect"]);
    expect(screen.getByTestId("browser-translate-status")).toHaveTextContent("This page is in German.");
    expect(screen.getByRole("button", { name: "Translate" })).toBeEnabled();
  });

  it("detects again when a load ends, so a session that arrived after the bar opened recovers", async () => {
    const session = { exists: false };
    answerOnceSessionExists(session);
    const props = { browserId: "b1", url: "https://de.example/katze", sessionReady: true, onClose: vi.fn() };
    const { rerender } = render(<BrowserTranslateBar {...props} loading />);
    await act(async () => {});
    const status = screen.getByTestId("browser-translate-status");
    expect(status.querySelector(":scope > span")).toHaveTextContent("Translation failed: This tab is no longer open.");
    expect(status.querySelector(":scope > span")).not.toHaveTextContent("BROWSER_NOT_FOUND");
    expect(within(status).getByTestId("error-detail")).toHaveTextContent("BROWSER_NOT_FOUND");

    session.exists = true;
    rerender(<BrowserTranslateBar {...props} loading={false} />);
    await act(async () => {});

    expect(ops()).toEqual(["detect", "detect"]);
    expect(screen.getByTestId("browser-translate-status")).toHaveTextContent("This page is in German.");
    expect(screen.getByRole("button", { name: "Translate" })).toBeEnabled();
  });

  it("waits for a session still being created instead of flashing BROWSER_NOT_FOUND, then detects", async () => {
    // Windows GUI QA r4 (todo 34): an on-screen tab restored at launch is created while its pane
    // already reports the session ready; a bar opened then showed "Translation failed:
    // BROWSER_NOT_FOUND" until the page's load ended.
    const session = { exists: false };
    answerOnceSessionExists(session);
    let created = () => {};
    const opening = new Promise<void>((resolve) => {
      created = resolve;
    });
    hydration.browserSessionOpening.mockImplementation((browserId) => (browserId === "b1" && !session.exists ? opening : undefined));
    await renderBar();

    expect(hydration.browserSessionOpening).toHaveBeenCalledWith("b1");
    expect(screen.getByTestId("browser-translate-status")).toHaveTextContent("Checking this page");
    expect(screen.getByTestId("browser-translate-status")).not.toHaveTextContent("BROWSER_NOT_FOUND");

    session.exists = true;
    await act(async () => {
      created();
      await opening;
    });
    await act(async () => {});

    expect(ops()).toEqual(["detect", "detect"]);
    expect(screen.getByTestId("browser-translate-status")).toHaveTextContent("This page is in German.");
  });

  it("drops the previous page's failure as soon as the page changes", async () => {
    page.runPageTranslation.mockRejectedValueOnce({ code: "INTERNAL_ERROR", message: "boom" });
    const bar = (url: string) => <BrowserTranslateBar browserId="b1" url={url} loading={false} sessionReady onClose={vi.fn()} />;
    const view = render(bar("https://example.de/a"));
    expect(await screen.findByText(/Translation failed/)).toBeInTheDocument();

    page.runPageTranslation.mockReturnValueOnce(new Promise(() => undefined));
    view.rerender(bar("https://example.de/b"));
    expect(screen.queryByText(/Translation failed/)).toBeNull();
  });

  it("closes from its close button", async () => {
    answer({ detect: [{ phase: "idle", sourceLang: "de" }] });
    const { onClose } = await renderBar();

    fireEvent.click(screen.getByRole("button", { name: "Close translate bar" }));

    expect(onClose).toHaveBeenCalledTimes(1);
  });
});
