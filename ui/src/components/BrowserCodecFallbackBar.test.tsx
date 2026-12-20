import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { BrowserMediaUnsupported } from "../lib/browserEngineFallback";
import { BrowserCodecFallbackBar } from "./BrowserCodecFallbackBar";

const media = vi.hoisted(() => ({
  listener: null as ((report: BrowserMediaUnsupported) => void) | null,
  onBrowserMediaUnsupported: vi.fn(),
}));

vi.mock("../lib/browserEngineFallback", () => ({
  onBrowserMediaUnsupported: media.onBrowserMediaUnsupported,
}));

const PAGE = "https://video.test/watch";

async function renderBar(props: { chromium?: boolean; onOpenInSystemEngine?: () => Promise<void> } = {}) {
  const onOpenInSystemEngine = props.onOpenInSystemEngine ?? vi.fn(async () => undefined);
  const bar = (url: string) => (
    <BrowserCodecFallbackBar browserId="b1" url={url} chromium={props.chromium ?? true} onOpenInSystemEngine={onOpenInSystemEngine} />
  );
  const view = render(bar(PAGE));
  await vi.waitFor(() => expect(media.listener).not.toBeNull());
  return { ...view, onOpenInSystemEngine, navigate: (url: string) => view.rerender(bar(url)) };
}

describe("BrowserCodecFallbackBar", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    media.listener = null;
    media.onBrowserMediaUnsupported.mockImplementation(async (listener: (report: BrowserMediaUnsupported) => void) => {
      media.listener = listener;
      return () => undefined;
    });
  });
  afterEach(cleanup);

  it("offers the system engine for its own tab's unplayable media only", async () => {
    await renderBar();
    act(() => media.listener?.({ browserId: "b2", kind: "decode" }));
    expect(screen.queryByTestId("browser-codec-fallback")).toBeNull();
    act(() => media.listener?.({ browserId: "b1", kind: "drm" }));
    expect(screen.getByTestId("browser-codec-fallback")).toHaveTextContent("Widevine");
    fireEvent.click(screen.getByRole("button", { name: "Dismiss media notice" }));
    expect(screen.queryByTestId("browser-codec-fallback")).toBeNull();
  });

  it("opens the page in the system engine and hides once it did", async () => {
    const { onOpenInSystemEngine } = await renderBar();
    act(() => media.listener?.({ browserId: "b1", kind: "decode" }));
    expect(screen.getByTestId("browser-codec-fallback")).toHaveTextContent("H.264");
    fireEvent.click(screen.getByRole("button", { name: "Open this page in the system engine" }));
    expect(onOpenInSystemEngine).toHaveBeenCalledTimes(1);
    await vi.waitFor(() => expect(screen.queryByTestId("browser-codec-fallback")).toBeNull());
  });

  it("pins and reloads on a single click, with no confirmation step", async () => {
    const { onOpenInSystemEngine } = await renderBar();
    act(() => media.listener?.({ browserId: "b1", kind: "decode" }));
    const button = screen.getByRole("button", { name: "Open this page in the system engine" });
    // One click pins the site and reloads it on the system engine: the handler runs once and the
    // bar goes away as the tab switches engines; there is no second confirm click.
    fireEvent.click(button);
    await vi.waitFor(() => expect(screen.queryByTestId("browser-codec-fallback")).toBeNull());
    expect(onOpenInSystemEngine).toHaveBeenCalledTimes(1);
  });

  it("says so when the switch fails and keeps the offer", async () => {
    await renderBar({ onOpenInSystemEngine: vi.fn(async () => Promise.reject(new Error("closed"))) });
    act(() => media.listener?.({ browserId: "b1", kind: "decode" }));
    fireEvent.click(screen.getByRole("button", { name: "Open this page in the system engine" }));
    expect(await screen.findByText("Could not switch this page to the system engine.")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Open this page in the system engine" })).not.toBeDisabled();
  });

  it("stays hidden on a system-engine tab", async () => {
    await renderBar({ chromium: false });
    act(() => media.listener?.({ browserId: "b1", kind: "decode" }));
    expect(screen.queryByTestId("browser-codec-fallback")).toBeNull();
  });

  it("drops the report once the tab moves to another page, and offers again for that page's own media", async () => {
    const { navigate } = await renderBar();
    act(() => media.listener?.({ browserId: "b1", kind: "decode" }));
    expect(screen.getByTestId("browser-codec-fallback")).toBeInTheDocument();

    act(() => navigate("https://de.wikipedia.org/wiki/Hauskatze"));
    expect(screen.queryByTestId("browser-codec-fallback")).toBeNull();

    act(() => media.listener?.({ browserId: "b1", kind: "decode" }));
    expect(screen.getByTestId("browser-codec-fallback")).toBeInTheDocument();
  });
});
