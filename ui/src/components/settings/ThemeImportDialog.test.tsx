import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { toast } from "sonner";
import { afterEach, describe, expect, it, vi } from "vitest";
import { setPublishedEnvironmentThemes } from "../../lib/appearanceSettings";
import { getStandardThemeColors, themeDefinitionToDocument } from "../../lib/themePalettes";
import { ThemeImportDialog } from "./ThemeImportDialog";

afterEach(() => { cleanup(); setPublishedEnvironmentThemes([]); vi.unstubAllGlobals(); });

function paste(raw: unknown, ids: string[] = []) {
  const onImport = vi.fn();
  render(<ThemeImportDialog open onOpenChange={vi.fn()} installedThemes={ids.map((id) => ({ id, name: id }))} onImport={onImport} />);
  fireEvent.change(screen.getByLabelText("Paste theme JSON or VS Code JSONC"), { target: { value: JSON.stringify(raw) } });
  return onImport;
}

describe("ThemeImportDialog canonical import", () => {
  it("keeps both full-length IDs/names within the v1 limits across repeated collisions", () => {
    const id = "a".repeat(48);
    const onImport = paste({ version: 1, id, name: id, appearance: "dark", colors: getStandardThemeColors("dark") }, [id, `${"a".repeat(46)}-2`]);
    fireEvent.click(screen.getByRole("button", { name: "Keep both" }));
    const doc = onImport.mock.calls[0][0];
    expect(doc.id).toBe(`${"a".repeat(46)}-3`);
    expect(doc.id).toMatch(/^[a-z0-9][a-z0-9-]{0,47}$/);
    expect(doc.name.length).toBeLessThanOrEqual(48);
  });

  it("does not allow replacing curated IDs through legacy compatibility input", () => {
    const onImport = paste({ version: 1, id: "t3-chat", name: "Imported", base: "dark", tokens: { "--background": "black" } });
    expect(screen.getByRole("button", { name: "Replace existing" })).toBeDisabled();
    fireEvent.click(screen.getByRole("button", { name: "Keep both" }));
    expect(onImport.mock.calls[0][0].id).toBe("t3-chat-2");
  });

  it("checks published themes even when installedThemes omits them", () => {
    const doc = themeDefinitionToDocument({ id: "published", label: "Published", appearance: "dark", colors: getStandardThemeColors("dark") });
    setPublishedEnvironmentThemes([{ doc, hasBackground: false }]);
    const onImport = paste({ version: 1, id: doc.id, name: doc.name, appearance: "dark", colors: getStandardThemeColors("dark") });
    fireEvent.click(screen.getByRole("button", { name: "Keep both" }));
    expect(onImport.mock.calls[0][0].id).toBe("published-2");
  });

  it.each([
    { name: "Shorthand", appearance: "dark", canvas: "black", accent: "blue" },
    { name: "VS Code", colors: { "editor.background": "black" } },
  ])("accepts supported shorthand and VS Code formats", (raw) => {
    const onImport = paste(raw);
    fireEvent.click(screen.getByRole("button", { name: "Import & activate" }));
    expect(onImport).toHaveBeenCalledOnce();
  });

  it.each(["drop", "choose"])("imports the actual file contents through %s", async (method) => {
    const onImport = vi.fn();
    const onOpenChange = vi.fn();
    render(<ThemeImportDialog open onOpenChange={onOpenChange} installedThemes={[]} onImport={onImport} />);
    const text = JSON.stringify({ name: "File theme", appearance: "dark", canvas: "#121212", accent: "#aaaaee" });
    const file = new File([text], "file-theme.json", { type: "application/json" });
    // jsdom File lacks Blob.text(); supply just the file I/O boundary, not the parser.
    Object.defineProperty(file, "text", { value: async () => text });
    if (method === "drop") {
      const zone = screen.getByText("Drop a .json or .jsonc theme file here").parentElement!;
      expect(fireEvent.dragOver(zone)).toBe(false);
      expect(fireEvent.drop(zone, { dataTransfer: { files: [file] } })).toBe(false);
    } else {
      const input = screen.getByLabelText("Choose theme JSON or VS Code theme file");
      const choose = vi.spyOn(input, "click");
      fireEvent.click(screen.getByRole("button", { name: "Choose file" }));
      expect(choose).toHaveBeenCalledOnce();
      fireEvent.change(input, { target: { files: [file] } });
      expect(input).toHaveValue("");
    }
    fireEvent.click(await screen.findByRole("button", { name: "Import & activate" }));
    expect(onImport).toHaveBeenCalledWith(expect.objectContaining({ id: "file-theme" }));
    expect(onOpenChange).toHaveBeenCalledWith(false);
    expect(screen.getByLabelText("Paste theme JSON or VS Code JSONC")).toHaveValue("");
  });

  it.each([
    '{"name":"Pasted","appearance":"dark","canvas":"#121212","accent":"#aaaaee"}',
    '{\n// JSONC comment\n"name":"Pasted", "colors":{"editor.background":"#121212",},\n}',
  ])("parses pasted JSON and JSONC through the textarea", (text) => {
    const onImport = vi.fn();
    render(<ThemeImportDialog open onOpenChange={vi.fn()} installedThemes={[]} onImport={onImport} />);
    fireEvent.change(screen.getByLabelText("Paste theme JSON or VS Code JSONC"), { target: { value: text } });
    fireEvent.click(screen.getByRole("button", { name: "Import & activate" }));
    expect(onImport).toHaveBeenCalledOnce();
    expect(onImport.mock.calls[0][0].id).toBe("pasted");
  });

  it.each([
    ["VS Code", { name: "밤 Night", colors: { "editor.background": "#121212" } }],
    ["id-less T3 Code", { version: 1, name: "밤 Night", appearance: "dark", colors: { canvas: "#121212" } }],
  ])("replaces a %s theme installed under the id its mixed-script name used to get", (_format, raw) => {
    const onImport = vi.fn();
    render(<ThemeImportDialog open onOpenChange={vi.fn()} installedThemes={[{ id: "night", name: "밤 Night" }]} onImport={onImport} />);
    fireEvent.change(screen.getByLabelText("Paste theme JSON or VS Code JSONC"), { target: { value: JSON.stringify(raw) } });
    fireEvent.click(screen.getByRole("button", { name: "Replace existing" }));
    expect(onImport).toHaveBeenCalledWith(expect.objectContaining({ id: "night", name: "밤 Night" }));
  });

  it("does not take over another theme that only shares the earlier id", () => {
    const onImport = vi.fn();
    render(<ThemeImportDialog open onOpenChange={vi.fn()} installedThemes={[{ id: "night", name: "Night" }]} onImport={onImport} />);
    fireEvent.change(screen.getByLabelText("Paste theme JSON or VS Code JSONC"), {
      target: { value: JSON.stringify({ name: "밤 Night", colors: { "editor.background": "#121212" } }) },
    });
    fireEvent.click(screen.getByRole("button", { name: "Import & activate" }));
    expect(onImport.mock.calls[0][0].id).not.toBe("night");
  });

  it("refuses several unrelated theme files instead of importing only the first", async () => {
    const onImport = vi.fn();
    render(<ThemeImportDialog open onOpenChange={vi.fn()} installedThemes={[]} onImport={onImport} />);
    const themeFile = (name: string, appearance: string) => {
      const text = JSON.stringify({ name, appearance, canvas: appearance === "dark" ? "#121212" : "#fafafa", accent: "#5555ee" });
      const file = new File([text], `${name}.json`, { type: "application/json" });
      Object.defineProperty(file, "text", { value: async () => text });
      return file;
    };
    const input = screen.getByLabelText("Choose theme JSON or VS Code theme file");
    fireEvent.change(input, { target: { files: [themeFile("Dusk", "dark"), themeFile("Moss", "dark"), themeFile("Reef", "light")] } });
    await screen.findByRole("alert");
    expect(screen.queryByRole("button", { name: "Import & activate" })).toBeNull();
    expect(screen.queryByText(/^Loaded /)).toBeNull();

    fireEvent.change(input, { target: { files: [themeFile("Dusk Light", "light"), themeFile("Dusk Dark", "dark")] } });
    fireEvent.click(await screen.findByRole("button", { name: "Import & activate" }));
    expect(screen.queryByRole("alert")).toBeNull();
    expect(onImport).toHaveBeenCalledWith(expect.objectContaining({ name: "Dusk", variants: { light: expect.anything() } }));
  });

  it("reports a wallpaper that could not be saved after the dialog closed", async () => {
    vi.stubGlobal("indexedDB", { open: () => { throw new Error("storage denied"); } });
    const reported = new Promise<unknown>((resolve) => {
      vi.spyOn(toast, "error").mockImplementation((message) => { resolve(message); return "wallpaper"; });
    });
    const onImport = paste({ name: "Papered", appearance: "dark", canvas: "#121212", accent: "#aaaaee" });
    const wallpaper = new File(["png"], "papered.png", { type: "image/png" });
    fireEvent.change(screen.getByLabelText("Choose theme JSON or VS Code theme file"), { target: { files: [wallpaper] } });
    await screen.findByText("Wallpaper attached: papered.png");
    fireEvent.click(screen.getByRole("button", { name: "Import & activate" }));
    expect(onImport).toHaveBeenCalledOnce();
    expect(await reported).toContain("Papered");
  });

  it("replaces a user-owned collision without changing its identity", () => {
    const onImport = paste({ version: 1, id: "owned", name: "Replacement", appearance: "dark", colors: getStandardThemeColors("dark") }, ["owned"]);
    fireEvent.click(screen.getByRole("button", { name: "Replace existing" }));
    expect(onImport).toHaveBeenCalledWith(expect.objectContaining({ id: "owned", name: "Replacement" }));
  });

  it.each(["{broken", '{"version":1,"id":"bad id","name":"Invalid","appearance":"dark","colors":{"canvas":"#121212"}}'])("announces invalid input and never offers import", (text) => {
    const onImport = vi.fn();
    render(<ThemeImportDialog open onOpenChange={vi.fn()} installedThemes={[]} onImport={onImport} />);
    fireEvent.change(screen.getByLabelText("Paste theme JSON or VS Code JSONC"), { target: { value: text } });
    expect(screen.getByRole("alert").children.length).toBeGreaterThan(0);
    expect(screen.queryByRole("button", { name: "Import & activate" })).not.toBeInTheDocument();
    expect(onImport).not.toHaveBeenCalled();
  });
});
