import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  BROWSER_SETTINGS_EVENT,
  BROWSER_ZOOM_LEVELS,
  browserNamedProfilesSupported,
  DEFAULT_BROWSER_SETTINGS,
  formatBrowserTabLabel,
  loadBrowserSettings,
  makeBrowserProfileId,
  newBrowserTabUrl,
  normalizeBrowserAddress,
  normalizeBrowserSettings,
  normalizeHomePageInput,
  resolveSupportedBrowserProfileId,
  saveBrowserSettings,
  searchUrlFor,
  setChromiumEngineAvailable,
  supportedBrowserProfiles,
} from "./browserSettings";
import { BROWSER_SETTINGS_STORAGE_KEY } from "./storageKeys";
import { SYNCED_BROWSER_SETTING_KEYS } from "./browserSync";

beforeEach(() => {
  localStorage.clear();
});

describe("named browser profiles on macOS", () => {
  let platformDescriptor: PropertyDescriptor | undefined;
  let userAgentDescriptor: PropertyDescriptor | undefined;

  beforeEach(() => {
    // browserNamedProfilesSupported() classifies the whole navigator, and jsdom's user agent
    // interpolates the real process.platform, so platform alone does not make this host macOS.
    platformDescriptor = Object.getOwnPropertyDescriptor(navigator, "platform");
    userAgentDescriptor = Object.getOwnPropertyDescriptor(navigator, "userAgent");
    Object.defineProperty(navigator, "platform", { configurable: true, value: "MacIntel" });
    Object.defineProperty(navigator, "userAgent", {
      configurable: true,
      value: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko)",
    });
  });

  afterEach(() => {
    setChromiumEngineAvailable(false);
    if (platformDescriptor) Object.defineProperty(navigator, "platform", platformDescriptor);
    else delete (navigator as unknown as Record<string, unknown>).platform;
    if (userAgentDescriptor) Object.defineProperty(navigator, "userAgent", userAgentDescriptor);
    else delete (navigator as unknown as Record<string, unknown>).userAgent;
  });

  it("supports named profiles unconditionally on macOS even before engine availability is reported", () => {
    const settings = normalizeBrowserSettings({
      ...DEFAULT_BROWSER_SETTINGS,
      profiles: [...DEFAULT_BROWSER_SETTINGS.profiles, { id: "work", name: "Work" }],
      defaultProfileId: "work",
    });
    expect(browserNamedProfilesSupported()).toBe(true);
    expect(supportedBrowserProfiles(settings).map((profile) => profile.id)).toEqual(["default", "private", "work"]);
    expect(resolveSupportedBrowserProfileId("work", settings)).toBe("work");

    setChromiumEngineAvailable(true);

    expect(browserNamedProfilesSupported()).toBe(true);
    expect(supportedBrowserProfiles(settings).map((profile) => profile.id)).toEqual(["default", "private", "work"]);
    expect(resolveSupportedBrowserProfileId("work", settings)).toBe("work");
  });

  it("notifies settings listeners only when engine availability changes", () => {
    const listener = vi.fn();
    window.addEventListener(BROWSER_SETTINGS_EVENT, listener);
    try {
      setChromiumEngineAvailable(true);
      setChromiumEngineAvailable(true);
      expect(listener).toHaveBeenCalledTimes(1);
      setChromiumEngineAvailable(false);
      expect(listener).toHaveBeenCalledTimes(2);
    } finally {
      window.removeEventListener(BROWSER_SETTINGS_EVENT, listener);
    }
  });
});

