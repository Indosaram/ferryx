/**
 * Chat density: one chat renderer serves a desktop pane (pointer, t3code desktop density:
 * 46rem reading/composer column, 14px reading text, quiet text-xs composer controls, flat
 * work log) and a phone (touch, 44px targets, 16px inputs so iOS does not zoom). The density
 * is decided once by the surface that mounts the chat and read by every chat component below it.
 *
 * `chatDensityClasses(density)` is the single source of truth for density-dependent layout and
 * typography classes. Every `MOBILE` entry preserves the phone layout byte-for-byte.
 *
 * Unwrapped components read "mobile": the standalone phone client and the legacy suites that
 * mount a component on its own keep their touch targets.
 */
import React, { createContext, useContext } from "react";

export type ChatDensity = "desktop" | "mobile";

const ChatDensityContext = createContext<ChatDensity>("mobile");

export function ChatDensityProvider({ value, children }: { value: ChatDensity; children: React.ReactNode }) {
  return <ChatDensityContext.Provider value={value}>{children}</ChatDensityContext.Provider>;
}

export function useChatDensity(): ChatDensity {
  return useContext(ChatDensityContext);
}

export interface ChatDensityClasses {
  /** Assistant prose text size and line height. */
  readonly prose: string;
  /** Highlighted prose when thread find is open. */
  readonly proseHighlight: string;
  /** Reading column max-width (shared left and right edges with the composer on desktop). */
  readonly columnWidth: string;
  /** Stream scroll container horizontal and vertical padding. */
  readonly streamPadding: string;
  /** User message row max-width. */
  readonly userRow: string;
  /** User message bubble corner radius, border, padding, and typography. */
  readonly userBubble: string;
  /** Outer composer form container (single column on desktop; framed panel on mobile). */
  readonly composerForm: string;
  /** The card an answer's prose sits in; a phone gives the prose the whole width instead. */
  readonly assistantBubble: string;
  /** Footer horizontal gutter shared by the decision dock and composer. */
  readonly footerGutter: string;
  /** Inner composer width and padding wrapper around the card. */
  readonly composerInner: string;
  /** Single composer card corner radius (`rounded-2xl` on desktop). */
  readonly composerSurface: string;
  /** The composer textarea: 16px on a phone so focusing it never zooms the page. */
  readonly input: string;
  /** Composer controls footer row padding. */
  readonly composerControlsRow: string;
  /** Composer left controls group layout. */
  readonly composerLeftGroup: string;
  /** Composer right controls group layout. */
  readonly composerRightGroup: string;
  /** Composer session options wrapper layout. */
  readonly sessionOptionsWrap: string;
  /** A pill trigger in the composer toolbar or a header. */
  readonly pill: string;
  /** Option row inside a composer popover or bottom sheet. */
  readonly optionRow: string;
  /** Text input inside a composer option panel (e.g. additional directories). */
  readonly optionInput: string;
  /** A square icon button (code block header, option remove). */
  readonly iconButton: string;
  /** Add-item icon button inside composer session options. */
  readonly optionAddButton: string;
  /** Composer toolbar icon button (attach, mic, hints, multi-target voice, send menu). */
  readonly composerToolButton: string;
  /** Composer primary circular action button (Send / Stop). */
  readonly composerActionButton: string;
  /** Composer primary pill action button (Interrupt / Queue / Steer). */
  readonly composerActionPill: string;
  /** Composer toolbar icon glyph size. */
  readonly composerIcon: string;
  /** Composer Stop icon glyph size. */
  readonly composerStopIcon: string;
  /** Message actions bar visibility (hover/focus reveal on desktop; always visible on mobile). */
  readonly messageActionsBar: string;
  /** Message actions bar pinned visibility while showing copied/failed feedback. */
  readonly messageActionsPinned: string;
  /** Message copy button size and hover chrome. */
  readonly messageCopyButton: string;
  /** Code block header bar height. */
  readonly codeBlockHeader: string;
  /** One work row or option row. */
  readonly row: string;
  /** Work row disclosure chevron top alignment offset. */
  readonly workChevronOffset: string;
  /** Work row label text size and line height. */
  readonly workRowText: string;
  /** Work group disclosure toggle button sizing and typography. */
  readonly workGroupToggle: string;
  /** Work group body gap and indentation (flat indented work log on desktop). */
  readonly workGroupBody: string;
  /** Worked-for disclosure toggle sizing and text. */
  readonly workedForToggle: string;
  /** Legacy tool call expanded panel chrome (flat indented log on desktop; bordered surface on mobile). */
  readonly toolCallBody: string;
  /** Background task result container (flat on desktop; bordered card on mobile). */
  readonly taskResultCard: string;
  /** Background task result summary row padding, height, and text size. */
  readonly taskResultSummary: string;
  /** Background task result expanded detail container. */
  readonly taskResultBody: string;
  /** Disclosure summary row height (compaction, abandoned branch, notice, skill). */
  readonly disclosureSummary: string;
  /** Suggestion menu / stash menu option row height and typography. */
  readonly suggestionRow: string;
  /** Queue tray icon action button size. */
  readonly trayIconButton: string;
  /** Queue tray disclosure chip / warning action button sizing. */
  readonly trayActionButton: string;
  /** Decision dock wrapper padding and alignment. */
  readonly decisionDock: string;
  /** Decision shelf header and folded bar sizing and typography. */
  readonly decisionShelfHeader: string;
  /** Decision shelf Show/Later action button sizing. */
  readonly decisionShelfAction: string;
  /** Decision shelf prev/next pager button sizing. */
  readonly decisionShelfPagerButton: string;
  /** Prompt card option row sizing and typography. */
  readonly promptOption: string;
  /** Prompt card primary/secondary action button sizing. */
  readonly promptAction: string;
  /** Inline message utility control sizing (table copy, mermaid toggle). */
  readonly inlineControl: string;
  /** Assistant selection toolbar button sizing. */
  readonly selectionToolbar: string;
  /** Thread find bar input sizing and typography (16px on mobile to prevent iOS zoom). */
  readonly findInput: string;
  /** Continuation strip wrapper padding and alignment. */
  readonly continuationStrip: string;
  /** Continuation button height and text size. */
  readonly continuationButton: string;
  /** The pane header bar. */
  readonly header: string;
  /** Header title and subtitle/breadcrumb container layout. */
  readonly headerTitleGroup: string;
  /** Header primary title typography. */
  /** With no back button before it, the title lines up with the messages below. */
  readonly headerTitleAlone: string;
  readonly headerTitle: string;
  /** Header subtitle / breadcrumb context typography. */
  readonly headerSubtitle: string;
  /** Header token-usage badge sizing and typography. */
  readonly headerTokenUsage: string;
  /** Header Chat/Terminal view switch sizing. */
  /** Scroll-to-latest floating pill button sizing. */
  readonly scrollPill: string;
}

