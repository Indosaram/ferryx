import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { CodecPinnedSitesGroup } from "./CodecPinnedSitesGroup";
import type { SiteEngine, SiteEnginePin } from "../../lib/browserEngineFallback";

const pins = vi.hoisted(() => ({
  listSiteEnginePins: vi.fn(),
  forgetSiteEnginePin: vi.fn(),
  setSiteEnginePin: vi.fn(),
  onSiteEnginePinsChanged: vi.fn(),
  listener: null as (() => void) | null,
}));

vi.mock("../../lib/browserEngineFallback", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../lib/browserEngineFallback")>()),
  ...pins,
}));

const initial: SiteEnginePin[] = [
  { host: "video.test", engine: "system" },
  { host: "music.test", engine: "system" },
];

function fakeStore(start: SiteEnginePin[]) {
  let list = start;
  pins.listSiteEnginePins.mockImplementation(async () => list);
  pins.forgetSiteEnginePin.mockImplementation(async (host: string) => {
    list = list.filter((pin) => pin.host !== host);
  });
  pins.setSiteEnginePin.mockImplementation(async (host: string, engine: SiteEngine) => {
    list = [...list.filter((pin) => pin.host !== host), { host, engine }];
  });
  return { replace: (next: SiteEnginePin[]) => { list = next; } };
}

describe("CodecPinnedSitesGroup (site engines manager)", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    pins.listener = null;
    pins.onSiteEnginePinsChanged.mockImplementation(async (listener: () => void) => {
      pins.listener = listener;
      return () => undefined;
    });
  });
  afterEach(cleanup);

  it("lists each site with its engine and a remove control", async () => {
    fakeStore([...initial, { host: "app.test", engine: "chromium" }]);
    render(<CodecPinnedSitesGroup />);
    expect(await screen.findByText("video.test")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Remove music.test" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Open video.test in Chromium" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Open app.test in the system engine" })).toBeInTheDocument();
  });

  it("removes a site so it opens on Chromium again", async () => {
    fakeStore(initial);
    render(<CodecPinnedSitesGroup />);
    fireEvent.click(await screen.findByRole("button", { name: "Remove video.test" }));
    expect(pins.forgetSiteEnginePin).toHaveBeenCalledWith("video.test");
    await vi.waitFor(() => expect(screen.queryByText("video.test")).toBeNull());
    expect(screen.getByText("music.test")).toBeInTheDocument();
  });

  it("forces a listed site onto the other engine", async () => {
    fakeStore(initial);
    render(<CodecPinnedSitesGroup />);
    fireEvent.click(await screen.findByRole("button", { name: "Open video.test in Chromium" }));
    expect(pins.setSiteEnginePin).toHaveBeenCalledWith("video.test", "chromium");
    expect(await screen.findByRole("button", { name: "Open video.test in the system engine" })).toBeInTheDocument();
  });

  it("adds a site on the engine the user picks", async () => {
    fakeStore([]);
    render(<CodecPinnedSitesGroup />);
    await screen.findByTestId("codec-pins-empty");
    fireEvent.change(screen.getByRole("textbox", { name: "Site to add" }), { target: { value: " news.test " } });
    fireEvent.click(screen.getByRole("button", { name: "Add as Chromium" }));
    expect(pins.setSiteEnginePin).toHaveBeenCalledWith("news.test", "chromium");
    expect(await screen.findByText("news.test")).toBeInTheDocument();
    expect(screen.getByRole("textbox", { name: "Site to add" })).toHaveValue("");
  });

  it("refreshes when a site's engine is kept or forgotten elsewhere", async () => {
    const store = fakeStore(initial);
    render(<CodecPinnedSitesGroup />);
    expect(await screen.findByText("video.test")).toBeInTheDocument();
    store.replace([]);
    pins.listener?.();
    await vi.waitFor(() => expect(screen.getByTestId("codec-pins-empty")).toBeInTheDocument());
  });

  it("shows the structured error code when the list cannot be read", async () => {
    pins.listSiteEnginePins.mockRejectedValue({ code: "IO_ERROR", message: "disk" });
    render(<CodecPinnedSitesGroup />);
    expect(await screen.findByRole("alert")).toHaveTextContent("IO_ERROR");
  });

  it("shows the structured error code when a site cannot be kept", async () => {
    fakeStore([]);
    pins.setSiteEnginePin.mockRejectedValue({ code: "INVALID_ARGUMENT", message: "not http" });
    render(<CodecPinnedSitesGroup />);
    await screen.findByTestId("codec-pins-empty");
    fireEvent.change(screen.getByRole("textbox", { name: "Site to add" }), { target: { value: "file:///x" } });
    fireEvent.click(screen.getByRole("button", { name: "Add as system engine" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("INVALID_ARGUMENT");
  });
});
