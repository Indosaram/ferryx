import type { ShortcutOverrides } from "../../lib/shortcutOverrides";
import type { ShortcutActionId, ShortcutBinding, ShortcutPreset } from "../../lib/shortcuts";

export type SectionId =
  | "account"
  | "general"
  | "appearance"
  | "terminal"
  | "shortcuts"
  | "chat"
  | "agents"
  | "browser"
  | "vault"
  | "notifications"
  | "remote"
  | "mcp"
  | "plan"
  | "permissions"
  | "ssh"
  | "voice";

export interface TerminalSectionProps {
  fontFamily: string;
  fontSize: number;
  macosOptionAsAlt: boolean;
  shell?: string | null;
  scrollback?: number;
  scrollbackCompression?: boolean;
  persistScrollbackAcrossReboots?: boolean;
  source: string;
  sourcePath: string | null;
  onFontFamily: (fontFamily: string) => void;
  onFontSize: (fontSize: number) => void;
  onOptionAsAlt: (enabled: boolean) => void;
  onShell?: (shell: string | null) => void;
  onScrollback?: (scrollback: number) => void;
  onScrollbackCompression?: (enabled: boolean) => void;
  onPersistScrollbackAcrossReboots?: (enabled: boolean) => void;
  onUseImported: () => void;
}

export interface ShortcutsSectionProps {
  isMac: boolean;
  /** Current sparse user remaps; rows render the resolved registry. */
  overrides: ShortcutOverrides;
  /** Active binding preset; omitted means `default`. Overrides apply on top of it. */
  preset?: ShortcutPreset;
  /** Present when the preset can be switched; the selector is hidden on macOS regardless. */
  onChangePreset?: (preset: ShortcutPreset) => void;
  /** A binding remaps the action, `null` unbinds it, `undefined` restores its default. */
  onChangeOverride: (id: ShortcutActionId, binding: ShortcutBinding | null | undefined) => void;
  onResetAll: () => void;
}
