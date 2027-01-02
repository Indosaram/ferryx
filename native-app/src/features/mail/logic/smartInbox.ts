import type { SmartInboxEmail } from "./ports";

export type SmartSectionKey =
  | "pinned"
  | "personal"
  | "notification"
  | "newsletter"
  | "promotion";

export const SMART_SECTION_ORDER: readonly SmartSectionKey[] = [
  "pinned",
  "personal",
  "notification",
  "newsletter",
  "promotion",
];

export const DEFAULT_COLLAPSED_SECTIONS: Readonly<Record<SmartSectionKey, boolean>> = {
  pinned: false,
  personal: false,
  notification: false,
  newsletter: true,
  promotion: true,
};

export const UNIQUE_SENDER_AVATAR_CAP = 3;
export const SECTION_HEADER_ESTIMATE_PX = 36;
export const SMART_INBOX_OVERSCAN = 3;
/**
 * CHECK: JSDOM fallback visible window (`30`) comes from web virtualizer tests;
 * keep constant for parity, though native FlatList/FlashList may not need it.
 */
export const FALLBACK_VISIBLE_ITEMS = 30;

export type ListDensity = "default" | "compact";

export function estimateSmartInboxRowHeight(options: {
  readonly estimateRowHeight?: number;
  readonly isMobile: boolean;
  readonly density?: ListDensity;
}): number {
  if (options.estimateRowHeight !== undefined) {
    return options.estimateRowHeight;
  }
  if (options.isMobile) return 116;
  return options.density === "compact" ? 62 : 82;
}

export interface UniqueSender {
  readonly key: string;
  readonly email: string;
  readonly name: string | null;
}

/**
 * Collects up to `cap` unique senders in email array order.
 * CHECK: `collectUniqueSenders` implementation is not shown in the contract;
 * deduplicating case-insensitively on `sender_email ?? sender` is assumed.
 */
export function collectUniqueSenders(
  emails: readonly SmartInboxEmail[],
  cap: number = UNIQUE_SENDER_AVATAR_CAP,
): readonly UniqueSender[] {
  if (cap <= 0) return [];
  const seen = new Set<string>();
  const result: UniqueSender[] = [];
  for (const email of emails) {
    const rawAddress = (email.sender_email ?? email.sender ?? "").trim();
    if (!rawAddress) continue;
    const key = rawAddress.toLowerCase();
    if (seen.has(key)) continue;
    seen.add(key);
    result.push({
      key,
      email: rawAddress,
      name: email.sender_name ?? null,
    });
    if (result.length >= cap) break;
  }
  return result;
}

export function classifySmartSection(
  email: SmartInboxEmail,
  pinnedIds?: ReadonlySet<string>,
): SmartSectionKey {
  if (email.is_pinned || pinnedIds?.has(email.id)) {
    return "pinned";
  }
  const cat = (email.smart_category ?? "personal").toLowerCase();
  if (cat === "notification" || cat === "newsletter" || cat === "promotion") {
    return cat;
  }
  return "personal";
}

export interface SmartSection<TEmail extends SmartInboxEmail = SmartInboxEmail> {
  readonly key: SmartSectionKey;
  readonly emails: readonly TEmail[];
  readonly totalCount: number;
  readonly unreadCount: number;
  readonly isOpen: boolean;
  readonly uniqueSenders: readonly UniqueSender[];
  readonly canArchive: boolean;
  readonly isArchiving: boolean;
}

export function buildSmartSections<TEmail extends SmartInboxEmail>(params: {
  readonly emails: readonly TEmail[];
  readonly pinnedIds?: ReadonlySet<string>;
  readonly collapsed: Readonly<Record<SmartSectionKey, boolean>>;
  readonly hasArchiveHandler: boolean;
  readonly archivingSections?: ReadonlySet<SmartSectionKey>;
}): readonly SmartSection<TEmail>[] {
  const groups: Record<SmartSectionKey, TEmail[]> = {
    pinned: [],
    personal: [],
    notification: [],
    newsletter: [],
    promotion: [],
  };

  for (const email of params.emails) {
    const key = classifySmartSection(email, params.pinnedIds);
    groups[key].push(email);
  }

  const sections: SmartSection<TEmail>[] = [];
  for (const key of SMART_SECTION_ORDER) {
    const items = groups[key];
    if (items.length === 0) continue;
    const isOpen = !params.collapsed[key];
    // CHECK: Unread field name on EmailSummary is not shown; assuming `is_read === false`.
    const unreadCount = items.reduce((acc, email) => acc + (email.is_read === false ? 1 : 0), 0);
    sections.push({
      key,
      emails: items,
      totalCount: items.length,
      unreadCount,
      isOpen,
      uniqueSenders: isOpen ? [] : collectUniqueSenders(items, UNIQUE_SENDER_AVATAR_CAP),
      canArchive: params.hasArchiveHandler && key !== "pinned",
      isArchiving: params.archivingSections?.has(key) ?? false,
    });
  }

  return sections;
}

