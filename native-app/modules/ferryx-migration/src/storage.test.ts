import { UpgradeStorage } from "./storage";
import type { StoreEntry } from "./store";
import { createStoredThemeStorage } from "./themeStorage";

const APPEARANCE = "ferryx.settings.appearance";
const dusk = { version: 1, id: "dusk", name: "Dusk", appearance: "dark", colors: { canvas: "#101020", text: "#f0f0f0" } };

function open(stored?: unknown) {
  const written: StoreEntry[][] = [];
  const store = {
    upgradeStoreRecord: jest.fn(async (entries: StoreEntry[]) => {
      written.push(entries);
    }),
  };
  const entries = stored === undefined ? [] : [{ key: APPEARANCE, value: JSON.stringify(stored) }];
  const storage = new UpgradeStorage(store, entries);
  return { storage, store, written, themes: createStoredThemeStorage(storage) };
}

it("shows a change at once and writes changes in order, also after a failure", async () => {
  const { storage, store, written } = open();
  store.upgradeStoreRecord.mockRejectedValueOnce(new Error("full"));
  const first = storage.set({ a: "1", b: "1" });
  const second = storage.set({ a: null, b: "2" });
  expect([storage.get("a"), storage.get("b")]).toEqual([null, "2"]);
  await expect(first).rejects.toThrow("full");
  await second;
  expect(written).toEqual([[{ key: "a", value: undefined }, { key: "b", value: "2" }]]);
});

it("does not show a change that could not be stored", async () => {
  const { storage, store } = open();
  await storage.set({ a: "1" });
  store.upgradeStoreRecord.mockRejectedValueOnce(new Error("full"));
  await expect(storage.set({ a: "2", b: "2" })).rejects.toThrow("full");
  expect([storage.get("a"), storage.get("b")]).toEqual(["1", null]);
});

it("reads the theme the previous app stored", () => {
  expect(open().themes.read()).toBeNull();
  expect(open([]).themes.read()).toBeNull();
  expect(open({ theme: "charcoal", customThemes: [dusk], activeCustomThemeId: "dusk" }).themes.read())
    .toMatchObject({ mode: "dark", document: { id: "dusk", name: "Dusk" } });
  expect(open({ theme: "system", customThemes: [{ id: "bad" }], activeCustomThemeId: "bad" }).themes.read())
    .toEqual({ mode: "system", document: null });
});

it("changes only what the user chose and keeps the rest for the previous app", () => {
  const before = { theme: "charcoal", customThemes: [dusk], activeCustomThemeId: "dusk", themeHalves: { light: "a" }, appearanceContrast: 7 };
  const { storage, themes } = open(before);
  const stored = () => JSON.parse(storage.get(APPEARANCE)!) as unknown;
  const current = themes.read()!;
  themes.write(current);
  expect(stored()).toEqual(before);
  const dawn = { ...current.document!, id: "dawn", name: "Dawn" };
  themes.write({ mode: "dark", document: dawn });
  expect(stored()).toMatchObject({ theme: "charcoal", activeCustomThemeId: "dawn", customThemes: [dusk, { id: "dawn" }] });
  expect(themes.read()).toEqual({ mode: "dark", document: dawn });
  themes.write(current);
  themes.write({ mode: "light", document: null });
  expect(stored()).toEqual({ theme: "light", customThemes: [dusk, { ...dawn }], activeCustomThemeId: null, appearanceContrast: 7 });
  expect(themes.read()).toEqual({ mode: "light", document: null });
});
