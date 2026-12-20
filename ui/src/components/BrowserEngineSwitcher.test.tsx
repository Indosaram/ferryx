import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { TabEngineChoice } from "../lib/browserEngineFallback";
import type { NativeMenuEntry } from "../lib/nativeMenu";
import { BrowserEngineSwitcher } from "./BrowserEngineSwitcher";

const engine = vi.hoisted(() => ({
  getTabEngineChoice: vi.fn(),
  setSiteEnginePin: vi.fn(async () => undefined),
  forgetSiteEnginePin: vi.fn(async () => undefined),
}));
const menu = vi.hoisted(() => ({
  openNativePopupMenu: vi.fn(),
  items: [] as NativeMenuEntry[],
  choose: null as ((id: string) => void) | null,
}));

vi.mock("../lib/browserEngineFallback", () => engine);
vi.mock("../lib/nativeMenu", () => ({ openNativePopupMenu: menu.openNativePopupMenu }));

const chromiumTab: TabEngineChoice = { engine: "chromium", popup: false, site: "video.test", siteEngine: null, tabEngine: null };

function item(label: string) {
  const found = menu.items.find((entry) => entry.kind === "item" && entry.label === label);
  if (!found || found.kind !== "item") throw new Error(`no menu item ${label}`);
  return found;
}

/** Picks a menu entry by id, as the native popup menu would; the menu must be open. */
function choose(id: string) {
  if (!menu.choose) throw new Error("the engine menu is not open");
  menu.choose(id);
}

async function openMenu(choice: TabEngineChoice, onSwitch = vi.fn(async () => undefined)) {
  engine.getTabEngineChoice.mockResolvedValue(choice);
  render(<BrowserEngineSwitcher browserId="b1" engine={choice.engine} onSwitch={onSwitch} />);
  fireEvent.click(screen.getByTestId("browser-engine-switcher"));
  await vi.waitFor(() => expect(menu.choose).not.toBeNull());
  return onSwitch;
}

describe("BrowserEngineSwitcher", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    menu.items = [];
    menu.choose = null;
    menu.openNativePopupMenu.mockImplementation(async (_command: string, items: NativeMenuEntry[], _at: unknown, onAction: (id: string) => void) => {
      menu.items = items;
      menu.choose = onAction;
      return () => undefined;
    });
  });
  afterEach(cleanup);

  it("names the engine drawing the tab", () => {
    render(<BrowserEngineSwitcher browserId="b1" engine="system" onSwitch={vi.fn(async () => undefined)} />);
    expect(screen.getByRole("button", { name: "Browser engine: System engine. Change engine" })).toHaveAttribute("data-engine", "system");
  });

  it("moves a Chromium tab to the system engine for this tab only", async () => {
    const onSwitch = await openMenu(chromiumTab);
    expect(item("Use Chromium for this tab").enabled).toBe(false);
    choose(item("Use the system engine for this tab").id);
    expect(onSwitch).toHaveBeenCalledWith("system", "tab");
  });

  it("moves a system tab back to Chromium", async () => {
    const onSwitch = await openMenu({ ...chromiumTab, engine: "system", tabEngine: "system" });
    choose(item("Use Chromium for this tab").id);
    expect(onSwitch).toHaveBeenCalledWith("chromium", "tab");
  });

  it("keeps a site's engine, reopening the tab only when it is on the other engine", async () => {
    const onSwitch = await openMenu(chromiumTab);
    choose(item("Always open video.test in the system engine").id);
    expect(onSwitch).toHaveBeenCalledWith("system", "site");
    menu.choose = null;
    cleanup();
    const unchanged = await openMenu({ ...chromiumTab, siteEngine: "system" });
    choose(item("Always open video.test in Chromium").id);
    expect(engine.setSiteEnginePin).toHaveBeenCalledWith("video.test", "chromium");
    expect(unchanged).not.toHaveBeenCalled();
  });

  it("never offers Chromium to a popup", async () => {
    const onSwitch = await openMenu({ ...chromiumTab, engine: "system", popup: true });
    expect(item("Use Chromium for this tab").enabled).toBe(false);
    expect(item("Always open video.test in Chromium").enabled).toBe(false);
    expect(item("Popups stay on the system engine").enabled).toBe(false);
    expect(onSwitch).not.toHaveBeenCalled();
  });

  it("forgets a site's engine choice", async () => {
    await openMenu({ ...chromiumTab, engine: "system", siteEngine: "system" });
    choose(item("Forget the engine choice for video.test").id);
    expect(engine.forgetSiteEnginePin).toHaveBeenCalledWith("video.test");
  });

  it("opens the menu so it ends inside the window under a button at the right edge", async () => {
    const width = window.innerWidth;
    const rect = { left: width - 60, right: width - 4, top: 10, bottom: 34, width: 56, height: 24, x: width - 60, y: 10 };
    const spy = vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockReturnValue({ ...rect, toJSON: () => rect } as DOMRect);
    await openMenu(chromiumTab);
    const at = menu.openNativePopupMenu.mock.calls[0][2] as { x: number; y: number };
    const longest = Math.max(...menu.items.map((entry) => (entry.kind === "item" ? entry.label.length : 0)));
    expect(at.y).toBe(34);
    expect(at.x).toBeGreaterThanOrEqual(0);
    // The menu's right edge lines up with the button's, not the window's right edge or beyond.
    expect(at.x + Math.ceil(longest * 7.5) + 64).toBeLessThanOrEqual(width - 4);
    spy.mockRestore();
  });

  it("shows the host's refusal code when a switch fails", async () => {
    await openMenu({ ...chromiumTab, engine: "system" }, vi.fn(async () => Promise.reject({ code: "INVALID_ARGUMENT" })));
    choose(item("Use Chromium for this tab").id);
    expect(await screen.findByTestId("browser-engine-switch-error")).toHaveAttribute("data-error-code", "INVALID_ARGUMENT");
  });
});