describe("browser settings", () => {
  it("normalizes and validates the default home page", () => {
    expect(normalizeHomePageInput("")).toBe("");
    expect(normalizeHomePageInput("example.com/path")).toBe("https://example.com/path");
    expect(normalizeHomePageInput("localhost:5173")).toBe("http://localhost:5173/");
    expect(normalizeHomePageInput("127.0.0.1:3000/app")).toBe("http://127.0.0.1:3000/app");
    expect(() => normalizeHomePageInput("ftp://example.com")).toThrow();
    expect(() => normalizeHomePageInput("not a host")).toThrow();
  });

  it("persists the home page and uses blank when unset", () => {
    expect(newBrowserTabUrl()).toBe("about:blank");
    saveBrowserSettings({ homePage: "https://example.com/home" });
    expect(loadBrowserSettings().homePage).toBe("https://example.com/home");
    expect(newBrowserTabUrl()).toBe("https://example.com/home");
  });

  it("keeps the history preference independent from partial browser-settings writes", () => {
    saveBrowserSettings({ rememberBrowsingHistory: false });
    expect(loadBrowserSettings().rememberBrowsingHistory).toBe(false);

    localStorage.setItem(BROWSER_SETTINGS_STORAGE_KEY, JSON.stringify({
      searchEngine: "google",
      defaultZoom: 125,
      restoreTabsOnLaunch: true,
    }));
    expect(loadBrowserSettings().rememberBrowsingHistory).toBe(false);

    saveBrowserSettings({ rememberBrowsingHistory: true });
    expect(loadBrowserSettings().rememberBrowsingHistory).toBe(true);
  });

  it("uses one search helper for Google, Bing, DuckDuckGo, and Brave Search", () => {
    expect(searchUrlFor("google", "orca browser")).toBe("https://www.google.com/search?q=orca%20browser");
    expect(searchUrlFor("bing", "orca browser")).toBe("https://www.bing.com/search?q=orca%20browser");
    expect(searchUrlFor("duckduckgo", "orca browser")).toBe("https://duckduckgo.com/?q=orca%20browser");
    expect(searchUrlFor("brave", "orca browser")).toBe("https://search.brave.com/search?q=orca%20browser");

    const google = normalizeBrowserSettings({ ...DEFAULT_BROWSER_SETTINGS, searchEngine: "google" });
    expect(normalizeBrowserAddress("same query", google)).toBe("https://www.google.com/search?q=same%20query");
    expect(normalizeBrowserAddress("localhost:3000", google)).toBe("http://localhost:3000");
    expect(normalizeBrowserAddress("example.com", google)).toBe("https://example.com");
  });

  it("treats ~-prefixed input as a search but keeps absolute HTML paths as file URLs", () => {
    const google = normalizeBrowserSettings({ ...DEFAULT_BROWSER_SETTINGS, searchEngine: "google" });
    expect(normalizeBrowserAddress("~/site/index.html", google))
      .toBe("https://www.google.com/search?q=~%2Fsite%2Findex.html");
    expect(normalizeBrowserAddress("/tmp/site/index.html", google)).toBe("file:///tmp/site/index.html");
  });

  it("matches http schemes case-insensitively and only bare localhost hosts", () => {
    const google = normalizeBrowserSettings({ ...DEFAULT_BROWSER_SETTINGS, searchEngine: "google" });
    expect(normalizeBrowserAddress("HTTP://Example.com/a", google)).toBe("HTTP://Example.com/a");
    expect(normalizeBrowserAddress("HTTPS://example.com", google)).toBe("HTTPS://example.com");
    expect(normalizeBrowserAddress("localhost", google)).toBe("http://localhost");
    expect(normalizeBrowserAddress("LOCALHOST:8080/docs", google)).toBe("http://LOCALHOST:8080/docs");
    expect(normalizeBrowserAddress("127.0.0.1:3000", google)).toBe("http://127.0.0.1:3000");
    expect(normalizeBrowserAddress("localhost docs", google)).toBe("https://www.google.com/search?q=localhost%20docs");
    expect(normalizeBrowserAddress("localhostfoo", google)).toBe("https://www.google.com/search?q=localhostfoo");
  });

  it("opens single-label dev hosts with a port and IPv6 literals over http", () => {
    const google = normalizeBrowserSettings({ ...DEFAULT_BROWSER_SETTINGS, searchEngine: "google" });
    expect(normalizeBrowserAddress("devbox:3000", google)).toBe("http://devbox:3000");
    expect(normalizeBrowserAddress("devbox:3000/api?x=1", google)).toBe("http://devbox:3000/api?x=1");
    expect(normalizeBrowserAddress("[::1]:8080", google)).toBe("http://[::1]:8080");
    expect(normalizeBrowserAddress("[::1]", google)).toBe("http://[::1]");
    expect(normalizeBrowserAddress("[fe80::1]:8080/x", google)).toBe("http://[fe80::1]:8080/x");
    expect(normalizeBrowserAddress("xn--bcher-kva.example", google)).toBe("https://xn--bcher-kva.example");
  });

  it("keeps bare labels, bad ports, known schemes and dangerous schemes as searches", () => {
    const google = normalizeBrowserSettings({ ...DEFAULT_BROWSER_SETTINGS, searchEngine: "google" });
    const search = (query: string) => `https://www.google.com/search?q=${encodeURIComponent(query)}`;
    expect(normalizeBrowserAddress("devbox", google)).toBe(search("devbox"));
    expect(normalizeBrowserAddress("devbox:99999", google)).toBe(search("devbox:99999"));
    expect(normalizeBrowserAddress("devbox:abc", google)).toBe(search("devbox:abc"));
    expect(normalizeBrowserAddress("[zz::1]:80", google)).toBe(search("[zz::1]:80"));
    expect(normalizeBrowserAddress("tel:911", google)).toBe(search("tel:911"));
    expect(normalizeBrowserAddress("javascript:alert(1)", google)).toBe(search("javascript:alert(1)"));
  });

  it("exposes every required default zoom level", () => {
    expect(BROWSER_ZOOM_LEVELS).toEqual([75, 80, 90, 100, 110, 125, 150, 175, 200]);
    expect(normalizeBrowserSettings({ defaultZoom: 125 }).defaultZoom).toBe(125);
    expect(normalizeBrowserSettings({ defaultZoom: 123 }).defaultZoom).toBe(100);
  });

  it("shows a worktree label only for localhost URLs while enabled", () => {
    const enabled = normalizeBrowserSettings({ localhostWorktreeLabels: true });
    const disabled = normalizeBrowserSettings({ localhostWorktreeLabels: false });
    expect(formatBrowserTabLabel("localhost:3000", "http://localhost:3000", "feature/login", enabled))
      .toBe("localhost:3000 · feature/login");
    expect(formatBrowserTabLabel("localhost:3000", "http://127.0.0.1:3000", "feature/login", enabled))
      .toBe("localhost:3000 · feature/login");
    expect(formatBrowserTabLabel("Docs", "https://example.com", "feature/login", enabled)).toBe("Docs");
    expect(formatBrowserTabLabel("localhost:3000", "http://localhost:3000", "feature/login", disabled))
      .toBe("localhost:3000");
  });

  it("keeps ask-where-to-save off unless a boolean turns it on", () => {
    expect(normalizeBrowserSettings({}).askWhereToSave).toBe(false);
    expect(normalizeBrowserSettings({ askWhereToSave: true }).askWhereToSave).toBe(true);
    expect(normalizeBrowserSettings({ askWhereToSave: "yes" }).askWhereToSave).toBe(false);
  });

  it("keeps the built-in default profile and falls back deterministically when the selected default is missing", () => {
    const normalized = normalizeBrowserSettings({
      profiles: [{ id: "work", name: "Work" }],
      defaultProfileId: "missing",
    });
    expect(normalized.profiles).toEqual([
      { id: "default", name: "Default" },
      { id: "private", name: "Private" },
      { id: "work", name: "Work" },
    ]);
    expect(normalized.defaultProfileId).toBe("default");
  });

  it("creates stable collision-free persisted profile ids", () => {
    expect(makeBrowserProfileId("Work Account", [{ id: "default", name: "Default" }])).toBe("work-account");
    expect(makeBrowserProfileId("Work Account", [
      { id: "default", name: "Default" },
      { id: "work-account", name: "Work Account" },
    ])).toBe("work-account-2");
  });

  it("round-trips linkClickTarget and modifierClickTarget through save and load", () => {
    // Set non-default values: both targets default to "builtin".
    saveBrowserSettings({ linkClickTarget: "external", modifierClickTarget: "external" });
    const loaded = loadBrowserSettings();
    expect(loaded.linkClickTarget).toBe("external");
    expect(loaded.modifierClickTarget).toBe("external");
  });

  it("keeps modifier-clicked links in the built-in browser by default", () => {
    expect(DEFAULT_BROWSER_SETTINGS.modifierClickTarget).toBe("builtin");
    expect(loadBrowserSettings().modifierClickTarget).toBe("builtin");
  });

  it("synchronizes linkClickTarget and openLinksInBuiltInBrowser in both directions", () => {
    const ext = saveBrowserSettings({ linkClickTarget: "external" });
    expect(ext.linkClickTarget).toBe("external");
    expect(ext.openLinksInBuiltInBrowser).toBe(false);

    const backToBuiltin = saveBrowserSettings({ openLinksInBuiltInBrowser: true });
    expect(backToBuiltin.linkClickTarget).toBe("builtin");
    expect(backToBuiltin.openLinksInBuiltInBrowser).toBe(true);

    const legacyExternal = saveBrowserSettings({ openLinksInBuiltInBrowser: false });
    expect(legacyExternal.linkClickTarget).toBe("external");
    expect(legacyExternal.openLinksInBuiltInBrowser).toBe(false);
  });

  it("defaults remoteLocalhostAction to remote-browser, round-trips it, and includes it in browserSync", () => {
    expect(DEFAULT_BROWSER_SETTINGS.remoteLocalhostAction).toBe("remote-browser");
    expect(SYNCED_BROWSER_SETTING_KEYS).toContain("remoteLocalhostAction");

    saveBrowserSettings({ remoteLocalhostAction: "port-forward" });
    expect(loadBrowserSettings().remoteLocalhostAction).toBe("port-forward");

    saveBrowserSettings({ remoteLocalhostAction: "ask" });
    expect(loadBrowserSettings().remoteLocalhostAction).toBe("ask");

    expect(
      normalizeBrowserSettings({ remoteLocalhostAction: "invalid" as never }).remoteLocalhostAction,
    ).toBe("remote-browser");
  });
});
