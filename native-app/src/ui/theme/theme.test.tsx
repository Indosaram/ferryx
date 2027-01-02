import { act, renderHook } from "@testing-library/react-native";
import { NavigationBar } from "expo-navigation-bar";
import { setStatusBarStyle } from "expo-status-bar";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import type { ReactNode } from "react";
import { Appearance, Platform } from "react-native";

import { useStackOptions } from "../navigation";
import { sampleThemes } from "../gallery/sampleThemes";
import { parseAnyThemeImport, parseThemeColor, resolveDocumentRoles, themeColorsToFerryxTokens } from "./engine";
import { COLOR_TOKENS, contrast, DEFAULT_PALETTES, type Palette, themePalette } from "./palette";
import { createMemoryThemeStorage, type ThemeStorage } from "./storage";
import { THEME_IMPORT_ERROR, ThemeProvider, useTheme } from "./ThemeProvider";

jest.mock("expo-status-bar", () => ({ ...jest.requireActual("expo-status-bar"), setStatusBarStyle: jest.fn() }));

jest.mock("expo-navigation-bar", () => ({ NavigationBar: { setStyle: jest.fn() } }));

const names = Object.keys(COLOR_TOKENS) as (keyof typeof COLOR_TOKENS)[];
const [nightfall, paper, vscode, broken, unknownColor] = sampleThemes.map(sample => sample.source) as [string, string, string, string, string];

