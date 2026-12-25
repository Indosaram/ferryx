import { Bell, GitBranch, Globe, Keyboard, Mail, Monitor, Settings } from "lucide-react";
import { describe, expect, it } from "vitest";

import { buildPaletteSections, parsePaletteQuery } from "./buildItems";
import type { PaletteItem } from "./types";

function makeItem(overrides: Partial<PaletteItem> & Pick<PaletteItem, "id" | "kind" | "section" | "title">): PaletteItem {
  return {
    icon: Keyboard,
    run: () => {},
    ...overrides,
  };
}

describe("commandPalette buildItems", () => {
  it("parses scope prefixes cleanly", () => {
    expect(parsePaletteQuery("  > split ")).toEqual({ scope: "commands", query: "split" });
    expect(parsePaletteQuery(",terminal")).toEqual({ scope: "settings", query: "terminal" });
    expect(parsePaletteQuery("@omarchy")).toEqual({ scope: "remote", query: "omarchy" });
    expect(parsePaletteQuery("#main")).toEqual({ scope: "worktrees", query: "main" });
    expect(parsePaletteQuery("feature")).toEqual({ scope: "all", query: "feature" });
  });

  it("orders empty-query sections with Attention -> Recent -> Worktrees -> Browser -> Commands and skips the targets on screen from Recent", () => {
    const items: PaletteItem[] = [
      makeItem({ id: "cmd:1", kind: "command", section: "Commands", title: "Toggle sidebar" }),
      makeItem({ id: "cmd:disabled", kind: "command", section: "Commands", title: "Reload browser", enabled: false }),
      makeItem({ id: "set:term", kind: "setting", section: "Settings", title: "Settings: Terminal", hideWhenEmpty: true, icon: Settings }),
      makeItem({ id: "wt:current", mruKey: "wt:p1:/current", kind: "worktree", section: "Worktrees", title: "current", icon: GitBranch }),
      makeItem({ id: "tab:current", mruKey: "tab:p1:t1", kind: "tab", section: "Sessions / Tabs", title: "current tab" }),
      makeItem({ id: "wt:prev", mruKey: "wt:p1:/prev", kind: "worktree", section: "Worktrees", title: "previous", icon: GitBranch }),
      makeItem({ id: "att:1", kind: "attention", section: "Needs Attention", title: "agent waiting", attentionRank: 40, icon: Bell }),
      makeItem({ id: "att:2", kind: "attention", section: "Needs Attention", title: "approval needed", attentionRank: 50, icon: Bell }),
      makeItem({ id: "br:1", mruKey: "browser:b1", kind: "browserTab", section: "Browser", title: "GitHub PR", icon: Globe }),
    ];

    const sections = buildPaletteSections(items, {
      rawQuery: "",
      mruKeys: ["tab:p1:t1", "wt:p1:/current", "wt:p1:/prev"],
      activeKeys: new Set(["wt:p1:/current", "tab:p1:t1"]),
    });

    expect(sections.map((section) => section.label)).toEqual([
      "Needs Attention",
      "Recent",
      "Worktrees",
      "Sessions / Tabs",
      "Browser",
      "Commands",
    ]);
    // Attention sorted by attentionRank desc
    expect(sections[0].items.map((row) => row.item.id)).toEqual(["att:2", "att:1"]);
    // Recent skips the targets on screen so Enter bounces immediately to previous
    expect(sections[1].items.map((row) => row.item.id)).toEqual(["wt:prev"]);
    // Previous item is not duplicated in Worktrees
    expect(sections[2].items.map((row) => row.item.id)).toEqual(["wt:current"]);
    // Disabled command and hideWhenEmpty settings are omitted on empty browse
    expect(sections[5].items.map((row) => row.item.id)).toEqual(["cmd:1"]);
  });

  it("reveals hideWhenEmpty items in their dedicated scope prefix and in unified search", () => {
    const items: PaletteItem[] = [
      makeItem({
        id: "set:term",
        kind: "setting",
        section: "Settings",
        title: "Settings: Terminal",
        subtitle: "Workspace · Font, shell, scrollback",
        aliases: ["scrollback", "font", "ghostty"],
        hideWhenEmpty: true,
        icon: Settings,
      }),
      makeItem({ id: "rd:1", kind: "remoteMachine", section: "Remote Machines", title: "omarchy", icon: Monitor }),
      makeItem({ id: "mail:1", kind: "mailCommand", section: "Mail", title: "Mail: Compose", hideWhenEmpty: true, icon: Mail }),
    ];

    expect(buildPaletteSections(items, { rawQuery: "," }).map((s) => s.label)).toEqual(["Settings"]);
    expect(buildPaletteSections(items, { rawQuery: "@" }).map((s) => s.label)).toEqual(["Remote Machines"]);
    expect(buildPaletteSections(items, { rawQuery: ">" }).map((s) => s.label)).toEqual(["Mail"]);

    const search = buildPaletteSections(items, { rawQuery: "scrollback" });
    expect(search.map((s) => s.label)).toEqual(["Settings"]);
    expect(search[0].items[0].item.id).toBe("set:term");
  });

  it("ranks enabled matches above disabled matches and promotes highest-scoring sections first", () => {
    const items: PaletteItem[] = [
      makeItem({ id: "wt:1", kind: "worktree", section: "Worktrees", title: "foo-bar-baz" }),
      makeItem({ id: "cmd:disabled", kind: "command", section: "Commands", title: "Reload page", enabled: false }),
      makeItem({ id: "cmd:enabled", kind: "command", section: "Commands", title: "Reload window", enabled: true }),
      makeItem({ id: "set:remote", kind: "setting", section: "Settings", title: "Settings: Remote", aliases: ["ssh"], hideWhenEmpty: true }),
    ];

    const reloadSearch = buildPaletteSections(items, { rawQuery: "reload" });
    expect(reloadSearch[0].items.map((r) => r.item.id)).toEqual(["cmd:enabled", "cmd:disabled"]);

    const remoteSearch = buildPaletteSections(items, { rawQuery: "remote" });
    expect(remoteSearch[0].label).toBe("Settings");
  });
});