const DESKTOP: ChatDensityClasses = {
  prose: "text-sm leading-relaxed",
  proseHighlight: "text-sm leading-relaxed",
  columnWidth: "max-w-[46rem]",
  streamPadding: "px-5 pt-4 pb-3",
  userRow: "max-w-[80%]",
  userBubble: "rounded-2xl px-3.5 py-2 text-sm leading-relaxed",
  assistantBubble: "min-w-0 w-fit max-w-full rounded-2xl border border-chat-border bg-chat-surface px-4 py-3 [&_.chat-markdown>:last-child]:mb-0",
  composerForm: "mx-auto flex w-full max-w-[46rem] flex-col pb-3 pt-1 select-none",
  footerGutter: "px-5",
  composerInner: "flex w-full flex-col",
  composerSurface: "rounded-2xl",
  input: "min-h-10 px-4 pt-3 text-sm",
  composerControlsRow: "px-2 pb-2 pt-1",
  composerLeftGroup: "shrink-0 items-center gap-1",
  composerRightGroup: "min-w-0 flex-1 flex-wrap items-center justify-end gap-1",
  sessionOptionsWrap: "min-w-0 flex-wrap gap-0.5",
  pill: "h-7 rounded-lg bg-transparent px-1.5 text-[13px] font-medium text-chat-foreground-secondary hover:bg-chat-surface-hover hover:text-chat-foreground",
  optionRow: "min-h-8 text-[13px]",
  optionInput: "h-8 text-xs",
  iconButton: "size-7",
  optionAddButton: "size-8",
  composerToolButton: "size-7",
  composerActionButton: "size-8",
  composerActionPill: "h-7 text-xs",
  composerIcon: "size-4",
  composerStopIcon: "size-3",
  messageActionsBar:
    "opacity-0 transition-opacity duration-150 focus-within:opacity-100 group-hover/message:opacity-100 motion-reduce:transition-none",
  messageActionsPinned: "opacity-100",
  messageCopyButton: "size-7 hover:bg-chat-surface-hover",
  codeBlockHeader: "h-9",
  row: "min-h-6 py-0.5",
  workChevronOffset: "mt-[3px]",
  workRowText: "text-sm leading-relaxed",
  workGroupToggle: "min-h-6 py-0.5 text-sm leading-relaxed",
  workGroupBody: "gap-0.5 pl-4",
  workedForToggle: "min-h-6 px-1 text-sm leading-relaxed",
  toolCallBody: "border-l-2 border-chat-border pl-3",
  taskResultCard: "",
  taskResultSummary: "min-h-6 rounded-md px-0.5 py-0.5 text-sm leading-relaxed",
  taskResultBody: "ml-5 mt-1 mb-1.5 border-l-2 border-chat-border pl-3",
  disclosureSummary: "min-h-8",
  suggestionRow: "min-h-8 text-xs",
  trayIconButton: "size-7",
  trayActionButton: "min-h-7 text-xs",
  decisionDock: "mx-auto w-full max-w-[46rem]",
  decisionShelfHeader: "min-h-9 px-3 text-xs",
  decisionShelfAction: "h-7 text-xs",
  decisionShelfPagerButton: "size-7",
  promptOption: "min-h-8 py-1.5 text-[13px]",
  promptAction: "min-h-8 px-3 text-xs",
  inlineControl: "min-h-7 text-xs",
  selectionToolbar: "min-h-8",
  findInput: "min-h-7 text-sm",
  continuationStrip: "mx-auto w-full max-w-[46rem] pt-2",
  continuationButton: "h-7 px-2.5 text-xs",
  header: "h-10 px-3",
  headerTitleGroup: "flex-1 items-center gap-1.5",
  headerTitleAlone: "",
  headerTitle: "text-sm font-medium",
  headerSubtitle: "text-sm text-chat-foreground-secondary",
  headerTokenUsage: "h-7 px-1.5 text-xs",
  scrollPill: "min-h-8 px-3 text-xs",
};