/** The phone colors of ui/src/index.css: the root palette, then what the remote client overrides. */
function webTokens(scheme: "dark" | "light"): Map<string, string> {
  const css = readFileSync(join(__dirname, "../../../../ui/src/index.css"), "utf8").replace(/\/\*[\s\S]*?\*\//g, "");
  const light = ':root[data-theme="light"]';
  const selectors = scheme === "dark" ? [":root", ".remote-app-root"] : [":root", ".remote-app-root", light, `${light} .remote-app-root`];
  const tokens = new Map<string, string>();
  const blocks = [...css.matchAll(/([^{}]+)\{([^{}]*)\}/g)];
  for (const selector of selectors) {
    for (const [, name, body] of blocks) {
      if (name?.trim() !== selector) continue;
      for (const [, token, value] of (body ?? "").matchAll(/(--[\w-]+)\s*:\s*([^;]+);/g)) tokens.set(token!, value!.trim());
    }
  }
  return tokens;
}

test.each(["dark", "light"] as const)("the %s colors are the phone colors of the current app", scheme => {
  const web = webTokens(scheme);
  for (const name of names) expect([name, DEFAULT_PALETTES[scheme][name]]).toEqual([name, web.get(COLOR_TOKENS[name])]);
});

test.each(["dark", "light"] as const)("the %s colors have enough contrast", scheme => {
  const colors = DEFAULT_PALETTES[scheme];
  const pairs: [keyof Palette, (keyof Palette)[], number][] = [
    ["text", ["screen", "surface", "raised", "control", "userBubble"], 4.5],
    ["textSecondary", ["screen", "surface", "raised", "control"], 4.5],
    ["textTertiary", ["screen", "surface"], 4.5],
    ["link", ["screen", "surface"], 4.5],
    ["code", ["screen", "surface"], 4.5],
    ["danger", ["screen", "surface"], 4.5],
    ["working", ["screen", "surface"], 4.5],
    ["warning", ["screen", "surface"], 4.5],
    ["success", ["screen", "surface"], 4.5],
    ["onPrimary", ["primary"], 4.5],
    ["onDanger", ["danger"], 4.5],
    ["inputBorder", ["screen"], 3],
  ];
  const weak = pairs.flatMap(([ink, fills, least]) =>
    fills.map(fill => ({ pair: `${ink} on ${fill}`, ratio: contrast(colors[ink], colors[fill]), least })).filter(({ ratio }) => ratio < least),
  );
  expect(weak).toEqual([]);
});

test.each([
  ["t3code shorthand", nightfall, "Nightfall", { screen: "#1a1b26", primary: "#7aa2f7" }],
  ["t3code v1", paper, "Paper and pine", { screen: "#f6f1e4", surface: "#fffaf0", text: "#22301f", primary: "#256b43", userBubble: "#e6ddc8" }],
  ["VS Code", vscode, "Tokyo Night Storm", { screen: "#24283b", text: "#c0caf5", primary: "#7aa2f7" }],
])("a %s file gets the colors the desktop app gives it", (_format, source, name, authored) => {
  const result = parseAnyThemeImport(source);
  if (!result.ok) throw new Error(JSON.stringify(result.errors));
  expect(result.doc.name).toBe(name);
  const colors = themePalette(result.doc, result.doc.appearance);
  expect(colors).toMatchObject(authored);
  const web = themeColorsToFerryxTokens(resolveDocumentRoles(result.doc, result.doc.appearance));
  for (const color of names) {
    const expected = parseThemeColor(web[COLOR_TOKENS[color]]!)!;
    const actual = parseThemeColor(colors[color])!;
    if (expected[3] === 1) expect([color, ...actual]).toEqual([color, ...expected]);
  }
});

function openTheme(storage: ThemeStorage = createMemoryThemeStorage()) {
  const wrapper = ({ children }: { children: ReactNode }) => <ThemeProvider storage={storage}>{children}</ThemeProvider>;
  return renderHook(useTheme, { wrapper });
}

test("an imported theme with both appearances follows the chosen one and survives a restart", async () => {
  const storage = createMemoryThemeStorage();
  const { result } = await openTheme(storage);
  await act(() => result.current.setMode("dark"));
  await act(() => expect(result.current.importTheme(paper)).toEqual({ ok: true, name: "Paper and pine" }));
  expect(result.current.colors.screen).toBe("#10201a");
  await act(() => result.current.setMode("light"));
  expect(result.current.colors.screen).toBe("#f6f1e4");

  const reopened = await openTheme(storage);
  expect(reopened.result.current.colors).toEqual(result.current.colors);
  await act(() => reopened.result.current.clearTheme());
  expect(reopened.result.current.colors).toBe(DEFAULT_PALETTES.light);
});

test("a dark-only theme makes the system's own menus and keyboard dark too", async () => {
  const appearance = jest.spyOn(Appearance, "setColorScheme");
  const { result } = await openTheme();
  expect(appearance).toHaveBeenLastCalledWith("unspecified");
  await act(() => void result.current.importTheme(nightfall));
  expect(result.current.scheme).toBe("dark");
  expect(appearance).toHaveBeenLastCalledWith("dark");
  await act(() => result.current.clearTheme());
  expect(appearance).toHaveBeenLastCalledWith("unspecified");
});

test.each(["ios", "android"] as const)("on %s the status bar follows the theme, not the system", async os => {
  const platform = jest.replaceProperty(Platform, "OS", os);
  const statusBar = jest.mocked(setStatusBarStyle);
  const wrapper = ({ children }: { children: ReactNode }) => <ThemeProvider storage={createMemoryThemeStorage()}>{children}</ThemeProvider>;
  const { result } = await renderHook(() => ({ theme: useTheme(), options: useStackOptions() }), { wrapper });
  const shown = () => (os === "ios" ? result.current.options.statusBarStyle : statusBar.mock.lastCall?.[0]);
  await act(() => result.current.theme.setMode("light"));
  expect(shown()).toBe("dark");
  await act(() => void result.current.theme.importTheme(nightfall));
  expect(shown()).toBe("light");
  platform.restore();
});

test("Android's navigation bar buttons contrast with the app's appearance when it differs from the system's", async () => {
  const platform = jest.replaceProperty(Platform, "OS", "android");
  const setStyle = jest.mocked(NavigationBar.setStyle);
  const { result } = await openTheme();
  await act(() => result.current.setMode("light"));
  expect(setStyle).toHaveBeenLastCalledWith("dark");
  await act(() => void result.current.importTheme(nightfall));
  expect(setStyle).toHaveBeenLastCalledWith("light");
  platform.restore();
});

test("Android's bars are told again after the switch was drawn", async () => {
  const platform = jest.replaceProperty(Platform, "OS", "android");
  const frames: FrameRequestCallback[] = [];
  const request = jest.spyOn(globalThis, "requestAnimationFrame").mockImplementation((frame) => frames.push(frame));
  const { result } = await openTheme();
  await act(() => result.current.setMode("light"));
  const [statusBar, buttons] = [jest.mocked(setStatusBarStyle), jest.mocked(NavigationBar.setStyle)];
  statusBar.mockClear();
  buttons.mockClear();
  for (let drawn = 0; drawn < 2; drawn += 1) for (const frame of frames.splice(0)) frame(0);
  expect(statusBar.mock.calls.map(([style]) => style).slice(-2)).toEqual(["light", "dark"]);
  expect(buttons.mock.calls.map(([style]) => style).slice(-2)).toEqual(["light", "dark"]);
  request.mockRestore();
  platform.restore();
});

test.each([
  ["cut off", broken],
  ["with a color that is none", unknownColor],
  ["that is empty", ""],
  ["of another kind", "[1, 2]"],
  ["that takes a built-in id", '{ "version": 1, "id": "ocean", "name": "Ocean", "appearance": "dark", "colors": { "canvas": "#000" } }'],
])("a file %s is refused with one sentence and the current theme stays", async (_problem, source) => {
  const storage = createMemoryThemeStorage();
  const { result } = await openTheme(storage);
  await act(() => void result.current.importTheme(paper));
  const before = { stored: storage.read(), colors: result.current.colors };
  await act(() => expect(result.current.importTheme(source)).toEqual({ ok: false, message: THEME_IMPORT_ERROR }));
  expect({ stored: storage.read(), colors: result.current.colors }).toEqual(before);
});
