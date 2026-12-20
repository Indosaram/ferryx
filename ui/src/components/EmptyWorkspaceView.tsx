import { Globe, Search, Terminal } from "lucide-react";

import { useAdvancedFeatures } from "../lib/advancedFeatures";
import { useShortcutOverrides, useShortcutPreset } from "../lib/shortcutOverrides";
import { isMacShortcutPlatform, shortcutLabel } from "../lib/shortcuts";

export interface EmptyWorkspaceViewProps {
  onNewTerminal: () => void;
  onNewBrowserTab: () => void;
  onOpenCommandPalette?: () => void;
}

export function EmptyWorkspaceView({
  onNewTerminal,
  onNewBrowserTab,
  onOpenCommandPalette,
}: EmptyWorkspaceViewProps) {
  const advancedFeatures = useAdvancedFeatures();
  const isMac = isMacShortcutPlatform();
  const { overrides } = useShortcutOverrides();
  const { preset } = useShortcutPreset(isMac);

  const newTerminalShortcut = shortcutLabel("tab.newTerminal", isMac, overrides, preset);
  const newBrowserShortcut = shortcutLabel("tab.newBrowser", isMac, overrides, preset);
  const paletteShortcut = shortcutLabel("commandPalette.open", isMac, overrides, preset);

  return (
    <div
      data-testid="empty-workspace-view"
      className="flex h-full flex-1 flex-col items-center justify-center gap-4 bg-background"
    >
      <div className="flex flex-col items-center gap-1 text-center">
        <p className="text-sm font-medium text-muted-foreground">No open tabs</p>
        <p className="text-xs text-muted-foreground/70">
          {advancedFeatures ? "Open a terminal or browser tab to get started." : "Open a terminal to get started."}
        </p>
      </div>
      <div className="flex items-center gap-2">
        <button
          type="button"
          onClick={onNewTerminal}
          data-shortcut="tab.newTerminal"
          className="flex items-center gap-2 rounded-md bg-primary px-3 py-1.5 text-xs font-medium text-primary-foreground shadow-sm hover:bg-primary/90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
        >
          <Terminal className="size-4" aria-hidden="true" />
          <span>New Terminal</span>
          {newTerminalShortcut ? (
            <kbd
              aria-hidden="true"
              className="rounded bg-primary-foreground/15 px-1 py-px text-[10px] text-primary-foreground"
            >
              {newTerminalShortcut}
            </kbd>
          ) : null}
        </button>
        {advancedFeatures ? (
          <button
            type="button"
            onClick={() => onNewBrowserTab()}
            data-shortcut="tab.newBrowser"
            className="flex items-center gap-2 rounded-md border border-border bg-card/60 px-3 py-1.5 text-xs font-medium text-foreground hover:bg-accent/50 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          >
            <Globe className="size-4" aria-hidden="true" />
            <span>New Browser Tab</span>
            {newBrowserShortcut ? (
              <kbd
                aria-hidden="true"
                className="rounded border border-border bg-muted px-1 py-px text-[10px] text-muted-foreground"
              >
                {newBrowserShortcut}
              </kbd>
            ) : null}
          </button>
        ) : null}
      </div>
      {onOpenCommandPalette ? (
        <button
          type="button"
          onClick={onOpenCommandPalette}
          data-testid="empty-workspace-command-palette"
          data-shortcut="commandPalette.open"
          className="flex items-center gap-1.5 rounded-md px-2 py-1 text-xs text-muted-foreground transition-colors hover:bg-accent/50 hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
        >
          <Search className="size-3.5" aria-hidden="true" />
          <span>Search commands &amp; worktrees</span>
          {paletteShortcut ? (
            <kbd
              aria-hidden="true"
              className="rounded border border-border bg-muted px-1 py-px text-[10px] text-muted-foreground"
            >
              {paletteShortcut}
            </kbd>
          ) : null}
        </button>
      ) : null}
    </div>
  );
}
