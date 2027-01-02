import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { getThemeDraftPreview, clearThemeDraftPreview } from "../../lib/appearanceSettings";
import type { ThemeDocumentV1 } from "../../lib/themeDocument";

const store = vi.hoisted(() => ({
  load: vi.fn(),
  reset: vi.fn(),
}));

vi.mock("../../lib/t3ThemeStore", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../lib/t3ThemeStore")>();
  return { ...actual, loadT3StoreCatalog: store.load };
});

import { T3ThemeStoreSection } from "./T3ThemeStoreSection";

function doc(id: string, name: string): ThemeDocumentV1 {
  return {
    version: 1,
    id,
    name,
    appearance: "dark",
    colors: { canvas: "#101214" },
  };
}

function theme(id: string, name: string, author: string | null) {
  return {
    id,
    name,
    author,
    sourcePath: id,
    description: null,
    base: "dark" as const,
    addedAt: 0,
    swatches: ["#101214"],
    doc: doc(id, name),
  };
}

describe("T3ThemeStoreSection", () => {
  beforeEach(() => {
    store.load.mockReset();
    store.reset.mockReset();
  });

  afterEach(() => { cleanup(); clearThemeDraftPreview(); });

  it("loads the store on Browse and installs a theme on click", async () => {
    store.load.mockResolvedValue({
      ok: true,
      skipped: 0,
      themes: [theme("basalt-shore", "Basalt Shore", "ada"), theme("ember-ash", "Ember Ash", "bo")],
    });
    const onInstallThemes = vi.fn();
    render(<T3ThemeStoreSection onInstallThemes={onInstallThemes} />);

    fireEvent.click(screen.getByRole("button", { name: /browse/i }));

    expect(await screen.findByText("Basalt Shore")).toBeTruthy();
    expect(screen.getByText(/ada · dark/)).toBeTruthy();

    const rows = screen.getAllByRole("button", { name: /install/i });
    fireEvent.click(rows[1]);

    expect(onInstallThemes).toHaveBeenCalledTimes(1);
    const [docs] = onInstallThemes.mock.calls[0];
    expect(docs).toHaveLength(1);
    expect(docs[0].id).toBe("ember-ash");
    expect(await screen.findByText(/Installed Ember Ash/)).toBeTruthy();
  });

  it("derives badges from getT3StoreThemeStatus: active supersedes installed", async () => {
    store.load.mockResolvedValue({ ok: true, skipped: 0, themes: [
      theme("on", "On", "ada"), theme("kept", "Kept", "ada"), theme("new", "New", "ada"),
    ] });
    render(<T3ThemeStoreSection activeThemeId="on" installedIds={new Set(["on", "kept"])} onInstallThemes={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: /browse/i }));
    const row = (name: string) => screen.getByText(name).closest("li")!;
    await screen.findByText("On");
    expect(row("On").textContent).toContain("Active");
    expect(row("On").textContent).not.toContain("Installed");
    expect(row("Kept").textContent).toContain("Installed");
    expect(row("Kept").textContent).not.toContain("Active");
    expect(row("New").textContent).not.toMatch(/Active|Installed/);
  });

  it("shows status and both appearances, previews on hover/focus, and rolls back", async () => {
    const dual = theme("dual", "Dual", "ada");
    dual.doc.variants = { light: {} };
    store.load.mockResolvedValue({ ok: true, skipped: 0, themes: [dual] });
    const { unmount } = render(<T3ThemeStoreSection activeThemeId="dual" installedIds={["dual"]} onInstallThemes={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: /browse/i }));
    await screen.findByText("Dual");
    expect(screen.getByText("Active")).toBeTruthy();
    expect(screen.queryByText("Installed")).toBeNull();
    const light = screen.getByRole("button", { name: "Use Dual (light)" });
    const dark = screen.getByRole("button", { name: "Use Dual (dark)" });
    fireEvent.mouseEnter(light.closest("li")!);
    expect(getThemeDraftPreview()?.doc.id).toBe("dual");
    fireEvent.mouseLeave(light.closest("li")!);
    expect(getThemeDraftPreview()).toBeNull();
    fireEvent.focus(light);
    fireEvent.click(light);
    expect(getThemeDraftPreview()?.appearance).toBe("light");
    fireEvent.blur(light, { relatedTarget: dark });
    expect(getThemeDraftPreview()).not.toBeNull();
    fireEvent.blur(dark);
    expect(getThemeDraftPreview()).toBeNull();
    fireEvent.focus(dark);
    unmount();
    expect(getThemeDraftPreview()).toBeNull();
  });

  it("filters the loaded catalog by query", async () => {
    store.load.mockResolvedValue({
      ok: true,
      skipped: 0,
      themes: [theme("basalt-shore", "Basalt Shore", "ada"), theme("ember-ash", "Ember Ash", "bo")],
    });
    render(<T3ThemeStoreSection onInstallThemes={vi.fn()} />);

    fireEvent.click(screen.getByRole("button", { name: /browse/i }));
    await screen.findByText("Basalt Shore");

    fireEvent.change(screen.getByRole("textbox"), { target: { value: "ember" } });

    await waitFor(() => expect(screen.queryByText("Basalt Shore")).toBeNull());
    expect(screen.getByText("Ember Ash")).toBeTruthy();
  });

  it("reports a load failure instead of an empty list", async () => {
    store.load.mockResolvedValue({
      ok: false,
      error: { code: "network", message: "Could not reach the t3code theme store: TypeError: Failed to fetch" },
    });
    render(<T3ThemeStoreSection onInstallThemes={vi.fn()} />);

    fireEvent.click(screen.getByRole("button", { name: /browse/i }));

    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("Could not reach the t3code theme store. Check your connection and try again.");
    expect(screen.getByTestId("error-detail").textContent).toContain("Failed to fetch");
  });

  it("surfaces how many store themes were skipped", async () => {
    store.load.mockResolvedValue({
      ok: true,
      skipped: 3,
      themes: [theme("basalt-shore", "Basalt Shore", "ada")],
    });
    render(<T3ThemeStoreSection onInstallThemes={vi.fn()} />);

    fireEvent.click(screen.getByRole("button", { name: /browse/i }));

    expect(await screen.findByText(/1 themes; 3 could not be imported/)).toBeTruthy();
  });
});
