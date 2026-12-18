import { readFileSync } from "node:fs";
import { join } from "node:path";

import { describe, expect, it } from "vitest";

const css = readFileSync(join(process.cwd(), "src", "index.css"), "utf8");
const main = readFileSync(join(process.cwd(), "src", "main.tsx"), "utf8");

describe("native terminal platform transparency", () => {
  it("keeps root application surfaces opaque outside macOS", () => {
    expect(css).not.toMatch(/(?:^|\n)html:has\(\[data-testid="native-terminal-pane"\]\)/);
    expect(css).toContain('html.platform-macos:has([data-testid="native-terminal-pane"])');
    expect(css).toContain('html.platform-macos [data-testid="tab-group-body"]:has([data-testid="native-terminal-pane"])');
    expect(main).toContain('document.documentElement.classList.toggle("platform-macos", isMacShortcutPlatform())');
    expect(css).not.toContain('html:has([data-testid="remote-desktop-pane"])');
    expect(css).not.toMatch(/(?:^|\n)html:has\(\[data-testid="remote-desktop-pane"\]/);
    expect(css).toContain('html.platform-macos:has([data-testid="remote-desktop-pane"][data-rd-native="true"])');
    expect(css).toContain('html.platform-macos [data-testid="tab-group-body"]:has([data-testid="remote-desktop-pane"][data-rd-native="true"])');
    expect(css).toContain('html.platform-macos [data-testid="activity-canvas-remote-desktop"][data-active="true"]:has([data-testid^="rd-view-"]:not([hidden]) [data-testid="remote-desktop-pane"][data-rd-native="true"])');
    // A transparent in-window fullscreen pane would otherwise show the app chrome, not the desktop.
    expect(css).toContain('html.platform-macos #root:has([data-testid="remote-desktop-pane"][data-rd-native="true"][data-rd-fullscreen="true"])');
  });
});