const MOBILE: ChatDensityClasses = {
  prose: "text-base leading-[1.6]",
  proseHighlight: "text-base leading-relaxed",
  columnWidth: "max-w-[780px]",
  streamPadding: "px-3 pt-4 pb-3 sm:px-5",
  userRow: "max-w-[88%]",
  userBubble: "rounded-2xl border border-chat-border/50 px-3.5 py-2.5 text-base leading-[1.6]",
  assistantBubble: "",
  composerForm:
    "mx-auto mb-2 flex w-[calc(100%-1.5rem)] max-w-[60rem] flex-col rounded-xl bg-chat-composer-panel pb-safe select-none",
  footerGutter: "",
  composerInner: "mx-auto flex w-full max-w-[780px] flex-col px-3 py-2",
  composerSurface: "rounded-[20px]",
  input: "min-h-11 px-3.5 pt-2.5 text-base",
  composerControlsRow: "px-2 pb-1.5 pt-0.5",
  composerLeftGroup: "min-w-0 flex-1 flex-nowrap items-center gap-1 overflow-x-auto scrollbar-none [mask-image:linear-gradient(to_right,black_calc(100%-24px),transparent)]",
  composerRightGroup: "shrink-0 items-center gap-1",
  sessionOptionsWrap: "shrink-0 flex-nowrap gap-1",
  pill: "min-h-11 min-w-11 justify-center rounded-full bg-transparent px-2.5 text-[13.5px] text-chat-foreground-secondary hover:bg-chat-surface-hover hover:text-chat-foreground",
  optionRow: "min-h-11 text-[15px]",
  optionInput: "min-h-11 text-base",
  iconButton: "size-11",
  optionAddButton: "size-11",
  composerToolButton: "size-11",
  composerActionButton: "size-11",
  composerActionPill: "h-11 text-sm",
  composerIcon: "size-5",
  composerStopIcon: "size-3.5",
  messageActionsBar: "",
  messageActionsPinned: "",
  messageCopyButton: "-my-2.5 size-11",
  codeBlockHeader: "h-11",
  row: "min-h-11 py-1",
  workChevronOffset: "mt-1",
  workRowText: "text-sm leading-snug",
  workGroupToggle: "min-h-11 py-1 text-sm",
  workGroupBody: "gap-1",
  workedForToggle: "min-h-11 pr-3 text-sm",
  toolCallBody: "rounded-lg border border-chat-border bg-chat-surface px-3 py-2",
  taskResultCard: "rounded-lg border border-chat-border bg-chat-surface",
  taskResultSummary: "min-h-11 rounded-lg px-2.5 py-1.5 text-sm",
  taskResultBody: "border-t border-chat-border px-2.5 py-2",
  disclosureSummary: "min-h-11",
  suggestionRow: "min-h-11 text-sm",
  trayIconButton: "size-11",
  trayActionButton: "min-h-11 text-sm",
  decisionDock: "px-3 sm:px-5",
  decisionShelfHeader: "min-h-10 px-3.5 text-[13px]",
  decisionShelfAction: "min-h-11",
  decisionShelfPagerButton: "size-10",
  promptOption: "min-h-11 py-2 text-[14px]",
  promptAction: "min-h-11 px-4 text-sm",
  inlineControl: "min-h-9 text-xs",
  selectionToolbar: "min-h-11",
  findInput: "min-h-11 text-base",
  continuationStrip: "px-3 pt-2",
  continuationButton: "h-11 px-3 text-sm",
  header: "px-1 py-1",
  headerTitleGroup: "flex-col",
  headerTitleAlone: "pl-2",
  headerTitle: "text-sm font-semibold",
  headerSubtitle: "font-mono text-xs text-chat-foreground-secondary",
  headerTokenUsage: "",
  scrollPill: "min-h-11 px-4 text-sm",
};

export function chatDensityClasses(density: ChatDensity): ChatDensityClasses {
  return density === "desktop" ? DESKTOP : MOBILE;
}