export type FocusHandoffTarget =
  | { readonly kind: "row"; readonly emailId: string; readonly sectionKey: SmartSectionKey; readonly preventScroll: boolean }
  | { readonly kind: "sectionHeader"; readonly sectionKey: SmartSectionKey; readonly preventScroll: boolean };

/**
 * Resolves where focus should move when pinning/unpinning moves a focused row
 * into another section.
 */
export function resolveFocusHandoff<TEmail extends SmartInboxEmail>(params: {
  readonly emailId: string;
  readonly sections: readonly SmartSection<TEmail>[];
  readonly usedPointer: boolean;
}): FocusHandoffTarget | null {
  for (const section of params.sections) {
    if (section.emails.some((email) => email.id === params.emailId)) {
      if (section.isOpen) {
        return {
          kind: "row",
          emailId: params.emailId,
          sectionKey: section.key,
          preventScroll: params.usedPointer,
        };
      }
      return {
        kind: "sectionHeader",
        sectionKey: section.key,
        preventScroll: params.usedPointer,
      };
    }
  }
  return null;
}

export interface SmartInboxState {
  readonly collapsed: Readonly<Record<SmartSectionKey, boolean>>;
  readonly archivingSections: ReadonlySet<SmartSectionKey>;
}

export type SmartInboxAction =
  | { readonly type: "TOGGLE_SECTION"; readonly key: SmartSectionKey }
  | { readonly type: "SET_COLLAPSED"; readonly collapsed: Partial<Record<SmartSectionKey, boolean>> }
  | { readonly type: "ARCHIVE_STARTED"; readonly key: SmartSectionKey }
  | { readonly type: "ARCHIVE_FINISHED"; readonly key: SmartSectionKey };

export function createInitialSmartInboxState(
  persistedCollapsed?: Partial<Record<SmartSectionKey, boolean>>,
): SmartInboxState {
  return {
    collapsed: {
      ...DEFAULT_COLLAPSED_SECTIONS,
      ...persistedCollapsed,
    },
    archivingSections: new Set<SmartSectionKey>(),
  };
}

export function smartInboxReducer(
  state: SmartInboxState,
  action: SmartInboxAction,
): SmartInboxState {
  switch (action.type) {
    case "TOGGLE_SECTION": {
      const nextCollapsed = {
        ...state.collapsed,
        [action.key]: !state.collapsed[action.key],
      };
      return { ...state, collapsed: nextCollapsed };
    }
    case "SET_COLLAPSED": {
      return {
        ...state,
        collapsed: {
          ...DEFAULT_COLLAPSED_SECTIONS,
          ...action.collapsed,
        },
      };
    }
    case "ARCHIVE_STARTED": {
      if (state.archivingSections.has(action.key)) return state;
      const next = new Set(state.archivingSections);
      next.add(action.key);
      return { ...state, archivingSections: next };
    }
    case "ARCHIVE_FINISHED": {
      if (!state.archivingSections.has(action.key)) return state;
      const next = new Set(state.archivingSections);
      next.delete(action.key);
      return { ...state, archivingSections: next };
    }
  }
}

export interface SmartInboxController {
  getState(): SmartInboxState;
  subscribe(listener: () => void): () => void;
  toggleSection(key: SmartSectionKey): void;
  exportCollapsed(): Readonly<Record<SmartSectionKey, boolean>>;
  /**
   * Double-tap guarded section archive. Returns `false` if skipped (pinned, empty,
   * no handler, or archive already in flight for this section).
   */
  archiveSection(key: SmartSectionKey, emailIds: readonly string[]): Promise<boolean>;
}

export function createSmartInboxController(options: {
  readonly persistedCollapsed?: Partial<Record<SmartSectionKey, boolean>>;
  readonly onPersistCollapsed?: (collapsed: Readonly<Record<SmartSectionKey, boolean>>) => void;
  readonly onArchiveSection?: (key: SmartSectionKey, ids: readonly string[]) => Promise<void>;
}): SmartInboxController {
  let state = createInitialSmartInboxState(options.persistedCollapsed);
  const listeners = new Set<() => void>();

  function dispatch(action: SmartInboxAction): void {
    const next = smartInboxReducer(state, action);
    if (next === state) return;
    state = next;
    for (const listener of [...listeners]) listener();
  }

  return {
    getState: () => state,
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    toggleSection(key) {
      dispatch({ type: "TOGGLE_SECTION", key });
      options.onPersistCollapsed?.(state.collapsed);
    },
    exportCollapsed: () => ({ ...state.collapsed }),
    async archiveSection(key, emailIds) {
      if (!options.onArchiveSection) return false;
      if (key === "pinned" || emailIds.length === 0) return false;
      if (state.archivingSections.has(key)) return false;

      dispatch({ type: "ARCHIVE_STARTED", key });
      try {
        await options.onArchiveSection(key, [...emailIds]);
        return true;
      } finally {
        dispatch({ type: "ARCHIVE_FINISHED", key });
      }
    },
  };
}
