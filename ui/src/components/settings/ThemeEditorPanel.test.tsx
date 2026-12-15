import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  _resetNativeOsThemeForTest,
  applyAppearanceSettings,
  DEFAULT_APPEARANCE_SETTINGS,
  loadAppearanceSettings,
} from "../../lib/appearanceSettings";
import { ThemeEditorPanel } from "./ThemeEditorPanel";
import { themeColorToHex, parseT3ThemeFile, serializeToT3ThemeFile as serializeThemeDocument } from "../../lib/themePalettes";
import { getThemeDraftPreview } from "../../lib/appearanceSettings";
import { AppearanceSection } from "./AppearanceSection";
import { ThemeEditorPanel } from "./ThemeEditorPanel";
import { inspectThemeRoleAtElement } from "./themeInspector";
import { CommandPalette } from "../CommandPalette";

vi.mock("../../lib/tauri", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../lib/tauri")>();
  return {
    ...actual,
    setTerminalAppearance: vi.fn().mockResolvedValue(null),
    setTerminalThemePalette: vi.fn().mockResolvedValue(null),
    listEnvironmentThemes: vi.fn().mockResolvedValue(null),
    readEnvironmentThemeBackground: vi.fn().mockResolvedValue(null),
    saveSupervisorTranscriptFile: vi.fn().mockResolvedValue("saved"),
    isTauriRuntime: () => false,
  };
});

