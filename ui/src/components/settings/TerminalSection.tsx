import { useEffect, useState } from "react";
import { AlertTriangle, RotateCcw, TerminalSquare } from "lucide-react";

import { Button } from "../ui/button";
import { Input } from "../ui/input";
import { Label } from "../ui/label";
import { Switch } from "../ui/switch";
import { SettingField, SettingRow, SettingsGroup, SettingsHeading } from "./primitives";
import { TerminalProfilesGroup } from "./TerminalProfilesGroup";
import type { TerminalSectionProps } from "./types";
import { isMacShortcutPlatform } from "../../lib/shortcuts";
import { loadFileLinkEditor, parseFileLinkEditor, saveFileLinkEditor } from "../../lib/fileLinkSettings";
import {
  TERMINAL_OPACITY_MIN,
  TERMINAL_PADDING_MAX,
  loadTerminalSettings,
  saveTerminalSettings,
  type TerminalCursorStyle,
  type TerminalRightClickAction,
} from "../../lib/terminalSettings";
import * as tauriApi from "../../lib/tauri";

type ShellPreset = { value: string; label: string };

/**
 * Presets are keyed to the HOST platform reported by the backend, never to the
 * browser OS: the mobile app can drive a host of a different platform.
 */
const WINDOWS_SHELL_PRESETS: ShellPreset[] = [
  { value: "pwsh", label: "PowerShell" },
  { value: "powershell", label: "Windows PowerShell" },
  { value: "cmd", label: "Command Prompt" },
  { value: "wsl", label: "WSL" },
];

const POSIX_SHELL_PRESETS: ShellPreset[] = [
  { value: "zsh", label: "zsh" },
  { value: "bash", label: "bash" },
  { value: "fish", label: "fish" },
];

