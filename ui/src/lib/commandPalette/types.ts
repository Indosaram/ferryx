import type { LucideIcon } from "lucide-react";

import type { FuzzyRange } from "../fuzzy";

export type PaletteScope = "all" | "commands" | "settings" | "remote" | "worktrees";

export type PaletteItemKind =
  | "attention"
  | "worktree"
  | "project"
  | "tab"
  | "browserTab"
  | "browserSpace"
  | "remoteMachine"
  | "setting"
  | "mailCommand"
  | "command";

export type PaletteBadgeTone = "working" | "warning" | "success" | "muted" | "destructive";

export type PaletteBadge = {
  readonly label: string;
  readonly tone?: PaletteBadgeTone;
  readonly dot?: "working" | "waiting" | "done" | "unread";
};

export type PalettePromptSpec = {
  readonly title: string;
  readonly placeholder: string;
  readonly initialValue: string;
  readonly submitLabel?: string;
  readonly allowEmpty?: boolean;
  /** Submitting moves no focus, so closing the palette gives it back to where it was. */
  readonly keepsFocus?: boolean;
  readonly onSubmit: (value: string) => void;
};

export type PaletteSubAction = {
  readonly id: string;
  readonly title: string;
  readonly subtitle?: string;
  readonly shortcut?: string;
  readonly icon?: LucideIcon;
  readonly destructive?: boolean;
  readonly enabled?: boolean;
  readonly disabledReason?: string;
  readonly keepOpen?: boolean;
  /** Running this moves no focus, so closing the palette gives it back to where it was. */
  readonly keepsFocus?: boolean;
  /** Opens the built-in live theme preview picker mode inside CommandPalette. */
  readonly openThemesMode?: true;
  readonly prompt?: PalettePromptSpec;
  readonly run?: () => void;
};

export type PaletteSecondaryAction = {
  readonly label: string;
  readonly title: string;
  readonly ariaLabel?: string;
  readonly enabled: boolean;
  readonly run: () => void;
};

export type PaletteItem = {
  readonly id: string;
  /** Stable key used for MRU persistence; omit for private or ephemeral items. */
  readonly mruKey?: string;
  readonly kind: PaletteItemKind;
  readonly section: string;
  readonly title: string;
  readonly subtitle?: string;
  /** Extra search terms (branch, full path, project name, URL, keywords). */
  readonly aliases?: readonly string[];
  readonly icon: LucideIcon;
  readonly badge?: PaletteBadge;
  readonly shortcut?: string;
  readonly enabled?: boolean;
  readonly disabledReason?: string;
  readonly keepOpen?: boolean;
  /** Running this moves no focus, so closing the palette gives it back to where it was. */
  readonly keepsFocus?: boolean;
  /** Opens the built-in live theme preview picker mode inside CommandPalette. */
  readonly openThemesMode?: true;
  readonly prompt?: PalettePromptSpec;
  /** Primary action executed on Enter or click. */
  readonly run?: () => void;
  /** Secondary action executed on Alt+Enter or the inline trailing button (e.g. Split). */
  readonly secondaryAction?: PaletteSecondaryAction;
  /** Contextual sub-actions shown in the drill-down view (→ at end of input or Mod+.). */
  readonly subActions?: readonly PaletteSubAction[];
  /** Preserved command identifier exposed via `data-command-id`. */
  readonly commandId?: string;
  /** Higher values sort first inside the Needs Attention section. */
  readonly attentionRank?: number;
  /** Hide from empty-query browsing when true (still discoverable by search or scope prefix). */
  readonly hideWhenEmpty?: boolean;
};

export type PaletteFilteredItem = {
  readonly item: PaletteItem;
  readonly ranges: readonly FuzzyRange[];
  readonly subtitleRanges: readonly FuzzyRange[];
  readonly score: number;
};

export type PaletteSection = {
  readonly id: string;
  readonly label: string;
  readonly items: readonly PaletteFilteredItem[];
};
