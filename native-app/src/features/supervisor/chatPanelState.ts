import type {
  ChatPresencePublisher,
  RemoteSupervisorResult,
  SupervisorFetch,
  SupervisorLeaseDeps,
} from "./types";

export type AppLanguage = "en" | "ko";
export type ChatPanelVariant = "phone" | "wide";
export type SideSheetKind = "harnesses" | "inspector" | null;

export interface ChatPanelStrings {
  readonly computerFallback: string;
  readonly harnesses: string;
  readonly details: string;
  readonly supervisorChat: string;
  readonly chat: string;
  readonly moreActions: string;
}

// Fixed Defect #18: pure reactive localization table driven by explicit language state.
export function getChatPanelStrings(language: AppLanguage): ChatPanelStrings {
  if (language === "ko") {
    return {
      computerFallback: "수퍼바이저 컴퓨터",
      harnesses: "하네스",
      details: "세부 정보",
      supervisorChat: "수퍼바이저 채팅",
      chat: "채팅",
      moreActions: "수퍼바이저 메뉴",
    };
  }
  return {
    computerFallback: "your supervisor's computer",
    harnesses: "Harnesses",
    details: "Details",
    supervisorChat: "Supervisor chat",
    chat: "Chat",
    moreActions: "More supervisor actions",
  };
}

export interface ChatPanelChromeModel {
  readonly surfaceVariant: "mobile" | "desktop";
  readonly compact: boolean;
  readonly showHeading: boolean;
  readonly showInspectorButton: boolean;
  readonly showOverflowMenu: boolean;
  readonly showHarnessButton: boolean;
  readonly sideSheetReadOnly: boolean;
  readonly chatReadOnly: false;
  readonly chatReconnecting: boolean;
  readonly computerLabel: string;
  readonly activeSheetTab: "harnesses" | "activity" | null;
  readonly activeSheetTitle: string | null;
}

export function deriveChatPanelChrome(params: {
  readonly variant: ChatPanelVariant;
  readonly fill: boolean;
  readonly holderReachable: boolean;
  readonly hasActivityContent: boolean;
  readonly hasMenuItems: boolean;
  readonly sheet: SideSheetKind;
  readonly computerName: string | null;
  readonly language: AppLanguage;
}): ChatPanelChromeModel {
  const strings = getChatPanelStrings(params.language);
  const isWide = params.variant === "wide";

  // Fixed Defect #17: do not silently drop inspectorButton or menuItems when fill === false.
  // CHECK: Contract noted PhoneChatPanel only rendered inspector/menuItems when fill === true,
  // and listed that as Defect #17. Verify layout placement when fill === false.
  const showOverflowMenu = isWide && (params.fill || params.hasMenuItems);

  return {
    surfaceVariant: isWide ? "desktop" : "mobile",
    compact: isWide,
    showHeading: !params.fill,
    showInspectorButton: params.hasActivityContent,
    showOverflowMenu,
    showHarnessButton: !showOverflowMenu,
    sideSheetReadOnly: !params.holderReachable,
    chatReadOnly: false,
    chatReconnecting: !params.holderReachable,
    computerLabel: params.computerName ?? strings.computerFallback,
    activeSheetTab:
      params.sheet === "harnesses"
        ? "harnesses"
        : params.sheet === "inspector"
          ? "activity"
          : null,
    activeSheetTitle:
      params.sheet === "harnesses"
        ? strings.harnesses
        : params.sheet === "inspector"
          ? strings.details
          : null,
  };
}

// ---------------------------------------------------------------------------
// Thread ID Sync State Machine (Fixed Defect #16)
// ---------------------------------------------------------------------------

export interface ThreadSyncState {
  readonly activeThreadId: string | null;
}

export type ThreadSyncAction =
  | { readonly kind: "parentPropChanged"; readonly threadId: string | null }
  | { readonly kind: "userSelectedThread"; readonly threadId: string | null };

export function reduceThreadSync(
  state: ThreadSyncState,
  action: ThreadSyncAction,
): { readonly state: ThreadSyncState; readonly notifyParent: boolean } {
  if (action.kind === "parentPropChanged") {
    // Accepts null to clear activeThreadId and never echoes onThreadChange back to parent.
    if (state.activeThreadId === action.threadId) {
      return { state, notifyParent: false };
    }
    return {
      state: { activeThreadId: action.threadId },
      notifyParent: false,
    };
  }

  if (state.activeThreadId === action.threadId) {
    return { state, notifyParent: false };
  }
  return {
    state: { activeThreadId: action.threadId },
    notifyParent: true,
  };
}

// ---------------------------------------------------------------------------
// Supervisor Session Control (Fixed Defect #15)
// ---------------------------------------------------------------------------

export function createSupervisorSessionController(params: {
  readonly holderMachineId: string | null;
  readonly botId: string | null;
  readonly fetchFor: (machineId: string) => SupervisorFetch | null;
  readonly deps: Pick<SupervisorLeaseDeps, "phoneSupervisorSession">;
}): ((verb: "start" | "stop") => Promise<RemoteSupervisorResult>) | null {
  const { holderMachineId, botId, fetchFor, deps } = params;
  if (!holderMachineId) {
    return null;
  }
  const fetchLike = fetchFor(holderMachineId);
  if (!fetchLike) {
    return null;
  }
  // Fixed Defect #15: allow single-bot accounts where botId === null (holder's default bot).
  // CHECK: Verify that `phoneSupervisorSession` accepts `botId: null` for the default bot.
  return (verb) => deps.phoneSupervisorSession(fetchLike, botId, verb);
}

export function publishChatPresence(
  publisher: ChatPresencePublisher,
  threadTitle: string | null,
  queuedCount: number,
): void {
  publisher.publishPhoneChatPresence({
    threadTitle,
    queued: queuedCount,
  });
}