describe("T3 Code visual theme editor, inspector, import dialog, and palette picker", () => {
  beforeEach(() => {
    localStorage.clear();
    _resetNativeOsThemeForTest();
    applyAppearanceSettings(DEFAULT_APPEARANCE_SETTINGS);
  });

  afterEach(() => {
    cleanup();
    applyAppearanceSettings(DEFAULT_APPEARANCE_SETTINGS);
    localStorage.clear();
  });

  it("opens visual ThemeEditorPanel, live-previews OKLCH edits, and saves a dual-mode theme with app CSS", () => {
    render(<AppearanceSection />);
    fireEvent.click(screen.getByRole("button", { name: "Create theme" }));
    expect(screen.getByTestId("theme-editor-panel")).toBeInTheDocument();

    fireEvent.change(screen.getByLabelText("Theme name"), { target: { value: "Midnight Berry" } });
    fireEvent.change(screen.getByLabelText("Canvas"), { target: { value: "#191524" } });
    fireEvent.change(screen.getByLabelText("Accent"), { target: { value: "#c084fc" } });
    expect(themeColorToHex(document.documentElement.style.getPropertyValue("--background"))).toBe("#191524");

    fireEvent.click(screen.getByRole("button", { name: /Add light variant/i }));
    fireEvent.click(screen.getByRole("tab", { name: /Custom CSS/i }));
    const cssBox = screen.getByLabelText("Theme custom CSS");
    fireEvent.change(cssBox, { target: { value: '[data-slot="sidebar"] { opacity: 0.95; }' } });

    fireEvent.click(screen.getByRole("button", { name: "Save theme" }));
    const stored = loadAppearanceSettings();
    const saved = stored.customThemes.find((t) => t.name === "Midnight Berry");
    expect(saved).toBeDefined();
    expect(saved?.appearance).toBe("dark");
    expect(saved?.variants?.light).toBeDefined();
    expect(stored.activeCustomThemeId).toBe(saved?.id);
  });

  it("defaults light theme editor accent to blue #2563eb and keeps dark default #7aa2f7", () => {
    const { unmount } = render(
      <ThemeEditorPanel
        defaultAppearance="light"
        existingIds={new Set()}
        onSave={vi.fn()}
        onCancel={vi.fn()}
      />,
    );
    expect(screen.getByLabelText("Accent")).toHaveValue("#2563eb");

    fireEvent.click(screen.getByRole("button", { name: /Switch base to dark/i }));
    expect(screen.getByLabelText("Accent")).toHaveValue("#7aa2f7");

    fireEvent.click(screen.getByRole("button", { name: /Add light variant/i }));
    expect(screen.getByLabelText("Accent")).toHaveValue("#2563eb");

    unmount();
    render(
      <ThemeEditorPanel
        defaultAppearance="dark"
        existingIds={new Set()}
        onSave={vi.fn()}
        onCancel={vi.fn()}
      />,
    );
    expect(screen.getByLabelText("Accent")).toHaveValue("#7aa2f7");
  });

  it("preserves moon-haze provenance, 61 colors, variants and CSS when only name/CSS change", () => {
    const raw = {
  "version": 1,
  "id": "moon-haze",
  "name": "Moon Haze",
  "appearance": "dark",
  "author": "mzhakuda",
  "description": "Dusk slate to moonlit linen: a vertical haze with fine film grain.",
  "colors": {
    "canvas": "rgb(35 40 54)",
    "chrome": "rgb(30 34 45)",
    "toolbar": "rgb(30 34 45)",
    "toolbarForeground": "rgb(226 216 199)",
    "toolbarBorder": "rgb(46 51 65)",
    "toolbarControl": "rgb(42 47 60)",
    "toolbarControlForeground": "rgb(226 216 199)",
    "toolbarControlHover": "rgb(52 57 71)",
    "surface": "rgb(42 47 60)",
    "surfaceRaised": "rgb(50 55 69)",
    "surfaceOverlay": "rgb(44 49 64)",
    "text": "rgb(236 230 218)",
    "textMuted": "rgb(207 202 193)",
    "border": "rgb(58 64 78)",
    "input": "rgb(58 64 78)",
    "focus": "rgb(161 157 152)",
    "accent": "rgb(226 216 199)",
    "accentForeground": "rgb(35 40 54)",
    "accentSurface": "rgb(59 61 68)",
    "accentSurfaceForeground": "rgb(232 223 207)",
    "secondary": "rgb(46 51 65)",
    "secondaryForeground": "rgb(226 216 199)",
    "muted": "rgb(42 47 60)",
    "mutedForeground": "rgb(207 202 193)",
    "placeholder": "rgb(165 167 175)",
    "secondaryLabel": "rgb(207 202 193)",
    "iconMuted": "rgb(161 157 152)",
    "error": "rgb(244 169 160)",
    "errorForeground": "rgb(247 189 181)",
    "errorSurface": "rgb(58 38 41)",
    "warning": "rgb(226 190 130)",
    "warningForeground": "rgb(235 203 150)",
    "warningSurface": "rgb(58 50 38)",
    "update": "rgb(180 192 214)",
    "updateForeground": "rgb(198 206 220)",
    "updateSurface": "rgb(43 50 66)",
    "messageSurface": "rgb(58 64 78)",
    "messageForeground": "rgb(239 233 222)",
    "messageAction": "rgb(226 216 199)",
    "messageActionForeground": "rgb(35 40 54)",
    "messageActionHover": "rgb(238 230 216)",
    "codeBackground": "rgb(28 32 42)",
    "codeForeground": "rgb(220 213 201)",
    "searchMatchBackground": "rgb(74 75 79)",
    "searchMatchForeground": "rgb(243 238 228)",
    "searchMatchActiveBackground": "rgb(122 116 106)",
    "searchMatchActiveForeground": "rgb(255 255 255)",
    "sidebar": "rgb(30 34 45)",
    "sidebarForeground": "rgb(226 216 199)",
    "sidebarMutedForeground": "rgb(181 177 170)",
    "sidebarControlSurface": "rgb(42 47 60)",
    "sidebarRowHover": "rgb(40 45 57)",
    "sidebarRowActive": "rgb(48 53 66)",
    "sidebarRowSelected": "rgb(56 61 74)",
    "sidebarBorder": "rgb(44 48 60)",
    "terminalBackground": "rgb(28 32 42)",
    "terminalForeground": "rgb(226 216 199)",
    "terminalCursor": "rgb(226 216 199)",
    "terminalSelection": "rgb(58 64 78)",
    "terminalScrollbar": "rgb(102 109 125)",
    "terminalScrollbarHover": "rgb(122 129 145)"
  },
  "variants": {
    "light": {
      "canvas": "rgb(35 40 54)",
      "chrome": "rgb(30 34 45)",
      "toolbar": "rgb(30 34 45)",
      "toolbarForeground": "rgb(226 216 199)",
      "toolbarBorder": "rgb(46 51 65)",
      "toolbarControl": "rgb(42 47 60)",
      "toolbarControlForeground": "rgb(226 216 199)",
      "toolbarControlHover": "rgb(52 57 71)",
      "surface": "rgb(42 47 60)",
      "surfaceRaised": "rgb(50 55 69)",
      "surfaceOverlay": "rgb(44 49 64)",
      "text": "rgb(236 230 218)",
      "textMuted": "rgb(207 202 193)",
      "border": "rgb(58 64 78)",
      "input": "rgb(58 64 78)",
      "focus": "rgb(161 157 152)",
      "accent": "rgb(226 216 199)",
      "accentForeground": "rgb(35 40 54)",
      "accentSurface": "rgb(59 61 68)",
      "accentSurfaceForeground": "rgb(232 223 207)",
      "secondary": "rgb(46 51 65)",
      "secondaryForeground": "rgb(226 216 199)",
      "muted": "rgb(42 47 60)",
      "mutedForeground": "rgb(207 202 193)",
      "placeholder": "rgb(165 167 175)",
      "secondaryLabel": "rgb(207 202 193)",
      "iconMuted": "rgb(161 157 152)",
      "error": "rgb(244 169 160)",
      "errorForeground": "rgb(247 189 181)",
      "errorSurface": "rgb(58 38 41)",
      "warning": "rgb(226 190 130)",
      "warningForeground": "rgb(235 203 150)",
      "warningSurface": "rgb(58 50 38)",
      "update": "rgb(180 192 214)",
      "updateForeground": "rgb(198 206 220)",
      "updateSurface": "rgb(43 50 66)",
      "messageSurface": "rgb(58 64 78)",
      "messageForeground": "rgb(239 233 222)",
      "messageAction": "rgb(226 216 199)",
      "messageActionForeground": "rgb(35 40 54)",
      "messageActionHover": "rgb(238 230 216)",
      "codeBackground": "rgb(28 32 42)",
      "codeForeground": "rgb(220 213 201)",
      "searchMatchBackground": "rgb(74 75 79)",
      "searchMatchForeground": "rgb(243 238 228)",
      "searchMatchActiveBackground": "rgb(122 116 106)",
      "searchMatchActiveForeground": "rgb(255 255 255)",
      "sidebar": "rgb(30 34 45)",
      "sidebarForeground": "rgb(226 216 199)",
      "sidebarMutedForeground": "rgb(181 177 170)",
      "sidebarControlSurface": "rgb(42 47 60)",
      "sidebarRowHover": "rgb(40 45 57)",
      "sidebarRowActive": "rgb(48 53 66)",
      "sidebarRowSelected": "rgb(56 61 74)",
      "sidebarBorder": "rgb(44 48 60)",
      "terminalBackground": "rgb(28 32 42)",
      "terminalForeground": "rgb(226 216 199)",
      "terminalCursor": "rgb(226 216 199)",
      "terminalSelection": "rgb(58 64 78)",
      "terminalScrollbar": "rgb(102 109 125)",
      "terminalScrollbarHover": "rgb(122 129 145)"
    }
  },
  "css": ".dark{--mh-haze:linear-gradient(180deg,rgb(42 48 64) 0%,rgb(61 63 71) 25%,rgb(74 70 65) 50%,rgb(50 56 71) 75%,rgb(35 40 54) 100%);--mh-top:rgb(42 48 64);--mh-grain:url(\"data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='200' height='200'%3E%3Cfilter id='n' color-interpolation-filters='sRGB' x='0' y='0' width='100%' height='100%'%3E%3CfeTurbulence type='fractalNoise' baseFrequency='.8' numOctaves='3' stitchTiles='stitch'/%3E%3CfeColorMatrix type='saturate' values='0'/%3E%3CfeComponentTransfer%3E%3CfeFuncR type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncG type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncB type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncA type='linear' slope='0' intercept='0.19'/%3E%3C/feComponentTransfer%3E%3C/filter%3E%3Crect width='100%' height='100%' filter='url(%23n)'/%3E%3C/svg%3E\");--mh-grain-h:url(\"data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='200' height='200'%3E%3Cfilter id='n' color-interpolation-filters='sRGB' x='0' y='0' width='100%' height='100%'%3E%3CfeTurbulence type='fractalNoise' baseFrequency='.8' numOctaves='3' stitchTiles='stitch'/%3E%3CfeColorMatrix type='saturate' values='0'/%3E%3CfeComponentTransfer%3E%3CfeFuncR type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncG type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncB type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncA type='linear' slope='0' intercept='0.2'/%3E%3C/feComponentTransfer%3E%3C/filter%3E%3Crect width='100%' height='100%' filter='url(%23n)'/%3E%3C/svg%3E\");--mh-grain-s:url(\"data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='200' height='200'%3E%3Cfilter id='n' color-interpolation-filters='sRGB' x='0' y='0' width='100%' height='100%'%3E%3CfeTurbulence type='fractalNoise' baseFrequency='.8' numOctaves='3' stitchTiles='stitch'/%3E%3CfeColorMatrix type='saturate' values='0'/%3E%3CfeComponentTransfer%3E%3CfeFuncR type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncG type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncB type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncA type='linear' slope='0' intercept='0.236'/%3E%3C/feComponentTransfer%3E%3C/filter%3E%3Crect width='100%' height='100%' filter='url(%23n)'/%3E%3C/svg%3E\");--mh-side:rgb(30 34 45);--mh-glass:rgba(49,55,70,.84)}\n:root:not(.dark){--mh-haze:linear-gradient(180deg,rgb(198 204 214) 0%,rgb(223 219 211) 25%,rgb(239 232 219) 50%,rgb(209 213 221) 75%,rgb(188 194 206) 100%);--mh-top:rgb(198 204 214);--mh-grain:url(\"data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='200' height='200'%3E%3Cfilter id='n' color-interpolation-filters='sRGB' x='0' y='0' width='100%' height='100%'%3E%3CfeTurbulence type='fractalNoise' baseFrequency='.8' numOctaves='3' stitchTiles='stitch'/%3E%3CfeColorMatrix type='saturate' values='0'/%3E%3CfeComponentTransfer%3E%3CfeFuncR type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncG type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncB type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncA type='linear' slope='0' intercept='0.417'/%3E%3C/feComponentTransfer%3E%3C/filter%3E%3Crect width='100%' height='100%' filter='url(%23n)'/%3E%3C/svg%3E\");--mh-grain-h:url(\"data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='200' height='200'%3E%3Cfilter id='n' color-interpolation-filters='sRGB' x='0' y='0' width='100%' height='100%'%3E%3CfeTurbulence type='fractalNoise' baseFrequency='.8' numOctaves='3' stitchTiles='stitch'/%3E%3CfeColorMatrix type='saturate' values='0'/%3E%3CfeComponentTransfer%3E%3CfeFuncR type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncG type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncB type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncA type='linear' slope='0' intercept='0.313'/%3E%3C/feComponentTransfer%3E%3C/filter%3E%3Crect width='100%' height='100%' filter='url(%23n)'/%3E%3C/svg%3E\");--mh-grain-s:url(\"data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='200' height='200'%3E%3Cfilter id='n' color-interpolation-filters='sRGB' x='0' y='0' width='100%' height='100%'%3E%3CfeTurbulence type='fractalNoise' baseFrequency='.8' numOctaves='3' stitchTiles='stitch'/%3E%3CfeColorMatrix type='saturate' values='0'/%3E%3CfeComponentTransfer%3E%3CfeFuncR type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncG type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncB type='linear' slope='2.4' intercept='-.7'/%3E%3CfeFuncA type='linear' slope='0' intercept='0.477'/%3E%3C/feComponentTransfer%3E%3C/filter%3E%3Crect width='100%' height='100%' filter='url(%23n)'/%3E%3C/svg%3E\");--mh-side:rgb(230 223 210);--mh-glass:rgba(248,245,239,.8)}\n[data-workspace-area=\"conversation\"]{background:var(--mh-grain),var(--mh-haze)!important;background-blend-mode:soft-light,normal!important}\n[data-workspace-area=\"conversation\"] .messages-timeline-scroll{background:transparent!important}\n[data-chat-header]{background:var(--mh-grain-h),var(--mh-top)!important;background-blend-mode:soft-light,normal!important}\n[data-slot=\"sidebar-inner\"]{background:var(--mh-grain-s),var(--mh-side)!important;background-blend-mode:soft-light,normal!important}\n[data-slot=\"composer-host\"]{background:var(--mh-glass)!important;backdrop-filter:blur(8px) saturate(1.04)}\n.dark [data-slot=\"composer-host\"]{--chat-composer-outline:rgba(226,216,199,.17)!important;--chat-composer-highlight:rgba(226,216,199,.10)!important;outline:1px solid rgba(226,216,199,.16)!important;outline-offset:-1px!important;box-shadow:0 8px 24px rgba(10,12,18,.32)!important}\n@media (prefers-reduced-transparency:reduce){[data-slot=\"composer-host\"]{backdrop-filter:none!important}.dark [data-slot=\"composer-host\"]{background:rgb(49 55 70)!important}:root:not(.dark) [data-slot=\"composer-host\"]{background:rgb(244 240 232)!important}}\n.dark .chat-markdown-codeblock :is(span[style*=\"rgb(99 99 99)\" i],span[style*=\"99, 99, 99\"],span[style*=\"99,99,99\"]){color:rgb(154 150 143)!important}\n.dark [data-user-message-bubble]{box-shadow:inset 0 0 0 1px rgba(226,216,199,.14)!important}\n:root:not(.dark) [data-user-message-bubble]{box-shadow:inset 0 0 0 1px rgba(58,64,78,.14)!important}",
  "collection": {
    "id": "community",
    "label": "Community"
  }
};
    const parsed = parseT3ThemeFile(raw);
    if (!parsed.ok) throw new Error(JSON.stringify(parsed.errors));
    const originalExport = JSON.parse(serializeThemeDocument(parsed.doc));
    const onSave = vi.fn();
    const { unmount } = render(<ThemeEditorPanel initialTheme={parsed.doc} defaultAppearance="dark" existingIds={new Set()} onSave={onSave} onCancel={vi.fn()} />);
    fireEvent.change(screen.getByLabelText("Theme name"), { target: { value: "Moon Haze edited" } });
    fireEvent.click(screen.getByRole("tab", { name: /Custom CSS/i }));
    const css = "body { opacity: 0.97; }";
    fireEvent.change(screen.getByLabelText("Theme custom CSS"), { target: { value: css } });
    fireEvent.click(screen.getByRole("button", { name: "Save theme" }));
    const exported = JSON.parse(serializeThemeDocument(onSave.mock.calls[0][0]));
    expect(exported.author).toBe(raw.author);
    expect(exported.description).toBe(raw.description);
    expect(exported.collection).toEqual(raw.collection);
    expect(Object.keys(exported.colors)).toHaveLength(61);
    expect(exported.colors).toEqual(originalExport.colors);
    expect(exported.variants).toEqual(originalExport.variants);
    expect(exported.css).toBe(css);
    expect(getThemeDraftPreview()).toBeNull();
    unmount();
    expect(getThemeDraftPreview()).toBeNull();
  });

  it("mints a valid 48-character ID when the full-length name already exists", () => {
    const onSave = vi.fn();
    const id = "a".repeat(48);
    render(<ThemeEditorPanel defaultAppearance="dark" existingIds={new Set([id])} onSave={onSave} onCancel={vi.fn()} />);
    fireEvent.change(screen.getByLabelText("Theme name"), { target: { value: id } });
    fireEvent.click(screen.getByRole("button", { name: "Save theme" }));
    expect(onSave.mock.calls[0][0].id).toBe(`${"a".repeat(46)}-2`);
  });

  it("maps app elements to exact theme roles in the live element inspector", () => {
    const sidebar = document.createElement("aside");
    sidebar.setAttribute("data-slot", "sidebar");
    const bubble = document.createElement("div");
    bubble.setAttribute("data-user-message-bubble", "");
    document.body.append(sidebar, bubble);

    expect(inspectThemeRoleAtElement(sidebar)?.primaryRole).toBe("sidebar");
    expect(inspectThemeRoleAtElement(bubble)?.primaryRole).toBe("messageSurface");
    sidebar.remove();
    bubble.remove();
  });

  it("opens CommandPalette in themes mode and selects a curated T3 Code theme", () => {
    const updateSettings = vi.fn();
    const onClose = vi.fn();
    render(
      <CommandPalette
        open
        initialMode="themes"
        worktrees={[]}
        tabs={[]}
        onSelectWorktree={vi.fn()}
        onSelectTab={vi.fn()}
        appearance={{
          settings: DEFAULT_APPEARANCE_SETTINGS,
          updateSettings,
          onOpen: vi.fn(),
        }}
        onClose={onClose}
      />,
    );
    const t3ChatBtn = screen.getByRole("button", { name: /T3 Chat/i });
    fireEvent.mouseEnter(t3ChatBtn);
    expect(document.documentElement.dataset.customTheme).toBe("t3-chat");
    fireEvent.click(t3ChatBtn);
    expect(updateSettings).toHaveBeenCalledWith({ activeCustomThemeId: "t3-chat", themeHalves: undefined });
    expect(onClose).toHaveBeenCalledOnce();
  });
});