export function TerminalSection({
  fontFamily,
  fontSize,
  macosOptionAsAlt,
  shell = null,
  scrollback = 50_000,
  scrollbackCompression = true,
  persistScrollbackAcrossReboots = true,
  copyOnSelect = true,
  scrollOnOutput = false,
  cursorStyle = "block",
  cursorBlink = false,
  ligatures = false,
  padding = 0,
  backgroundOpacity = 1,
  unsupportedGhosttyKeys = [],
  source,
  sourcePath,
  onFontFamily,
  onFontSize,
  onOptionAsAlt,
  onShell,
  onScrollback,
  onScrollbackCompression,
  onPersistScrollbackAcrossReboots,
  onCopyOnSelect,
  onScrollOnOutput,
  onCursorStyle,
  onCursorBlink,
  onLigatures,
  onPadding,
  onBackgroundOpacity,
  onUseImported,
}: TerminalSectionProps) {
  const [familyDraft, setFamilyDraft] = useState(fontFamily);
  const [fileEditor, setFileEditor] = useState(loadFileLinkEditor);
  const [rightClickAction, setRightClickAction] = useState<TerminalRightClickAction>(
    () => loadTerminalSettings().rightClickAction,
  );
  const [sizeDraft, setSizeDraft] = useState(String(fontSize));
  const [scrollbackDraft, setScrollbackDraft] = useState(String(scrollback));
  const [paddingDraft, setPaddingDraft] = useState(String(padding));
  const [opacityDraft, setOpacityDraft] = useState(String(backgroundOpacity));

  const [hostPlatform, setHostPlatform] = useState<string | null>(null);
  // While the host platform is unknown no preset is offered: guessing either side
  // would list shells that cannot spawn on the host.
  const shellPresets: ShellPreset[] =
    hostPlatform === "windows"
      ? WINDOWS_SHELL_PRESETS
      : hostPlatform === "macos" || hostPlatform === "linux"
        ? POSIX_SHELL_PRESETS
        : [];
  const knownShells = shellPresets.map((preset) => preset.value);
  const isKnownShell = shell !== null && knownShells.includes(shell);
  const isCustomShell = shell !== null && shell !== "" && !isKnownShell;

  const [selectedShell, setSelectedShell] = useState<string>(() => {
    if (shell === null || shell === "") return "";
    if (isKnownShell) return shell;
    return "custom";
  });
  const [customDraft, setCustomDraft] = useState<string>(() => (isCustomShell ? shell : ""));

  useEffect(() => {
    setFamilyDraft(fontFamily);
  }, [fontFamily]);

  useEffect(() => {
    setSizeDraft(String(fontSize));
  }, [fontSize]);

  useEffect(() => {
    setScrollbackDraft(String(scrollback));
  }, [scrollback]);

  useEffect(() => {
    setPaddingDraft(String(padding));
  }, [padding]);

  useEffect(() => {
    setOpacityDraft(String(backgroundOpacity));
  }, [backgroundOpacity]);

  useEffect(() => {
    const syncRightClickAction = () => {
      setRightClickAction(loadTerminalSettings().rightClickAction);
    };
    window.addEventListener("orca:terminal-settings", syncRightClickAction);
    window.addEventListener("storage", syncRightClickAction);
    return () => {
      window.removeEventListener("orca:terminal-settings", syncRightClickAction);
      window.removeEventListener("storage", syncRightClickAction);
    };
  }, []);

  useEffect(() => {
    let cancelled = false;
    void Promise.resolve()
      .then(() => {
        try {
          if (
            typeof window !== "undefined" &&
            "__TAURI_INTERNALS__" in window &&
            typeof tauriApi.getHostPlatformFromBackend === "function"
          ) {
            return tauriApi.getHostPlatformFromBackend();
          }
        } catch {
          // Partial mocks in tests may only expose getSystemPermissionsStatus.
        }
        return tauriApi.getSystemPermissionsStatus().then((status) => status?.platform ?? null);
      })
      .then((platform) => {
        if (!cancelled) setHostPlatform(platform ?? null);
      })
      .catch(() => {
        if (!cancelled) setHostPlatform(null);
      });
    return () => {
      cancelled = true;
    };
  }, []);

  useEffect(() => {
    if (shell === null || shell === "") {
      setSelectedShell("");
    } else if (knownShells.includes(shell)) {
      setSelectedShell(shell);
    } else {
      setSelectedShell("custom");
      setCustomDraft(shell);
    }
  }, [shell, hostPlatform]);

  const commitFamily = () => {
    if (familyDraft.trim() === "") {
      setFamilyDraft(fontFamily);
      return;
    }
    onFontFamily(familyDraft);
  };

  const handleFontSizeChange = (event: React.ChangeEvent<HTMLInputElement>) => {
    setSizeDraft(event.target.value);
  };

  const commitFontSize = () => {
    const parsed = Number(sizeDraft);
    if (sizeDraft.trim() === "" || !Number.isFinite(parsed)) {
      setSizeDraft(String(fontSize));
      return;
    }
    onFontSize(parsed);
  };

  const handleScrollbackChange = (event: React.ChangeEvent<HTMLInputElement>) => {
    setScrollbackDraft(event.target.value);
  };

  const commitScrollback = () => {
    const parsed = Number(scrollbackDraft);
    if (scrollbackDraft.trim() === "" || !Number.isFinite(parsed)) {
      setScrollbackDraft(String(scrollback));
      return;
    }
    const clamped = Math.min(100_000, Math.max(1_000, Math.round(parsed)));
    setScrollbackDraft(String(clamped));
    onScrollback?.(clamped);
  };

  const commitPadding = () => {
    const parsed = Number(paddingDraft);
    if (paddingDraft.trim() === "" || !Number.isFinite(parsed)) {
      setPaddingDraft(String(padding));
      return;
    }
    const clamped = Math.min(TERMINAL_PADDING_MAX, Math.max(0, Math.round(parsed)));
    setPaddingDraft(String(clamped));
    onPadding?.(clamped);
  };

  const commitOpacity = () => {
    const parsed = Number(opacityDraft);
    if (opacityDraft.trim() === "" || !Number.isFinite(parsed)) {
      setOpacityDraft(String(backgroundOpacity));
      return;
    }
    const clamped = Math.min(1, Math.max(TERMINAL_OPACITY_MIN, parsed));
    setOpacityDraft(String(clamped));
    onBackgroundOpacity?.(clamped);
  };

  const handleShellChange = (event: React.ChangeEvent<HTMLSelectElement>) => {
    const value = event.target.value;
    setSelectedShell(value);
    if (value === "custom") {
      if (customDraft.trim()) {
        onShell?.(customDraft.trim());
      }
    } else {
      onShell?.(value === "" ? null : value);
    }
  };

  const commitCustom = () => {
    const trimmed = customDraft.trim();
    if (trimmed) {
      onShell?.(trimmed);
    } else {
      onShell?.(null);
    }
  };



  return (
    <section aria-labelledby="settings-terminal-heading">
      <SettingsHeading
        icon={<TerminalSquare />}
        title="Terminal"
        description="Ghostty preferences are imported by the native runtime. Explicit values set here take precedence locally."
      />
      <h2 id="settings-terminal-heading" className="sr-only">
        Terminal
      </h2>
      <SettingsGroup
        title="Effective preferences"
        action={
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={onUseImported}
            className="no-drag h-7 shrink-0 gap-1.5 px-2 text-[13px] text-muted-foreground hover:bg-accent hover:text-foreground"
          >
            <RotateCcw className="size-3" />
            Use imported
          </Button>
        }
      >
        <div className="px-4 py-3">
          <div className="text-[13px] text-muted-foreground">{source}</div>
          {sourcePath ? (
            <div className="mt-0.5 truncate font-mono text-[13px] text-muted-foreground/65">
              {sourcePath}
            </div>
          ) : null}
          {unsupportedGhosttyKeys.length > 0 ? (
            <div
              role="alert"
              className="mt-2 flex items-start gap-2 rounded-md border border-status-warning/40 bg-status-warning/10 px-2.5 py-2"
            >
              <AlertTriangle className="mt-0.5 size-3.5 shrink-0 text-status-warning" />
              <div className="text-[13px] leading-[18px] text-muted-foreground">
                <span className="font-medium text-foreground">
                  Ferryx cannot honor {unsupportedGhosttyKeys.length === 1 ? "this Ghostty key" : "these Ghostty keys"}:{" "}
                </span>
                <span className="font-mono">{unsupportedGhosttyKeys.join(", ")}</span>.
                The Ghostty defaults apply to them; every other imported key still takes effect.
              </div>
            </div>
          ) : null}
        </div>
      </SettingsGroup>

      <TerminalProfilesGroup />

      <SettingsGroup
        title="Appearance"
        description="Local overrides for how terminals look. Reset a value with Use imported to follow Ghostty again."
      >
        <SettingRow
          label="Cursor style"
          description="Shape of the terminal cursor."
        >
          <select
            id="terminal-cursor-style"
            aria-label="Cursor style"
            value={cursorStyle}
            onChange={(event) => onCursorStyle?.(event.target.value as TerminalCursorStyle)}
            className="h-8 w-[200px] rounded-md border border-input bg-transparent px-3 py-1 text-[13px] shadow-sm ring-offset-background focus:outline-none focus:ring-1 focus:ring-ring"
          >
            <option value="block" className="bg-popover text-popover-foreground">Block</option>
            <option value="bar" className="bg-popover text-popover-foreground">Bar</option>
            <option value="underline" className="bg-popover text-popover-foreground">Underline</option>
          </select>
        </SettingRow>
        <div className="flex items-center justify-between gap-4 border-b border-border/50 px-4 py-3 last:rounded-b-[9px] last:border-b-0">
          <div>
            <Label
              htmlFor="terminal-cursor-blink"
              className="text-[14px] font-medium leading-5 text-foreground cursor-pointer"
            >
              Blinking cursor
            </Label>
            <div className="mt-0.5 text-[13px] text-muted-foreground">
              Blinks the cursor while the terminal is focused.
            </div>
          </div>
          <Switch id="terminal-cursor-blink" checked={cursorBlink} onCheckedChange={onCursorBlink} />
        </div>
        <div className="flex items-center justify-between gap-4 border-b border-border/50 px-4 py-3 last:rounded-b-[9px] last:border-b-0">
          <div>
            <Label
              htmlFor="terminal-ligatures"
              className="text-[14px] font-medium leading-5 text-foreground cursor-pointer"
            >
              Ligatures
            </Label>
            <div className="mt-0.5 text-[13px] text-muted-foreground">
              Joins operator runs such as {"=>"} into the font's ligature glyphs.
            </div>
          </div>
          <Switch id="terminal-ligatures" checked={ligatures} onCheckedChange={onLigatures} />
        </div>
        <SettingField
          label="Padding"
          htmlFor="terminal-padding"
          description={`Space on every side of the grid in logical pixels (0 – ${TERMINAL_PADDING_MAX}).`}
        >
          <Input
            id="terminal-padding"
            type="number"
            min={0}
            max={TERMINAL_PADDING_MAX}
            value={paddingDraft}
            onChange={(event) => setPaddingDraft(event.target.value)}
            onBlur={commitPadding}
            onKeyDown={(event) => {
              if (event.key === "Enter") commitPadding();
            }}
            className="h-8 text-[13px]"
          />
        </SettingField>
        <SettingField
          label="Background opacity"
          htmlFor="terminal-background-opacity"
          description={`Opacity of the terminal background (${TERMINAL_OPACITY_MIN} – 1). Below 1 the desktop shows through; supported on macOS.`}
        >
          <Input
            id="terminal-background-opacity"
            type="number"
            min={TERMINAL_OPACITY_MIN}
            max={1}
            step={0.05}
            value={opacityDraft}
            onChange={(event) => setOpacityDraft(event.target.value)}
            onBlur={commitOpacity}
            onKeyDown={(event) => {
              if (event.key === "Enter") commitOpacity();
            }}
            className="h-8 text-[13px]"
          />
        </SettingField>
      </SettingsGroup>

      <SettingsGroup title="Terminal">
        <SettingField
          label="File link editor"
          htmlFor="terminal-file-editor"
          description={
            (isMacShortcutPlatform() ? "Cmd" : "Ctrl") +
            "+click a local file path to open it. Choose an editor to jump to its line and column."
          }
        >
          <select
            id="terminal-file-editor"
            value={fileEditor}
            onChange={(event) => {
              const editor = parseFileLinkEditor(event.target.value);
              saveFileLinkEditor(editor);
              setFileEditor(editor);
            }}
            className="h-8 w-full rounded-md border border-input bg-background px-3 text-[13px] focus:outline-none focus:ring-1 focus:ring-ring"
          >
            <option value="system">System default</option>
            <option value="vscode">Visual Studio Code</option>
            <option value="cursor">Cursor</option>
            <option value="zed">Zed</option>
          </select>
        </SettingField>
        <SettingField
          label="Font family"
          htmlFor="terminal-font-family"
          description="Leave the local override reset to follow Ghostty. Font and shell belong to the profile in use."
        >
          <Input
            id="terminal-font-family"
            value={familyDraft}
            onChange={(event) => setFamilyDraft(event.target.value)}
            onBlur={commitFamily}
            onKeyDown={(event) => {
              if (event.key === "Enter") {
                commitFamily();
              }
            }}
            className="h-8 text-[13px]"
          />
        </SettingField>
        <SettingField label="Font size" htmlFor="terminal-font-size">
          <Input
            id="terminal-font-size"
            type="number"
            min={10}
            max={24}
            value={sizeDraft}
            onChange={handleFontSizeChange}
            onBlur={commitFontSize}
            onKeyDown={(event) => {
              if (event.key === "Enter") commitFontSize();
            }}
            className="h-8 text-[13px]"
          />
        </SettingField>
        <SettingField
          label="Scrollback lines"
          htmlFor="terminal-scrollback"
          description="Maximum scrollback lines retained in memory (1,000 – 100,000)."
        >
          <Input
            id="terminal-scrollback"
            type="number"
            min={1000}
            max={100000}
            step={1000}
            value={scrollbackDraft}
            onChange={handleScrollbackChange}
            onBlur={commitScrollback}
            onKeyDown={(event) => {
              if (event.key === "Enter") commitScrollback();
            }}
            className="h-8 text-[13px]"
          />
        </SettingField>
        <div className="flex items-center justify-between gap-4 border-b border-border/50 px-4 py-3 last:rounded-b-[9px] last:border-b-0">
          <div>
            <Label
              htmlFor="terminal-scrollback-compression"
              className="text-[14px] font-medium leading-5 text-foreground cursor-pointer"
            >
              Compress idle scrollback
            </Label>
            <div className="mt-0.5 text-[13px] text-muted-foreground">
              Compresses older scrollback in memory while a terminal is idle. History stays fully searchable.
            </div>
          </div>
          <Switch
            id="terminal-scrollback-compression"
            checked={scrollbackCompression}
            onCheckedChange={onScrollbackCompression}
          />
        </div>
        <div className="flex items-center justify-between gap-4 border-b border-border/50 px-4 py-3 last:rounded-b-[9px] last:border-b-0">
          <div>
            <Label
              htmlFor="terminal-persist-scrollback-across-reboots"
              className="text-[14px] font-medium leading-5 text-foreground cursor-pointer"
            >
              Preserve scrollback across restarts
            </Label>
            <div className="mt-0.5 text-[13px] text-muted-foreground">
              Saves a redacted, compressed tail of terminal output so reopened panes restore prior scrollback after a restart or crash.
            </div>
          </div>
          <Switch
            id="terminal-persist-scrollback-across-reboots"
            checked={persistScrollbackAcrossReboots}
            onCheckedChange={onPersistScrollbackAcrossReboots}
          />
        </div>
        <div className="flex items-center justify-between gap-4 border-b border-border/50 px-4 py-3 last:rounded-b-[9px] last:border-b-0">
          <div>
            <Label
              htmlFor="terminal-scroll-on-output"
              className="text-[14px] font-medium leading-5 text-foreground cursor-pointer"
            >
              Scroll to bottom on output
            </Label>
            <div className="mt-0.5 text-[13px] text-muted-foreground">
              New output returns a scrolled-up terminal to the bottom. When off, it keeps your place until you scroll down or type.
            </div>
          </div>
          <Switch id="terminal-scroll-on-output" checked={scrollOnOutput} onCheckedChange={onScrollOnOutput} />
        </div>
        <div className="flex items-center justify-between gap-4 border-b border-border/50 px-4 py-3 last:rounded-b-[9px] last:border-b-0">
          <div>
            <Label
              htmlFor="terminal-copy-on-select"
              className="text-[14px] font-medium leading-5 text-foreground cursor-pointer"
            >
              Copy on select
            </Label>
            <div className="mt-0.5 text-[13px] text-muted-foreground">
              Copies text to the clipboard as soon as you finish selecting it with the mouse.
            </div>
          </div>
          <Switch id="terminal-copy-on-select" checked={copyOnSelect} onCheckedChange={onCopyOnSelect} />
        </div>
        <SettingField
          label="Default shell"
          htmlFor="terminal-default-shell"
          description="Choose the default shell spawned in new tabs and panes."
        >
          <select
            id="terminal-default-shell"
            value={selectedShell}
            onChange={handleShellChange}
            className="h-8 w-full rounded-md border border-input bg-transparent px-3 py-1 text-[13px] shadow-sm ring-offset-background placeholder:text-muted-foreground focus:outline-none focus:ring-1 focus:ring-ring"
          >
            <option value="" className="bg-popover text-popover-foreground">Platform default</option>
            {shellPresets.map((preset) => (
              <option key={preset.value} value={preset.value} className="bg-popover text-popover-foreground">
                {preset.label}
              </option>
            ))}
            <option value="custom" className="bg-popover text-popover-foreground">Custom...</option>
          </select>
          {selectedShell === "custom" ? (
            <div className="mt-2">
              <Input
                id="terminal-custom-shell"
                placeholder="/path/to/shell"
                aria-label="Custom shell path"
                value={customDraft}
                onChange={(event) => setCustomDraft(event.target.value)}
                onBlur={commitCustom}
                onKeyDown={(event) => {
                  if (event.key === "Enter") commitCustom();
                }}
                className="h-8 text-[13px]"
              />
            </div>
          ) : null}
        </SettingField>
        <SettingField
          label="Right-click action"
          htmlFor="terminal-right-click-action"
          description="Hold Shift while right-clicking to always open the context menu, even inside mouse-tracking TUI apps."
        >
          <select
            id="terminal-right-click-action"
            value={rightClickAction}
            onChange={(event) => {
              const next = event.target.value as TerminalRightClickAction;
              setRightClickAction(next);
              const current = loadTerminalSettings();
              saveTerminalSettings({ ...current, rightClickAction: next });
            }}
            className="h-8 w-full rounded-md border border-input bg-transparent px-3 py-1 text-[13px] shadow-sm ring-offset-background placeholder:text-muted-foreground focus:outline-none focus:ring-1 focus:ring-ring"
          >
            <option value="context-menu" className="bg-popover text-popover-foreground">
              Show context menu
            </option>
            <option value="paste" className="bg-popover text-popover-foreground">
              Paste from clipboard
            </option>
            <option value="copy-or-paste" className="bg-popover text-popover-foreground">
              Copy selection, or paste
            </option>
          </select>
        </SettingField>
        {isMacShortcutPlatform() && (
          <div className="flex items-center justify-between gap-4 px-4 py-3 last:rounded-b-[9px]">
            <div>
              <Label
                htmlFor="terminal-macos-option-as-alt"
                className="text-[14px] font-medium leading-5 text-foreground cursor-pointer"
              >
                macOS Option as Alt
              </Label>
              <div className="mt-0.5 text-[13px] text-muted-foreground">
                Maps the Option key to terminal Meta/Alt behavior.
              </div>
            </div>
            <Switch
              id="terminal-macos-option-as-alt"
              checked={macosOptionAsAlt}
              onCheckedChange={onOptionAsAlt}
            />
          </div>
        )}
      </SettingsGroup>
    </section>
  );
}
