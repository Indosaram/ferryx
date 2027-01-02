import { ChevronDown, LoaderCircle, MailPlus, Plus } from "lucide-react";
import { turnWithoutHubContext } from "../lib/hubContext";
import React, { lazy, Suspense, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { Toaster } from "../components/ui/sonner";
import { StopSupervisorDialog } from "../components/StopSupervisorDialog";
import { createCoalescedRunner } from "./coalescedRunner";
import {
  createEndpointRefreshController,
  detectDirectRuntime,
  fetchCapabilitiesPublishedOrigins,
  isDirectPathEnabled,
  normalizeDirectCandidateOrigin,
  setDirectPathEnabled,
  type CandidateEndpoint,
  type CandidateEndpointType,
  type DirectRouteStats,
  type EndpointRefreshController,
  type TransportPreference,
} from "../lib/directPathUpgrade";
import { classifySchemaCompatibility } from "../lib/canonicalOutcome";
import { cn } from "../lib/cn";
import { TAKEOVER_PRESS_LIFETIME_MS } from "../lib/takeoverPresses";
import type { TakeoverFrom } from "./RemoteTerminal";
import { usePaneToOpen } from "./usePaneToOpen";
import { SCHEMA_MAJOR, type SchemaCompatibility, type SchemaGate } from "../lib/scopedContracts";
import { plainLaneWorkspaceId } from "../lib/sidebarPersistence";
import {
  createDiagnosticsUploader,
  deviceDiagnosticsRing,
  DEVICE_LOGS_PATH,
  recordDeviceDiagnostic,
} from "../lib/deviceDiagnostics";
import {
  clearRemoteAuthToken,
  getRemoteAuthToken,
  setRemoteAuthToken,
} from "../lib/remoteClient";
import { accountHomeRelayRoute, dialRelay } from "../lib/homeRelay";
import {
  getHostTransportPreference,
  hostHomeRelayRoute,
  remoteHostStore,
  replaceHostPublishedOrigins,
  selectActiveHost,
  setCachedDirectRoute,
  setHostTransportPreference,
} from "../state/remoteHostStore";
import { useSoftKeyboardOpen } from "../components/MobileKeyDock";
import { subscribeSoftKeyboard, visibleViewport } from "../lib/softKeyboard";
import { MobileHostDrawer } from "./MobileHostDrawer";
import {
  contextName,
  getRemoteDocumentTitle,
  mirrorInventory,
  normalizeRemoteWorkspaceState,
  paneSelectionOption,
  RemoteWorkspaceMirror,
  sidebarRowOption,
  sidebarSessionOption,
  sshOwnerTarget,
  useRemoteDesktopSidebar,
  type RemoteContextOption,
  type RemoteTerminalItem,
  type RemoteTerminalTabInfo,
  type RemoteWorkspaceModel,
} from "./RemoteSessionList";
import { BUILD_STAMP } from "../lib/buildStamp";
import { stripTabs } from "./RemoteTerminalTabStrip";
import type { SharedTabPane } from "./remoteSidebarSource";
import { arrangeBySharedLayout, nameBySharedLayout, orderBySharedLayout, useSharedTabPanes } from "./useSharedTabPanes";
import { sidebarAttentionByMachine } from "./remoteSidebarLive";
import { isIosCompanion, isMobileCompanion } from "../lib/clientRuntime";
import { MobileTopBar, type MobileTopBarActivityState } from "./chat/MobileTopBar";
import {
  harnessDescriptor,
  HarnessIcon,
  ModelReasoningSheet,
  REASONING_EFFORTS,
  sheetEffortFor,
  type HarnessId,
  type ReasoningEffortId,
} from "./chat/ModelReasoningSheet";
import {
  buildSessionAgentLaunchStartup,
  getChatAgentLaunchCapabilities,
  isChatPermissionMode,
  LAUNCHABLE_CHAT_AGENTS,
  normalizeLaunchAgentId,
  phoneOpener,
  resolveLaunchEffort,
  SESSION_AGENT_LAUNCH_CAPABILITY,
  type ChatModelInfo,
  type ChatPermissionMode,
  type SessionCreateStartup,
} from "../lib/chatLaunchTypes";
import { ChatDensityProvider } from "./chat/ChatDensityContext";
import { MobileSessionSwitcherSheet } from "./chat/MobileSessionSwitcherSheet";
import { hasOwnName, sessionLabel } from "./sessionLabel";
import { machineDisplayLabel } from "../lib/machineLabel";
import { MobileOverflowSheet } from "./chat/MobileOverflowSheet";
import { MobileSheet } from "./chat/MobileSheet";
import { PhoneVaultApprovals } from "./vault/PhoneVaultApprovals";
import {
  RemoteWorktreeDeleteSheet,
  WORKTREES_ROUTE,
  type WorktreeDeleteTarget,
  type WorktreeResponse,
  type WorktreeRetirementReceipt,
} from "./RemoteWorktreeDeleteSheet";
import { useRemoteWorktreeActions } from "./useRemoteWorktreeActions";
import {
  RemoteFileViewerSheet,
  WORKTREE_FILE_READ_ROUTE,
  type FileReadSendOptions,
  type FileViewerTarget,
  type MediaStreamTransport,
} from "./RemoteFileViewerSheet";
import {
  WORKTREE_FILE_STREAM_OPEN_ROUTE,
  WORKTREE_FILE_STREAM_PREFIX,
} from "./remoteFileRead";
import { listedWorktreeSessions, type RemoteSidebarTarget } from "./RemoteSidebar";
import { PhoneAlertsSettings } from "../components/settings/NotificationsSection";
import { useNotificationSettings } from "../lib/notificationSettings";
import { useApplyAppearanceSettings } from "../lib/appearanceSettings";
import { RemoteAppearanceButton, RemoteAppearanceSheet } from "./appearance/RemoteAppearanceSheet";
import { forgetPhoneAlerts, muteSessionPush, type PushRequest } from "../lib/pushSubscription";
import type { SidebarViewId } from "../components/sidebar/SidebarViewTabs";
import { backendSessionId, DecisionFocusContext, useDecisionDeepLink, type DecisionFocus } from "./decisionDeepLink";
import { usePanelPresence } from "./panelPresence";
import { SessionMuteContext, type SessionMute } from "./sessionMute";
import { capRetainedMessages } from "./agentConversation";
import {
  ReferenceHistoryFetchError,
  classifyReferenceHistoryBody,
  encodeReferenceHistoryAfter,
  referenceHistoryCursorForStream,
  referenceHistoryErrorIsIdentity,
  referenceHistoryFence,
  referenceHistoryNotice,
  type ReferenceHistoryFence,
} from "./agentConversation";
import type { MobileChatMessageProps } from "./chat/MobileChatMessage";
import type { MobileChatComposerHandle } from "./chat/MobileChatComposer";
import type { ComposerControlChange, ComposerControlNotice } from "./chat/MobileChatComposer";
import { applyReferenceControl, REFERENCE_CONTROL_EFFORT_ID } from "./chat/referenceControl";
import { referenceDrafts } from "./chat/referenceDraft";
import { TerminalLineDrafts } from "./terminalLineDrafts";
import { referenceQueues, type HeldMessage } from "./chat/referenceQueue";
import {
  SEND_QUEUE_CAPABILITY,
  SEND_QUEUE_UNSUPPORTED,
  legacyFollowUpTargets,
  pendingEnqueue,
  queuedNothing,
  useLegacyFollowUpMigration,
  useSendQueue,
  type SendQueueCall,
  type SendQueueParams,
} from "./chat/scheduledSendQueue";
import { ReferencePromptCard } from "./chat/ReferencePromptCard";
import { referenceAnswerAttachmentStore } from "./chat/promptAttach/referencePromptAttach";
import { answerAttachSeam, composerControlsFromCapabilities } from "./chat/workspace/seams";
import { imageActionHandlers } from "./chat/messages/imageActions";
import { usePaneChatPreferences } from "../lib/usePaneChatPreferences";
import {
  ANNOUNCE_LEVELS,
  DEFAULT_ANNOUNCE_LEVEL,
  saveAnnounceLevel,
  saveRenderMath,
  saveToolCallVisibility,
  TOOL_CALL_VISIBILITIES,
  type ToolCallVisibility,
} from "../lib/paneChatPreferences";
import type { AnnounceLevel } from "./chat/messages/announcer";
import type { ChipItem, ChipSources } from "./chat/composer/chipTypes";
import { revokeDrafts } from "./chat/composer/draftStorage";
import type { HostSttOption } from "./chat/useMultiDictation";
import { useReferenceImageCache, useStagedAttachmentPreviews } from "./chat/useReferenceImageCache";
import {
  ReferenceFileError,
  cancelReferenceChatFile,
  parseReferenceStagedFileList,
  referenceMentionInsertion,
  referenceMentionPathOf,
  referenceSentWords,
  stageReferenceChatFile,
  type ReferenceFileStagingTransport,
  referenceFileLimitMessage,
} from "./chat/referenceFiles";
import {
  referenceAnswerFromText,
  referenceAnswerHint,
} from "./chat/referencePromptAnswer";
import {
  REFERENCE_IMAGE_V1,
  REFERENCE_OUTCOME_UNKNOWN_CODE,
  REFERENCE_SUBMIT_MAX_CHARS,
  REFERENCE_HISTORY_DELTA_V1,
  REFERENCE_PAYLOAD_V1,
  REFERENCE_WORKSPACE_FILES_V1,
  TERMINAL_CONTINUE_V1,
  referenceAnswerIsSingleChoice,
  referenceChatRoute,
  referenceIsOutcomeUnknown,
  referenceMentionFor,
  canonicalReferenceRegistryId,
  referenceNativeKindFromRegistryId,
  referenceNativeKindIsNative,
  referencePromptNeedsConfirmation,
  sameReferenceTarget,
  referenceTargetKey,
  type ReferenceFileReceipt,
  type ReferenceHistoryAnchor,
  type ReferenceHistoryCursor,
  type ReferenceHistoryPage,
  type ReferenceImageRef,
  type ReferenceImageResponse,
  type ReferencePayloadRef,
  type ReferencePrompt,
  type ReferencePromptAnswer,
  type ReferencePromptAnswerPayload,
  type ReferenceStopCapability,
  type ReferenceStopPayload,
  type ReferenceSubmitPayload,
  type ReferenceTargetRef,
  type ReferenceTurn,
  type ReferenceWorkspaceFilesResponse,
} from "./chat/referenceTypes";
import { bindReferencePayloadRoute, loadReferencePayload } from "./chat/referencePayload";
import {
  createReferenceHistorySync,
  referenceHistoryTurnFingerprints,
  type HistoryReadReason,
  type HistoryReadTicket,
  type ReferenceHistorySync,
} from "./chat/referenceHistorySync";
import {
  continuationOutcomeUnknown,
  continuationUnknownHeld,
  holdContinuationUnknown,
  normalizeAgentProviderSession,
  providerSessionKeyForAgent,
} from "../lib/agentResume";
import { getContinuationAffordance } from "../lib/agentResumeAffordance";
import type { AgentContinueMode } from "../lib/tauri";
import type { AgentProviderSession, TerminalLifecycle, TerminalSession } from "../lib/types";
import {
  formatReferenceDuration,
  type ReferencePartRenderContext,
} from "./chat/MobileChatComponents";
import {
  buildRemoteSessionCreateRequest,
  CHAT_SESSION_ROWS,
  hostTransportUrl,
  noteTokenRotation,
  onDeviceTokenRotated,
  remoteFetch,
  remoteOpenSocket,
  remoteSocketTarget,
} from "./remoteClient";

import { AccountLoginPage } from "./AccountLoginPage";
import {
  connectionFailureGraceMs,
  rankConnectionFailure,
  isAutoScopeUnsupported,
  markAutoScopeUnsupported,
  useAccountWorktrees,
  type AccountWorktreeOption,
  type AcquireConnectionOutcome,
} from "./useAccountWorktrees";
import { useBoundedRead } from "./useBoundedRead";
import {
  HISTORY_READ_CAPABILITY,
  HISTORY_SEARCH_CAPABILITY,
  readRemoteHistoryByEntryKey,
  readRemoteHistoryConversation,
  RemoteSearchSheet,
  searchRemoteHistory,
  sessionIdForProviderSession,
  type RemoteHistoryHit,
  type RemoteHistorySearchRequest,
} from "./RemoteSearchSheet";
import {
  isAbsoluteRemotePath,
  isPathWithinWorktree,
  mergeSessionInventory,
  normalizeRemotePath,
  changesSessionList,
  parseInventoryEvent,
  parseMachineAgentStateFrame,
  parseSessionsPayload,
  preferredSessionForWorktree,
  selectInventorySession,
  type RemoteSessionInventory,
  type RemoteSessionInventoryEntry,
  isListedPane,
} from "./remoteSessionInventory";
import { canRetryPane, findReplacementRow, isPaneEnded, paneContinuityNotice, paneRetryRefusal } from "../lib/paneContinuity";
import { PANE_CONTINUITY_CAPABILITY } from "../lib/types";

const EXTERNAL_WORKTREE_SPAWN_V1 = "externalWorktreeSpawnV1";

const RemoteTerminal = lazy(() =>
  import("./RemoteTerminal").then((m) => ({ default: m.RemoteTerminal }))
);

const RemoteBrowserWorkspace = lazy(() =>
  import("./RemoteBrowserWorkspace").then((m) => ({ default: m.RemoteBrowserWorkspace }))
);
const RemoteBrowserNoTab = lazy(() =>
  import("./RemoteBrowserWorkspace").then((m) => ({ default: m.RemoteBrowserNoTab }))
);

/* Only a phone with its own mail loads this; mail's i18n comes first so no key shows raw. */
const ShellScheduledSendPrompt = lazy(() =>
  import("../mail/app/i18n")
    .then(() => import("../mail/app/components/common/ScheduledSendPrompt"))
    .then((module) => ({ default: module.ShellScheduledSendPrompt })),
);
const MobileChatWorkspace = lazy(() =>
  import("./chat/MobileChatWorkspace").then((m) => ({ default: m.MobileChatWorkspace }))
);
import {
  getStoredAccountSessionToken,
  getStoredAccountId,
  resolveStoredAccountId,
  ACCOUNT_SESSION_CHANGED_EVENT,
  getAccountContinuity,
  putAccountContinuity,
  AccountSessionError,
  type AccountContinuityPointer,
  getStoredAccountTokenOrigin,
  clearStoredAccountSessionToken,
  clearAccountPreferredSessions,
  getAccountPreferredSessionId,
  setAccountPreferredSessionId,
  getAccountLastSelectedTarget,
  setAccountLastSelectedTarget,
  clearAccountLastSelectedTarget,
  logoutAccountSession,
  allocateSession,
  createAccountConnection,
  openAccountWebSocket,
  getStoredAccountEntitlementSnapshot,
  storeAccountEntitlementSnapshot,
  clearStoredAccountEntitlementSnapshot,
  planLimitStateFromError,
  planLimitStateFromCloseEvent,
  planLimitStateWithEntitlement,
  type AccountConnection,
  type AccountMachineView,
  type PlanLimitState,
} from "./accountSession";
import { canRestoreStoredTarget, resolveAccountContinuity, resolveWaitingLastTarget, continuityRestoreMessages, continuityRestoreFailureFor } from "./accountContinuityRestore";
import { createPhoneContinuityPublisher, type PhoneContinuityPublication } from "./phoneContinuityPublication";
import { PlanLimitNotice } from "./PlanLimitNotice";
import {
  clearCarCredentials,
  clearNativeMachineAttachPin,
  deleteAccount,
  syncCarCredentials,
  type CarCredentials,
} from "./accountSession";
import { getOrCreateInstallationId } from "../lib/storageKeys";
import { paneSupervision } from "../lib/supervisorModel";
import { toast } from "sonner";
import { AccountSheet, getStoredAccountEmail, storeAccountEmail } from "./home/AccountSheet";
import { createSupervisorFrameBus, MACHINE_EVENTS_HIDDEN_GRACE_MS, useMachineEventSockets } from "./home/machineSupervisorSources";
import { DIRECT_SIDEBAR_MACHINE, useRemoteSidebarMachines } from "./useRemoteSidebarMachines";
import {
  HEADLESS_BROWSER_CAPABILITY,
  canOpenBrowserView,
  closeHeadlessTab,
  isHeadlessBrowserId,
  type BrowserSessionSummary,
  type HostRequest,
} from "./headlessBrowserApi";
import {
  doneBrowserHandoff,
  parseBrowserHandoffFrame,
  type BrowserHandoffRecord,
} from "./browserHandoff";
import { RemoteBrowserHandoffBanner } from "./RemoteBrowserHandoffBanner";
import { directSidebarInventory } from "./directSidebarInventory";
import type { SidebarFetch } from "./remoteSidebarSource";
import { useRemoteSidebarModel } from "./useRemoteSidebarModel";
import { paneSelection, useRemotePaneMarks, withWorktreePath, WORKSPACE_VIEW_CAPABILITY } from "./useRemotePaneMarks";
import { AccountButton } from "./home/AccountButton";
import { HOME_HEADER_ICON } from "./home/PhoneHomeHeader";
import { optionForSession } from "./home/phoneHomeModel";
import { PhoneHomeLayer } from "./home/PhoneHomeLayer";
import { PhoneHomeView } from "./home/PhoneHomeView";
import { SupervisorSessionStrip } from "./home/SupervisorSessionStrip";
import { usePhoneChatPresence } from "./supervisorChat/phoneChatPresence";
import { usePhoneNavigation } from "./home/usePhoneNavigation";
import { edgeSwipeHostSupported, useEdgeSwipeBack, type EdgeSwipeUnderlay } from "./home/useEdgeSwipeBack";
import { usePhoneSupervisor } from "./home/usePhoneSupervisor";
import { usePhonePanel, type PanelActionResult, type PanelState } from "./supervisorPanel/usePhonePanel";
import { usePhoneBots } from "./supervisorPanel/phoneBots";
import { BotSwitcher } from "../components/supervisorBots/BotSwitcher";
import type { SessionTriagePort } from "../lib/supervisorPanel/usePanelAttention";
import {
  effectivePanelState,
  NO_HUB_HOST_MESSAGE,
  supervisorHeld,
  panelSessionTarget,
  pickSetupHost,
  pinPanelHost,
  readPanelHost,
  SEVERAL_HUB_HOSTS_MESSAGE,
} from "./supervisorPanel/panelHost";
import { PhoneSupervisorSettings } from "./supervisorPanel/PhoneSupervisorSettings";
import { WidePanel } from "./supervisorPanel/WidePanel";
import type { PhoneChatInputs } from "./supervisorChat/PhoneChatPanel";
import { supervisorLeaseCards } from "./supervisorPanel/leaseCards";
import { supervisorLeaseNotices } from "./supervisorPanel/leaseFeed";
import { WorktreesFilterButton, WorktreesFilterPopover } from "./home/WorktreesFilterMenu";
import { WorktreesHome } from "./home/WorktreesHome";
import {
  detectPreviewRuntime,
  MobileDevPreviewSheet,
  type PreviewAccessScope,
  type PreviewMachine,
} from "./MobileDevPreviewSheet";
import {
  createSessionTriagePort,
  mintPreviewSocketTicket,
} from "./phoneMachineTools";
import { raceNativeDirectRoute, type TunnelTransport, type TunnelWebSocket } from "./attachTunnel";
import { getOrCreateAttachKey } from "./accountAttach";
import {
  allocateE2ESession,
  directCandidateKeepsTrafficPrivate,
  E2E_CHANNEL_REQUIRED,
  isPermanentRelayE2EFailure,
  openRelayE2ETransport,
  registerRelayE2E,
  relayE2EFor,
  remoteFetchE2E,
  RelayE2EError,
  RelayRepairRequiredError,
  relayE2EState,
  REPAIR_REQUIRED,
} from "./relayE2E";
import { ErrorNote } from "../components/ui/ErrorNote";
import { reconnectingText } from "../lib/supervisorConnection";
import { errorDetail, plainError, userFacingCode, userFacingError, type PlainError } from "../lib/userFacingError";
import { CHAT_ALLOW_RESEND_LABEL } from "../lib/desktopChat";
import { chatNoAgentText, chatNoReaderText, chatRefusedWithoutAgent } from "../lib/chatHostRefusal";
import { tr } from "../mail/app/i18n/language";
import { checkoutBadges, checkoutProjectLabel } from "./chat/checkoutBadges";
import { uploadTerminalImage } from "./terminalImagePaste";
import { tunnelSupervisorFetch } from "./home/machineSupervisorSources";
import type { SupervisorFetch } from "./remoteSupervisor";
import { collapseAgentFailures, collapseAgentFailureTurns } from "./chat/agentFailure";
import { remoteVoicePort, type VoiceFetch } from "../lib/voiceCallPort";
import {
  attachLiveVoicePort,
  mobileNativeLiveVoicePort,
  remoteLiveVoicePort,
} from "../lib/liveVoiceClient";
import { useVoiceConversation } from "../lib/useVoiceConversation";
import { createRemoteMailTransport } from "./remoteMailTransport";
import { MailUnreadBadge, remoteMailLabels } from "./RemoteMailSurface";
import { MailSourcePane, type MailSourceKind } from "./MailSourcePane";
import { UnpairedMailStart } from "./UnpairedMailStart";
import { useLocalMail } from "./useLocalMail";
import { SCHEDULE_HANDOFF_CAPABILITY, type ScheduleComputer } from "../mail/app/schedule_handoff";
import type { MailUnreadSummary } from "../mail/shellTransport";

const REMOTE_MAIL_CAPABILITY = "mailV1";

type SelectionFailureCode =
  | "LIST_FAILED"
  | "SERVER"
  | "SESSION_GONE"
  | "EPOCH_CHANGED"
  | "EPOCH_UNKNOWN"
  | "SSH_NO_TERMINAL"
  | "EXTERNAL_WORKTREE_UNSUPPORTED"
  | "INVENTORY_INCOMPLETE"
  | "CREATE_FAILED"
  | "SELECT_FAILED"
  | "AGENT_NOT_INSTALLED"
  | "AGENT_LAUNCH_UNSUPPORTED"
  | "AGENT_LAUNCH_CAPABILITY_MISSING"
  | "OUTCOME_UNKNOWN";

/** Restore outcomes the phone home answers by itself (the list is the choice), so no notice is shown. */
const SILENT_RESTORE_OUTCOMES: ReadonlySet<string> = new Set(["session-gone", "worktree-gone", "machine-unknown"]);

/** A selection refusal with its cause as a code; the status stays for diagnostics only. */
export class SelectionFailure extends Error {
  constructor(readonly code: SelectionFailureCode, readonly status?: number, readonly detail?: string | null) {
    super(detail ?? (status === undefined ? code : `${code} (${status})`));
    this.name = "SelectionFailure";
  }
}

const NON_RETRYABLE_LAUNCH_CODES: ReadonlySet<SelectionFailureCode> = new Set([
  "OUTCOME_UNKNOWN",
  "AGENT_LAUNCH_CAPABILITY_MISSING",
  "AGENT_NOT_INSTALLED",
  "SSH_NO_TERMINAL",
]);

const TOOL_CALL_VISIBILITY_LABEL: Record<ToolCallVisibility, string> = {
  all: "Show all tool calls",
  "hide-successful": "Hide successful",
  "hide-all": "Hide all",
  zen: "Zen",
};

const TOOL_CALL_VISIBILITY_DESCRIPTION: Record<ToolCallVisibility, string> = {
  all: "Commands, file edits, searches, and MCP tool calls stay in the conversation.",
  "hide-successful": "A call shows while it runs and stays only if it fails.",
  "hide-all": "Every call is hidden and Thinking shows while the agent works.",
  zen: "In-between messages are hidden too: each turn shows your message and the agent's last reply.",
};

const ANNOUNCE_LEVEL_LABEL: Record<AnnounceLevel, string> = {
  "status-only": "Status only",
  "status-and-messages": "Status and messages",
  everything: "Everything",
};

const ANNOUNCE_LEVEL_DESCRIPTION: Record<AnnounceLevel, string> = {
  "status-only": "Says when a turn starts, needs your approval or input, and ends.",
  "status-and-messages": "Also reads each message the agent writes and then keeps working after.",
  everything: "Also says the step the agent is on, such as the command it is running.",
};

const CACHED_HARNESS_MODELS_STORAGE_KEY = "ferryx.mobile.cachedModels.v2";

function parseModelInfoList(value: unknown): readonly ChatModelInfo[] {
  if (!Array.isArray(value)) return [];
  const items: ChatModelInfo[] = [];
  const seen = new Set<string>();
  for (const entry of value) {
    if (entry === null || typeof entry !== "object") continue;
    const record = entry as Record<string, unknown>;
    const id = typeof record.id === "string" ? record.id.trim() : "";
    if (!id || seen.has(id)) continue;
    seen.add(id);
    const label = typeof record.label === "string" && record.label.trim() ? record.label.trim() : id;
    const efforts = Array.isArray(record.efforts)
      ? record.efforts.filter((effort): effort is string => typeof effort === "string" && effort.length > 0)
      : [];
    items.push({ id, label, efforts });
  }
  return items;
}

function readCachedHarnessModels(): Record<string, readonly ChatModelInfo[]> {
  try {
    const raw = localStorage.getItem(CACHED_HARNESS_MODELS_STORAGE_KEY);
    if (!raw) return {};
    const parsed: unknown = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return {};
    const out: Record<string, readonly ChatModelInfo[]> = {};
    for (const [key, value] of Object.entries(parsed as Record<string, unknown>)) {
      const models = parseModelInfoList(value);
      if (models.length > 0) out[key] = models;
    }
    return out;
  } catch {
    return {};
  }
}

function writeCachedHarnessModels(cache: Readonly<Record<string, readonly ChatModelInfo[]>>): void {
  try {
    localStorage.setItem(CACHED_HARNESS_MODELS_STORAGE_KEY, JSON.stringify(cache));
  } catch {
    // Storage unavailable; keep cached models in memory only.
  }
}

function parseDirectAgentStateEvent(raw: string) {
  const direct = parseMachineAgentStateFrame(raw);
  if (direct) return direct;
  try {
    const parsed: unknown = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return null;
    const record = parsed as Record<string, unknown>;
    if (record.type !== "agent_state" || typeof record.sessionId !== "string") return null;
    return parseMachineAgentStateFrame({
      ...record,
      target: {
        sessionId: record.sessionId,
        ...(record.daemonEpoch !== undefined ? { daemonEpoch: record.daemonEpoch } : {}),
      },
    });
  } catch {
    return null;
  }
}

const SELECTION_FAILURE_COPY: Record<SelectionFailureCode, string> = {
  LIST_FAILED: "Your computer didn't answer. Try again.",
  SERVER: "Your computer had a problem answering. Try again in a moment.",
  SESSION_GONE: "That terminal has closed. Pick another session or start a new one.",
  EPOCH_CHANGED: "That terminal was restarted on your computer. Open it again to continue.",
  EPOCH_UNKNOWN: "Couldn't attach to that terminal yet. Try again in a moment.",
  SSH_NO_TERMINAL: "No terminal is running in this SSH project. Open one on your computer first.",
  EXTERNAL_WORKTREE_UNSUPPORTED: "Update Ferryx on your computer to open external Git worktrees.",
  INVENTORY_INCOMPLETE: "Your computer is still listing its terminals. Try again in a moment.",
  CREATE_FAILED: "Couldn't start a new terminal on your computer. Try again.",
  SELECT_FAILED: "Your computer didn't accept that choice. Try again.",
  AGENT_NOT_INSTALLED: "That agent isn't installed on your computer.",
  AGENT_LAUNCH_UNSUPPORTED: "Your computer doesn't support launching that agent with those options.",
  AGENT_LAUNCH_CAPABILITY_MISSING: "Update Ferryx on your computer to start a chat",
  OUTCOME_UNKNOWN: "Your computer didn't confirm whether the chat started. It will not be started again on its own.",
};

/** The refusal in plain words; an SSH project names the computer that reaches it, since that
 * computer - not the one that hosts the checkout - is the one that cannot start the terminal. */
export function selectionErrorMessage(error: unknown, machineName?: string | null): string {
  const name = machineName?.trim();
  if (error instanceof SelectionFailure && error.code === "SSH_NO_TERMINAL" && name) {
    return `${name} reaches this project over SSH and can't start a terminal there. Open the project under the computer that hosts it, or start a terminal there first.`;
  }
  if (error instanceof SelectionFailure && error.code === "AGENT_LAUNCH_CAPABILITY_MISSING") {
    const target = name || "your computer";
    return `Update Ferryx on ${target} to start a chat`;
  }
  if (error instanceof SelectionFailure) {
    return SELECTION_FAILURE_COPY[error.code];
  }
  return userFacingError(error, { lead: "Couldn't open this worktree." });
}

/** One plain sentence per picker failure cause, naming the computer that failed; machine codes
 * never reach the picker. */
function pickerFailureMessage(status: {
  errorCode?: string;
  machine: { displayName: string; machineId: string; platform?: string };
}): string {
  const code = status.errorCode ?? null;
  if (code === "UNAUTHORIZED") {
    return "You were signed out. Sign in again to see your worktrees.";
  }
  const machine = machineDisplayLabel(status.machine);
  return userFacingError(
    { code: code ?? undefined },
    { lead: `Couldn't load worktrees from ${machine}.` },
  );
}

/** The worktree name a typed label becomes: lowercase letters, numbers and single dashes. */
function worktreeSlugFrom(entered: string): string {
  return entered.trim().toLowerCase().replace(/[^a-z0-9-]+/g, "-").replace(/^-+|-+$/g, "");
}

/** How long a connection may take before the screen says the computer may be asleep. */
const SLOW_CONNECT_MS = 10000;

/** The Session screen while a worktree is being opened: progress, a way out, and the cause on failure. */
function ConnectingBody({ label, error, onRetry, onCancel }: {
  readonly label: string;
  readonly error: string | null;
  readonly onRetry?: () => void;
  readonly onCancel: () => void;
}) {
  const [slow, setSlow] = useState(false);
  useEffect(() => {
    if (error) return;
    setSlow(false);
    const timer = setTimeout(() => setSlow(true), SLOW_CONNECT_MS);
    return () => clearTimeout(timer);
  }, [error, label]);
  return (
    <div data-testid="remote-connecting" className="flex flex-1 flex-col items-center justify-center gap-4 bg-background p-6 text-center text-foreground">
      <div className="space-y-2">
        <h2 className="text-base font-semibold tracking-tight">{error ? `Couldn't open ${label}` : `Opening ${label}...`}</h2>
        {error ? null : (
          <div role="status" className="flex items-center justify-center gap-2 text-sm text-muted-foreground">
            <LoaderCircle aria-hidden="true" className="size-4 animate-spin motion-reduce:animate-none" />
            <span>{slow ? "Still connecting... your computer may be asleep." : "Connecting to your computer..."}</span>
          </div>
        )}
      </div>
      {error ? (
        <p role="alert" className="max-w-sm rounded-lg bg-destructive/10 p-3.5 text-left text-sm leading-relaxed text-foreground">
          {error}
        </p>
      ) : null}
      <div className="flex flex-wrap items-center justify-center gap-2">
        {error && onRetry ? (
          <button
            type="button"
            onClick={onRetry}
            className="flex h-11 items-center rounded-lg bg-primary px-4 text-sm font-medium text-primary-foreground transition-colors hover:bg-primary/90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          >
            Try again
          </button>
        ) : null}
        <button
          type="button"
          onClick={onCancel}
          className="flex h-11 items-center rounded-lg border border-border px-4 text-sm font-medium text-foreground transition-colors hover:bg-muted focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
        >
          {error ? "Back to worktrees" : "Cancel"}
        </button>
      </div>
    </div>
  );
}

const REMOTE_ACTIVE_SELECTION_CHANGED_EVENT = "remote_active_selection_changed";
/// How long a selection may stay unconfirmed before the picker is released for
/// a retry. The desktop normally republishes within one refresh round-trip.
const CONFIRMATION_TIMEOUT_MS = 6000;
/** How long an opening may wait to hear what the computer supports: well before the phone gives up on it. */
const OPENING_CAPABILITIES_TIMEOUT_MS = 2000;
/** How long the foreground probe of the account tunnel may take before it counts as dead. */
const TUNNEL_PROBE_TIMEOUT_MS = 5000;
/** A reconnect that failed keeps its structured reason so the strip can word it and offer one action. */
type ReconnectFailure = Extract<AcquireConnectionOutcome, { ok: false }>;
const DIRECT_ROUTE_FAILURE: ReconnectFailure = {
  ok: false,
  code: "DIRECT_ROUTE_UNAVAILABLE",
  message: "No direct route to this computer answered.",
};
const MACHINE_KEY_CHANGED_FAILURE: ReconnectFailure = {
  ok: false,
  code: "MACHINE_KEY_CHANGED",
  message: userFacingError({ code: "MACHINE_KEY_CHANGED" }),
};

/** What the connection strip offers besides its sentence; null means no button helps right now. */
type ReconnectAction =
  | { readonly kind: "sign-in"; readonly label: string }
  | { readonly kind: "retry-direct"; readonly label: string }
  | { readonly kind: "use-relay"; readonly label: string };

type ConnectionStripModel = {
  readonly text: string;
  readonly spinner?: boolean;
  readonly action: ReconnectAction | null;
  /** A second, explicit choice; a forced direct route never falls back to the relay by itself. */
  readonly secondaryAction?: ReconnectAction;
};

/** Capped exponential backoff for transient account-tunnel reconnect failures. */
const TUNNEL_AUTO_RETRY_BASE_MS = 3_000;
const TUNNEL_AUTO_RETRY_MAX_MS = 30_000;
const TUNNEL_RETRY_AFTER_CAP_MS = 300_000;

function tunnelAutoRetryDelayMs(attempt: number, retryAfterSeconds?: number): number {
  const backoffMs = Math.min(TUNNEL_AUTO_RETRY_MAX_MS, TUNNEL_AUTO_RETRY_BASE_MS * 2 ** Math.min(attempt, 4));
  if (typeof retryAfterSeconds === "number" && Number.isFinite(retryAfterSeconds) && retryAfterSeconds > 0) {
    return Math.max(backoffMs, Math.min(TUNNEL_RETRY_AFTER_CAP_MS, Math.ceil(retryAfterSeconds * 1000)));
  }
  return backoffMs;
}

/**
 * The sentence and the single action a stalled connection offers. Transient loss (offline, dropped
 * direct link, unreachable computer, transport error, rate limit) always shows only the reconnecting
 * spinner while the app retries automatically. Failures waiting cannot fix (expired sign-in, changed
 * security key, unlinked computer, plan limit, refused direct route) state the cause and action.
 */
function connectionStrip(input: {
  readonly health: "connected" | "reconnecting" | "offline";
  readonly machineName: string;
  readonly failure: ReconnectFailure | null;
  readonly directLinkDown: boolean;
}): ConnectionStripModel | null {
  if (input.health === "connected") return null;
  const reconnecting: ConnectionStripModel = { text: reconnectingText(), spinner: true, action: null };
  if (input.health === "offline") return reconnecting;
  const failure = input.failure;
  if (failure === null) {
    // Transient reconnect in flight, or a direct/paired link whose events socket is retrying.
    return input.directLinkDown ? reconnecting : reconnecting;
  }
  const signIn: ReconnectAction = { kind: "sign-in", label: "Sign in again" };
  switch (failure.code) {
    case "UNAUTHORIZED":
      return {
        text: `Your session expired. Sign in again to reconnect to ${input.machineName}.`,
        action: signIn,
      };
    case "MACHINE_KEY_CHANGED":
      return {
        text: `${input.machineName}'s security key changed. Sign in again to pair this phone with it.`,
        action: signIn,
      };
    case "DIRECT_ROUTE_UNAVAILABLE":
      return {
        text: `No direct route to ${input.machineName} answered. Ferryx stays off the relay until you choose it.`,
        action: { kind: "retry-direct", label: "Retry direct" },
        secondaryAction: { kind: "use-relay", label: "Use relay" },
      };
    case "MISSING_MACHINE":
      return {
        text: `${input.machineName} is no longer linked to this account.`,
        action: signIn,
      };
    case "PLAN_LIMIT":
      return { text: userFacingError({ code: "PLAN_LIMIT" }), action: null };
    case "RATE_LIMITED":
    case "MACHINE_OFFLINE":
    case "TRANSPORT_ERROR":
      return reconnecting;
    default: {
      const unreachable: never = failure.code;
      return unreachable;
    }
  }
}

/** A dropped events socket is shown only once it stays down this long; brief blips stay quiet. */
const CONNECTION_STRIP_DELAY_MS = 2500;

/** The client's own schema gate; the host's answer is classified against it. */
const LOCAL_SCHEMA_GATE: SchemaGate = { schemaMajor: SCHEMA_MAJOR };

/** `incompatible` only on a major mismatch; a host that publishes no schema is a skew, never a block. */
export function remoteSchemaCompatibility(
  identity: Pick<ChatGatewayIdentity, "schemaMajor" | "schemaFingerprint">,
  local: SchemaGate = LOCAL_SCHEMA_GATE,
): SchemaCompatibility {
  return classifySchemaCompatibility(local, {
    ...(identity.schemaMajor === undefined ? {} : { schemaMajor: identity.schemaMajor }),
    ...(identity.schemaFingerprint === undefined ? {} : { schemaFingerprint: identity.schemaFingerprint }),
  });
}

const ROUTE_LABEL: Record<CandidateEndpointType, string> = {
  lan: "LAN direct",
  tailscale: "Tailscale direct",
  relay: "Relay",
};

/** How long a requested session may take to appear before it is reported as gone. */
const REQUESTED_SESSION_TIMEOUT_MS = 10000;

type RemoteActiveSelectionEvent = {
  readonly workspaceId: string | null;
  readonly worktreeSlug: string | null;
  readonly tabId?: string | null;
};

type RemoteActiveSelectionChange = {
  readonly selection: RemoteActiveSelectionEvent | null;
};

export type WaitingTabTarget = {
  readonly tabId?: string | null;
  readonly sessionId?: string | null;
  readonly label: string;
  readonly workspaceId: string;
  readonly worktreeSlug: string | null;
  readonly worktreeLabel: string | null;
};

/** The label to send with a tab's selection. A tab that names its own worktree is labelled by
 * that worktree (its slug when it publishes no label); only a tab that omits its worktree, and so
 * resolves to the current one, inherits the current worktree's label. */
function tabWorktreeLabel(
  tab: { readonly worktreeSlug?: string | null; readonly worktreeLabel?: string | null },
  currentLabel: string | null | undefined,
): string | null {
  if (tab.worktreeLabel) return tab.worktreeLabel;
  return tab.worktreeSlug ? tab.worktreeSlug : (currentLabel ?? null);
}

function collectWaitingTargets(model: RemoteWorkspaceModel): WaitingTabTarget[] {
  const targets: WaitingTabTarget[] = [];
  const seen = new Set<string>();

  const currentWorkspaceId = model.context.workspaceId;
  const currentWorktreeSlug = model.context.worktreeSlug;
  const currentWorktreeLabel = model.context.worktreeLabel;
  const activeTabId = model.context.activeTabId;

  if (currentWorkspaceId && model.context.terminalTabs) {
    for (const tab of model.context.terminalTabs) {
      if (tab.activityState === "waiting" && tab.id !== activeTabId) {
        const worktreeSlug = tab.worktreeSlug ?? currentWorktreeSlug;
        const key = `${currentWorkspaceId}\u0000${worktreeSlug ?? ""}\u0000${tab.id}`;
        if (!seen.has(key)) {
          seen.add(key);
          targets.push({
            tabId: tab.id,
            sessionId: tab.sessionId,
            label: tab.label,
            workspaceId: currentWorkspaceId,
            worktreeSlug,
            worktreeLabel: tabWorktreeLabel(tab, currentWorktreeLabel),
          });
        }
      }
    }
  }

  for (const option of model.options) {
    if (option.attention === "waiting") {
      const isCurrent =
        option.workspaceId === currentWorkspaceId &&
        (option.worktreeSlug ?? option.worktreeLabel) === (currentWorktreeSlug ?? currentWorktreeLabel) &&
        (!option.tabId || option.tabId === activeTabId);
      if (!isCurrent) {
        const key = `${option.workspaceId}\u0000${option.worktreeSlug ?? ""}\u0000${option.tabId ?? ""}`;
        if (!seen.has(key)) {
          seen.add(key);
          targets.push({
            tabId: option.tabId ?? null,
            sessionId: option.sessionId ?? null,
            label: option.worktreeLabel ?? option.worktreeSlug ?? option.workspaceId,
            workspaceId: option.workspaceId,
            worktreeSlug: option.worktreeSlug,
            worktreeLabel: option.worktreeLabel,
          });
        }
      }
    }
  }

  return targets;
}



function formatAttentionAriaLabel(
  target: WaitingTabTarget,
  currentContext: RemoteWorkspaceModel["context"],
  waitingCount: number,
): string {
  const currentWorktree = currentContext.worktreeSlug ?? currentContext.worktreeLabel;
  const targetWorktree = target.worktreeLabel ?? target.worktreeSlug;
  const differentWorktree =
    (target.workspaceId && currentContext.workspaceId && target.workspaceId !== currentContext.workspaceId) ||
    (Boolean(targetWorktree) && Boolean(currentWorktree) && targetWorktree !== currentWorktree);

  const location = differentWorktree && targetWorktree ? ` (${targetWorktree})` : "";
  const countSuffix = waitingCount > 1 ? ` (${waitingCount} waiting)` : " (waiting)";
  return `${target.label}${location}${countSuffix}`;
}

/* Read-only desktop-context sync policy: the machine's published active context may
   only follow the machine the current context belongs to. It never runs while a stored
   target is still in flight, never replaces an independently chosen session, and never
   reads through a connection for a different machine (a lingering root tab from another
   host must not leak into the chosen machine's picker). */
export function desktopContextSyncDecision(input: {
  hasToken: boolean;
  connectionMachineId: string | null;
  contextMachineId: string | null;
  targetInFlight: boolean;
  independentSessionChosen: boolean;
}): boolean {
  return (
    input.hasToken &&
    input.connectionMachineId !== null &&
    input.connectionMachineId === input.contextMachineId &&
    !input.targetInFlight &&
    !input.independentSessionChosen
  );
}

const EMPTY_MODEL: RemoteWorkspaceModel = {
  context: {
    workspaceId: null,
    worktreeSlug: null,
    worktreeLabel: null,
    activeTerminal: null,
  },
  options: [],
};

function record(value: unknown): Record<string, unknown> | null {
  return value !== null && typeof value === "object" && !Array.isArray(value)
    ? value as Record<string, unknown>
    : null;
}

function optionalString(value: unknown): string | null {
  return typeof value === "string" && value.trim() ? value : null;
}

/** The events socket's push that a session's prompt card may have changed (answered elsewhere). */
type AgentPromptChange = { sessionId: string; promptId: string | null };

function parseAgentPromptChange(raw: string): AgentPromptChange | null {
  let message: unknown;
  try {
    message = JSON.parse(raw);
  } catch {
    return null;
  }
  const event = record(message);
  if (event?.type !== "agentPromptChanged") return null;
  const sessionId = optionalString(event.sessionId);
  if (!sessionId) return null;
  return { sessionId, promptId: optionalString(event.promptId) };
}

function parseActiveSelectionEvent(raw: unknown): RemoteActiveSelectionChange | null {
  if (typeof raw !== "string") return null;
  let message: unknown;
  try {
    message = JSON.parse(raw);
  } catch (error) {
    if (error instanceof SyntaxError) return null;
    throw error;
  }
  const event = record(message);
  if (event?.event !== REMOTE_ACTIVE_SELECTION_CHANGED_EVENT) return null;
  const payload = record(event.payload);
  if (!payload) return { selection: null };
  return {
    selection: {
      workspaceId: optionalString(payload.workspaceId),
      worktreeSlug: optionalString(payload.worktreeSlug),
      tabId: optionalString(payload.tabId ?? payload.activeTabId),
    },
  };
}

function selectionMatchesActiveContext(
  option: RemoteContextOption,
  selection: RemoteActiveSelectionEvent,
): boolean {
  if (selection.workspaceId !== option.workspaceId) return false;
  if (option.worktreeSlug !== null && selection.worktreeSlug !== null && selection.worktreeSlug !== option.worktreeSlug) {
    return false;
  }
  if (option.tabId && selection.tabId && selection.tabId !== option.tabId) {
    return false;
  }
  return true;
}

function modelConfirmsSelection(option: RemoteContextOption, model: RemoteWorkspaceModel): boolean {
  if (option.sessionId && !option.tabId) {
    return model.context.workspaceId === option.workspaceId
      && model.context.activeTerminal?.sessionId === option.sessionId;
  }
  const confirmedWorktree = model.context.worktreeSlug ?? model.context.worktreeLabel;
  const requestedWorktree = option.worktreeSlug ?? option.worktreeLabel;
  const workspaceMatches = model.context.workspaceId === option.workspaceId;
  const worktreeMatches = requestedWorktree === null || confirmedWorktree === requestedWorktree;
  const tabMatches = !option.tabId || model.context.activeTabId === option.tabId;
  return workspaceMatches && worktreeMatches && tabMatches;
}

/**
 * Direct-path upgrade
 * ===================
 * The page is always served over the relay, so the relay endpoint is the only one
 * guaranteed to work and is what the first render connects through. LAN / Tailscale
 * endpoints are *hints* published by the desktop (query string on the pairing link,
 * or a previously stored hint). The gateway health response proves reachability but
 * not possession of the paired machine identity, so these hints remain untrusted and
 * the active transport stays on the relay.
 *
 * Probing costs a request per candidate, so it only runs when at least one hint
 * exists: a relay-only client never issues a probe.
 */

const DIRECT_HINT_STORAGE_KEY = "ferryx_remote_direct_candidates";
/** LAN beats Tailscale beats relay; see `selectBestDirectCandidate`. */
const CANDIDATE_PRIORITY: Record<CandidateEndpointType, number> = {
  lan: 30,
  tailscale: 20,
  relay: 10,
};
/** Transport detail, shown only behind the health label: how this phone reaches the computer. */
const CONNECTION_BADGE_LABEL: Record<CandidateEndpointType, string> = {
  relay: "through Ferryx relay",
  lan: "on your local network",
  tailscale: "over Tailscale",
};
const CONNECTION_HEALTH_LABEL = {
  connected: "Connected",
  reconnecting: "Reconnecting...",
  offline: "Offline",
};

function directCandidate(type: "lan" | "tailscale", value: unknown): CandidateEndpoint | null {
  const url = normalizeDirectCandidateOrigin(value);
  return url ? { type, url, priority: CANDIDATE_PRIORITY[type] } : null;
}

/**
 * Reads direct-endpoint hints from the current URL query first and falls back to the last
 * hints this device stored. Any hint found in the URL is persisted so later loads keep the
 * fast path.
 */
function readDirectCandidateHints(hostId: string, readUrl: boolean): CandidateEndpoint[] {
  const storageKey = `${DIRECT_HINT_STORAGE_KEY}_${hostId}`;
  const params = new URLSearchParams(readUrl ? window.location.search : "");
  const fromUrl = [
    ...(params.get("hints") ?? "").split(",").map((value) => {
      const origin = normalizeDirectCandidateOrigin(value);
      const type = origin && /^100\.(?:6[4-9]|[7-9]\d|1[01]\d|12[0-7])\./.test(new URL(origin).hostname)
        ? "tailscale" : "lan";
      return directCandidate(type, value);
    }),
    directCandidate("lan", params.get("lan")),
    directCandidate("tailscale", params.get("ts") ?? params.get("tailscale")),
  ].filter((candidate): candidate is CandidateEndpoint => candidate !== null);

  if (fromUrl.length > 0) {
    try {
      localStorage.setItem(storageKey, JSON.stringify(fromUrl));
    } catch {
      // Private-mode storage denial must not block the upgrade for this session.
    }
    return fromUrl;
  }

  let stored: unknown;
  try {
    stored = JSON.parse(localStorage.getItem(storageKey) ?? "null");
  } catch {
    return [];
  }
  if (!Array.isArray(stored)) return [];
  return stored
    .map((entry) => {
      const row = record(entry);
      const type = row?.type;
      if (type !== "lan" && type !== "tailscale") return null;
      return directCandidate(type, row?.url);
    })
    .filter((candidate): candidate is CandidateEndpoint => candidate !== null);
}

function relayEndpoint(url: string): CandidateEndpoint {
  return { type: "relay", url, priority: CANDIDATE_PRIORITY.relay };
}

/* ------------------------------------------------------------------------- *
 * Herdr reference chat lane (plan task 12)
 *
 * The chat is a lens over the pane's own program. History, prompts, submit, Stop and files all
 * speak to the ORIGINAL session through the frozen reference-chat routes; the raw terminal
 * socket belongs to the explicit terminal mode alone. Nothing here starts a managed child,
 * fabricates an assistant turn, or replays a mutation whose outcome is unknown.
 * ------------------------------------------------------------------------- */

/**
 * The host id a MUTATION names when the gateway publishes none.
 *
 * `reference_chat_target()` compares a caller-named host id against its own `reference_host_id()`
 * — `FERRYX_HOST_ID` when the deployment sets one, `local` otherwise — so `local` is the
 * documented default, never a universal substitute. The lane prefers the id the gateway
 * publishes (see `ChatGatewayIdentity.referenceHostId`), and a READ names no host at all: the
 * gateway then answers from its own identity, which is what keeps a renamed host correct. A
 * deployment that renames its host must publish that id; until it does, a mutation from here
 * answers a typed FORBIDDEN instead of guessing another host.
 */
const REFERENCE_CHAT_DEFAULT_HOST_ID = "local";

type MachineLink = { readonly transport: Pick<TunnelTransport, "fetchLike">; readonly deviceToken: string };

/**
 * Borrows the pooled tunnel when there is one, which keeps the sidebar's link open so its refetch
 * sees the change; otherwise links the computer for this use only. Null when it cannot be reached.
 */
async function overMachineLink<T>(
  discovery: Pick<ReturnType<typeof useAccountWorktrees>, "peekConnection" | "acquireConnection">,
  machineId: string,
  use: (link: MachineLink) => Promise<T>,
  signal?: AbortSignal,
): Promise<T | null> {
  const pooled = discovery.peekConnection(machineId);
  if (pooled) return use(pooled);
  if (signal?.aborted) throw new DOMException("Aborted", "AbortError");
  const connection = await discovery.acquireConnection(machineId);
  if (!connection) return null;
  try {
    if (signal?.aborted) throw new DOMException("Aborted", "AbortError");
    return await use(connection);
  } finally {
    try { connection.close(); } catch {}
  }
}

/** Where a lane's own host answers: its base URL and the bearer it accepts. */
interface ChatLaneRoute {
  readonly baseUrl: string;
  readonly token: string | null;
  /** How to reach the host again once the screen has left it; null when `baseUrl` is dialed directly. */
  readonly computer: ChatLaneComputer | null;
}

type ChatLaneComputer =
  | { readonly kind: "account"; readonly machineId: string }
  | {
      readonly kind: "relay";
      readonly relayOrigin: string;
      readonly machineId: string;
      readonly enrollmentEpoch: string | number;
      readonly machineAttachPublicKey: string;
    };

/**
 * The identity the owning host publishes for itself, as `/api/v1/capabilities` answers it.
 *
 * `daemonEpoch` is the value the reference-chat route compares a target against, so it is the
 * authoritative incarnation on EVERY transport (relay, direct and the account tunnel alike).
 * `referenceHostId` is the gateway's own `reference_host_id()` where it publishes one.
 * `referenceOwnerId` is the OWNER authority for reference-chat targets, published beside the host
 * id by the same gateway and on the same instance/incarnation lifetime as `daemonEpoch`. It is
 * never asserted by this client, never taken from the environment and never derived from the
 * request: a target that does not echo it is refused TARGET_EXPIRED exactly like a stale epoch,
 * and a gateway that publishes none leaves the lane with no target at all rather than an owner
 * this client invented.
 * `machineId` is the host's machine identity: recorded for diagnostics, NEVER substituted for
 * the host id, because the two are different values.
 */
export interface ChatGatewayIdentity {
  readonly daemonEpoch: string;
  /** Authenticated gateway report; omitted by older gateways. */
  readonly platform?: string;
  readonly referenceHostId: string | null;
  readonly referenceOwnerId: string | null;
  readonly machineId: string | null;
  /** Advertised host capabilities. Empty when the payload omits the list. */
  readonly capabilities: readonly string[];
  /** Optional host-advertised installed/launchable agent ids. */
  readonly installedAgents?: readonly string[];
  /** Optional host-advertised discovered models keyed by normalized agent id. */
  readonly agentModels?: Readonly<Record<string, readonly ChatModelInfo[]>>;
  readonly schemaMajor?: number;
  readonly schemaFingerprint?: string;
}

/** Field names a gateway may publish its reference host id under. */
const CHAT_HOST_ID_FIELDS: readonly string[] = ["referenceHostId", "hostId"];

/**
 * The one field a gateway publishes its reference OWNER authority under.
 *
 * Deliberately not an alias list, unlike the host id: the route compares a target's owner against
 * this value, so accepting a second spelling would be this client choosing which field is
 * authoritative. Absence is absence - it never falls back to a configured or local owner.
 */
const CHAT_OWNER_ID_FIELD = "referenceOwnerId";

function chatText(value: unknown): string | null {
  return typeof value === "string" && value.trim().length > 0 ? value.trim() : null;
}

function chatRecord(value: unknown): Record<string, unknown> | null {
  return value !== null && typeof value === "object" ? (value as Record<string, unknown>) : null;
}

/**
 * Parse the authenticated capabilities payload. A missing or non-canonical epoch is not an
 * identity: without the exact value the route compares against there is no target at all.
 */
export function parseChatGatewayIdentity(raw: unknown): ChatGatewayIdentity | null {
  const body = chatRecord(raw);
  if (body === null) return null;
  const daemonEpoch = chatText(body.daemonEpoch);
  if (daemonEpoch === null || !/^(?:0|[1-9][0-9]*)$/.test(daemonEpoch)) return null;
  let referenceHostId: string | null = null;
  for (const field of CHAT_HOST_ID_FIELDS) {
    const value = chatText(body[field]);
    if (value !== null) {
      referenceHostId = value;
      break;
    }
  }
  const schemaFingerprint = chatText(body.schemaFingerprint);
  const rawInstalled = body.installedAgents ?? body.launchableAgents ?? body.availableAgents;
  const installedAgents = Array.isArray(rawInstalled)
    ? rawInstalled.filter((item): item is string => typeof item === "string" && item.trim().length > 0)
    : undefined;
  const rawAgentModels = chatRecord(body.agentModels ?? body.modelsByAgent);
  let agentModels: Record<string, readonly ChatModelInfo[]> | undefined;
  if (rawAgentModels !== null) {
    const parsedMap: Record<string, readonly ChatModelInfo[]> = {};
    for (const [agentKey, rawList] of Object.entries(rawAgentModels)) {
      const normalizedKey = normalizeLaunchAgentId(agentKey);
      if (!normalizedKey) continue;
      const models = parseModelInfoList(rawList);
      if (models.length > 0) parsedMap[normalizedKey] = models;
    }
    if (Object.keys(parsedMap).length > 0) agentModels = parsedMap;
  }
  return {
    daemonEpoch,
    ...(typeof body.platform === "string" ? { platform: body.platform } : {}),
    referenceHostId,
    referenceOwnerId: chatText(body[CHAT_OWNER_ID_FIELD]),
    machineId: chatText(body.machineId),
    capabilities: chatCapabilityList(body.capabilities),
    ...(installedAgents !== undefined ? { installedAgents } : {}),
    ...(agentModels !== undefined ? { agentModels } : {}),
    ...(typeof body.schemaMajor === "number" && Number.isInteger(body.schemaMajor) ? { schemaMajor: body.schemaMajor } : {}),
    ...(schemaFingerprint === null ? {} : { schemaFingerprint }),
  };
}

function chatCapabilityList(value: unknown): readonly string[] {
  if (!Array.isArray(value)) return [];
  return value.filter((item): item is string => typeof item === "string" && item.length > 0);
}

/**
 * The provider session the host published for this pane.
 * A non-wire key is not invented: the published id is kept only when this agent
 * has one verified key. Two disagreeing rows stay unknown.
 */
export function chatProviderSessionFromRows(
  rows: readonly unknown[],
  sessionId: string,
  agentType: string | null,
): AgentProviderSession | null {
  const found: AgentProviderSession[] = [];
  for (const raw of rows) {
    const row = chatRecord(raw);
    if (row === null) continue;
    const target = chatRecord(row.target);
    const rowSessionId = chatText(row.sessionId) ?? (target === null ? null : chatText(target.sessionId));
    if (rowSessionId !== sessionId) continue;
    const provider = chatRecord(row.providerSession);
    if (provider === null) continue;
    const normalized = normalizeAgentProviderSession(provider);
    if (normalized) {
      found.push(normalized);
      continue;
    }
    const id = chatText(provider.id);
    const key = providerSessionKeyForAgent(agentType ?? "");
    if (!id || key !== "session_id") continue;
    const built = normalizeAgentProviderSession({ key: "session_id", id });
    if (built) found.push(built);
  }
  const first = found[0];
  if (!first) return null;
  if (found.some((item) => item.key !== first.key || item.id !== first.id)) return null;
  return first;
}

function publishedProviderSession(id: string | null, agentType: string | null): AgentProviderSession | null {
  if (!id || providerSessionKeyForAgent(agentType ?? "") !== "session_id") return null;
  return normalizeAgentProviderSession({ key: "session_id", id });
}

function providerSessionFromPublishedTab(
  tab: { providerSession?: unknown; agentType?: string } | undefined,
  agentType: string | null,
): AgentProviderSession | null {
  if (!tab) return null;
  const normalized = normalizeAgentProviderSession(tab.providerSession);
  if (normalized) return normalized;
  const provider = chatRecord(tab.providerSession);
  if (provider === null) return null;
  return publishedProviderSession(chatText(provider.id), agentType ?? tab.agentType ?? null);
}

function remoteContinuationSession(args: {
  sessionId: string;
  workspaceId: string;
  agentType: string | null;
  running: boolean;
  activity: string | null;
  providerSession: AgentProviderSession | null;
}): TerminalSession {
  const lifecycle: TerminalLifecycle = args.activity === "working"
    ? "working"
    : args.activity === "waiting"
      ? "waiting"
      : args.running
        ? "running"
        : "exited";
  return {
    id: args.sessionId,
    cwd: "",
    workspaceId: args.workspaceId,
    worktree: null,
    backendSessionId: lifecycle === "exited" ? null : args.sessionId,
    lifecycle,
    agentType: args.agentType,
    providerSession: args.providerSession,
  };
}

function remoteContinuationSessions(
  rows: readonly unknown[],
  tabs: readonly { sessionId?: string; agentType?: string; workspaceId?: string | null; activityState?: string; running?: boolean; providerSession?: unknown }[] | undefined,
  fallbackWorkspaceId: string,
): TerminalSession[] {
  const sessions: TerminalSession[] = [];
  for (const raw of rows) {
    const row = chatRecord(raw);
    if (row === null) continue;
    const target = chatRecord(row.target);
    const sessionId = chatText(row.sessionId) ?? (target === null ? null : chatText(target.sessionId));
    if (sessionId === null) continue;
    const tab = tabs?.find((item) => item.sessionId === sessionId);
    const agentType = tab?.agentType ?? chatText(row.agentType);
    const workspaceId = chatText(row.workspaceId) ?? tab?.workspaceId ?? fallbackWorkspaceId;
    if (!workspaceId) continue;
    // A sessions row that is still running is registry-live and wins over a published flag.
    const running = row.running !== false;
    sessions.push(remoteContinuationSession({
      sessionId,
      workspaceId,
      agentType,
      running,
      activity: tab?.activityState ?? null,
      providerSession: chatProviderSessionFromRows(rows, sessionId, agentType)
        ?? providerSessionFromPublishedTab(tab, agentType),
    }));
  }
  return sessions;
}

function createdSessionIdentity(body: unknown): { sessionId: string; daemonEpoch: string | null } | null {
  const record = chatRecord(body);
  if (record === null) return null;
  const data = chatRecord(record.data);
  const target = chatRecord(record.target) ?? (data === null ? null : chatRecord(data.target));
  const sessionId = chatText(record.sessionId)
    ?? (data === null ? null : chatText(data.sessionId))
    ?? (target === null ? null : chatText(target.sessionId));
  if (Array.isArray(record.sessions) && sessionId === null) return null;
  if (sessionId === null) return null;
  return {
    sessionId,
    daemonEpoch: chatText(record.daemonEpoch)
      ?? (data === null ? null : chatText(data.daemonEpoch))
      ?? (target === null ? null : chatText(target.daemonEpoch)),
  };
}

/** How a continuation create answered. Unknown is held and is not posted again. */
export type ContinuationCreateDisposition = "created" | "unknown" | "rejected";

/** Machine error code from `{ error: { code } }`. A message that merely mentions a code is not one. */
function continuationMachineErrorCode(body: unknown): string | null {
  const error = chatRecord(chatRecord(body)?.error);
  return error === null ? null : chatText(error.code);
}

function continuationMachineErrorMessage(body: unknown): string | null {
  const error = chatRecord(chatRecord(body)?.error);
  return error === null ? null : chatText(error.message);
}

type SelectContextLaunchOptions = {
  readonly startup?: SessionCreateStartup;
  readonly requestId?: string;
  readonly onCreatedSession?: (created: {
    readonly sessionId: string;
    readonly daemonEpoch: string | null;
    readonly agentType: string | null;
  }) => void;
  readonly onFailure?: (error: unknown) => void;
  readonly onSettled?: () => void;
};

/**
 * Classify a continuation create response.
 *
 * A 2xx with a session identity is created. Anything else whose structured code is
 * OPERATION_OUTCOME_UNKNOWN is unknown, including the host's 409, and is not a rejection.
 */
export function continuationCreateDisposition(status: number, body: unknown): ContinuationCreateDisposition {
  if (status >= 200 && status < 300) {
    return createdSessionIdentity(body) === null ? "unknown" : "created";
  }
  if (
    continuationMachineErrorCode(body) === "OPERATION_OUTCOME_UNKNOWN"
    || status < 400
    || status === 408
    || status >= 500
  ) {
    return "unknown";
  }
  return "rejected";
}

/** The bearer and host an identity was answered for; any other pair has none until it answers. */
function chatGatewayScope(token: string, baseUrl: string): string {
  return `${baseUrl}\u0000${token}`;
}

function tunnelRawToResponse(raw: { status: number; headers?: Record<string, string>; body: Uint8Array }): Response {
  if (raw.status === 204 || raw.status === 205 || raw.status === 304) {
    return new Response(null, { status: raw.status, headers: raw.headers });
  }
  const { buffer, byteOffset, byteLength } = raw.body;
  const body = buffer instanceof ArrayBuffer ? new Uint8Array(buffer, byteOffset, byteLength) : raw.body.slice();
  return new Response(body, { status: raw.status, headers: raw.headers });
}

/** The gateway's own identity, from the one authenticated route that publishes it. */
export async function readChatGatewayIdentity(args: {
  baseUrl: string;
  token: string;
  signal?: AbortSignal;
  transport?: TunnelTransport | null;
}): Promise<ChatGatewayIdentity | null> {
  let response: Response;
  try {
    if (args.transport) {
      args.signal?.throwIfAborted();
      const raw = await args.transport.fetchLike("/api/v1/capabilities", {
        headers: { Authorization: `Bearer ${args.token}` },
        signal: args.signal,
      });
      args.signal?.throwIfAborted();
      response = tunnelRawToResponse(raw);
    } else {
      response = await remoteFetch(args.baseUrl, "/api/v1/capabilities", {
        headers: { Authorization: `Bearer ${args.token}` },
        signal: args.signal,
      });
    }
  } catch {
    return null;
  }
  if (!response.ok) return null;
  noteTokenRotation(args.token, response);
  try {
    return parseChatGatewayIdentity(await response.json());
  } catch {
    return null;
  }
}

/**
 * The provider session id the owning host published for THIS session.
 *
 * Only the machine-scope session row carries one (`providerSession.id`). A row naming another
 * session contributes nothing, and two rows naming this one with DIFFERENT ids are refused: an
 * ambiguous provider identity is never guessed, and the reader then binds by the host's own
 * owner/source rules rather than by a conversation this client picked. Absence means unknown —
 * never permission to read another session's file, and never "the newest" or a same-cwd match.
 */
export function chatProviderSessionId(rows: readonly unknown[], sessionId: string): string | null {
  const found = new Set<string>();
  for (const raw of rows) {
    const row = chatRecord(raw);
    if (row === null) continue;
    const target = chatRecord(row.target);
    const rowSessionId = chatText(row.sessionId) ?? (target === null ? null : chatText(target.sessionId));
    if (rowSessionId !== sessionId) continue;
    const provider = chatRecord(row.providerSession);
    const id = provider === null ? null : chatText(provider.id);
    if (id !== null) found.add(id);
  }
  return found.size === 1 ? [...found][0] : null;
}

/**
 * The provider session to keep after reading `rows`, given the `held` one. A host whose daemon was
 * replaced may know only the conversation the agent was started with (`launchProviderSession`): that
 * says nothing against the one this client learned, and with none held the host picks for itself.
 */
export function nextChatProviderSession(rows: readonly unknown[], sessionId: string, held: string | null): string | null {
  const published = chatProviderSessionId(rows, sessionId);
  if (published !== null || held === null) return published;
  let onlyLaunch = false;
  for (const raw of rows) {
    const row = chatRecord(raw);
    if (row === null) continue;
    const target = chatRecord(row.target);
    const rowSessionId = chatText(row.sessionId) ?? (target === null ? null : chatText(target.sessionId));
    if (rowSessionId !== sessionId) continue;
    if (chatRecord(row.providerSession) !== null) return null;
    if (chatRecord(row.launchProviderSession) !== null) onlyLaunch = true;
  }
  return onlyLaunch ? held : null;
}

/**
 * The daemon incarnation a session row published for THIS session, on the same no-guessing rule:
 * two rows that disagree are ambiguous and yield nothing.
 */
export function chatDaemonEpochFromRows(rows: readonly unknown[], sessionId: string): string | null {
  const found = new Set<string>();
  for (const raw of rows) {
    const row = chatRecord(raw);
    if (row === null) continue;
    const target = chatRecord(row.target);
    const rowSessionId = chatText(row.sessionId) ?? (target === null ? null : chatText(target.sessionId));
    if (rowSessionId !== sessionId) continue;
    const epoch = chatText(row.daemonEpoch) ?? (target === null ? null : chatText(target.daemonEpoch));
    if (epoch !== null) found.add(epoch);
  }
  return found.size === 1 ? [...found][0] : null;
}

/** The owning host's session rows, on whichever transport this connection uses. */
export async function fetchChatSessionRows(args: {
  baseUrl: string;
  token: string;
  tunnel: { transport: TunnelTransport } | null;
  signal?: AbortSignal;
}): Promise<unknown[]> {
  const readRows = (data: unknown): unknown[] => {
    const record = chatRecord(data);
    if (Array.isArray(data)) return data;
    if (record !== null && Array.isArray(record.sessions)) return record.sessions;
    return [];
  };
  try {
    if (args.tunnel !== null) {
      const res = await args.tunnel.transport.fetchLike("/api/v1/sessions", {
        headers: { Authorization: `Bearer ${args.token}` },
      });
      if (res.status < 200 || res.status >= 300) return [];
      return readRows(JSON.parse(new TextDecoder().decode(res.body)));
    }
    const response = await remoteFetch(args.baseUrl, "/api/v1/sessions", {
      headers: { Authorization: `Bearer ${args.token}` },
      signal: args.signal,
    });
    if (!response.ok) return [];
    return readRows(await response.json());
  } catch {
    return [];
  }
}

const CHAT_REFRESH_WARNING = "Couldn't refresh the chat. Showing the last messages received.";
/** The same failure while there is nothing on screen yet; the read repeats every few seconds. */
const CHAT_LOAD_WARNING = "Couldn't load this chat yet. Trying again.";
const CHAT_UNAVAILABLE_WARNING = "This session's chat can't be shown on this phone.";
/** The agent has no conversation on record: one that is waiting for its first message has none. */
const CHAT_NOT_STARTED_WARNING = "No conversation in this terminal yet. It appears here after your first message.";

const CHAT_RETENTION_WARNING = "Older messages are hidden to keep the phone view responsive.";
const CHAT_SEND_FAILED_WARNING = "That message was not delivered. It is back in the message box.";
const CHAT_VIEW_ONLY_WARNING =
  "This phone can only view this session, so that message wasn't sent. It is back in the message box.";
const CHAT_OUTCOME_UNKNOWN_WARNING =
  "That message may have reached the session, but your computer didn't confirm it. It is back in the message box, held read-only, and won't be sent again on its own.";
/** The same refusals for a held or queued message, whose row keeps the text. */
const CHAT_ROW_NO_AGENT_WARNING =
  "No agent is running in this terminal, so that message wasn't sent. It is still in the list by the message box.";
const CHAT_ROW_SEND_FAILED_WARNING = "That message was not delivered. It is still in the list by the message box.";
const CHAT_ROW_VIEW_ONLY_WARNING =
  "This phone can only view this session, so that message wasn't sent. It is still in the list by the message box.";
const CHAT_ROW_OUTCOME_UNKNOWN_WARNING =
  "That message may have reached the session, but your computer didn't confirm it. It is still in the list by the message box and won't be sent again on its own.";
const CHAT_STOP_REFUSED_WARNING =
  "Stop isn't available for this agent here, so nothing was sent. Open the terminal and press Ctrl-C to interrupt it.";
const CHAT_QUEUE_POLL_MS = 2_000;
const CHAT_STOP_FAILED_WARNING = "The stop request was not delivered. Try again.";
const CHAT_STOP_WARNINGS: readonly string[] = [CHAT_STOP_REFUSED_WARNING, CHAT_STOP_FAILED_WARNING];
const CHAT_HELD_WARNING = "Not sent: answer with one of the options above.";
const CHAT_AMBIGUOUS_ANSWER_WARNING = "That answer did not name exactly one option, so it was not sent.";
const CHAT_NO_SESSION_WARNING = "This session is not attached yet, so nothing was sent.";
const CHAT_PANE_STARTING_WARNING = "This terminal is still starting, so nothing was sent. Try again in a moment.";
const CHAT_SUBMIT_TOO_LONG_WARNING = "That message is longer than the composer allows, so it was not sent.";
const CHAT_OLDER_FAILED_WARNING = "Could not load earlier messages.";
const CHAT_PROMPT_CHANGED_MESSAGE = "The question changed on your computer. Check it and answer again.";
const CHAT_HELD_REMOVED_NOTICE = "Held message removed.";
/** How long a removed held message can be brought back. */
const CHAT_HELD_UNDO_MS = 5000;

/** A file refusal as one plain sentence (the limit codes name the limit, nothing else leaks), and
    whether only this file is at fault, so the rest of the pick can still go through. */
function chatAttachFailure(error: unknown): { readonly message: string; readonly fileOnly: boolean } {
  const { code, details } = (error && typeof error === "object" ? error : {}) as { code?: unknown; details?: unknown };
  const limit = referenceFileLimitMessage(code, details);
  return {
    message: limit ?? userFacingError(error, { lead: "Couldn't attach that file." }),
    fileOnly: limit !== null && (details as { limit?: unknown } | undefined)?.limit !== "fileCount",
  };
}

const CHAT_ATTACH_NAMES_SHOWN = 3;
/** Names the files left out of a pick of several; a single file needs no name. */
function chatAttachErrorText(picked: number, skipped: readonly string[], messages: ReadonlySet<string>): string {
  const reasons = [...messages].join(" ");
  if (picked === 1) return reasons;
  const more = skipped.length - CHAT_ATTACH_NAMES_SHOWN;
  const names = skipped.slice(0, CHAT_ATTACH_NAMES_SHOWN).join(", ");
  return `Not attached: ${names}${more > 0 ? ` and ${more} more` : ""}. ${reasons}`;
}

const NO_CHAT_WARNINGS: readonly string[] = [];

/** The reference-chat page size for the newest read and for an older page. */
const CHAT_HISTORY_PAGE_LIMIT = 200;

/** Add a warning once: the same fact repeated is noise, not information. */
function withChatWarning(warnings: readonly string[], added: string): readonly string[] {
  return warnings.includes(added) ? warnings : [...warnings, added];
}

/** Everything a reference turn draws, as one string, cached per message object. */
const chatTurnSignatures = new WeakMap<MobileChatMessageProps, string>();
function chatTurnSignature(message: MobileChatMessageProps): string {
  let signature = chatTurnSignatures.get(message);
  if (signature === undefined) {
    signature = JSON.stringify([
      message.role,
      message.content,
      message.timestamp ?? null,
      message.durationLabel ?? null,
      message.referenceSource ?? null,
      message.referenceAbandoned ?? null,
      message.referenceParts ?? null,
      message.referenceMeta ?? null,
    ]);
    chatTurnSignatures.set(message, signature);
  }
  return signature;
}

function newChatRequestId(): string {
  return (
    globalThis.crypto?.randomUUID?.() ??
    `${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`
  );
}

/** The pane's own stop behavior, or an honest refusal where the chat cannot know it. */
function chatStopCapabilityFor(agentType: string | null | undefined): ReferenceStopCapability {
  if (!agentType) return "refused";
  return referenceNativeKindIsNative(referenceNativeKindFromRegistryId(agentType))
    ? "providerInterrupt"
    : "refused";
}

/** A turn's recorded duration: last assistant activity minus its start, never inferred. */
function chatTurnDuration(startedAt?: string | null, endedAt?: string | null): string | undefined {
  if (!startedAt || !endedAt) return undefined;
  const start = Date.parse(startedAt);
  const end = Date.parse(endedAt);
  if (!Number.isFinite(start) || !Number.isFinite(end) || end < start) return undefined;
  // A turn stamped with the same start and end (still streaming, or a record without timing)
  // has no measured work time; "Worked for 0ms" would be a false claim.
  if (end - start < 1000) return undefined;
  return formatReferenceDuration(end - start);
}

/** A stable identity for a turn, so a prepended older page does not remount the ones below. */
function chatTurnSeed(turn: ReferenceTurn): string {
  const first = turn.parts.find((part) => part.kind === "text") as { text?: string } | undefined;
  return `${turn.role}|${turn.startedAt ?? ""}|${(first?.text ?? "").slice(0, 64)}`;
}

function chatTurnId(seed: string): string {
  let hash = 0;
  for (let index = 0; index < seed.length; index += 1) {
    hash = (hash * 31 + seed.charCodeAt(index)) >>> 0;
  }
  return `turn-${hash.toString(36)}`;
}

/**
 * Where a slid window joins the one before it: the first index whose suffix of `previous` is a
 * prefix of `next`, compared turn by turn. A single id is not enough when turns repeat.
 */
function chatSlideJoin(previous: readonly MobileChatMessageProps[], next: readonly MobileChatMessageProps[]): number {
  for (let start = 0; start < previous.length; start += 1) {
    const overlap = Math.min(previous.length - start, next.length);
    let matches = true;
    for (let index = 0; index < overlap; index += 1) {
      if (previous[start + index].id !== next[index].id) {
        matches = false;
        break;
      }
    }
    if (matches) return start;
  }
  return -1;
}

/**
 * One reference page as chat messages: a turn per message, its rich parts intact, its own
 * abandoned disclosure left for the page to compose. No assistant turn is ever invented.
 */
function mapReferenceTurns(page: ReferenceHistoryPage): MobileChatMessageProps[] {
  return page.turns.map(turnWithoutHubContext).map((turn) => {
    const seed = chatTurnSeed(turn);
    // The agent's own failed requests arrive as `Error: ...` text; they are notices, not prose.
    const parts = turn.role === "assistant" ? collapseAgentFailures(turn.parts) : turn.parts;
    const text = parts
      .map((part) =>
        part.kind === "text" || part.kind === "thinking" || part.kind === "compact" ? part.text : null,
      )
      .filter((part): part is string => part !== null)
      .join("\n\n");
    return {
      id: typeof turn.id === "string" && turn.id.length > 0 ? turn.id : chatTurnId(seed),
      role: turn.role,
      content: text,
      timestamp: turn.startedAt ?? undefined,
      lastActivityAt: turn.endedAt ?? undefined,
      referenceParts: parts,
      referenceSource: turn.source ?? null,
      referenceAbandoned: turn.abandoned ?? null,
      referenceMeta: turn.meta ?? null,
      durationLabel:
        turn.role === "assistant" ? chatTurnDuration(turn.startedAt, turn.endedAt) : undefined,
    };
  });
}

const chatNewestTurnsStampCache = new WeakMap<ReferenceHistoryPage, string>();
const chatComposerStampCache = new WeakMap<ReferenceHistoryPage, string>();

/** Turn text and meta, so a replacement or a meta-only update does not keep the previous page. */
export function chatNewestTurnsStamp(page: ReferenceHistoryPage): string {
  const cached = chatNewestTurnsStampCache.get(page);
  if (cached !== undefined) return cached;
  const stamp = page.turns
    .map(
      (turn) =>
        `${turn.id ?? ""}\0${turn.role}\0${turn.startedAt ?? ""}\0${turn.endedAt ?? ""}\0${turn.source ?? ""}\0${turn.abandoned ?? ""}\0${JSON.stringify(turn.parts)}\0${JSON.stringify(turn.meta ?? null)}`,
    )
    .join("\n");
  chatNewestTurnsStampCache.set(page, stamp);
  return stamp;
}

/** What the composer controls offer and stand at, so a model change alone replaces the page. */
function chatComposerStamp(page: ReferenceHistoryPage): string {
  const cached = chatComposerStampCache.get(page);
  if (cached !== undefined) return cached;
  const { composer } = page;
  const stamp = !composer
    ? ""
    : JSON.stringify([
        composer.models?.current ?? null,
        composer.models?.choices.length ?? 0,
        composer.options.map((option) => [option.id, option.current]),
      ]);
  chatComposerStampCache.set(page, stamp);
  return stamp;
}

export function isSameChatHistoryPage(
  prev: ReferenceHistoryPage | null,
  next: ReferenceHistoryPage,
): boolean {
  if (prev === next) return true;
  if (prev === null) return false;
  return (
    prev.generation === next.generation &&
    prev.source === next.source &&
    prev.availability === next.availability &&
    prev.hasMore === next.hasMore &&
    (prev.unavailableReason ?? null) === (next.unavailableReason ?? null) &&
    prev.turns.length === next.turns.length &&
    (prev.cursor?.streamId ?? null) === (next.cursor?.streamId ?? null) &&
    (prev.cursor?.offset ?? null) === (next.cursor?.offset ?? null) &&
    chatComposerStamp(prev) === chatComposerStamp(next) &&
    chatNewestTurnsStamp(prev) === chatNewestTurnsStamp(next)
  );
}

/** A typed refusal from the prompt lane; the card reads `code` to tell a moved screen apart. */
class ReferencePromptRefused extends Error {
  readonly code: string;
  constructor(code: string, message: string) {
    super(message);
    this.name = "ReferencePromptRefused";
    this.code = code;
  }
}

/** The prompt the original pane is waiting on, or null. Anything unreadable is no prompt. */
export function parseChatPrompt(raw: unknown): ReferencePrompt | null {
  if (raw === null || raw === undefined || typeof raw !== "object") return null;
  const body = raw as Record<string, unknown>;
  const inner = body.prompt === undefined ? body : body.prompt;
  if (inner === null || inner === undefined || typeof inner !== "object") return null;
  const prompt = inner as Record<string, unknown>;
  const id =
    typeof prompt.promptId === "string" ? prompt.promptId : typeof prompt.id === "string" ? prompt.id : null;
  const agent = typeof prompt.agent === "string" ? prompt.agent : null;
  const kind = typeof prompt.kind === "string" ? prompt.kind : null;
  const title = typeof prompt.title === "string" ? prompt.title : null;
  const question = typeof prompt.question === "string" ? prompt.question : null;
  if (id === null || agent === null || kind === null || title === null || question === null) return null;
  if (kind !== "question" && kind !== "approval" && kind !== "plan" && kind !== "menu") return null;
  const rawOptions = Array.isArray(prompt.options) ? prompt.options : [];
  const options = rawOptions.map((option) => {
    const entry = (option ?? {}) as Record<string, unknown>;
    const label = typeof entry.label === "string" ? entry.label : "";
    const description = typeof entry.description === "string" ? entry.description : null;
    return description === null ? { label } : { label, description };
  });
  const steps = Array.isArray(prompt.steps)
    ? prompt.steps.map((step, index) => {
        const entry = (step ?? {}) as Record<string, unknown>;
        return {
          label: typeof entry.label === "string" ? entry.label : `Step ${index + 1}`,
          answered: entry.answered === true,
          current: entry.current === true,
        };
      })
    : null;
  return {
    id,
    agent,
    kind,
    title,
    question,
    options,
    multiSelect: prompt.multiSelect === true,
    ...(typeof prompt.body === "string" ? { body: prompt.body } : {}),
    ...(typeof prompt.customOptionIndex === "number" ? { customOptionIndex: prompt.customOptionIndex } : {}),
    ...(prompt.queued === "open" || prompt.queued === "collapsed" ? { queued: prompt.queued } : {}),
    ...(prompt.fallback === true ? { fallback: true } : {}),
    ...(prompt.answerStatus === "outcomeUnknown" || prompt.answerStatus === "terminalOnly" ? { answerStatus: prompt.answerStatus } : {}),
    ...(steps !== null ? { steps } : {}),
  };
}

/** The screen revision the card was rendered from; the answer names it, so a move is refused. */
function parseChatScreenRevision(raw: unknown): string | null {
  if (raw === null || raw === undefined || typeof raw !== "object") return null;
  const body = raw as Record<string, unknown>;
  const revision = body.screenRevision;
  return typeof revision === "string" && revision.length > 0 ? revision : null;
}

/** The status a failed reference-chat read maps to, when the body names no code. */
function chatStatusErrorCode(status: number): string {
  switch (status) {
    case 400:
      return "INVALID_REQUEST";
    case 401:
      return "UNAUTHORIZED";
    case 403:
      return "FORBIDDEN";
    case 404:
      return "NOT_FOUND";
    case 409:
      return "REQUEST_CONFLICT";
    case 410:
      return "TARGET_EXPIRED";
    case 413:
      return "PAYLOAD_TOO_LARGE";
    case 422:
      return "UNSUPPORTED";
    case 503:
      return "INVENTORY_INCOMPLETE";
    case 504:
      return "TIMEOUT";
    default:
      return "REQUEST_FAILED";
  }
}

/** The typed failure inside a machine error envelope or a frozen ScopeResult. */
function chatFailureOf(record: Record<string, unknown>): {
  code: string;
  message: string;
  retryable: boolean;
  details?: unknown;
} | null {
  const raw = record.error;
  if (raw === null || raw === undefined) return null;
  if (typeof raw === "string") return { code: raw, message: raw, retryable: false };
  if (typeof raw !== "object") return null;
  const entry = raw as Record<string, unknown>;
  const code = typeof entry.code === "string" ? entry.code : "REQUEST_FAILED";
  const message = typeof entry.message === "string" ? entry.message : code;
  return { code, message, retryable: entry.retryable === true, details: entry.details };
}

type ChatMutationOutcome =
  | { readonly ok: true; readonly data: Record<string, unknown> }
  | { readonly ok: false; readonly code: string; readonly message: string; readonly retryable: boolean; readonly details?: unknown };

function submittedFileKey(target: ReferenceTargetRef, id: string): string {
  return `${referenceTargetKey(target)}\u0000${id}`;
}

/** Validated receipts are owned by every durable held row still naming their mention. */
function heldChatFileIsReferenced(target: ReferenceTargetRef, file: ReferenceFileReceipt): boolean {
  referenceQueues.refresh(target);
  const path = referenceMentionPathOf(file.mentionText);
  return path !== null && referenceQueues.read(target).some(
    (row) => row.text.includes(referenceMentionFor(path).trimEnd()),
  );
}

/**
 * One mutation, as the frozen envelope carries it. The route answers the frozen ScopeResult, and
 * a refusal before the mutation answers the machine error envelope; both are read here.
 */
async function postChatMutation(
  baseUrl: string,
  sessionId: string,
  token: string,
  route: string,
  body: unknown,
  signal?: AbortSignal,
  transport?: TunnelTransport | null,
): Promise<ChatMutationOutcome> {
  let response: Response;
  try {
    const path = referenceChatRoute(sessionId, route);
    const payload = JSON.stringify(body);
    if (transport) {
      signal?.throwIfAborted();
      const raw = await transport.fetchLike(path, {
        method: "POST",
        headers: { Authorization: `Bearer ${token}`, "Content-Type": "application/json" },
        body: payload,
        signal,
      });
      signal?.throwIfAborted();
      response = tunnelRawToResponse(raw);
    } else {
      response = await remoteFetch(baseUrl, path, {
        method: "POST",
        headers: { Authorization: `Bearer ${token}`, "Content-Type": "application/json" },
        body: payload,
        signal,
      });
    }
  } catch (error) {
    return {
      ok: false,
      code: REFERENCE_OUTCOME_UNKNOWN_CODE,
      message: error instanceof Error ? error.message : String(error),
      retryable: false,
    };
  }
  let parsed: unknown = null;
  try {
    parsed = await response.json();
  } catch {
    parsed = null;
  }
  if (parsed !== null && typeof parsed === "object") {
    const record = parsed as Record<string, unknown>;
    if (record.ok === true) {
      const data = record.data;
      return { ok: true, data: data !== null && typeof data === "object" ? (data as Record<string, unknown>) : {} };
    }
    const failure = chatFailureOf(record);
    if (failure !== null) return { ok: false, ...failure };
  }
  return {
    ok: false,
    code: REFERENCE_OUTCOME_UNKNOWN_CODE,
    message: `The reference-chat request failed with status ${response.status}.`,
    retryable: false,
  };
}

/** The query a reference-chat read binds its target with, as the route reads it. */
function referenceChatReadQuery(
  target: ReferenceTargetRef,
  registryId: string,
  limit?: number,
  cursor?: ReferenceHistoryCursor | null,
  after?: ReferenceHistoryAnchor | null,
): string {
  const { ownerId, epoch, backendSessionId } = target.target;
  const params = new URLSearchParams();
  // A READ names no host: the route falls back to the gateway's own `reference_host_id()`, so a
  // renamed host answers from its own identity instead of a client-side guess. A mutation still
  // carries a host id, because the frozen envelope requires one.
  // The owner is queried so the route can compare it: it is the gateway's published authority,
  // and a read that names an owner the live incarnation did not publish is refused, not served.
  params.set("ownerId", ownerId);
  params.set("epoch", epoch);
  params.set("backendSessionId", backendSessionId);
  params.set("registryId", registryId);
  const providerSessionId = target.providerSessionId;
  if (typeof providerSessionId === "string" && providerSessionId.trim().length > 0) {
    params.set("providerSessionId", providerSessionId);
  }
  if (limit !== undefined) params.set("limit", String(limit));
  if (after) {
    params.set("after", encodeReferenceHistoryAfter(after));
  } else if (cursor) {
    params.set("cursor", String(cursor.offset));
    params.set("cursorStream", cursor.streamId);
  }
  return params.toString();
}

/** The typed code a failed read answered with, or the status as a code. */
async function readChatErrorCode(response: Response): Promise<string> {
  try {
    const parsed: unknown = JSON.parse(await response.text());
    if (parsed !== null && typeof parsed === "object") {
      const failure = chatFailureOf(parsed as Record<string, unknown>);
      if (failure !== null) return failure.code;
    }
  } catch {
    /* a body that is not JSON is answered by its status */
  }
  return chatStatusErrorCode(response.status);
}

type ChatHistoryReadArgs = {
  baseUrl: string;
  sessionId: string;
  token: string;
  target: ReferenceTargetRef;
  registryId: string;
  limit: number;
  cursor?: ReferenceHistoryCursor | null;
  after?: ReferenceHistoryAnchor | null;
  signal?: AbortSignal;
  transport?: Pick<TunnelTransport, "fetchLike"> | null;
};

type ChatHistoryRead =
  | { kind: "page"; page: ReferenceHistoryPage; fence: ReferenceHistoryFence; fingerprints: readonly (string | null)[] }
  | { kind: "delta"; delta: Extract<import("./chat/referenceTypes").ReferenceHistoryDeltaResponse, { mode: "delta" }>; fence: ReferenceHistoryFence }
  | { kind: "reset"; reason: import("./chat/referenceTypes").ReferenceHistoryResetReason; page: ReferenceHistoryPage; fence: ReferenceHistoryFence };

/** Daemon incarnations that read an mhc transcript only under its reader's id (`omo`). */
const readerIdOnlyHosts = new Set<string>();

/**
 * One history read, bound to the target and the registry entry the pane runs.
 *
 * The host lists models by running the CLI this id names, so mhc is read as `maho`: under the
 * reader's id `omo` a computer without the omo CLI lists none. A host that does not know `maho`
 * answers with plain scrollback and is read again under the reader's id.
 */
async function readChatHistory(args: ChatHistoryReadArgs): Promise<ChatHistoryRead> {
  const readerId = canonicalReferenceRegistryId(args.registryId);
  const { ownerId, epoch } = args.target.target;
  const host = `${ownerId}\u0000${epoch}`;
  const isMaho = readerId === "omo" && args.registryId.trim().toLowerCase() !== "omo";
  if (!isMaho || readerIdOnlyHosts.has(host)) {
    return fetchChatHistory({ ...args, registryId: readerId });
  }
  const read = await fetchChatHistory({ ...args, registryId: "maho" });
  if (read.kind === "delta" || read.page.availability !== "scrollback") return read;
  const retried = await fetchChatHistory({ ...args, registryId: readerId });
  if (retried.kind === "delta" || retried.page.availability !== "scrollback") readerIdOnlyHosts.add(host);
  return retried;
}

async function fetchChatHistory(args: ChatHistoryReadArgs): Promise<ChatHistoryRead> {
  const path = `${referenceChatRoute(args.sessionId, "history")}?${referenceChatReadQuery(
    args.target,
    args.registryId,
    args.limit,
    args.cursor,
    args.after,
  )}`;
  let response: Response;
  try {
    args.signal?.throwIfAborted();
    if (args.transport) {
      const raw = await args.transport.fetchLike(path, {
        headers: { Authorization: `Bearer ${args.token}` },
      });
      args.signal?.throwIfAborted();
      response = new Response(raw.body.slice(), { status: raw.status, headers: raw.headers });
    } else {
      response = await remoteFetch(args.baseUrl, path, {
        headers: { Authorization: `Bearer ${args.token}` },
        signal: args.signal,
      });
    }
  } catch (error) {
    if (args.signal?.aborted) throw error;
    throw new ReferenceHistoryFetchError(
      "NETWORK_ERROR",
      error instanceof Error ? error.message : String(error),
    );
  }
  if (!response.ok) {
    throw new ReferenceHistoryFetchError(
      await readChatErrorCode(response),
      `Reference history request failed with status ${response.status}`,
    );
  }
  let body: unknown;
  let text = "";
  try {
    text = await response.text();
    body = JSON.parse(text);
  } catch {
    throw new ReferenceHistoryFetchError(
      "MALFORMED_RESPONSE",
      "Reference history response body is not valid JSON",
    );
  }
  const classified = classifyReferenceHistoryBody(body);
  if (classified.kind === "negotiated") {
    if (classified.response.mode === "delta") {
      return {
        kind: "delta",
        delta: classified.response,
        fence: referenceHistoryFence(args.sessionId, args.target, classified.response.generation),
      };
    }
    return {
      kind: "reset",
      reason: classified.response.reason,
      page: classified.response.page,
      fence: referenceHistoryFence(args.sessionId, args.target, classified.response.page.generation),
    };
  }
  const page = classified.page;
  return {
    kind: "page",
    page,
    fence: referenceHistoryFence(args.sessionId, args.target, page.generation),
    fingerprints: referenceHistoryTurnFingerprints(text, page.turns),
  };
}

export const RemoteApp: React.FC = () => {
  // The shared shell-agnostic applier also follows storage and system-theme changes.
  useApplyAppearanceSettings();
  const state = useSyncExternalStore(remoteHostStore.subscribe, remoteHostStore.getState);
  // The mode the user asked for lives here, ABOVE the keyed connection below: the key is the
  // host identity, so a pairing adoption or a host switch remounts that subtree. Chat stays the
  // default because this state is born chat; an explicit terminal choice now survives the
  // remount instead of being discarded with the component that held it. Nothing is persisted and
  // no store is involved - the owner is simply the first component that does not remount.
  const [viewMode, setViewMode] = useState<"chat" | "terminal" | "browser" | "mail">("chat");
  // Opening another host is opening a new context: it lands in chat like a new worktree does.
  // Adjusted during render so the new host's first frame never mounts the previous mode.
  const openedHostKey = state.activeHostId;
  const [viewModeHostKey, setViewModeHostKey] = useState(openedHostKey);
  if (viewModeHostKey !== openedHostKey) {
    setViewModeHostKey(openedHostKey);
    setViewMode("chat");
  }
  const host = selectActiveHost(state);
  const hostId = state.activeHostId ?? `local:${window.location.origin}`;
  const address = host?.address ?? window.location.origin;
  const relayUrl = new URL(address.includes("://") ? address : `http://${address}`).origin;
  return (
    <RemoteHostConnection
      key={`${hostId}:${relayUrl}`}
      hostId={hostId}
      relayUrl={relayUrl}
      readUrlHints={state.activeHostId === null}
      viewMode={viewMode}
      onViewModeChange={setViewMode}
    />
  );
};

interface MinimalMachineSessionTarget {
  machineId: string;
  sessionId: string;
  daemonEpoch?: string | number | null;
}

interface MinimalMachineSession {
  workspaceId: string;
  worktree: { wsId: string; slug: string } | null;
  cwd?: string | null;
  target?: MinimalMachineSessionTarget | null;
  sessionId?: string | null;
  daemonEpoch?: string | number | null;
  running?: boolean;
  title?: string | null;
  agentType?: string | null;
}

const normalizeRemoteWorktreePath = normalizeRemotePath;
const isAbsoluteRemoteWorktreePath = isAbsoluteRemotePath;
const isRemotePathWithinWorktree = isPathWithinWorktree;

type RemoteViewMode = "chat" | "terminal" | "browser" | "mail";

type RemoteWorktreeRef = {
  readonly workspaceId: string | null;
  readonly worktreeSlug?: string | null;
  readonly worktreePath?: string | null;
};

/** Whether two references name the same worktree; a root or external checkout is told apart by path. */
export function sameRemoteWorktree(a: RemoteWorktreeRef, b: RemoteWorktreeRef): boolean {
  if (a.workspaceId !== b.workspaceId) return false;
  const slug = a.worktreeSlug ?? null;
  if (slug !== (b.worktreeSlug ?? null)) return false;
  return slug !== null || normalizeRemoteWorktreePath(a.worktreePath) === normalizeRemoteWorktreePath(b.worktreePath);
}

/**
 * The view an explicit open lands in. Another worktree starts in Chat (or the Terminal the user
 * just asked to create); within the same worktree the user's own Chat/Terminal switch stands, and
 * a Browser or Mail view never carries over to the session the user picked.
 */
export function viewModeAfterOpen(
  current: RemoteViewMode,
  opened: { readonly sameWorktree: boolean; readonly createTerminal: boolean; readonly preferTerminal?: boolean },
): RemoteViewMode {
  if (opened.preferTerminal) return "terminal";
  if (opened.sameWorktree && (current === "chat" || current === "terminal")) return current;
  return opened.createTerminal ? "terminal" : "chat";
}

/** Tab strip for one machine worktree, built from the merged inventory so each state stays
 * attached to its own epoch. Only live sessions are offered: selecting a stopped one can only be
 * refused (`selectInventorySession` requires a running PTY), which the phone reported as "That
 * terminal has closed". */
export function machineTabsFromInventory(
  entries: readonly RemoteSessionInventoryEntry[],
  workspaceId: string | null,
  worktreeSlug: string | null,
  worktreeLabel: string | null,
  scope?: { readonly worktreePath?: string | null; readonly repoRoot?: string | null },
): RemoteTerminalTabInfo[] {
  const slug = worktreeSlug ?? null;
  const targetPath = slug === null ? normalizeRemoteWorktreePath(scope?.worktreePath) : null;
  const rootPath = slug === null ? normalizeRemoteWorktreePath(scope?.repoRoot) : null;
  return entries.flatMap((entry) => {
    if (!entry.running) return [];
    if (workspaceId && entry.workspaceId !== workspaceId) return [];
    if ((entry.worktreeSlug ?? null) !== slug) return [];
    if (slug === null) {
      if (targetPath) {
        if (!isAbsoluteRemoteWorktreePath(entry.cwd) || !isRemotePathWithinWorktree(entry.cwd, targetPath)) return [];
      } else if (rootPath && isAbsoluteRemoteWorktreePath(entry.cwd)) {
        if (!isRemotePathWithinWorktree(entry.cwd, rootPath)) return [];
      }
    }
    return [{
      id: entry.sessionId,
      label: sessionLabel(entry, worktreeLabel),
      ...(entry.givenName ? { givenName: entry.givenName } : {}),
      ...(hasOwnName(entry, worktreeLabel) ? {} : { unnamed: true as const }),
      sessionId: entry.sessionId,
      ...(worktreeSlug ? { worktreeSlug } : {}),
      ...(worktreeLabel ? { worktreeLabel } : {}),
      ...(scope?.worktreePath ? { worktreePath: scope.worktreePath } : {}),
      ...(entry.daemonEpoch ? { daemonEpoch: entry.daemonEpoch } : {}),
      ...(entry.activityState ? { activityState: entry.activityState } : {}),
      ...(entry.explicitIdle ? { explicitIdle: true } : {}),
      ...(entry.agentType ? { agentType: entry.agentType } : {}),
    }];
  });
}

export const RemoteHostConnection: React.FC<{
  hostId: string;
  relayUrl: string;
  readUrlHints: boolean;
  // The mode owner is above this component when a caller supplies it: this subtree is keyed by
  // the host identity, so anything it owns alone is lost on a host switch. Callers that keep no
  // mode state (the desktop shell, the selection-lifetime harness) leave these out and get the
  // same chat default from the local fallback.
  viewMode?: "chat" | "terminal" | "browser" | "mail";
  onViewModeChange?: (mode: "chat" | "terminal" | "browser" | "mail") => void;
}> = ({ hostId, relayUrl, readUrlHints, viewMode: controlledViewMode, onViewModeChange }) => {
  const desktopSidebar = useRemoteDesktopSidebar();
  const [token, setToken] = useState<string | null>(() => {
    const storedHost = remoteHostStore.getState().hosts[hostId];
    const scoped = storedHost?.deviceToken ?? getRemoteAuthToken(hostId);
    if (scoped || !readUrlHints) return scoped;
    // Legacy credentials belong only to the original same-origin connection.
    const legacy = getRemoteAuthToken();
    if (legacy) {
      setRemoteAuthToken(legacy, hostId);
      clearRemoteAuthToken();
    }
    return legacy;
  });
  // Capture fragment hints before successful pairing removes the fragment.
  const [directHints] = useState(() => {
    const stored = remoteHostStore.getState().hosts[hostId]?.directHints;
    return stored?.length ? stored : readDirectCandidateHints(hostId, readUrlHints);
  });
  // The host rotates a bearer token near its absolute expiry when this client reconnects. Adopt
  // the replacement only for the credential this host actually stores, so a rotation answered
  // for another host's token, or after a re-pair, cannot overwrite it.
  useEffect(() => onDeviceTokenRotated((previous, fresh) => {
    const host = remoteHostStore.getState().hosts[hostId];
    const stored = host?.deviceToken ?? getRemoteAuthToken(hostId);
    if (stored !== previous) return;
    setRemoteAuthToken(fresh, hostId);
    if (host) remoteHostStore.upsertHost({ ...host, deviceToken: fresh });
    setToken((current) => (current === previous ? fresh : current));
  }), [hostId]);
  const [publishedModel, setModel] = useState<RemoteWorkspaceModel>(EMPTY_MODEL);
  const modelRef = useRef(publishedModel);
  /** The session opened on this phone, including continuation, kept over desktop refreshes. */
  const localSessionRef = useRef<{ workspaceId: string; tabId: string; terminal: RemoteTerminalItem } | null>(null);
  /** Direct-mode freshly launched pane kept over early /workspace/state refreshes before desktop adoption. */
  const pendingDirectLaunchRef = useRef<{
    workspaceId: string;
    tab: RemoteTerminalTabInfo;
    terminal: RemoteTerminalItem;
    startedAt: number;
  } | null>(null);
  const modelMachineIdRef = useRef<string | null>(null);
  // Set by every user-driven selection that names a session or tab: the read-only
  // desktop-context sync must never replace an independently chosen session.
  const independentSessionRef = useRef(false);
  modelRef.current = publishedModel;
  const [pending, setPending] = useState<RemoteContextOption | null>(null);
  const [selectorOpen, setSelectorOpen] = useState(false);
  const [switcherOpen, setSwitcherOpen] = useState(false);
  const [menuOpen, setMenuOpen] = useState(false);
  /** Where the open Actions sheet shows the terminal's own options. */
  const [terminalOptionsSlot, setTerminalOptionsSlot] = useState<HTMLDivElement | null>(null);
  const [phoneAlertsOpen, setPhoneAlertsOpen] = useState(false);
  const [appearanceOpen, setAppearanceOpen] = useState(false);
  const [chatPreferencesOpen, setChatPreferencesOpen] = useState(false);
  const [findOpenRequest, setFindOpenRequest] = useState(0);
  const handleMachineAgentStateFrameRef = useRef<(raw: string) => void>(() => {});
  const [creationError, setCreationError] = useState<string | null>(null);
  const [signedOutNotice, setSignedOutNotice] = useState<string | null>(null);
  /** When the shell's events socket last went down; null while it is up. */
  const [eventsDownSince, setEventsDownSince] = useState<number | null>(null);
  /** The events effect's own recovery: re-dials a dead socket or re-reads state on a live one. */
  const eventsReconnectRef = useRef<(() => void) | null>(null);
  const creationSessionsRef = useRef<Set<string> | null>(null);
  /* The one owner of the soft-keyboard layout: the root follows the visible height and its offset,
     so iOS scrolling the layout viewport under the keyboard never hides the top bar or the
     composer. No focused-field scrolling: the composer docks above the keyboard by layout. Written
     to the element, not to state: the height changes on every frame of the keyboard's slide. */
  const [root, setRoot] = useState<HTMLDivElement | null>(null);
  useLayoutEffect(() => {
    if (!root) return;
    const update = () => {
      const box = visibleViewport();
      if (!box) return;
      Object.assign(root.style, { position: "fixed", left: "0px", right: "0px", top: `${box.top}px`, height: `${box.height}px` });
    };
    update();
    return subscribeSoftKeyboard(update);
  }, [root]);
  const softKeyboardOpen = useSoftKeyboardOpen();
  const [hostDrawerOpen, setHostDrawerOpen] = useState(false);
  // Chat is the default at EVERY width: the terminal is a mode the user asks for, never the
  // landing surface of a phone or a desktop. One owner decides the mode, so no nested drawer
  // can mount the same session twice. When the caller owns that mode, the choice outlives this
  // keyed subtree; the local fallback keeps the same default for callers that do not.
  const [localViewMode, setLocalViewMode] = useState<"chat" | "terminal" | "browser" | "mail">("chat");
  const viewMode = controlledViewMode ?? localViewMode;
  const setViewMode = onViewModeChange ?? setLocalViewMode;
  const viewModeRef = useRef(viewMode);
  viewModeRef.current = viewMode;
  const [chatMessages, setChatMessages] = useState<MobileChatMessageProps[]>([]);
  const chatMessagesRef = useRef<MobileChatMessageProps[]>(chatMessages);
  chatMessagesRef.current = chatMessages;
  const [chatWarnings, setChatWarnings] = useState<readonly string[]>([]);
  // The lane the chat speaks to: the owning target of the session in focus.

  const [chatDraftText, setChatDraftText] = useState("");
  const [chatStagedFiles, setChatStagedFiles] = useState<readonly ReferenceFileReceipt[]>([]);
  const [chatAttaching, setChatAttaching] = useState(false);
  const [chatAttachError, setChatAttachError] = useState<string | null>(null);
  const [chatHeld, setChatHeld] = useState<readonly HeldMessage[]>([]);
  // Every held row whose send is still on its way: one id per row, so a second row's send never
  // re-enables the first, and a settled row never re-enables one still in flight.
  const [chatHeldSendingIds, setChatHeldSendingIds] = useState<readonly string[]>([]);
  const chatHeldSendingRef = useRef<Set<string>>(new Set());
  const launchPendingSessionsRef = useRef<Set<string>>(new Set());
  /** Chats this screen started and nobody has written to: choosing another agent may replace one. */
  const unusedLaunchedChatsRef = useRef<Set<string>>(new Set());
  const [directLaunchPollNonce, setDirectLaunchPollNonce] = useState(0);
  /** A new chat's first message, kept until its pane has a target the queue can address. */
  const pendingLaunchDeliveryRef = useRef<{
    readonly sessionId: string;
    readonly agentType: HarnessId;
    readonly text: string;
  } | null>(null);
  const launchAgentsRef = useRef<Map<string, HarnessId>>(new Map());
  const preserveLaunchFailureOnceRef = useRef(false);
  const chatActivityRef = useRef<string | null>(null);
  const chatPromptRef = useRef<ReferencePrompt | null>(null);
  const chatPageRef = useRef<ReferenceHistoryPage | null>(null);
  // Older pages, kept apart from the newest page so the newest-page poll never overwrites them.
  const [chatOlderMessages, setChatOlderMessages] = useState<MobileChatMessageProps[]>([]);
  const [chatOlderLoading, setChatOlderLoading] = useState(false);
  const [chatOlderFailed, setChatOlderFailed] = useState(false);
  const [chatLoadedOlder, setChatLoadedOlder] = useState(false);
  const [chatPage, setChatPage] = useState<ReferenceHistoryPage | null>(null);
  /** The agent `chatPage` was read from; the pane's agent changes a render before the page clears. */
  const chatPageRegistryRef = useRef<string | null>(null);
  const [chatOlderCursor, setChatOlderCursor] = useState<ReferenceHistoryCursor | null>(null);
  const [chatHasOlder, setChatHasOlder] = useState(false);
  const chatLoadedOlderRef = useRef(false);
  // Where the newest page started when the older pages were joined to it: a later newest page
  // that starts anywhere else no longer meets them, and they are dropped rather than left a gap.
  const chatNewestStartRef = useRef<ReferenceHistoryCursor | null>(null);
  // The turns the last newest page held: a window that slid forward hands the ones it dropped to
  // the older block instead of leaving them out.
  const chatNewestTurnsRef = useRef<MobileChatMessageProps[]>([]);
  // Bumped whenever the older chain's anchor moves or the transcript clears: an older read that
  // started under another generation joins nothing on screen and is dropped when it lands.
  const chatOlderGenerationRef = useRef(0);
  const [chatPrompt, setChatPrompt] = useState<ReferencePrompt | null>(null);
  // False until this pane's prompt read settles. A null card before that is not an observation.
  const [chatPromptKnown, setChatPromptKnown] = useState(false);
  const chatPromptIdRef = useRef<string | null>(null);
  const chatPromptRevisionRef = useRef<string | null>(null);
  const chatPromptGenerationRef = useRef(0);
  /** Set by the prompt lane: a pushed `agentPromptChanged` frame for a session re-reads its card. */
  const chatPromptPushRef = useRef<((change: AgentPromptChange) => void) | null>(null);
  /** A matching `referenceHistoryChanged` frame for the visible pane. */
  const chatHistoryPushRef = useRef<((raw: unknown) => void) | null>(null);
  /** A reconnected events socket forces one history read. The first open does not. */
  const chatHistoryReconnectRef = useRef<(() => void) | null>(null);
  const historySyncRef = useRef<ReferenceHistorySync | null>(null);
  const chatDeltaCapableRef = useRef(false);
  const payloadFlightRef = useRef<string | null>(null);
  const [loadingPayloadRef, setLoadingPayloadRef] = useState<string | null>(null);
  const chatComposerRef = useRef<MobileChatComposerHandle | null>(null);
  const [chatScreenRevision, setChatScreenRevision] = useState<string | null>(null);
  const [chatTypedAnswer, setChatTypedAnswer] = useState<ReferencePromptAnswer | null>(null);
  const [chatPromptError, setChatPromptError] = useState<string | null>(null);
  const [chatPromptRefresh, setChatPromptRefresh] = useState(0);
  /** The owning host's own identity, as its authenticated capabilities answer publishes it. */
  const [chatGatewayAnswer, setChatGatewayAnswer] = useState<{ scope: string; identity: ChatGatewayIdentity } | null>(null);
  /** The provider session id the host published for THIS pane; null means unknown, never guessed. */
  const [chatProviderSession, setChatProviderSession] = useState<string | null>(null);
  /** The host's session rows, used only for continuation identity. Empty until that read lands. */
  const [chatSessionRows, setChatSessionRows] = useState<readonly unknown[]>([]);
  const [chatControlNotice, setChatControlNotice] = useState<ComposerControlNotice | null>(null);
  const [continuationBusy, setContinuationBusy] = useState(false);
  const controlFlightRef = useRef<string | null>(null);
  const controlUnknownRef = useRef(new Map<string, string>());
  const continuationFlightRef = useRef(false);
  /** Bumped when a history read is refused TARGET_EXPIRED, so the pane's session rows are re-read. */
  const [chatSessionRowsTick, setChatSessionRowsTick] = useState(0);
  const [chatComposerNotice, setChatComposerNotice] = useState<string | null>(null);
  /** The pane that last refused a message, and whether a row kept its text; the reason is shown for as long as it holds. */
  const [chatRefused, setChatRefused] = useState<{ readonly sessionId: string | null; readonly keptInRow: boolean } | null>(null);
  /** Sessions shown here that had an agent: without one now, they are no plain shell to start another in. */
  const agentSessionsRef = useRef(new Set<string>());
  const [chatComposerNoticeAction, setChatComposerNoticeAction] = useState<{ readonly label: string; readonly onAction: () => void } | null>(null);
  // The fence the newest read was issued under: a response for another one is dropped.
  const chatFenceRef = useRef<ReferenceHistoryFence | null>(null);
  const chatRetentionTruncatedRef = useRef(false);
  // How many history turns already carried an echo's exact words when it was sent, and which ones:
  // only a turn beyond that count, or one not on screen then, is the echo's delivery.
  const chatEchoBaselineRef = useRef<Map<string, { ids: Set<string>; count: number }>>(new Map());

  const [browserSessions, setBrowserSessions] = useState<Array<{ browserId: string; title?: string; url?: string }>>([]);
  const [selectedBrowserId, setSelectedBrowserId] = useState<string | null>(null);
  const [browserListFailed, setBrowserListFailed] = useState(false);
  const [browserHandoffs, setBrowserHandoffs] = useState<BrowserHandoffRecord[]>([]);
  const [handoffBusyBrowserId, setHandoffBusyBrowserId] = useState<string | null>(null);
  const [handoffErrorMessage, setHandoffErrorMessage] = useState<string | null>(null);
  // First render always speaks to the relay; a verified probe swaps this for a direct endpoint.
  const [transport, setTransport] = useState<CandidateEndpoint>(() => relayEndpoint(relayUrl));
  const remoteHostState = useSyncExternalStore(remoteHostStore.subscribe, remoteHostStore.getState);
  const activeHost = remoteHostState.hosts[hostId] ?? null;
  /* The per-host route choice. Only the native mobile shell races direct routes; the web/PWA page
     is locked to the relay. A forced `direct` that cannot be reached is reported with explicit
     choices, never silently replaced by the relay. */
  const [directRuntime] = useState(() => detectDirectRuntime());
  const [transportPreference, setTransportPreference] = useState<TransportPreference>(() => getHostTransportPreference(hostId));
  const transportPreferenceRef = useRef(transportPreference);
  transportPreferenceRef.current = transportPreference;
  const [directRouteFailure, setDirectRouteFailure] = useState<ReconnectFailure | null>(null);
  const [routeRaceAttempt, setRouteRaceAttempt] = useState(0);
  const [optimisticSessionId, setOptimisticSessionId] = useState<string | null>(null);
  const [terminalRetry, setTerminalRetry] = useState<{ generation: number; takeoverSessionId: string | null; grantedAt: number; takeoverFrom?: TakeoverFrom; isAsked?: boolean }>({
    generation: 0, takeoverSessionId: null, grantedAt: 0,
  });
  const pendingSelectionRef = useRef<RemoteContextOption | null>(null);
  /** The last selection made by following the desktop, not by the person. */
  const followSelectionRef = useRef<RemoteContextOption | null>(null);
  /** Counts the person's own picks. A desktop focus noticed before the latest one never replaces it. */
  const pickCountRef = useRef(0);
  const pickOverDeferredFollowRef = useRef(false);
  const noteExplicitPick = useCallback(() => {
    pickCountRef.current += 1;
    pickOverDeferredFollowRef.current ||= desktopFollowDeferredRef.current;
  }, []);
  const optimisticSocketSessionIdRef = useRef<string | null>(null);
  const optimisticSocketClosedRef = useRef(false);
  const selectionRequestAcceptedRef = useRef(false);
  const selectionEventReceivedRef = useRef(false);
  const confirmationInFlightRef = useRef(false);
  const confirmationRequeuedRef = useRef(false);
  /* A timed-out account selection whose machine answer is still in flight. It may land late
     only while no newer selection, back-out or connection change has replaced it. */
  const lateSelectionRef = useRef<RemoteContextOption | null>(null);
  const workspaceRefreshVersionRef = useRef(0);
  const confirmationTimeoutRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  // Aborted on unmount so a selection request that never answers does not outlive the page.
  const selectionAbortRef = useRef(new AbortController());


  const [initialAccountTarget, setInitialAccountTarget] = useState<{
    machineId: string;
    workspaceId: string;
    worktreeSlug: string | null;
    worktreeLabel: string | null;
    worktreePath?: string | null;
    /* Preserve exact identity through the acquire-connection hop. */
    sessionId?: string | null;
    daemonEpoch?: string | null;
    /** Ephemeral like sessionId: a published Inbox row opens only what already runs. */
    attachOnly?: boolean;
    createTerminal?: boolean;
    preferTerminal?: boolean;
    continuitySource?: "explicit" | "restore" | "follow";
    continuityPublication?: PhoneContinuityPublication | null;
    launchOptions?: SelectContextLaunchOptions;
  } | null>(null);
  // Read by selection callbacks so their identities (and the event socket that depends
  // on them) do not churn every time the account target changes.
  const initialAccountTargetRef = useRef(initialAccountTarget);
  initialAccountTargetRef.current = initialAccountTarget;

  const [accountSessionToken, setAccountSessionToken] = useState<string | null>(
    () => getStoredAccountSessionToken(relayUrl),
  );
  const [activeTunnelConnection, setActiveTunnelConnection] = useState<AccountConnection | null>(null);
  const [directRouteStats, setDirectRouteStats] = useState<DirectRouteStats | null>(null);
  useEffect(() => {
    setDirectRouteStats(activeTunnelConnection?.routeStats?.() ?? null);
    return activeTunnelConnection?.subscribeRoute?.(setDirectRouteStats);
  }, [activeTunnelConnection]);
  const [directPathOn, setDirectPathOn] = useState(() => isDirectPathEnabled());
  const changeDirectPath = (enabled: boolean) => {
    setDirectPathEnabled(enabled);
    setDirectPathOn(enabled);
    activeTunnelConnection?.refreshDirectPath?.();
  };
  const resumeConnectionRef = useRef(activeTunnelConnection);
  // Account mode has no remoteHostStore record, so hostTransportUrl would leave this
  // pointing at the relay root. Every machine API then 404s there (the relay only serves
  // them under /host/<machineId>), which is why the remote chat view and workspace refresh
  // stayed empty. Derive the host-scoped base URL from the connected machine instead.
  const accountHostBaseUrl = activeTunnelConnection && !activeHost
    ? `${relayUrl}/host/${encodeURIComponent(activeTunnelConnection.machine.machineId)}`
    : null;
  // Only the authenticated route race moves `transport` off the relay (see raceNativeDirectRoute).
  const verifiedDirectOrigin = transport.type === "relay" ? null : new URL(transport.url).origin;
  const transportBaseUrl = accountHostBaseUrl ?? hostTransportUrl(activeHost, transport.url, verifiedDirectOrigin);
  // CarPlay & Android Auto credential sync runs below once account discovery and supervisor state are available.
  const chatGateway =
    chatGatewayAnswer !== null && token && chatGatewayAnswer.scope === chatGatewayScope(token, transportBaseUrl)
      ? chatGatewayAnswer.identity
      : null;
  /* The host's schema answer from the same authenticated capabilities read. Only a major
     mismatch blocks: the shell then stops dialing and asks for an update instead of spinning. */
  const schemaCompatibility: SchemaCompatibility | null = chatGateway ? remoteSchemaCompatibility(chatGateway) : null;
  const schemaBlocked = schemaCompatibility === "incompatible";
  useEffect(() => {
    if (schemaCompatibility !== null) recordDeviceDiagnostic("schema_gate", { schema: schemaCompatibility });
  }, [schemaCompatibility]);
  const chatGatewayRef = useRef<ChatGatewayIdentity | null>(chatGateway);
  chatGatewayRef.current = chatGateway;
  // The transferred tunnel is owned here: close it when it is replaced or on unmount.
  // AccountConnection.close is idempotent, so explicit closes elsewhere are safe.
  useEffect(() => {
    resumeConnectionRef.current = activeTunnelConnection;
    return () => {
      resumeConnectionRef.current = null;
      activeTunnelConnection?.close();
    };
  }, [activeTunnelConnection]);

  // Relay traffic is end-to-end encrypted whenever this client can: account mode rides the
  // active tunnel, and a relay-paired host with attach info gets its own encrypted transport.
  // remoteFetch/remoteOpenSocket route every request for the registered base through it.
  const relayE2EMode = activeTunnelConnection ? "e2e" : relayE2EState(activeHost, transport.url, verifiedDirectOrigin);
  const e2eHost = !activeTunnelConnection && relayE2EMode === "e2e"
    ? activeHost
    : null;
  const e2eRelayOrigin = e2eHost?.relayOrigin ?? null;
  const e2eMachineId = e2eHost?.machineId ?? null;
  const e2eEnrollmentEpoch = e2eHost?.enrollmentEpoch ?? null;
  const e2eMachineKey = e2eHost?.attachPublicKey ?? null;
  const [relayE2EBase, setRelayE2EBase] = useState<string | null>(null);
  useEffect(() => {
    if (activeTunnelConnection && accountHostBaseUrl) {
      const unregister = registerRelayE2E(accountHostBaseUrl, {
        fetchLike: (pathAndQuery, init) => activeTunnelConnection.transport.fetchLike(pathAndQuery, init),
        openWebSocket: (pathAndQuery) => activeTunnelConnection.openWebSocket(pathAndQuery),
      });
      setRelayE2EBase(accountHostBaseUrl);
      return () => {
        unregister();
        setRelayE2EBase(null);
      };
    }
    if (!e2eRelayOrigin || !e2eMachineId || !e2eEnrollmentEpoch || !e2eMachineKey || !token) return;
    const connection = openRelayE2ETransport({
      relayOrigin: e2eRelayOrigin,
      route: hostHomeRelayRoute(hostId),
      machineId: e2eMachineId,
      enrollmentEpoch: e2eEnrollmentEpoch,
      machineAttachPublicKey: e2eMachineKey,
      attachKey: getOrCreateAttachKey(),
      bearer: token,
    });
    const unregister = registerRelayE2E(transportBaseUrl, connection);
    setRelayE2EBase(transportBaseUrl);
    return () => {
      unregister();
      connection.close();
      setRelayE2EBase(null);
    };
  }, [
    activeTunnelConnection,
    accountHostBaseUrl,
    e2eRelayOrigin,
    e2eMachineId,
    e2eEnrollmentEpoch,
    e2eMachineKey,
    hostId,
    token,
    transportBaseUrl,
  ]);
  // A relay that refused plaintext (E2E_REQUIRED) for this base; reconnecting stops until re-pair.
  const [relayRepairErrorBase, setRelayRepairErrorBase] = useState<string | null>(null);
  const [relayRepairDismissedBase, setRelayRepairDismissedBase] = useState<string | null>(null);
  const [relayRepairConfirming, setRelayRepairConfirming] = useState(false);
  const relayRepairError = relayRepairErrorBase !== null && relayRepairErrorBase === transportBaseUrl;
  const showRelayRepairNotice = relayRepairError
    || (relayE2EMode === REPAIR_REQUIRED && relayRepairDismissedBase !== transportBaseUrl);
  // An encrypted relay session the relay refused for good (see isPermanentRelayE2EFailure).
  const [relayE2EStop, setRelayE2EStop] = useState<{ base: string; code: string } | null>(null);
  const relayE2EStopCode = relayE2EStop !== null && relayE2EStop.base === transportBaseUrl
    ? relayE2EStop.code
    : null;

  const [planLimitNotice, setPlanLimitNotice] = useState<PlanLimitState | null>(null);
  const planLimitSuspendedRef = useRef(false);
  planLimitSuspendedRef.current = planLimitNotice !== null;

  const clearPendingSelectionRef = useRef<(retryFailedSocket?: boolean) => void>(() => {});

  const handlePlanLimit = useCallback((state: PlanLimitState) => {
    // Billing limits only exist for account relay connections; paired and local
    // sessions keep their existing behavior untouched.
    if (!accountSessionToken) return;
    const merged = planLimitStateWithEntitlement(state, getStoredAccountEntitlementSnapshot(relayUrl));
    storeAccountEntitlementSnapshot(relayUrl, {
      plan: merged.plan,
      status: merged.status,
      graceEndsAt: merged.graceEndsAt,
      stoppedAt: merged.stoppedAt,
    });
    setPlanLimitNotice(merged);
    // Explicitly drop active connections and clear tokens immediately so that the UI
    // transitions synchronously out of any active terminal or workspace view. The terminal
    // pane's socket rides the account tunnel, so closing the tunnel closes it too.
    clearPendingSelectionRef.current();
    setInitialAccountTarget(null);
    if (activeTunnelConnection) {
      activeTunnelConnection.close();
      setActiveTunnelConnection(null);
    }
    setToken(null);
    workspaceRefreshVersionRef.current += 1;
  }, [accountSessionToken, relayUrl, activeTunnelConnection]);

  const disconnect = useCallback(() => {
    if (activeTunnelConnection) {
      activeTunnelConnection.close();
      setActiveTunnelConnection(null);
    }
    setInitialAccountTarget(null);
    clearRemoteAuthToken(hostId);
    forgetPhoneAlerts(hostId);
    const host = remoteHostStore.getState().hosts[hostId];
    if (host) remoteHostStore.upsertHost({ ...host, deviceToken: null, authStatus: "unpaired" });
    setToken(null);
    setRelayE2EStop(null);
    setModel(EMPTY_MODEL);
    setPending(null);
    setOptimisticSessionId(null);
    setHeldPick(null);
    optimisticSocketSessionIdRef.current = null;
    optimisticSocketClosedRef.current = false;
    pendingSelectionRef.current = null;
    localSessionRef.current = null;
    pendingDirectLaunchRef.current = null;
    lateSelectionRef.current = null;
    selectionRequestAcceptedRef.current = false;
    selectionEventReceivedRef.current = false;
    confirmationInFlightRef.current = false;
    workspaceRefreshVersionRef.current += 1;
  }, [activeTunnelConnection, hostId]);

  const [phonePublisher] = useState(createPhoneContinuityPublisher);
  const accountSelectionGenerationRef = useRef(0);
  const accountSessionTokenRef = useRef<string | null>(accountSessionToken);
  accountSessionTokenRef.current = accountSessionToken;

  useEffect(() => {
    const syncAccount = () => {
      const current = getStoredAccountSessionToken(relayUrl);
      if (current === accountSessionTokenRef.current) return;
      phonePublisher.invalidate();
      accountSelectionGenerationRef.current += 1;
      accountSessionTokenRef.current = current;
      if (current === null) revokeDrafts(window.localStorage);
      disconnect();
      setAccountSessionToken(current);
    };
    window.addEventListener(ACCOUNT_SESSION_CHANGED_EVENT, syncAccount);
    window.addEventListener("storage", syncAccount);
    return () => {
      window.removeEventListener(ACCOUNT_SESSION_CHANGED_EVENT, syncAccount);
      window.removeEventListener("storage", syncAccount);
    };
  }, [relayUrl, disconnect]);

  const handleLogout = useCallback(() => {
    phonePublisher.invalidate();
    accountSelectionGenerationRef.current += 1;
    accountSessionTokenRef.current = null;
    clearStoredAccountSessionToken();
    clearAccountPreferredSessions();
    clearAccountLastSelectedTarget();
    clearStoredAccountEntitlementSnapshot(relayUrl);
    revokeDrafts(window.localStorage);
    setAccountSessionToken(null);
    storeAccountEmail(null);
    setAccountEmail(null);
    setPlanLimitNotice(null);
    disconnect();
  }, [disconnect, relayUrl]);

  const phoneNavResetRef = useRef<() => void>(() => {});
  const handleSignOut = useCallback(() => {
    phoneNavResetRef.current();
    if (accountSessionToken) {
      const issuer = getStoredAccountTokenOrigin() || relayUrl;
      void logoutAccountSession(issuer, accountSessionToken);
    }
    handleLogout();
  }, [accountSessionToken, handleLogout, relayUrl]);

  const accountDiscovery = useAccountWorktrees(
    relayUrl,
    accountSessionToken,
    Boolean(accountSessionToken) && planLimitNotice === null,
    handleLogout,
    handlePlanLimit,
  );
  const {
    applyParsedInventoryEvent,
    acknowledgeOutcome,
    noteSessionActivity,
    noteSessionsPayload,
  } = accountDiscovery;
  const accountDiscoveryRef = useRef(accountDiscovery);
  accountDiscoveryRef.current = accountDiscovery;
  // Moving to another computer closes the previous one's connection; it is linked again at once,
  // because the account supervisor may be running there.
  const relinkComputers = accountDiscovery.relink;
  useEffect(() => {
    void relinkComputers();
  }, [activeTunnelConnection, relinkComputers]);
  // Phone home: the signed-in account email (Account sheet) and the per-machine fan-out of
  // `/api/v1/events` frames the supervisor feed listens to.
  const [accountEmail, setAccountEmail] = useState<string | null>(() => getStoredAccountEmail());
  const [accountSheetOpen, setAccountSheetOpen] = useState(false);
  const [supervisorBus] = useState(createSupervisorFrameBus);

  /* The machine inventory is read from effects and socket callbacks that are declared
     before the derived model below, so it is mirrored into a ref every render. */
  const inventoryRef = useRef<RemoteSessionInventory | null>(null);
  /** A direct connection's session rows, kept apart from the account inventories. */
  const [directHostRows, setDirectHostRows] = useState<{ connection: string; inventory: RemoteSessionInventory } | null>(null);
  const directHostRowsRef = useRef(directHostRows);
  /** A direct connection's pick of a held pane. `desktop` is where the desktop stood when it was
      made (or since it reached the pane), so a later report elsewhere means it moved on.
      `started` marks a pane begun here that no session list names yet. `agentType` is the last
      agent known there: its agent until the list names the pane, afterwards only what it had. */
  const [heldPick, setHeldPick] = useState<{ sessionId: string; tabId: string | null; desktop: string; started: boolean;
    agentType: string | null;
    place: { workspaceId: string; worktreeSlug: string | null; worktreeLabel: string | null; worktreePath: string | null } } | null>(null);
  /** What this device shows. With no desktop window the owner's context stays where it was, so a
      held pick names the project itself: the header, the tab strip and New terminal follow it. */
  const shownModel = useMemo<RemoteWorkspaceModel>(() => {
    if (!heldPick || publishedModel.context.activeTabId) return publishedModel;
    const { workspaceId, worktreeSlug, worktreeLabel, worktreePath } = heldPick.place;
    const entries = directHostRows?.inventory.entries ?? [];
    const entry = entries.find((row) => row.sessionId === heldPick.sessionId);
    return {
      ...publishedModel,
      context: {
        ...publishedModel.context,
        workspaceId,
        worktreeSlug,
        worktreeLabel,
        worktreePath,
        daemonEpoch: entry?.daemonEpoch ?? publishedModel.context.daemonEpoch,
        activeTerminal: {
          sessionId: heldPick.sessionId,
          running: entry?.running ?? heldPick.started,
          title: entry?.title ?? "Terminal",
          workspaceId,
          worktreeLabel,
        },
        terminalTabs: machineTabsFromInventory(entries, workspaceId, worktreeSlug, worktreeLabel, { worktreePath }),
      },
    };
  }, [directHostRows, heldPick, publishedModel]);
  /** The panes of this worktree as the shared layout orders them, the same on every device. */
  const [sharedTabPanes, setSharedTabPanes] = useState<readonly SharedTabPane[]>([]);
  const model = useMemo<RemoteWorkspaceModel>(() => {
    const { terminalTabs } = shownModel.context;
    if (sharedTabPanes.length === 0) return shownModel;
    return {
      ...shownModel,
      options: nameBySharedLayout(shownModel.options, sharedTabPanes),
      ...(terminalTabs ? { context: { ...shownModel.context, terminalTabs: arrangeBySharedLayout(terminalTabs, sharedTabPanes) } } : {}),
    };
  }, [sharedTabPanes, shownModel]);
  const [paneRetry, setPaneRetry] = useState<{ sessionId: string; pending: boolean; error: PlainError | string | null } | null>(null);
  /** The pane being retried, under its current id. */
  const paneRetryInFlightRef = useRef<string | null>(null);
  const heldPickRef = useRef(heldPick);
  const sidebarSectionsRef = useRef<ReturnType<typeof useRemoteSidebarModel>>([]);
  heldPickRef.current = heldPick;
  const directConnectionRef = useRef<string | null>(null);
  const directReadRef = useRef(0);
  const directAppliedRef = useRef(0);
  const directHeldRef = useRef<{ connection: string; sid: string } | null>(null);
  const scheduleInventoryRefreshRef = useRef<() => void>(() => {});
  // Re-arms the read-only desktop-context sync when a same-machine inventory refresh
  // (session started/exited boundary) lands: same-context tab changes are re-read
  // without ever selecting desktop focus.
  const [desktopSyncTick, setDesktopSyncTick] = useState(0);
  // Always-follow: bumped when the machine publishes a desktop focus change, and when a
  // follow attempt had to wait for an in-flight selection to settle.
  const [desktopFollowTick, setDesktopFollowTick] = useState(0);
  const desktopFollowDeferredRef = useRef(false);
  // A null key on a known connection means a desktop change is still owed,
  // not that the phone is waiting to establish its initial focus baseline.
  const lastFollowedRef = useRef<{ connection: AccountConnection; key: string | null } | null>(null);
  const exactContinuityRestoreRef = useRef(false);
  const restoredFocusBaseline = useRef<AccountConnection | null>(null);
  // The chat someone has touched or typed in on this screen. Following the desktop away from it
  // would hand their next message to another agent, so only a chat merely being watched follows.
  const handledChatSessionRef = useRef<string | null>(null);
  useEffect(() => {
    const note = () => {
      if (viewModeRef.current === "chat") {
        handledChatSessionRef.current = modelRef.current.context.activeTerminal?.sessionId ?? null;
      }
    };
    window.addEventListener("pointerdown", note, true);
    window.addEventListener("keydown", note, true);
    return () => {
      window.removeEventListener("pointerdown", note, true);
      window.removeEventListener("keydown", note, true);
    };
  }, []);
  /* The exact restore is a settle-scoped fence: it exists only while selectAccountOption is in
     flight for an automatically restored session, and it must end with that attempt. A follow
     that arrived during the window is remembered and replayed once the fence lifts. */
  const releaseExactContinuityRestore = useCallback(() => {
    exactContinuityRestoreRef.current = false;
    // Refs do not re-render, so a follow or context sync that skipped its run inside the fence
    // is re-armed here. Without this the phone silently stopped following the desktop until
    // some unrelated dependency happened to change.
    if (desktopFollowDeferredRef.current) {
      desktopFollowDeferredRef.current = false;
      setDesktopFollowTick((tick) => tick + 1);
      setDesktopSyncTick((tick) => tick + 1);
    }
  }, []);
  const continuityOriginRef = useRef(relayUrl);
  continuityOriginRef.current = relayUrl;
  const [continuityRead, setContinuityRead] = useState<{
    token: string; origin: string; result: { kind: "ready"; pointer: AccountContinuityPointer | null } | { kind: "failed" };
  } | null>(null);
  const currentRead = continuityRead?.token === accountSessionToken && continuityRead?.origin === relayUrl
    ? continuityRead.result : null;
  const continuityLoaded = currentRead?.kind === "ready";
  const continuityPointer = currentRead?.kind === "ready" ? currentRead.pointer : null;
  const retryPointerRead = useRef<(() => void) | null>(null);
  const [continuityNotice, setContinuityNotice] = useState<string | null>(null);

  const beginContinuityPublication = useCallback((): PhoneContinuityPublication | null => {
    const expectedToken = accountSessionTokenRef.current;
    if (!expectedToken) return null;
    const accountId = getStoredAccountId(relayUrl);
    return phonePublisher.begin({ origin: relayUrl, token: expectedToken, accountId }, {
      isCurrent: () => continuityOriginRef.current === relayUrl && accountSessionTokenRef.current === expectedToken &&
        getStoredAccountSessionToken(relayUrl) === expectedToken &&
        (accountId === null || getStoredAccountId(relayUrl) === accountId),
      read: (signal) => getAccountContinuity(relayUrl, expectedToken, signal),
      write: (target, revision, signal) => putAccountContinuity(relayUrl, expectedToken, revision, target, signal),
    });
  }, [phonePublisher, relayUrl]);

  useEffect(() => {
    let cancelled = false;
    const controller = new AbortController();
    phonePublisher.invalidate();
    setContinuityRead(null);
    restoreAttemptInFlightRef.current = false;
    restoreAttemptedForTokenRef.current = null;
    setContinuityNotice(null);
    exactContinuityRestoreRef.current = false;
    if (!accountSessionToken) return;
    void resolveStoredAccountId(relayUrl, accountSessionToken, controller.signal).catch((error) => {
      if (!cancelled) console.warn("[remote] account identity resolution failed", error);
    });
    let canRead = true;
    const readPointer = () => {
      if (cancelled || !canRead || restoreAttemptedForTokenRef.current === accountSessionToken) return;
      canRead = false;
      void getAccountContinuity(relayUrl, accountSessionToken, controller.signal).then((pointer) => {
        if (cancelled) return;
        setContinuityRead({ token: accountSessionToken, origin: relayUrl, result: { kind: "ready", pointer } });
        setContinuityNotice((notice) => notice === continuityRestoreMessages["network-error"] ? null : notice);
      }).catch((error: unknown) => {
        if (cancelled) return;
        canRead = true;
        if (restoreAttemptedForTokenRef.current === accountSessionToken) return;
        console.warn("[remote] continuity read failed", error);
        setContinuityRead({ token: accountSessionToken, origin: relayUrl, result: { kind: "failed" } });
        setContinuityNotice(continuityRestoreMessages["network-error"]);
      });
    };
    retryPointerRead.current = readPointer;
    window.addEventListener("online", readPointer);
    readPointer();
    return () => {
      cancelled = true;
      retryPointerRead.current = null;
      window.removeEventListener("online", readPointer);
      controller.abort();
      phonePublisher.invalidate();
    };
  }, [accountSessionToken, relayUrl]);

  useEffect(() => {
    if (accountDiscovery.initialized && !accountDiscovery.loading && !accountDiscovery.error) retryPointerRead.current?.();
  }, [accountDiscovery.initialized, accountDiscovery.loading, accountDiscovery.error]);

  // Auto-restore last explicitly selected account target upon page load / refresh
  const retryableRestoreRef = useRef<{ target: NonNullable<typeof initialAccountTarget>;
    inventory: (typeof accountDiscovery.sessionInventories)[string] | undefined; generation: number } | null>(null);
  const restoreAttemptInFlightRef = useRef(false);
  const restoreAttemptedForTokenRef = useRef<string | null>(null);
  useEffect(() => {
    if (!accountSessionToken) {
      restoreAttemptedForTokenRef.current = null;
      restoreAttemptInFlightRef.current = false;
      return;
    }
    if (token || activeTunnelConnection || restoreAttemptInFlightRef.current) return;
    if (!accountDiscovery.initialized || accountDiscovery.loading || accountDiscovery.error) return;

    if (!continuityLoaded || restoreAttemptedForTokenRef.current === accountSessionToken) return;
    const result = resolveAccountContinuity(continuityPointer, accountDiscovery);
    if (result.kind !== "session-alive") {
      // A last session that is simply gone needs no notice: the home list is the choice.
      // Such an outcome also takes back the "Finding your last session" an earlier pass published.
      setContinuityNotice(result.kind === "absent" || SILENT_RESTORE_OUTCOMES.has(result.kind) ? null : continuityRestoreMessages[result.kind]);
      /* Only a pointer that names a target this account can no longer reach justifies spending
         the attempt on the device-local target. A listing that is still in flight, a partial
         listing, or a transport error says nothing about the target being gone: falling back
         there would contradict the notice ("it will open as soon as...") and, for a gone
         session, attach the phone to a different session in the same worktree. Leave the
         attempt unspent so the next discovery change retries the exact restore. */
      if (!canRestoreStoredTarget(result.kind)) return;
      /* No live account session to resume, so fall back to the target this device stored from
         its last accepted selection. The account-wide pointer answers "what did any device pick
         most recently" and is frequently empty; the device-local target is what makes a reload
         land back on the same worktree. HEAD's page-load restore carries over unchanged below,
         sharing the same once-per-token attempt marker as the exact continuity restore. */
      const storedTarget = getAccountLastSelectedTarget(relayUrl);
      if (!storedTarget) return;
      const targetMachine = accountDiscovery.machines.find((m) => m.machineId === storedTarget.machineId);
      if (!targetMachine) {
        // A complete, error-free discovery that no longer lists the machine is authoritative:
        // this account cannot restore that target any more, so the key would only mislead.
        clearAccountLastSelectedTarget(relayUrl);
        return;
      }
      // An offline machine may come back; keep the target so the next load restores it.
      if (targetMachine.online === false) return;
      const storedMachineStatus = accountDiscovery.machineStatuses[storedTarget.machineId];
      // Still probing: the answer is not in yet, so neither restore nor clear.
      if (!storedMachineStatus || storedMachineStatus.status === "tunneling" || storedMachineStatus.status === "idle") return;
      // A transient probe failure says nothing about the target's validity.
      if (storedMachineStatus.status === "error" || storedMachineStatus.status === "offline") return;
      if (storedMachineStatus.status !== "ready") return;
      const storedWorktreePath = normalizeRemoteWorktreePath(storedTarget.worktreePath);
      const matchingOption = accountDiscovery.accountOptions.find(
        (opt) =>
          opt.machineId === storedTarget.machineId &&
          opt.workspaceId === storedTarget.workspaceId &&
          (opt.worktreeSlug ?? null) === (storedTarget.worktreeSlug ?? null) &&
          (storedWorktreePath
            ? normalizeRemoteWorktreePath(opt.worktreePath) === storedWorktreePath
            : !opt.worktreePath),
      );
      if (!matchingOption) return;
      restoreAttemptInFlightRef.current = true;
      setContinuityNotice(null);
      const attempt = selectAccountOption(matchingOption, "restore");
      const generation = accountSelectionGenerationRef.current;
      const failedToStart = () => {
        if (generation !== accountSelectionGenerationRef.current || accountSessionTokenRef.current !== accountSessionToken) return;
        restoreAttemptInFlightRef.current = false;
        setContinuityNotice(continuityRestoreMessages["network-error"]);
      };
      void attempt.then((queued) => { if (!queued) failedToStart(); }, failedToStart);
      return;
    }
    restoreAttemptInFlightRef.current = true;
    exactContinuityRestoreRef.current = true;
    setContinuityNotice(null);
    const attempt = selectAccountOption(result.option, "restore");
    const generation = accountSelectionGenerationRef.current;
    const failedToStart = () => {
      if (accountSelectionGenerationRef.current !== generation || accountSessionTokenRef.current !== accountSessionToken) return;
      restoreAttemptInFlightRef.current = false;
      releaseExactContinuityRestore();
      setContinuityNotice(continuityRestoreMessages["network-error"]);
    };
    void attempt.then((queued) => { if (!queued) failedToStart(); }, failedToStart);
  }, [
    accountSessionToken,
    token,
    activeTunnelConnection,
    accountDiscovery.initialized,
    accountDiscovery.loading,
    accountDiscovery.error,
    accountDiscovery.machines,
    accountDiscovery.machineStatuses,
    accountDiscovery.accountOptions,
    relayUrl,
    continuityLoaded,
    continuityPointer,
    accountDiscovery.sessionInventories,
    releaseExactContinuityRestore,
  ]);

  const sessionEpochsRef = useRef<Map<string, string>>(new Map());
  const [sessionEpochs, setSessionEpochs] = useState<Record<string, string>>({});
  const sessionEpochMissesRef = useRef<Map<string, number>>(new Map());

  const getSessionDaemonEpoch = useCallback(async (sessionId: string): Promise<string | null> => {
    const cached = sessionEpochsRef.current.get(sessionId);
    if (cached) return cached;

    const now = Date.now();
    const lastMiss = sessionEpochMissesRef.current.get(sessionId);
    if (lastMiss && now - lastMiss < 5000) {
      return null;
    }

    // The daemon incarnation a target binds is published by the host's own session list; both
    // transports answer it, so the chat lane learns the epoch on the relay path too.
    if (token) {
      try {
        const rows = await fetchChatSessionRows({
          baseUrl: transportBaseUrl,
          token,
          tunnel: activeTunnelConnection,
        });
        const newEpochs: Record<string, string> = {};
        for (const row of rows) {
          const record = chatRecord(row);
          if (record === null) continue;
          const target = chatRecord(record.target);
          const sid = chatText(record.sessionId) ?? (target === null ? null : chatText(target.sessionId));
          const epoch = chatText(record.daemonEpoch) ?? (target === null ? null : chatText(target.daemonEpoch));
          if (sid !== null && epoch !== null) {
            sessionEpochsRef.current.set(sid, epoch);
            newEpochs[sid] = epoch;
          }
        }
        if (Object.keys(newEpochs).length > 0) {
          setSessionEpochs((prev) => ({ ...prev, ...newEpochs }));
        }
      } catch (err) {
        console.warn("Failed to fetch session daemonEpoch", err);
      }
    }

    const resolved = sessionEpochsRef.current.get(sessionId);
    if (resolved) {
      sessionEpochMissesRef.current.delete(sessionId);
      setSessionEpochs((prev) => (prev[sessionId] === resolved ? prev : { ...prev, [sessionId]: resolved }));
      return resolved;
    }
    sessionEpochMissesRef.current.set(sessionId, now);
    return null;
  }, [activeTunnelConnection, token, transportBaseUrl]);


  // Read-only desktop-context sync (account route): after a fresh machine context is
  // established, follow that machine's published active context — validate the exact
  // session and daemon epoch against authoritative /api/v1/sessions, enrich tab activity
  // through noteContextTabs, and apply the active session only inside the workspace and
  // worktree the user already chose. Never POSTs /workspace/select; an explicit workspace,
  // a stored target in flight, or an independently chosen session always wins.
  useEffect(() => {
    if (!token || !activeTunnelConnection) return;
    // The exact restore owns this connection until it settles; replay the sync afterwards
    // instead of dropping it.
    if (exactContinuityRestoreRef.current) {
      desktopFollowDeferredRef.current = true;
      return;
    }
    const machineId = activeTunnelConnection.machine.machineId;
    const chosenWorkspace = model.context.workspaceId;
    const chosenWorktree = model.context.worktreeSlug;
    // Intentional empty initial account picker: no chosen context, no sync.
    if (!chosenWorkspace) return;
    if (
      !desktopContextSyncDecision({
        hasToken: true,
        connectionMachineId: machineId,
        contextMachineId: modelMachineIdRef.current,
        targetInFlight: initialAccountTargetRef.current !== null,
        independentSessionChosen: independentSessionRef.current,
      })
    ) return;
    let cancelled = false;
    void (async () => {
      try {
        const res = await activeTunnelConnection.transport.fetchLike("/api/v1/workspace/state", {
          headers: { Authorization: `Bearer ${token}` },
        });
        if (cancelled || res.status < 200 || res.status >= 300) return;
        const state = normalizeRemoteWorkspaceState(JSON.parse(new TextDecoder().decode(res.body)));
        // Explicit workspace/worktree choice wins — compared exactly, including null:
        // a desktop active context from another worktree (or another shape of context)
        // is never applied.
        if (state.context.workspaceId !== chosenWorkspace) return;
        if (state.context.worktreeSlug !== chosenWorktree) return;
        const active = state.context.activeTerminal;
        const activeSessionId = active?.sessionId ?? null;
        const activeEpoch =
          state.context.daemonEpoch === null || state.context.daemonEpoch === undefined
            ? null
            : String(state.context.daemonEpoch);
        // Tab labels sync independently as soon as the active context matches the chosen
        // scope; they are activity observations and can never select a target.
        if (
          !cancelled &&
          desktopContextSyncDecision({
            hasToken: true,
            connectionMachineId: machineId,
            contextMachineId: modelMachineIdRef.current,
            targetInFlight: initialAccountTargetRef.current !== null,
            independentSessionChosen: independentSessionRef.current,
          })
        ) {
          accountDiscovery.noteContextTabs(machineId, state.context.terminalTabs);
        }
        // No epoch on the boundary means no fence: the apply path stays closed.
        if (!activeSessionId || activeEpoch === null) return;
        const sessRes = await activeTunnelConnection.transport.fetchLike("/api/v1/sessions", {
          headers: { Authorization: `Bearer ${token}` },
        });
        if (cancelled || sessRes.status < 200 || sessRes.status >= 300) return;
        const sessData = JSON.parse(new TextDecoder().decode(sessRes.body));
        // Canonical parser: machine attribution, required running, canonical epoch.
        const parsedSessions = parseSessionsPayload(machineId, sessData);
        if (!parsedSessions.ok) return;
        const validated = parsedSessions.inventory.entries.some(
          (entry) =>
            entry.sessionId === activeSessionId &&
            entry.machineId === machineId &&
            entry.workspaceId === chosenWorkspace &&
            entry.worktreeSlug === chosenWorktree &&
            entry.running &&
            entry.daemonEpoch === activeEpoch,
        );
        // The user may have chosen a session (or a stored target may surface) while the
        // reads were in flight — refs are rechecked immediately before applying.
        if (
          !validated ||
          cancelled ||
          !desktopContextSyncDecision({
            hasToken: true,
            connectionMachineId: machineId,
            contextMachineId: modelMachineIdRef.current,
            targetInFlight: initialAccountTargetRef.current !== null,
            independentSessionChosen: independentSessionRef.current,
          })
        ) return;
        // Scope may have moved while the reads were in flight; React's updater rejects
        // that on prev, so reject it here before any trusted write as well.
        if (
          modelRef.current.context.workspaceId !== chosenWorkspace ||
          modelRef.current.context.worktreeSlug !== chosenWorktree
        ) return;
        // The pick confirmation persists its resolved default as this worktree's preferred
        // entry, and the follow-up refresh derives candidateSid from that preference ahead
        // of the model's own request. Persist the validated desktop active now, invalidate any
        // in-flight background refresh so it cannot overwrite this desktop focus with stale
        // session state, and mirror the same context into modelRef for readers before render.
        setAccountPreferredSessionId(relayUrl, machineId, chosenWorkspace, chosenWorktree, activeSessionId);
        workspaceRefreshVersionRef.current += 1;
        modelRef.current = {
          ...modelRef.current,
          context: {
            ...modelRef.current.context,
            // The tab strip is keyed by session id, not by the desktop's own pane id.
            activeTabId: activeSessionId,
            activeTerminal: active,
            daemonEpoch: state.context.daemonEpoch ?? modelRef.current.context.daemonEpoch,
          },
        };
        setModel((prev) => {
          if (prev.context.workspaceId !== chosenWorkspace) return prev;
          if (prev.context.worktreeSlug !== chosenWorktree) return prev;
          if (
            prev.context.activeTerminal?.sessionId === activeSessionId &&
            prev.context.activeTabId === activeSessionId
          ) return prev;
          return {
            ...prev,
            context: {
              ...prev.context,
              activeTabId: activeSessionId,
              activeTerminal: active,
              daemonEpoch: state.context.daemonEpoch ?? prev.context.daemonEpoch,
            },
          };
        });
      } catch (error) {
        // Best effort by design: a transient or malformed read-only answer leaves the
        // current context untouched, but it is never silently swallowed.
        console.warn("[remote] desktop-context sync skipped", error);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [
    token,
    activeTunnelConnection,
    model.context.workspaceId,
    model.context.worktreeSlug,
    accountDiscovery.noteContextTabs,
    relayUrl,
    desktopSyncTick,
  ]);

  const rollbackTransport = useCallback(() => {
    if (transportPreferenceRef.current === "direct") {
      setDirectRouteFailure(DIRECT_ROUTE_FAILURE);
      return;
    }
    setTransport((current) => current.url === relayUrl ? current : relayEndpoint(relayUrl));
  }, [relayUrl]);

  const fetchBrowserSessions = useCallback(async () => {
    if (!token) return;
    try {
      const wsId = model.context.workspaceId || "";
      const wtSlug = model.context.worktreeSlug || "";
      const params = new URLSearchParams();
      if (wsId) params.set("workspaceId", wsId);
      if (wtSlug) params.set("worktreeSlug", wtSlug);
      const query = params.toString() ? `?${params.toString()}` : "";
      const response = await remoteFetch(transportBaseUrl, `/api/v1/browser/sessions${query}`, {
        headers: { Authorization: `Bearer ${token}` },
      });
      if (response.ok) {
        const data = await response.json();
        if (Array.isArray(data)) {
          setBrowserSessions(data);
          if (data.length > 0 && !selectedBrowserId) {
            setSelectedBrowserId(data[0].browserId);
          }
        }
      }
      setBrowserListFailed(!response.ok && response.status !== 404);
    } catch (error) {
      console.warn("Browser session list failed", error);
      setBrowserListFailed(true);
    }
  }, [token, model.context.workspaceId, model.context.worktreeSlug, transportBaseUrl, selectedBrowserId]);
  // The phone opens and closes headless tabs on the host itself, so the browser view never
  // depends on the desktop app having a tab open.
  const browserHostRequest = useCallback<HostRequest>(
    (path, init = {}) =>
      remoteFetch(transportBaseUrl, path, {
        ...init,
        headers: { ...(init.headers as Record<string, string> | undefined), Authorization: `Bearer ${token}` },
      }),
    [token, transportBaseUrl],
  );
  const browserEventsMachine = activeTunnelConnection ? activeTunnelConnection.machine.machineId : DIRECT_SIDEBAR_MACHINE;
  const subscribeBrowserEvents = useCallback(
    (handler: (frame: unknown) => void) => supervisorBus.subscribe(browserEventsMachine, handler),
    [supervisorBus, browserEventsMachine],
  );
  useEffect(() => {
    if (!token) {
      setBrowserHandoffs([]);
      return;
    }
    return subscribeBrowserEvents((frame) => {
      const record = parseBrowserHandoffFrame(frame);
      if (!record) return;
      setBrowserHandoffs((current) => {
        const filtered = current.filter((item) => item.browserId !== record.browserId);
        return record.status === "pending" ? [record, ...filtered] : filtered;
      });
    });
  }, [token, subscribeBrowserEvents]);
  const handleBrowserHandoffTakeOver = useCallback((browserId: string) => {
    setHandoffErrorMessage(null);
    setSelectedBrowserId(browserId);
    setViewMode("browser");
  }, []);
  const handleBrowserHandoffResolve = useCallback(
    async (browserId: string, outcome: "complete" | "cancel") => {
      setHandoffBusyBrowserId(browserId);
      setHandoffErrorMessage(null);
      try {
        const updated = await doneBrowserHandoff(browserHostRequest, browserId, outcome);
        setBrowserHandoffs((current) =>
          current.filter((item) => item.browserId !== updated.browserId),
        );
      } catch (err) {
        setHandoffErrorMessage(
          userFacingError(err, { lead: "Couldn't update the browser handoff." }),
        );
      } finally {
        setHandoffBusyBrowserId((current) => (current === browserId ? null : current));
      }
    },
    [browserHostRequest],
  );
  const handleBrowserTabOpened = useCallback((session: BrowserSessionSummary) => {
    setBrowserSessions((current) =>
      current.some((entry) => entry.browserId === session.browserId) ? current : [...current, session]);
    setSelectedBrowserId(session.browserId);
  }, []);
  const closeBrowserTab = useCallback(async (browserId: string) => {
    await closeHeadlessTab(browserHostRequest, browserId);
    const remaining = browserSessions.filter((entry) => entry.browserId !== browserId);
    setBrowserSessions(remaining);
    setSelectedBrowserId(remaining[0]?.browserId ?? null);
  }, [browserHostRequest, browserSessions]);
  // A host that publishes browser sessions for this worktree makes the browser view reachable.
  // Read through a ref: picking a browser must not refetch the list.
  const fetchBrowserSessionsRef = useRef(fetchBrowserSessions);
  fetchBrowserSessionsRef.current = fetchBrowserSessions;
  const browserContextWorkspace = model.context.workspaceId;
  const browserContextWorktree = model.context.worktreeSlug;
  useEffect(() => {
    if (!token || !browserContextWorkspace) return;
    void fetchBrowserSessionsRef.current();
  }, [token, browserContextWorkspace, browserContextWorktree, transportBaseUrl]);

  useEffect(() => {
    const selectionAbort = new AbortController();
    selectionAbortRef.current = selectionAbort;
    return () => {
      workspaceRefreshVersionRef.current += 1;
      pendingSelectionRef.current = null;
      selectionAbort.abort();
      if (confirmationTimeoutRef.current !== null) clearTimeout(confirmationTimeoutRef.current);
    };
  }, []);

  // This computer refused the device for good: what was written for its supervisor goes with the access.
  const revokeHostDrafts = useCallback(() => {
    revokeDrafts(window.localStorage, remoteHostStore.getState().hosts[hostId]?.machineId ?? hostId);
  }, [hostId]);

  /** The listed session that replaced `heldSid`, on either kind of connection. */
  const findHeldReplacement = useCallback(async (
    heldSid: string | null,
    inventory: RemoteSessionInventory | null,
    readDetail: (path: string) => Promise<Response>,
  ) => {
    if (!heldSid || !inventory) return undefined;
    const named = findReplacementRow(inventory.entries, heldSid);
    if (named || inventory.entries.some((entry) => entry.sessionId === heldSid)) return named;
    /* A row names only the id it last replaced. After several restores while this phone was
       away, the host's answer for the held id is what still leads to the current one. */
    const detail = await readDetail(`/api/v1/sessions/${encodeURIComponent(heldSid)}`);
    if (detail.status !== 404) return undefined;
    const body = (await detail.json()) as { error?: { details?: { replacementSessionId?: unknown } } } | null;
    const replacedBy = body?.error?.details?.replacementSessionId;
    return typeof replacedBy === "string"
      ? inventory.entries.find((entry) => entry.sessionId === replacedBy)
      : undefined;
  }, []);
  const terminalLineDrafts = useMemo(() => new TerminalLineDrafts(hostId), [hostId]);
  /** Moves that wait for the computer to say which host id its chat storage is kept under. */
  const pendingPaneMovesRef = useRef<{ from: string; to: string; epoch: string }[]>([]);
  /** Replaced session id to its successor, for what settles after the pane's storage has moved. */
  const movedPanesRef = useRef(new Map<string, string>());
  const paneHome = useCallback((target: ReferenceTargetRef): ReferenceTargetRef => {
    let backendSessionId = target.target.backendSessionId;
    for (let next = movedPanesRef.current.get(backendSessionId); next !== undefined;
      next = movedPanesRef.current.get(backendSessionId)) backendSessionId = next;
    return backendSessionId === target.target.backendSessionId
      ? target
      : { ...target, target: { ...target.target, backendSessionId } };
  }, []);
  /** Moves the pane's draft and held rows, once the computer's identity is known. */
  const moveChatRows = useCallback(() => {
    const gateway = chatGatewayRef.current;
    const ownerId = gateway?.referenceOwnerId;
    if (!gateway || !ownerId) return;
    for (const { from, to, epoch } of pendingPaneMovesRef.current.splice(0)) {
      const paneOf = (backendSessionId: string) => ({
        target: {
          hostId: gateway.referenceHostId ?? REFERENCE_CHAT_DEFAULT_HOST_ID,
          ownerId,
          epoch: gateway.daemonEpoch || epoch,
          backendSessionId,
        },
      });
      referenceDrafts.move(paneOf(from), paneOf(to));
      referenceQueues.move(paneOf(from), paneOf(to));
      movedPanesRef.current.set(from, to);
      const shown = chatTargetRef.current?.target.backendSessionId;
      if (shown === from || shown === to) {
        setChatDraftText(referenceDrafts.read(paneOf(to)).text);
        setChatHeld([...referenceQueues.read(paneOf(to))]);
      }
    }
  }, []);
  /** Moves what this phone holds for a pane to the session that replaced it. */
  const moveToReplacement = useCallback((heldSid: string, replacement: RemoteSessionInventory["entries"][number]) => {
    terminalLineDrafts.move(heldSid, replacement.sessionId);
    pendingPaneMovesRef.current.push(
      { from: heldSid, to: replacement.sessionId, epoch: replacement.daemonEpoch ?? "" });
    moveChatRows();
    setOptimisticSessionId((optimistic) => (optimistic === heldSid ? replacement.sessionId : optimistic));
    setHeldPick((pick) => (pick?.sessionId === heldSid ? { ...pick, sessionId: replacement.sessionId } : pick));
    // A refused Retry stays with its pane under the new id.
    setPaneRetry((retry) => (retry?.sessionId === heldSid ? { ...retry, sessionId: replacement.sessionId } : retry));
    if (paneRetryInFlightRef.current === heldSid) paneRetryInFlightRef.current = replacement.sessionId;
  }, [moveChatRows, terminalLineDrafts]);
  // Declared before the chat lane's own effect, so a lane opening now reads the moved rows.
  useEffect(() => moveChatRows(), [chatGateway, moveChatRows]);

  directConnectionRef.current = activeTunnelConnection ? null : `${transportBaseUrl}\n${token}`;
  // Learned after the first load; becoming true loads again, with the session rows.
  const directRestoresPanes = !activeTunnelConnection &&
    chatGateway?.capabilities.includes(PANE_CONTINUITY_CAPABILITY) === true;

  /** Reads a direct connection's session rows; a failed read keeps the ones already held. */
  const followDirectSessions = useCallback(async (headers: { Authorization: string }) => {
    const connection = directConnectionRef.current;
    if (connection === null) return;
    const read = ++directReadRef.current;
    // Taken before the state read applies a new selection. It stays until a listing answers, so
    // a failed read does not forget which pane's draft still has to move.
    if (directHeldRef.current?.connection !== connection) {
      // The pane this phone shows: its own held pick comes before the desktop's.
      const sid = heldPickRef.current?.sessionId ?? localSessionRef.current?.terminal.sessionId ??
        modelRef.current.context.activeTerminal?.sessionId ?? null;
      directHeldRef.current = sid ? { connection, sid } : null;
    }
    const held = directHeldRef.current;
    // Older than what is shown, or asked over a connection that is gone.
    const stale = () => directConnectionRef.current !== connection || read < directAppliedRef.current;
    try {
      const listing = await remoteFetch(transportBaseUrl, "/api/v1/sessions", { headers });
      /* Only a machine grant is served session rows with continuity; a mirror grant gets the
         plain legacy list, which the parser refuses, and keeps following the desktop. */
      if (!listing.ok || stale()) return;
      const listed = (await listing.json()) as { sessions?: { target?: { machineId?: string } }[] } | null;
      const parsed = parseSessionsPayload(listed?.sessions?.[0]?.target?.machineId ?? DIRECT_SIDEBAR_MACHINE, listed);
      if (!parsed.ok || stale()) return;
      directAppliedRef.current = read;
      const previous = directHostRowsRef.current;
      const inventory = mergeSessionInventory(
        previous?.connection === connection ? previous.inventory : null, parsed.inventory);
      directHostRowsRef.current = { connection, inventory };
      setDirectHostRows(directHostRowsRef.current);
      if (!held) return;
      const replacement = await findHeldReplacement(held.sid, inventory,
        (path) => remoteFetch(transportBaseUrl, path, { headers }));
      if (stale()) return;
      if (directHeldRef.current === held) directHeldRef.current = null;
      if (!replacement) return;
      moveToReplacement(held.sid, replacement);
      const local = localSessionRef.current;
      if (local?.terminal.sessionId === held.sid) {
        localSessionRef.current = { ...local, terminal: { ...local.terminal, sessionId: replacement.sessionId } };
        scheduleInventoryRefreshRef.current();
      }
    } catch (error) {
      console.warn("The session list of this computer could not be read:", error);
    }
  }, [findHeldReplacement, moveToReplacement, transportBaseUrl]);

  const loadWorkspace = useCallback(async (): Promise<RemoteWorkspaceModel | null> => {
    if (!token) return null;
    try {
      if (activeTunnelConnection) {
        // In machine account mode, load state strictly from machine projects, worktrees and sessions.
        // Never query or overwrite with legacy desktop mirror /api/v1/workspace/state.
        const authHeaders = { Authorization: `Bearer ${token}` };
        const triedAutoScope = !isAutoScopeUnsupported(activeTunnelConnection.transport);
        const projectsPath = triedAutoScope
          ? "/api/v1/workspace/projects?scope=auto"
          : "/api/v1/workspace/projects";
        let [projRes, sessRes] = await Promise.all([
          activeTunnelConnection.transport.fetchLike(projectsPath, {
            headers: authHeaders,
          }),
          activeTunnelConnection.transport.fetchLike("/api/v1/sessions", {
            headers: authHeaders,
          }),
        ]);
        let autoScoped = triedAutoScope && projRes.status >= 200 && projRes.status < 300;
        if (triedAutoScope && (projRes.status === 400 || projRes.status === 404)) {
          markAutoScopeUnsupported(activeTunnelConnection.transport);
          projRes = await activeTunnelConnection.transport.fetchLike("/api/v1/workspace/projects", {
            headers: authHeaders,
          });
          autoScoped = false;
        }

        if (projRes.status < 200 || projRes.status >= 300 || sessRes.status < 200 || sessRes.status >= 300) {
          return null;
        }

        let projsData = JSON.parse(new TextDecoder().decode(projRes.body));
        if (!autoScoped && projsData?.desktopLocalSnapshotExists === true) {
          const scoped = await activeTunnelConnection.transport.fetchLike("/api/v1/workspace/projects?scope=desktopLocal", {
            headers: authHeaders,
          });
          if (scoped.status < 200 || scoped.status >= 300) return null;
          projsData = JSON.parse(new TextDecoder().decode(scoped.body));
        }
        const sessData = sessRes.status >= 200 && sessRes.status < 300
          ? JSON.parse(new TextDecoder().decode(sessRes.body))
          : null;

        if (!Array.isArray(sessData) && !Array.isArray(sessData?.sessions)) {
          return null;
        }

        const projectsList = Array.isArray(projsData?.projects) ? projsData.projects : [];
        const sessionRows: MinimalMachineSession[] = Array.isArray(sessData)
          ? sessData
          : sessData.sessions;

        const newEpochs: Record<string, string> = {};
        for (const s of sessionRows) {
          const sid = s.sessionId ?? s.target?.sessionId;
          const epoch = s.daemonEpoch ?? s.target?.daemonEpoch;
          if (sid && epoch !== undefined && epoch !== null) {
            sessionEpochsRef.current.set(sid, String(epoch));
            newEpochs[sid] = String(epoch);
          }
        }
        if (Object.keys(newEpochs).length > 0) {
          setSessionEpochs((prev) => ({ ...prev, ...newEpochs }));
        }

        const machineId = activeTunnelConnection.machine.machineId;
        if (modelMachineIdRef.current !== machineId) {
          modelMachineIdRef.current = machineId;
          // The chosen context may have rendered before its computer was known, and a ref does not
          // re-render: the desktop follow that skipped it then runs now.
          setDesktopSyncTick((tick) => tick + 1);
        }
        noteSessionsPayload(machineId, sessData);
        const parsedInventory = parseSessionsPayload(machineId, sessData);
        const previousInventory = accountDiscoveryRef.current.sessionInventories[machineId] ?? null;
        /* Selection and tabs come from the merged inventory, never from this one partial
           answer: otherwise a response that omits the selected session would move the
           user to a different terminal. */
        const inventory = parsedInventory.ok
          ? mergeSessionInventory(previousInventory, parsedInventory.inventory)
          : previousInventory;

        // If an initial account target or selected model exists, retain or focus that machine context
        const currentTarget = initialAccountTargetRef.current;
        const currentModel = modelRef.current;
        const requestedWs = currentTarget?.workspaceId ?? currentModel.context.workspaceId;
        // A refresh never moves an existing selection to another project: the user's
        // terminal and input stay on the workspace they chose even when it is offline.
        // Only the very first pick falls back to a ready desktop member.
        const currentWs = requestedWs ?? (projsData?.desktopLocalSnapshotExists === true
          ? projectsList.find((project: { availability: string }) => project.availability === "ready")?.workspaceId ?? null
          : projectsList[0]?.workspaceId ?? null);
        const retainedWorkspace = currentWs === requestedWs;
        const currentSlug = retainedWorkspace ? currentTarget?.worktreeSlug ?? currentModel.context.worktreeSlug ?? null : null;
        const currentWorktreePath = retainedWorkspace && currentSlug === null
          ? currentTarget?.worktreePath ?? currentModel.context.worktreePath ?? null
          : null;
        const currentRepoRoot = currentWs
          ? projectsList.find((p: { workspaceId?: string; repoRoot?: string }) => p.workspaceId === currentWs)?.repoRoot
            ?? accountDiscoveryRef.current.machineStatuses[machineId]?.projectRepoRoots?.[currentWs]
            ?? null
          : null;
        const currentScope = currentWorktreePath
          ? { worktreePath: currentWorktreePath, repoRoot: currentRepoRoot }
          : currentRepoRoot
            ? { repoRoot: currentRepoRoot }
            : undefined;
        const currentLabel = retainedWorkspace ? currentTarget?.worktreeLabel ?? currentModel.context.worktreeLabel ?? currentSlug ?? "main" : "main";
        const requestedSessionId = retainedWorkspace ? currentModel.context.activeTerminal?.sessionId ?? null : null;

        // The pending target's exact session outranks any remembered preference: a
        // background refresh must never resolve a chosen session to the worktree's first
        // one while the selection is still being issued.
        const preferredSid = currentWs && !currentWorktreePath
          ? getAccountPreferredSessionId(relayUrl, machineId, currentWs, currentSlug)
          : null;
        const pendingSid = retainedWorkspace ? currentTarget?.sessionId ?? null : null;
        const heldSid = pendingSid ?? preferredSid ?? requestedSessionId;
        /* A host that restored this pane lists it under a new id: the selection, the message box
           draft and the remembered pick move there, and nothing is started. */
        /* A lookup that fails says nothing about the held pane: it is neither replaced nor cleared. */
        let heldUnknown = false;
        const replacement = await findHeldReplacement(heldSid, inventory, async (path) => {
          const detail = await activeTunnelConnection.transport.fetchLike(path, { headers: authHeaders });
          return tunnelRawToResponse(detail);
        }).catch((error: unknown) => {
          console.warn("The computer did not say what replaced the held terminal:", error);
          heldUnknown = true;
          return undefined;
        });
        const candidateSid = replacement?.sessionId ?? heldSid;
        const candidateEpoch = replacement
          ? replacement.daemonEpoch
          : pendingSid
            ? currentTarget?.daemonEpoch ?? sessionEpochsRef.current.get(pendingSid) ?? null
            : sessionEpochsRef.current.get(candidateSid ?? "") ?? null;
        if (replacement && heldSid) {
          moveToReplacement(heldSid, replacement);
          if (preferredSid === heldSid && currentWs) {
            setAccountPreferredSessionId(relayUrl, machineId, currentWs, currentSlug, replacement.sessionId);
          }
          if (pendingSid === heldSid) {
            setInitialAccountTarget((target) => target && target.sessionId === heldSid
              ? { ...target, sessionId: replacement.sessionId, daemonEpoch: replacement.daemonEpoch }
              : target);
          }
        }

        const chosen = candidateSid && inventory
          ? selectInventorySession(inventory, {
              workspaceId: currentWs ?? "",
              worktreeSlug: currentSlug,
              ...(currentWorktreePath ? { worktreePath: currentWorktreePath } : {}),
              sessionId: candidateSid,
              daemonEpoch: candidateEpoch,
              requireRunning: false,
            })
          : null;

        let sid: string | null = null;
        let activeTitle: string | null = null;
        let isRunning = false;
        if (candidateSid && chosen) {
          sid = chosen.entry.sessionId;
          activeTitle = chosen.entry.title;
          isRunning = chosen.entry.running;
        } else if (pendingSid) {
          /* The pending selection is not confirmed for this epoch. Stay gated: never
             synthesize an active terminal that the same-id confirmation could accept, and
             never fall through to a sibling session. A previously confirmed terminal for a
             different session stays only if it is the one already shown. */
          const previous = currentModel.context.activeTerminal;
          const samePrevious = previous && previous.sessionId === pendingSid ? previous : null;
          sid = samePrevious?.sessionId ?? null;
          activeTitle = samePrevious?.title ?? null;
          isRunning = samePrevious ? samePrevious.running !== false : false;
        } else if (candidateSid && (heldUnknown || inventory?.completeness !== "complete")) {
          /* Absence in a partial or unknown answer is not evidence the terminal is gone,
             so the session the UI already shows stays selected. */
          sid = requestedSessionId;
          activeTitle = currentModel.context.activeTerminal?.title ?? null;
          isRunning = currentModel.context.activeTerminal?.running !== false;
        } else if (!candidateSid && currentWs) {
          const deterministic = inventory
            ? preferredSessionForWorktree(inventory, currentWs, currentSlug, [preferredSid, requestedSessionId], currentScope)
            : null;
          if (deterministic) {
            sid = deterministic.sessionId;
            activeTitle = deterministic.title;
            isRunning = deterministic.running;
          }
        }

        return {
          context: {
            workspaceId: currentWs,
            worktreeSlug: currentSlug,
            worktreeLabel: currentLabel,
            ...(currentWorktreePath ? { worktreePath: currentWorktreePath } : {}),
            activeTerminal: sid
              ? {
                  sessionId: sid,
                  running: isRunning,
                  title: activeTitle ?? "Terminal",
                  workspaceId: currentWs,
                  worktreeLabel: currentLabel,
                }
              : null,
            activeTabId: sid ?? null,
            terminalTabs: machineTabsFromInventory(inventory?.entries ?? [], currentWs, currentSlug, currentLabel, currentScope),
          },
          options: accountDiscoveryRef.current.accountOptions,
        };
      }
      const headers = { Authorization: `Bearer ${token}` };
      // Started beside the state read and never awaited: the desktop is followed with or without it.
      if (directRestoresPanes) void followDirectSessions(headers);
      const response = await remoteFetch(transportBaseUrl, "/api/v1/workspace/state", { headers });
      if (!response.ok) {
        if (response.status === 401 || response.status === 403) {
          setSignedOutNotice("This phone was signed out of your computer. Sign in to continue.");
          revokeHostDrafts();
          disconnect();
        }
        return null;
      }
      return normalizeRemoteWorkspaceState(await response.json());
    } catch {
      return null;
    }
  }, [activeTunnelConnection, directRestoresPanes, disconnect, findHeldReplacement, followDirectSessions, moveToReplacement, relayUrl, revokeHostDrafts, token, transportBaseUrl]);

  const refreshWorkspace = useCallback(async (): Promise<RemoteWorkspaceModel | null> => {
    const refreshVersion = workspaceRefreshVersionRef.current;
    const next = await loadWorkspace();
    if (!next || workspaceRefreshVersionRef.current !== refreshVersion) return null;
    // A session opened on this phone stays on screen while it is listed:
    // a desktop refresh updates the mirror around it, never takes it back.
    const DIRECT_LAUNCH_ADOPTION_GRACE_MS = 15_000;
    const local = localSessionRef.current;
    const pendingLaunch = pendingDirectLaunchRef.current;
    const localTab = local && next.context.workspaceId === local.workspaceId
      ? next.context.terminalTabs?.find(
          (tab) =>
            (tab.id === local.tabId && tab.sessionId === local.terminal.sessionId) ||
            tab.sessionId === local.terminal.sessionId,
        )
      : undefined;
    if (localTab && pendingLaunch && localTab.sessionId === pendingLaunch.terminal.sessionId) {
      pendingDirectLaunchRef.current = null;
    }
    const preservePendingLaunch = Boolean(
      local &&
      !localTab &&
      pendingLaunch &&
      pendingLaunch.terminal.sessionId === local.terminal.sessionId &&
      next.context.workspaceId === pendingLaunch.workspaceId &&
      Date.now() - pendingLaunch.startedAt < DIRECT_LAUNCH_ADOPTION_GRACE_MS,
    );
    if (local && !localTab && !preservePendingLaunch) {
      localSessionRef.current = null;
      if (pendingLaunch && pendingLaunch.terminal.sessionId === local.terminal.sessionId) {
        pendingDirectLaunchRef.current = null;
      }
    }
    const shown = localTab && local
      ? {
          ...next,
          context: {
            ...next.context,
            activeTabId: localTab.id,
            activeTerminal: {
              ...local.terminal,
              ...(localTab.label ? { title: localTab.label } : {}),
            },
          },
        }
      : preservePendingLaunch && pendingLaunch
        ? {
            ...next,
            context: {
              ...next.context,
              activeTabId: pendingLaunch.tab.id,
              activeTerminal: pendingLaunch.terminal,
              terminalTabs: [
                ...(next.context.terminalTabs ?? []).filter((tab) => tab.id !== pendingLaunch.tab.id),
                pendingLaunch.tab,
              ],
            },
          }
        : next;
    setModel(shown);
    return shown;
  }, [loadWorkspace]);

  /* An inventory boundary can arrive in bursts (a busy watched tree republishes several
     times a second). Every tunnel request shares one serial queue, so a read per boundary
     would starve a selection's own requests past its confirmation deadline. At most one
     refresh cycle (workspace read, then the desktop-context sync it re-arms) is in flight;
     boundaries landing meanwhile collapse into a single trailing cycle. */
  const refreshWorkspaceRef = useRef(refreshWorkspace);
  refreshWorkspaceRef.current = refreshWorkspace;
  const [inventoryRefresher] = useState(() =>
    createCoalescedRunner(
      () => refreshWorkspaceRef.current(),
      150,
      () => setDesktopSyncTick((tick) => tick + 1),
    ),
  );
  useEffect(() => () => inventoryRefresher.cancel(), [inventoryRefresher]);
  scheduleInventoryRefreshRef.current = inventoryRefresher.trigger;

  useEffect(() => {
    if (token) void refreshWorkspace();
  }, [refreshWorkspace, token]);

  /* The authenticated direct route race (native mobile shell only). A route counts only once its
     Noise IK handshake proves the attach key pinned at pairing; a plain reachability answer never
     moves this phone off the relay. */
  const raceMachineId = activeHost?.machineId ?? null;
  const raceEnrollmentEpoch = activeHost?.enrollmentEpoch ?? null;
  const raceAttachKey = activeHost?.attachPublicKey ?? null;
  const raceCandidates = activeHost?.directHints ?? directHints;
  const raceRelayPaired = Boolean(activeHost?.relayOrigin);
  useEffect(() => {
    if (!token || directRuntime !== "native-mobile" || transportPreference === "relay") return;
    if (!raceMachineId || !raceEnrollmentEpoch || !raceAttachKey) return;
    let disposed = false;
    const startedAt = Date.now();
    recordDeviceDiagnostic("route_race_start", { attempt: routeRaceAttempt });
    void raceNativeDirectRoute({
      candidates: raceCandidates,
      machineId: raceMachineId,
      enrollmentEpoch: raceEnrollmentEpoch,
      machineAttachPublicKey: raceAttachKey,
      transportPreference,
      runtime: directRuntime,
    }).then((decision) => {
      if (disposed) return;
      const durationMs = Date.now() - startedAt;
      switch (decision.transport) {
        case "direct":
          if (!directCandidateKeepsTrafficPrivate(raceRelayPaired, decision.candidate)) {
            // The route proved the machine key natively, but this WebView would send its own
            // requests there outside the Noise channel: stay on the encrypted relay path.
            recordDeviceDiagnostic("route_race_fail", { route: "relay", code: "CLEARTEXT_ROUTE_REFUSED", durationMs });
            setDirectRouteFailure(transportPreference === "direct" ? DIRECT_ROUTE_FAILURE : null);
            return;
          }
          recordDeviceDiagnostic("route_race_winner", { route: decision.candidate.type, durationMs });
          setCachedDirectRoute(hostId, decision.route);
          setDirectRouteFailure(null);
          setTransport(decision.candidate);
          return;
        case "relay":
          recordDeviceDiagnostic("route_race_fail", { route: "relay", code: decision.reason, durationMs });
          setDirectRouteFailure(null);
          return;
        case "none":
          recordDeviceDiagnostic("route_race_fail", { route: "none", code: decision.code, durationMs });
          setDirectRouteFailure(decision.machineKeyChanged ? MACHINE_KEY_CHANGED_FAILURE : DIRECT_ROUTE_FAILURE);
          return;
        default: {
          const unreachable: never = decision;
          return unreachable;
        }
      }
    }, (error: unknown) => {
      if (disposed) return;
      console.warn("Direct route race failed", error);
      recordDeviceDiagnostic("route_race_fail", { code: "RACE_FAILED", durationMs: Date.now() - startedAt });
      if (transportPreference === "direct") setDirectRouteFailure(DIRECT_ROUTE_FAILURE);
    });
    return () => {
      disposed = true;
    };
  }, [
    directRuntime,
    hostId,
    raceAttachKey,
    raceCandidates,
    raceEnrollmentEpoch,
    raceMachineId,
    raceRelayPaired,
    routeRaceAttempt,
    token,
    transportPreference,
  ]);

  /* Every 5 minutes while connected and visible, the host's published routes are re-read from its
     authenticated capabilities, so a changed LAN address heals without re-pairing. */
  const eventsUpRef = useRef(eventsDownSince === null);
  eventsUpRef.current = eventsDownSince === null;
  const endpointRefreshRef = useRef<EndpointRefreshController | null>(null);
  useEffect(() => {
    if (!token || directRuntime !== "native-mobile" || !raceMachineId) return;
    const base = transportBaseUrl;
    const bearer = token;
    const controller = createEndpointRefreshController({
      fetchPublishedOrigins: (signal) => fetchCapabilitiesPublishedOrigins(async (path, init) => {
        const response = await remoteFetch(base, path, { headers: { Authorization: `Bearer ${bearer}` }, signal: init.signal });
        return { status: response.status, body: await response.text() };
      }, signal),
      replaceHints: (origins) => {
        replaceHostPublishedOrigins(remoteHostStore, hostId, origins);
      },
      onError: (error) => console.warn("Endpoint refresh failed", error),
    });
    endpointRefreshRef.current = controller;
    controller.setConnected(eventsUpRef.current);
    return () => {
      endpointRefreshRef.current = null;
      controller.dispose();
    };
  }, [directRuntime, hostId, raceMachineId, token, transportBaseUrl]);
  useEffect(() => {
    endpointRefreshRef.current?.setConnected(eventsDownSince === null);
  }, [eventsDownSince]);

  /* Redacted connection diagnostics go to the host only inside the paired end-to-end channel, on
     an authenticated reconnect and at most once every 30 seconds. */
  const diagnosticsTargetRef = useRef<{ baseUrl: string; token: string } | null>(null);
  const [diagnosticsUploader] = useState(() => createDiagnosticsUploader({
    ring: deviceDiagnosticsRing(),
    send: (body) => {
      const target = diagnosticsTargetRef.current;
      if (!target) {
        return Promise.reject(
          new RelayE2EError(E2E_CHANNEL_REQUIRED, "Diagnostics are only sent over an end-to-end encrypted channel."),
        );
      }
      return remoteFetchE2E(target.baseUrl, DEVICE_LOGS_PATH, {
        method: "POST",
        headers: { Authorization: `Bearer ${target.token}`, "Content-Type": "application/json" },
        body,
      });
    },
  }));
  const e2eChannelUp = Boolean(token) && relayE2EBase !== null && relayE2EBase === transportBaseUrl;
  useEffect(() => {
    if (!token || !e2eChannelUp || eventsDownSince !== null) {
      diagnosticsTargetRef.current = null;
      return;
    }
    diagnosticsTargetRef.current = { baseUrl: transportBaseUrl, token };
    void diagnosticsUploader.flush();
  }, [diagnosticsUploader, e2eChannelUp, eventsDownSince, token, transportBaseUrl]);

  useEffect(() => {
    if (!token) {
      document.title = "Ferryx";
      return;
    }
    document.title = getRemoteDocumentTitle(model);
    return () => {
      document.title = "Ferryx";
    };
  }, [model, token]);

  const clearPendingSelection = useCallback((retryFailedSocket = false) => {
    if (confirmationTimeoutRef.current !== null) {
      clearTimeout(confirmationTimeoutRef.current);
      confirmationTimeoutRef.current = null;
    }
    creationSessionsRef.current = null;
    pendingSelectionRef.current = null;
    lateSelectionRef.current = null;
    selectionRequestAcceptedRef.current = false;
    selectionEventReceivedRef.current = false;
    confirmationInFlightRef.current = false;
    setPending(null);
    setOptimisticSessionId(null);
    if (retryFailedSocket && optimisticSocketClosedRef.current) {
      setTerminalRetry((current) => ({ ...current, generation: current.generation + 1, takeoverSessionId: null }));
    }
    if (!retryFailedSocket) optimisticSocketSessionIdRef.current = null;
    optimisticSocketClosedRef.current = false;
  }, []);

  // A limited or suspended account must not keep retrying: drop the account connection (and
  // with it the tunnelled terminal socket), stop the workspace refresh, and let the discovery
  // hook (disabled by planLimitNotice) close every retained tunnel. Recovery is the notice's
  // explicit retry.
  useEffect(() => {
    if (!planLimitNotice) return;
    clearPendingSelection();
    setInitialAccountTarget(null);
    if (activeTunnelConnection) {
      activeTunnelConnection.close();
      setActiveTunnelConnection(null);
    }
    setToken(null);
    workspaceRefreshVersionRef.current += 1;
  }, [activeTunnelConnection, clearPendingSelection, planLimitNotice]);

  // Switching the active host is a connection change: any pending selection or optimistic
  // terminal socket belonged to the previous connection and must be dropped before the
  // workspace state for the newly active host is loaded. The initial mount is skipped since
  // the token-load effect above already fetches the first workspace snapshot.
  const previousHostIdRef = useRef(remoteHostState.activeHostId);
  useEffect(() => {
    if (previousHostIdRef.current === remoteHostState.activeHostId) return;
    previousHostIdRef.current = remoteHostState.activeHostId;
    if (!token) return;
    clearPendingSelection();
    setModel(EMPTY_MODEL);
    workspaceRefreshVersionRef.current += 1;
    void refreshWorkspace();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [remoteHostState.activeHostId]);

  const handleTerminalSocketLifecycle = useCallback((sessionId: string, state: "open" | "closed") => {

    if (optimisticSocketSessionIdRef.current !== sessionId) return;
    if (state === "open") {
      optimisticSocketClosedRef.current = false;
      return;
    }
    if (pendingSelectionRef.current) {
      optimisticSocketClosedRef.current = true;
    } else {
      optimisticSocketSessionIdRef.current = null;
    }
  }, []);

  const confirmSelection = useCallback(async (option: RemoteContextOption) => {
    // A selection event can land while a confirmation read is in flight; it invalidates that
    // read (refresh version bump), so it must re-run the read instead of being dropped.
    if (confirmationInFlightRef.current) {
      confirmationRequeuedRef.current = true;
      return;
    }
    confirmationInFlightRef.current = true;
    let confirmed: RemoteWorkspaceModel | null;
    do {
      confirmationRequeuedRef.current = false;
      confirmed = await refreshWorkspace();
    } while (confirmationRequeuedRef.current && pendingSelectionRef.current === option);
    confirmationInFlightRef.current = false;
    if (pendingSelectionRef.current !== option) return;
    const creating = creationSessionsRef.current;
    const newSession = confirmed?.context.activeTerminal?.sessionId;
    if (confirmed && modelConfirmsSelection(option, confirmed)
      && (!creating || (newSession && !creating.has(newSession)))) {
      const tgt = initialAccountTargetRef.current;
      if (tgt) {
        const confirmedSlug = confirmed.context.worktreeSlug ?? null;
        const requestedSlug = tgt.worktreeSlug ?? null;
        if (
          confirmed.context.workspaceId === tgt.workspaceId &&
          confirmedSlug === requestedSlug
        ) {
          // A restored target that names an exact session is a manual choice: keep it
          // independent across the target-clear so sync cannot take the session over.
          independentSessionRef.current = Boolean(tgt.sessionId);
          setInitialAccountTarget(null);
        }
      }
      // The new terminal takes over from the pane held here while it was awaited.
      if (creating) setHeldPick(null);
      clearPendingSelection(true);
    }
  }, [clearPendingSelection, refreshWorkspace]);

  useEffect(() => {
    if (!token) return;
    if (planLimitNotice) return;
    if (schemaBlocked) return;
    if (!activeTunnelConnection && typeof WebSocket === "undefined") return;
    let socket: WebSocket | TunnelWebSocket | null = null;
    let retry: ReturnType<typeof setTimeout> | null = null;
    let attempt = 0;
    let disposed = false;
    let permanentStop = false;
    let connecting = false;
    let eventsOpened = false;
    const NON_RETRYABLE_EVENTS_CODES = new Set([
      "UNAUTHORIZED",
      "FORBIDDEN",
      "MACHINE_KEY_CHANGED",
      "REPAIR_REQUIRED",
      "DEVICE_REVOKED",
      "E2E_REQUIRED",
      "E2E_UNSUPPORTED",
      "DAEMON_UPDATE_REQUIRED",
      "DAEMON_UPGRADE_REQUIRED",
      "UPDATE_REQUIRED",
      "UNSUPPORTED",
      "HOST_UNKNOWN",
      "MISSING_MACHINE",
      "PLAN_LIMIT",
    ]);
    const abort = new AbortController();
    const onMessage = (raw: any) => {
      const text = typeof raw === "string"
        ? raw
        : raw instanceof Uint8Array
        ? new TextDecoder().decode(raw)
        : String(raw ?? "");

      const promptChange = parseAgentPromptChange(text);
      if (promptChange) {
        chatPromptPushRef.current?.(promptChange);
        if (activeTunnelConnection) supervisorBus.emit(activeTunnelConnection.machine.machineId, text);
        else supervisorBus.emit(DIRECT_SIDEBAR_MACHINE, text);
        return;
      }

      if (text.includes('"referenceHistoryChanged"')) {
        chatHistoryPushRef.current?.(text);
        if (activeTunnelConnection) supervisorBus.emit(activeTunnelConnection.machine.machineId, text);
        else supervisorBus.emit(DIRECT_SIDEBAR_MACHINE, text);
        return;
      }

      const agentStateFrame = parseDirectAgentStateEvent(text);
      if (agentStateFrame) {
        if (activeTunnelConnection) {
          supervisorBus.emit(activeTunnelConnection.machine.machineId, text);
          handleMachineAgentStateFrameRef.current(text);
        } else {
          supervisorBus.emit(DIRECT_SIDEBAR_MACHINE, text);
          const updateTab = (tab: RemoteTerminalTabInfo): RemoteTerminalTabInfo => {
            if (tab.sessionId !== agentStateFrame.sessionId) return tab;
            const paneEpoch =
              tab.daemonEpoch === null || tab.daemonEpoch === undefined ? null : String(tab.daemonEpoch);
            if (agentStateFrame.daemonEpoch && paneEpoch && agentStateFrame.daemonEpoch !== paneEpoch) {
              return tab;
            }
            const { activityState: _prevActivity, explicitIdle: _prevExplicitIdle, ...restTab } = tab;
            const nextAgent = agentStateFrame.agent ?? tab.agentType;
            const nextEpoch = agentStateFrame.daemonEpoch ?? tab.daemonEpoch;
            if (agentStateFrame.state === "idle") {
              return {
                ...restTab,
                ...(agentStateFrame.explicitIdle ? { explicitIdle: true } : {}),
                ...(nextAgent ? { agentType: nextAgent } : {}),
                ...(nextEpoch !== undefined && nextEpoch !== null ? { daemonEpoch: nextEpoch } : {}),
              };
            }
            return {
              ...restTab,
              activityState: agentStateFrame.state,
              ...(nextAgent ? { agentType: nextAgent } : {}),
              ...(nextEpoch !== undefined && nextEpoch !== null ? { daemonEpoch: nextEpoch } : {}),
            };
          };
          if (pendingDirectLaunchRef.current?.tab.sessionId === agentStateFrame.sessionId) {
            pendingDirectLaunchRef.current = {
              ...pendingDirectLaunchRef.current,
              tab: updateTab(pendingDirectLaunchRef.current.tab),
            };
          }
          setModel((prev) => {
            const tabs = prev.context.terminalTabs;
            if (!tabs || !tabs.some((tab) => tab.sessionId === agentStateFrame.sessionId)) return prev;
            return {
              ...prev,
              context: {
                ...prev.context,
                terminalTabs: tabs.map(updateTab),
              },
            };
          });
        }
        return;
      }

      if (activeTunnelConnection) {
        supervisorBus.emit(activeTunnelConnection.machine.machineId, text);
        const inventoryEvent = parseInventoryEvent(activeTunnelConnection.machine.machineId, text);
        if (inventoryEvent.kind === "inventory") {
          applyParsedInventoryEvent(activeTunnelConnection.machine.machineId, inventoryEvent);
          scheduleInventoryRefreshRef.current();
        }
        if (inventoryEvent.kind === "ignored" && changesSessionList(inventoryEvent.type)) {
          scheduleInventoryRefreshRef.current();
          return;
        }
        if (inventoryEvent.kind === "ignored" && inventoryEvent.type === "desktopSelectionChanged") {
          if (restoredFocusBaseline.current === activeTunnelConnection) {
            // This event supersedes even an unread baseline. Re-read the actual target below.
            restoredFocusBaseline.current = null;
            lastFollowedRef.current = { connection: activeTunnelConnection, key: null };
          }
          setDesktopFollowTick((tick) => tick + 1);
          return;
        }
        if (inventoryEvent.kind !== "ignored") return;
      } else {
        supervisorBus.emit(DIRECT_SIDEBAR_MACHINE, text);
        const inventoryEvent = parseInventoryEvent(DIRECT_SIDEBAR_MACHINE, text);
        if (inventoryEvent.kind !== "ignored" || changesSessionList(inventoryEvent.type)) {
          scheduleInventoryRefreshRef.current();
          return;
        }
      }

      const change = parseActiveSelectionEvent(text);
      if (!change) return;

      // In machine account mode, ignore legacy desktop activeSelection focus events.
      // Machine context is owned by the mobile client's machine session.
      if (activeTunnelConnection) return;

      workspaceRefreshVersionRef.current += 1;
      const selection = change.selection;
      const pendingSelection = pendingSelectionRef.current;
      if (!pendingSelection) {
        void refreshWorkspace();
        return;
      }
      if (!selection || !selectionMatchesActiveContext(pendingSelection, selection)) {
        clearPendingSelection();
        void refreshWorkspace();
        return;
      }
      selectionEventReceivedRef.current = true;
      if (selectionRequestAcceptedRef.current) void confirmSelection(pendingSelection);
    };
    const connect = async () => {
      if (disposed || permanentStop || connecting) return;
      connecting = true;
      if (retry !== null) {
        clearTimeout(retry);
        retry = null;
      }
      let current: WebSocket | TunnelWebSocket;
      try {
        if (activeTunnelConnection) {
          current = await activeTunnelConnection.openWebSocket("/api/v1/events");
          if (disposed) { current.close(); return; }
        } else {
          const opened = await remoteSocketTarget(transportBaseUrl, "/api/v1/events", token, abort.signal);
          if (disposed) {
            if (typeof opened !== "string") opened.close();
            return;
          }
          // Dial a ticketed URL here so the handlers below attach in the same tick.
          current = typeof opened === "string" ? new WebSocket(opened) : opened;
        }
      } catch (error) {
        if (disposed) return;
        if (error instanceof RelayRepairRequiredError) {
          // The relay only carries encrypted traffic and this device cannot encrypt to the host:
          // retrying cannot succeed, so surface the re-pair prompt and stop.
          permanentStop = true;
          setRelayRepairErrorBase(transportBaseUrl);
          return;
        }
        if (isPermanentRelayE2EFailure(error)) {
          // A revoked device or a relay too old to carry ciphertext: retrying cannot succeed, so
          // stop and say why instead of re-dialing forever.
          permanentStop = true;
          console.warn("Event socket connection refused", error);
          if (error.code === "UNAUTHORIZED") revokeHostDrafts();
          setRelayE2EStop({ base: transportBaseUrl, code: error.code });
          return;
        }
        const limitState = planLimitStateFromError(error);
        if (limitState) {
          permanentStop = true;
          handlePlanLimit(limitState);
          return;
        }
        const errorCode = userFacingCode(error);
        if (errorCode && NON_RETRYABLE_EVENTS_CODES.has(errorCode)) {
          permanentStop = true;
          console.warn("Event socket stopped on non-retryable error", error);
          return;
        }
        if (!activeTunnelConnection && transport.url !== relayUrl) rollbackTransport();
        else {
          console.warn("Event socket connection failed", error);
          setEventsDownSince((since) => since ?? Date.now());
          retry = setTimeout(connect, Math.min(10000, 1000 * 2 ** attempt) * (1 - 0.5 * Math.random()));
          attempt = Math.min(attempt + 1, 4);
        }
        return;
      } finally {
        connecting = false;
      }
      current.onerror = () => {
        if (!disposed && socket === current && !activeTunnelConnection && transport.url !== relayUrl) rollbackTransport();
      };
      socket = current;
      current.onmessage = (event: any) => {
        if (!disposed && socket === current) onMessage(event.data);
      };
      current.onopen = () => {
        if (disposed || socket !== current) return;
        attempt = 0;
        recordDeviceDiagnostic("tunnel_open", { route: activeTunnelConnection ? "relay" : transport.type });
        setEventsDownSince(null);
        workspaceRefreshVersionRef.current += 1;
        if (eventsOpened) chatHistoryReconnectRef.current?.();
        eventsOpened = true;
        // On an account connection the pick's own request settles it, which may still have to open a
        // session there: a read that finds the worktree without one is no answer to it.
        const pendingSelection = activeTunnelConnection ? null : pendingSelectionRef.current;
        if (pendingSelection) void confirmSelection(pendingSelection);
        else void refreshWorkspace();
      };
      if (current.readyState === 1) {
        queueMicrotask(() => {
          if (!disposed && socket === current && current.readyState === 1) {
            const handler = current.onopen;
            if (handler) {
              (handler as (ev: Event) => void).call(current, new Event("open"));
            }
          }
        });
      }
      current.onclose = (event?: unknown) => {
        if (disposed || socket !== current) return;
        socket = null;
        recordDeviceDiagnostic("tunnel_close", { route: activeTunnelConnection ? "relay" : transport.type, attempt });
        setEventsDownSince((since) => since ?? Date.now());
        const limitState = planLimitStateFromCloseEvent(event);
        if (limitState) {
          permanentStop = true;
          handlePlanLimit(limitState);
          return;
        }
        if (!activeTunnelConnection && transport.url !== relayUrl) {
          rollbackTransport();
          return;
        }
        retry = setTimeout(connect, Math.min(10000, 1000 * 2 ** attempt) * (1 - 0.5 * Math.random()));
        attempt = Math.min(attempt + 1, 4);
      };
    };
    const recover = () => {
      if (disposed || permanentStop || document.visibilityState === "hidden") return;
      if (!socket) {
        if (retry !== null) {
          clearTimeout(retry);
          retry = null;
        }
        connect();
      } else {
        void refreshWorkspace();
      }
    };
    // A socket held through a sleep or a lost network can be dead without ever reporting a close,
    // and then no state change arrives again. Its replacement opens with the current state.
    const replace = () => {
      if (disposed || permanentStop) return;
      const held = socket;
      socket = null;
      held?.close();
      recover();
    };
    let hiddenAt: number | null = null;
    const onVisibility = () => {
      if (document.visibilityState === "hidden") {
        hiddenAt ??= Date.now();
        return;
      }
      const slept = hiddenAt !== null && Date.now() - hiddenAt >= MACHINE_EVENTS_HIDDEN_GRACE_MS;
      hiddenAt = null;
      if (slept) replace();
      else recover();
    };
    eventsReconnectRef.current = recover;
    connect();
    window.addEventListener("online", replace);
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      disposed = true;
      abort.abort();
      if (retry !== null) clearTimeout(retry);
      setEventsDownSince(null);
      eventsReconnectRef.current = null;
      socket?.close();
      window.removeEventListener("online", replace);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [activeTunnelConnection, clearPendingSelection, confirmSelection, refreshWorkspace, revokeHostDrafts, token, transport.url, transport.type, transportBaseUrl, relayUrl, rollbackTransport, handlePlanLimit, planLimitNotice, schemaBlocked]);

  clearPendingSelectionRef.current = clearPendingSelection;

  // A desktop that never republishes a matching selection (stale listener,
  // closed window) must not strand the picker: every chip is disabled while a
  // selection is pending, so without a terminal state the phone can only retry
  // by reloading the page.
  const armConfirmationTimeout = useCallback((option: RemoteContextOption) => {
    if (confirmationTimeoutRef.current !== null) clearTimeout(confirmationTimeoutRef.current);
    confirmationTimeoutRef.current = setTimeout(() => {
      confirmationTimeoutRef.current = null;
      if (pendingSelectionRef.current !== option) return;
      if (creationSessionsRef.current) {
        setCreationError("Your computer didn't confirm the new terminal. Check it before trying again.");
      } else if (initialAccountTargetRef.current && initialAccountTargetRef.current.continuitySource !== "restore") {
        // An automatic restore that the computer never confirms is not the person's failed pick.
        setCreationError("Your computer didn't confirm this worktree. It may be asleep. Try again or go back.");
      } else if (!accountSessionTokenRef.current && !modelRef.current.context.activeTabId) {
        setCreationError("No terminal is open there, and your computer has no window to start one.");
      }
      clearPendingSelection();
      // The picker is released, but the attempt's own bounded request may still answer.
      lateSelectionRef.current = option;
    }, CONFIRMATION_TIMEOUT_MS);
  }, [clearPendingSelection]);

  /** What this page is doing by itself: following the desktop, reopening the last session. A tap goes before it. */
  const selectsByItself = (option: RemoteContextOption | null) => option !== null &&
    (option === followSelectionRef.current || initialAccountTargetRef.current?.continuitySource === "restore");

  const selectContextOnce = useCallback(async (requestedOption: RemoteContextOption, createTerminal = false, source: "explicit" | "restore" | "follow" = "explicit", capturedPublication?: PhoneContinuityPublication | null, launchOptions?: SelectContextLaunchOptions): Promise<boolean> => {
    const startup: SessionCreateStartup = launchOptions?.startup ?? { kind: "shell" };
    if (token && source === "explicit" && selectsByItself(pendingSelectionRef.current)) clearPendingSelection();
    if (!token || pendingSelectionRef.current) {
      launchOptions?.onSettled?.();
      return false;
    }
    const publication = source === "explicit" ? (capturedPublication === undefined ? beginContinuityPublication() : capturedPublication) : null;
    if (source === "explicit") {
      noteExplicitPick();
      exactContinuityRestoreRef.current = false;
      restoreAttemptedForTokenRef.current = accountSessionTokenRef.current;
      setContinuityNotice(null);
    }
    // A user selection naming a session (or an explicit tab) is an independent choice:
    // the read-only desktop-context sync must never replace it afterwards.
    independentSessionRef.current = Boolean(requestedOption.sessionId || requestedOption.tabId || startup.kind === "agentLaunch");
    localSessionRef.current = null;
    pendingDirectLaunchRef.current = null;
    // A picker can reuse an option object; each attempt needs its own identity.
    const option = { ...requestedOption };
    lateSelectionRef.current = null;
    const attemptIsCurrent = () => pendingSelectionRef.current === option || lateSelectionRef.current === option;
    setCreationError(null);
    creationSessionsRef.current = createTerminal ? new Set([
      ...(modelRef.current.context.terminalTabs?.flatMap((tab) => tab.sessionId ? [tab.sessionId] : []) ?? []),
      ...(modelRef.current.context.activeTerminal ? [modelRef.current.context.activeTerminal.sessionId] : []),
    ]) : null;
    pendingSelectionRef.current = option;
    if (source === "follow") followSelectionRef.current = option;
    selectionRequestAcceptedRef.current = false;
    selectionEventReceivedRef.current = false;
    optimisticSocketClosedRef.current = false;
    setPending(option);
    if (option.sessionId) {
      optimisticSocketSessionIdRef.current = option.sessionId;
      setOptimisticSessionId(option.sessionId);
    }
    // Bound the whole request, including a server that never sends headers.
    armConfirmationTimeout(option);

    try {
      let ok = false;
      let status = 0;
      const directWorktreePath = !option.worktreeSlug && option.worktreePath ? option.worktreePath : null;
      const selectPayload = {
        workspaceId: option.workspaceId,
        ...(option.worktreeSlug ? { worktreeSlug: option.worktreeSlug } : {}),
        ...(option.worktreeLabel ? { worktreeLabel: option.worktreeLabel } : {}),
        ...(directWorktreePath ? { worktreePath: directWorktreePath } : {}),
        ...(option.tabId ? { tabId: option.tabId } : {}),
        ...(!option.tabId && option.sessionId ? { sessionId: option.sessionId } : {}),
        ...(createTerminal ? { createTerminal: true } : {}),
      };

      const classifyCreateError = (resStatus: number, errBody: unknown, hasExternalWorktreePath: boolean): SelectionFailure => {
        const errCode = continuationMachineErrorCode(errBody);
        const errMessage = continuationMachineErrorMessage(errBody);
        if (startup.kind === "agentLaunch") {
          if (continuationCreateDisposition(resStatus, errBody) === "unknown") {
            return new SelectionFailure("OUTCOME_UNKNOWN", resStatus, errMessage);
          }
          if (errCode === "AGENT_NOT_INSTALLED") {
            return new SelectionFailure("AGENT_NOT_INSTALLED", resStatus, errMessage);
          }
          if (errCode === "AGENT_LAUNCH_UNSUPPORTED") {
            return new SelectionFailure("AGENT_LAUNCH_UNSUPPORTED", resStatus, errMessage);
          }
        }
        if (hasExternalWorktreePath && resStatus === 400 && errCode === "INVALID_REQUEST") {
          return new SelectionFailure("EXTERNAL_WORKTREE_UNSUPPORTED", resStatus);
        }
        if (option.workspaceId.startsWith("ssh:")) return new SelectionFailure("SSH_NO_TERMINAL", resStatus);
        return new SelectionFailure(resStatus >= 500 ? "SERVER" : "CREATE_FAILED", resStatus, errMessage);
      };

      if (activeTunnelConnection) {
        // In machine account mode, discover or create the machine session directly via /api/v1/sessions
        let targetSession: MinimalMachineSession | null = null;
        let isOpenedHere = false;
        const machineId = activeTunnelConnection.machine.machineId;
        if (option.machineId && option.machineId !== machineId) {
          throw new SelectionFailure("SESSION_GONE");
        }
        const isExplicitAgentLaunch = createTerminal && startup.kind === "agentLaunch";
        let isComplete = false;
        let rows: MinimalMachineSession[] = [];
        let parsedListing: ReturnType<typeof parseSessionsPayload> = { ok: false, error: "skipped" };
        let inventory: RemoteSessionInventory | null =
          accountDiscoveryRef.current.sessionInventories[machineId] ?? null;

        if (!isExplicitAgentLaunch) {
          const sessListRes = await activeTunnelConnection.transport.fetchLike("/api/v1/sessions", {
            headers: { Authorization: `Bearer ${token}` },
          });
          if (!attemptIsCurrent()) return false;

          if (sessListRes.status < 200 || sessListRes.status >= 300) {
            throw new SelectionFailure(sessListRes.status >= 500 ? "SERVER" : "LIST_FAILED", sessListRes.status);
          }

          const sessListData = JSON.parse(new TextDecoder().decode(sessListRes.body));
          if (!sessListData || typeof sessListData !== "object" || !Array.isArray(sessListData.sessions)) {
            throw new SelectionFailure("LIST_FAILED");
          }
          isComplete = sessListData.completeness === "complete";
          rows = sessListData.sessions;
          parsedListing = parseSessionsPayload(machineId, sessListData);
          inventory = parsedListing.ok
            ? mergeSessionInventory(inventory, parsedListing.inventory)
            : inventory;
        }

        const rawOptionWorktreePath = !option.worktreeSlug && option.worktreePath ? option.worktreePath : null;
        const optionRepoRoot =
          accountDiscoveryRef.current.machineStatuses[machineId]?.projectRepoRoots?.[option.workspaceId] ?? null;
        const optionWorktreePath =
          rawOptionWorktreePath &&
          (!optionRepoRoot ||
            normalizeRemoteWorktreePath(rawOptionWorktreePath) !== normalizeRemoteWorktreePath(optionRepoRoot))
            ? rawOptionWorktreePath
            : null;
        const optionScope = optionWorktreePath
          ? { worktreePath: optionWorktreePath, repoRoot: optionRepoRoot }
          : optionRepoRoot
            ? { repoRoot: optionRepoRoot }
            : undefined;

        if (!createTerminal) {
          if (option.sessionId) {
            // Only this response can confirm an attach. A merged cache is useful for
            // displaying tabs, but must not authenticate an absent or rejected row.
            if (!parsedListing.ok) throw new SelectionFailure("LIST_FAILED");
            const lookup = {
              workspaceId: option.workspaceId,
              worktreeSlug: option.worktreeSlug ?? null,
              ...(optionWorktreePath ? { worktreePath: optionWorktreePath } : {}),
              sessionId: option.sessionId,
            };
            const expectedEpoch = (option as { daemonEpoch?: string | null }).daemonEpoch ??
              sessionEpochsRef.current.get(option.sessionId) ?? null;
            // A pane the host still holds is picked without a process: its notice offers Retry.
            const select = (daemonEpoch?: string | null) => {
              const found = selectInventorySession(parsedListing.inventory,
                { ...lookup, daemonEpoch, requireRunning: false });
              return found && isListedPane(found.entry) ? found : null;
            };
            const current = select(expectedEpoch);
            if (!current) {
              if (expectedEpoch && select()) {
                throw new SelectionFailure("EPOCH_CHANGED");
              }
              if (parsedListing.inventory.completeness !== "complete") throw new SelectionFailure("INVENTORY_INCOMPLETE");
              throw new SelectionFailure("SESSION_GONE");
            }
            if (expectedEpoch && !current.epochVerified) throw new SelectionFailure("EPOCH_UNKNOWN");
            const entry = current.entry;
            targetSession = {
              sessionId: entry.sessionId,
              daemonEpoch: entry.daemonEpoch,
              workspaceId: entry.workspaceId,
              running: entry.running,
              title: entry.title,
              agentType: entry.agentType,
              cwd: entry.cwd ?? null,
              worktree: entry.worktreeSlug === null ? null : { wsId: entry.workspaceId, slug: entry.worktreeSlug },
            };
          } else {
            const cachedId = optionWorktreePath
              ? null
              : getAccountPreferredSessionId(relayUrl, machineId, option.workspaceId, option.worktreeSlug);
            const deterministic = inventory
              ? preferredSessionForWorktree(
                  inventory,
                  option.workspaceId,
                  option.worktreeSlug ?? null,
                  [cachedId, model.context.activeTerminal?.sessionId ?? null],
                  optionScope,
                )
              : null;
            // A partial list may only have left the remembered pane out.
            if (cachedId && !deterministic && !optionWorktreePath && parsedListing.ok && isComplete) {
              setAccountPreferredSessionId(relayUrl, machineId, option.workspaceId, option.worktreeSlug, "");
            }
            if (deterministic) {
              targetSession = rows.find((r) => (r.target?.sessionId ?? r.sessionId) === deterministic.sessionId) ?? null;
            } else {
              const matching = rows.find((r) => {
                if (r.running === false) return false;
                if (r.workspaceId !== option.workspaceId) return false;
                const slug = r.worktree?.slug ?? null;
                if (slug !== (option.worktreeSlug || null)) return false;
                if (slug === null) {
                  if (optionWorktreePath) {
                    return isAbsoluteRemoteWorktreePath(r.cwd) && isRemotePathWithinWorktree(r.cwd, optionWorktreePath);
                  }
                  if (optionRepoRoot && isAbsoluteRemoteWorktreePath(r.cwd)) {
                    return isRemotePathWithinWorktree(r.cwd, optionRepoRoot);
                  }
                }
                return true;
              });
              targetSession = matching ?? null;
            }
          }
        }

        if (!targetSession && option.attachOnly) {
          /* A desktop Inbox row names a pane the desktop already runs. When the machine no longer
             lists one here, open the worktree with no terminal instead of starting a shell. */
          const contextLabel = option.worktreeLabel ?? option.worktreeSlug ?? "main";
          const workspaceOnly = {
            workspaceId: option.workspaceId,
            worktreeSlug: option.worktreeSlug ?? null,
            worktreeLabel: contextLabel,
            ...(optionWorktreePath ? { worktreePath: optionWorktreePath } : {}),
            activeTerminal: null,
            activeTabId: null,
            terminalTabs: machineTabsFromInventory(inventory?.entries ?? [], option.workspaceId, option.worktreeSlug ?? null, contextLabel, optionScope),
          };
          workspaceRefreshVersionRef.current += 1;
          modelRef.current = { ...modelRef.current, context: workspaceOnly };
          setModel((prev) => ({ ...prev, context: workspaceOnly }));
          setInitialAccountTarget(null);
          setCreationError(null);
          clearPendingSelection(true);
          return true;
        }

        if (!targetSession) {
          /* The machine API cannot start a terminal on an SSH-host project (the desktop
             answers INVALID_PATH); say so instead of surfacing a bare status code. */
          if (option.workspaceId.startsWith("ssh:")) {
            throw new SelectionFailure("SSH_NO_TERMINAL");
          }
          // A host that knows this phone opens the session gives it a tab at once; one that is not
          // told waits for a desktop to do so. A host that does not answer in time is asked without it.
          let gateway = chatGatewayRef.current;
          let isHeldUp = false;
          if (gateway === null) {
            const limit = new AbortController();
            const timer = setTimeout(() => limit.abort(), OPENING_CAPABILITIES_TIMEOUT_MS);
            gateway = await readChatGatewayIdentity({
              baseUrl: chatBaseUrlRef.current,
              token,
              signal: limit.signal,
              transport: activeTunnelConnection.transport,
            });
            clearTimeout(timer);
            isHeldUp = limit.signal.aborted;
            if (!attemptIsCurrent()) return false;
            if (gateway !== null) {
              chatGatewayRef.current = gateway;
              setChatGatewayAnswer({ scope: chatGatewayScope(token, chatBaseUrlRef.current), identity: gateway });
            }
          }
          if (startup.kind === "agentLaunch" && !gateway?.capabilities.includes(SESSION_AGENT_LAUNCH_CAPABILITY)) {
            throw new SelectionFailure("AGENT_LAUNCH_CAPABILITY_MISSING");
          }
          if (!isComplete && !isExplicitAgentLaunch) {
            throw new SelectionFailure("INVENTORY_INCOMPLETE");
          }
          if (
            optionWorktreePath &&
            chatGatewayRef.current !== null &&
            !chatGatewayRef.current.capabilities.includes(EXTERNAL_WORKTREE_SPAWN_V1)
          ) {
            throw new SelectionFailure("EXTERNAL_WORKTREE_UNSUPPORTED");
          }
          const createPayload = buildRemoteSessionCreateRequest({
            requestId: launchOptions?.requestId ?? crypto.randomUUID(),
            workspaceId: option.workspaceId,
            worktreeSlug: option.worktreeSlug,
            worktreePath: optionWorktreePath,
            startup,
            capabilities: chatGatewayRef.current?.capabilities,
          });
          const create = (link: MachineLink) => link.transport.fetchLike("/api/v1/sessions", {
            method: "POST",
            headers: {
              "Content-Type": "application/json",
              Authorization: `Bearer ${link.deviceToken}`,
            },
            body: JSON.stringify(createPayload),
          });
          const current: MachineLink = { transport: activeTunnelConnection.transport, deviceToken: token };
          let createRes: { status: number; headers?: Record<string, string>; body: Uint8Array };
          try {
            // A tunnel answers in order, so the unanswered read holds up whatever follows it there.
            createRes = (isHeldUp ? await overMachineLink(accountDiscoveryRef.current, machineId, create) : null)
              ?? await create(current);
          } catch (postError) {
            if (startup.kind === "agentLaunch") {
              throw new SelectionFailure("OUTCOME_UNKNOWN");
            }
            throw postError;
          }
          if (!attemptIsCurrent()) return false;

          if (createRes.status >= 200 && createRes.status < 300) {
            let parsedCreated: unknown = null;
            try {
              parsedCreated = JSON.parse(new TextDecoder().decode(createRes.body));
            } catch {
              parsedCreated = null;
            }
            if (startup.kind === "agentLaunch" && createdSessionIdentity(parsedCreated) === null) {
              throw new SelectionFailure("OUTCOME_UNKNOWN", createRes.status);
            }
            targetSession = parsedCreated as MinimalMachineSession;
            isOpenedHere = createPayload.opener === "viewer";
            noteSessionsPayload(machineId, { completeness: "partial", sessions: [targetSession] });
          } else {
            status = createRes.status;
            let errBody: unknown = null;
            try {
              errBody = JSON.parse(new TextDecoder().decode(createRes.body));
            } catch {
              errBody = null;
            }
            throw classifyCreateError(createRes.status, errBody, Boolean(optionWorktreePath));
          }
        }

        if (targetSession) {
          ok = true;
          const sid = targetSession.target?.sessionId ?? targetSession.sessionId;
          const resolvedAgentType =
            targetSession.agentType ?? (startup.kind === "agentLaunch" ? startup.agentType : undefined);
          if (sid && publication?.isCurrent()) {
            const target = { machineId: activeTunnelConnection.machine.machineId, workspaceId: option.workspaceId, worktreeSlug: option.worktreeSlug ?? null, sessionId: sid };
            setAccountLastSelectedTarget(relayUrl, {
              ...target,
              worktreeLabel: option.worktreeLabel,
              ...(optionWorktreePath ? { worktreePath: optionWorktreePath } : {}),
            });
            void Promise.resolve().then(async () => {
              try {
                await publication.publish(target);
              } catch (error) {
                if (!publication.isCurrent()) return;
                if (error instanceof AccountSessionError && error.status === 409 && error.code === "CONTINUITY_CONFLICT") {
                  // A failed pointer CAS does not revoke the already-attached session.
                  setContinuityNotice("Another device selected a newer session. Choose a session to publish fresh intent.");
                } else if (error instanceof AccountSessionError && error.code === "CONTINUITY_UNSUPPORTED" && error.status === 404) {
                  // The local pick already succeeded. Older account servers do not store a pointer.
                  console.warn("[remote] account server does not support continuity", error);
                } else {
                  console.warn("[remote] continuity publication failed", error);
                  setContinuityNotice("Couldn't save this selection to your account.");
                }
              }
            });
          }
          const epoch = targetSession.target?.daemonEpoch ?? targetSession.daemonEpoch;
          if (sid && epoch !== undefined && epoch !== null) {
            sessionEpochsRef.current.set(sid, String(epoch));
            setSessionEpochs((prev) => ({ ...prev, [sid]: String(epoch) }));
          }
          if (sid) {
            option.sessionId = sid;
            if (!optionWorktreePath) {
              setAccountPreferredSessionId(relayUrl, machineId, option.workspaceId, option.worktreeSlug, sid);
            }
            if (createTerminal) {
              launchOptions?.onCreatedSession?.({
                sessionId: sid,
                daemonEpoch: epoch !== undefined && epoch !== null ? String(epoch) : null,
                agentType: resolvedAgentType ?? null,
              });
            }
          }

          const isRunning = targetSession.running !== false;
          const contextLabel = option.worktreeLabel ?? option.worktreeSlug ?? "main";

          /* The tab strip is every session the machine still reports for this worktree,
             merged so a partial answer cannot hide the others. */
          const baseTabs = machineTabsFromInventory(
            inventory?.entries ?? [],
            option.workspaceId,
            option.worktreeSlug ?? null,
            contextLabel,
            optionScope,
          );
          const contextTabs = sid && !baseTabs.some((t) => t.sessionId === sid)
            ? [
                ...baseTabs,
                {
                  id: sid,
                  label: targetSession.title ?? (resolvedAgentType ? harnessDescriptor(resolvedAgentType).label : "Terminal"),
                  ...(hasOwnName(targetSession, contextLabel) ? {} : { unnamed: true as const }),
                  sessionId: sid,
                  ...(option.worktreeSlug ? { worktreeSlug: option.worktreeSlug } : {}),
                  ...(contextLabel ? { worktreeLabel: contextLabel } : {}),
                  ...(optionWorktreePath ? { worktreePath: optionWorktreePath } : {}),
                  ...(epoch !== undefined && epoch !== null ? { daemonEpoch: String(epoch) } : {}),
                  ...(resolvedAgentType ? { agentType: resolvedAgentType } : {}),
                },
              ]
            : baseTabs;
          const activeContext = {
            workspaceId: option.workspaceId,
            worktreeSlug: option.worktreeSlug ?? null,
            worktreeLabel: contextLabel,
            ...(optionWorktreePath ? { worktreePath: optionWorktreePath } : {}),
            activeTerminal: sid
              ? {
                  sessionId: sid,
                  running: isRunning,
                  title: targetSession.title ?? (resolvedAgentType ? harnessDescriptor(resolvedAgentType).label : "Terminal"),
                  workspaceId: option.workspaceId,
                  worktreeLabel: contextLabel,
                }
              : null,
            activeTabId: sid ?? null,
            terminalTabs: contextTabs,
          };

          // Invalidate any in-flight background refresh to prevent stale overwrites
          workspaceRefreshVersionRef.current += 1;

          modelRef.current = {
            ...modelRef.current,
            context: activeContext,
          };

          setModel((prev) => ({
            ...prev,
            context: activeContext,
          }));
          // A desktop that follows the document can attach to the new session first. It is the person
          // opening it here who controls it.
          if (sid && isOpenedHere) setTerminalRetry((current) => ({ ...current, takeoverSessionId: sid, grantedAt: Date.now(), takeoverFrom: { takenGeneration: 0 }, isAsked: false }));

          setInitialAccountTarget(null);
          // A late answer that lands supersedes its own timeout banner.
          setCreationError(null);
          clearPendingSelection(true);
          return true;
        }
      } else if (startup.kind === "agentLaunch") {
        if (option.workspaceId.startsWith("ssh:")) {
          throw new SelectionFailure("SSH_NO_TERMINAL");
        }
        let gateway = chatGatewayRef.current;
        if (gateway === null) {
          gateway = await readChatGatewayIdentity({
            baseUrl: transportBaseUrl,
            token,
            signal: selectionAbortRef.current.signal,
          });
          if (!attemptIsCurrent()) return false;
          if (gateway !== null) {
            chatGatewayRef.current = gateway;
            setChatGatewayAnswer({ scope: chatGatewayScope(token, transportBaseUrl), identity: gateway });
          }
        }
        if (!gateway?.capabilities.includes(SESSION_AGENT_LAUNCH_CAPABILITY)) {
          throw new SelectionFailure("AGENT_LAUNCH_CAPABILITY_MISSING");
        }
        if (
          directWorktreePath &&
          chatGatewayRef.current !== null &&
          !chatGatewayRef.current.capabilities.includes(EXTERNAL_WORKTREE_SPAWN_V1)
        ) {
          throw new SelectionFailure("EXTERNAL_WORKTREE_UNSUPPORTED");
        }
        const createPayload = buildRemoteSessionCreateRequest({
          requestId: launchOptions?.requestId ?? crypto.randomUUID(),
          workspaceId: option.workspaceId,
          worktreeSlug: option.worktreeSlug,
          worktreePath: directWorktreePath,
          startup,
          capabilities: gateway.capabilities,
        });
        let response: Response;
        try {
          response = await remoteFetch(
            transportBaseUrl,
            "/api/v1/sessions",
            {
              method: "POST",
              headers: { "Content-Type": "application/json", Authorization: `Bearer ${token}` },
              body: JSON.stringify(createPayload),
              signal: selectionAbortRef.current.signal,
            },
          );
        } catch {
          throw new SelectionFailure("OUTCOME_UNKNOWN");
        }
        if (!attemptIsCurrent()) return false;
        let parsedBody: unknown = null;
        try {
          parsedBody = await response.json();
        } catch {
          parsedBody = null;
        }
        if (!response.ok) {
          throw classifyCreateError(response.status, parsedBody, Boolean(directWorktreePath));
        }
        const created = createdSessionIdentity(parsedBody);
        if (created === null) {
          throw new SelectionFailure("OUTCOME_UNKNOWN", response.status);
        }
        const createdRow = chatRecord(parsedBody);
        const resolvedAgentType = (createdRow ? chatText(createdRow.agentType) : null) ?? startup.agentType;
        const resolvedTitle = (createdRow ? chatText(createdRow.title) : null) ?? harnessDescriptor(resolvedAgentType).label;
        const epoch = created.daemonEpoch;
        if (epoch !== null) {
          sessionEpochsRef.current.set(created.sessionId, epoch);
          setSessionEpochs((prev) => ({ ...prev, [created.sessionId]: epoch }));
        }
        option.sessionId = created.sessionId;
        launchOptions?.onCreatedSession?.({
          sessionId: created.sessionId,
          daemonEpoch: epoch,
          agentType: resolvedAgentType,
        });
        const contextLabel = option.worktreeLabel ?? option.worktreeSlug ?? model.context.worktreeLabel ?? "main";
        // No desktop will follow a launch beside a held pane, so the new pane is held in its place.
        if (heldPickRef.current) {
          setHeldPick({
            ...heldPickRef.current,
            sessionId: created.sessionId,
            tabId: null,
            started: true,
            agentType: resolvedAgentType,
            place: {
              workspaceId: option.workspaceId,
              worktreeSlug: option.worktreeSlug,
              worktreeLabel: contextLabel,
              worktreePath: directWorktreePath,
            },
          });
          setCreationError(null);
          clearPendingSelection(true);
          scheduleInventoryRefreshRef.current();
          return true;
        }
        const active: RemoteTerminalItem = {
          sessionId: created.sessionId,
          running: true,
          title: resolvedTitle,
          workspaceId: option.workspaceId,
          worktreeLabel: contextLabel,
          ...(epoch !== null ? { daemonEpoch: epoch } : {}),
        };
        independentSessionRef.current = true;
        localSessionRef.current = { workspaceId: option.workspaceId, tabId: created.sessionId, terminal: active };
        const existingTabs = modelRef.current.context.workspaceId === option.workspaceId
          ? (modelRef.current.context.terminalTabs ?? [])
          : [];
        const nextTab: RemoteTerminalTabInfo = {
          id: created.sessionId,
          sessionId: created.sessionId,
          label: resolvedTitle,
          ...(hasOwnName({ title: createdRow ? chatText(createdRow.title) : null }, contextLabel) ? {} : { unnamed: true as const }),
          agentType: resolvedAgentType,
          ...(option.worktreeSlug ? { worktreeSlug: option.worktreeSlug } : {}),
          ...(contextLabel ? { worktreeLabel: contextLabel } : {}),
          ...(directWorktreePath ? { worktreePath: directWorktreePath } : {}),
          ...(epoch !== null ? { daemonEpoch: epoch } : {}),
        };
        pendingDirectLaunchRef.current = {
          workspaceId: option.workspaceId,
          tab: nextTab,
          terminal: active,
          startedAt: Date.now(),
        };
        const terminalTabs = existingTabs.some((tab) => tab.sessionId === created.sessionId)
          ? existingTabs.map((tab) => (tab.sessionId === created.sessionId ? { ...tab, ...nextTab } : tab))
          : [...existingTabs, nextTab];
        const nextContext = {
          workspaceId: option.workspaceId,
          worktreeSlug: option.worktreeSlug ?? null,
          worktreeLabel: contextLabel,
          ...(directWorktreePath ? { worktreePath: directWorktreePath } : {}),
          activeTerminal: active,
          activeTabId: created.sessionId,
          terminalTabs,
        };
        workspaceRefreshVersionRef.current += 1;
        modelRef.current = { ...modelRef.current, context: nextContext };
        setModel((prev) => ({ ...prev, context: nextContext }));
        setInitialAccountTarget(null);
        setCreationError(null);
        clearPendingSelection(true);
        return true;
      } else {
        if (
          directWorktreePath &&
          chatGatewayRef.current !== null &&
          !chatGatewayRef.current.capabilities.includes(EXTERNAL_WORKTREE_SPAWN_V1)
        ) {
          throw new SelectionFailure("EXTERNAL_WORKTREE_UNSUPPORTED");
        }
        const response = await remoteFetch(
          transportBaseUrl,
          "/api/v1/workspace/select",
          {
            method: "POST",
            headers: { "Content-Type": "application/json", Authorization: `Bearer ${token}` },
            body: JSON.stringify(selectPayload),
            signal: selectionAbortRef.current.signal,
          },
        );
        ok = response.ok;
        status = response.status;
      }
      if (pendingSelectionRef.current !== option) return false;
      if (!ok) throw new SelectionFailure(status >= 500 ? "SERVER" : "SELECT_FAILED", status);

      selectionRequestAcceptedRef.current = true;
      if (initialAccountTargetRef.current || selectionEventReceivedRef.current) void confirmSelection(option);
      return true;
    } catch (error) {
      if (!attemptIsCurrent()) return false;
      console.warn("Selection failed", error);
      if (startup.kind === "agentLaunch" && initialAccountTargetRef.current) {
        if (!modelRef.current.context.workspaceId) {
          const contextLabel = option.worktreeLabel ?? option.worktreeSlug ?? "main";
          const fallbackContext = {
            workspaceId: option.workspaceId,
            worktreeSlug: option.worktreeSlug ?? null,
            worktreeLabel: contextLabel,
            ...(option.worktreePath ? { worktreePath: option.worktreePath } : {}),
            activeTerminal: null,
            activeTabId: null,
            terminalTabs: [],
          };
          modelRef.current = { ...modelRef.current, context: fallbackContext };
          setModel((prev) => ({ ...prev, context: fallbackContext }));
        }
        preserveLaunchFailureOnceRef.current = true;
        setInitialAccountTarget(null);
      }
      launchOptions?.onFailure?.(error);
      // Only a pick the person made gets the inline error; an automatic restore or desktop follow
      // that misses (its session closed meanwhile) must not leave a banner on the home screen.
      if (source === "explicit" && startup.kind !== "agentLaunch") {
        setCreationError(selectionErrorMessage(error, activeTunnelConnection ? machineDisplayLabel(activeTunnelConnection.machine) : null));
      }
      clearPendingSelection();
      if (source === "restore") {
        const failure = continuityRestoreFailureFor(error instanceof SelectionFailure ? error : null);
        if (!SILENT_RESTORE_OUTCOMES.has(failure)) setContinuityNotice(continuityRestoreMessages[failure]);
        // Only "the session this machine no longer lists" revokes the connection; a transient
        // refusal leaves it in place so the released marker can retry on the next change.
        if (failure === "session-gone") {
          // A definitive refusal ends this automatic attempt without creating or substituting a pane.
          restoreAttemptedForTokenRef.current = accountSessionTokenRef.current;
          retryableRestoreRef.current = null;
          disconnect();
        } else {
          const target = initialAccountTargetRef.current;
          if (target?.continuitySource === "restore") retryableRestoreRef.current = {
            target, inventory: accountDiscoveryRef.current.sessionInventories[target.machineId],
            generation: accountSelectionGenerationRef.current,
          };
        }
      }
      return false;
    } finally {
      launchOptions?.onSettled?.();
    }
  }, [activeTunnelConnection, armConfirmationTimeout, clearPendingSelection, confirmSelection, model, token, transportBaseUrl, relayUrl, disconnect, beginContinuityPublication]);

  /* Where an open lands is decided against the context it leaves, and applied only once the
     selection succeeded: a refused pick (SESSION_GONE, a stale epoch) keeps the current view.
     A pathless slugless pick that names a session of this checkout (an inventory row of the tab
     strip or Sessions sheet) is this checkout, not the repository root. */
  const selectContext = useCallback(async (requestedOption: RemoteContextOption, createTerminal = false, source: "explicit" | "restore" | "follow" = "explicit", capturedPublication?: PhoneContinuityPublication | null, launchOptions?: SelectContextLaunchOptions): Promise<boolean> => {
    // A start may never be confirmed: the header, and so the next start, keep the held pane's place.
    if (!createTerminal) setHeldPick(null);
    let picked = requestedOption.sessionId;
    // No desktop will answer for a tapped worktree row: open one of its panes here, a running one first.
    if (!picked && source === "explicit" && !createTerminal && !activeTunnelConnection &&
        !model.context.activeTabId) {
      const panes = listedWorktreeSessions(sidebarSectionsRef.current[0], requestedOption)?.sessions ?? [];
      picked = (panes.find((pane) => pane.running) ?? panes[0])?.sessionId;
    }
    const held = activeTunnelConnection || createTerminal || !picked ? undefined
      : directHostRowsRef.current?.inventory.entries.find((entry) => entry.sessionId === picked);
    // With no desktop window nothing confirms a selection, so a running pane is held here too.
    if (held && isListedPane(held) && (!held.running || !model.context.activeTabId)) {
      // Shown here whether or not a desktop window takes the selection; one that does focuses its tab.
      setCreationError(null);
      // A published tab may leave out its external worktree's folder; the worktree list knows it.
      const listed = held.worktreeSlug || requestedOption.worktreePath ? undefined
        : listedWorktreeSessions(sidebarSectionsRef.current[0], { workspaceId: null, worktreeSlug: null })?.targetOf(held);
      const external = listed && listed.node.workspaceId === held.workspaceId && listed.node.worktreeSlug === null &&
        !listed.node.root ? listed.node : null;
      setHeldPick({
        started: false,
        agentType: held.agentType,
        sessionId: held.sessionId,
        tabId: requestedOption.tabId
          ?? model.context.terminalTabs?.find((tab) => tab.sessionId === held.sessionId)?.id ?? null,
        desktop: JSON.stringify([model.context.activeTabId ?? null, model.context.activeTerminal?.sessionId ?? null]),
        place: {
          workspaceId: held.workspaceId,
          worktreeSlug: held.worktreeSlug,
          worktreeLabel: held.worktreeLabel ?? external?.label ?? requestedOption.worktreeLabel ?? null,
          worktreePath: held.worktreeSlug ? null : requestedOption.worktreePath ?? external?.path ?? null,
        },
      });
      setOptimisticSessionId(null);
      void remoteFetch(transportBaseUrl, "/api/v1/workspace/select", {
        method: "POST",
        headers: { Authorization: `Bearer ${token}`, "Content-Type": "application/json" },
        body: JSON.stringify({ workspaceId: held.workspaceId, sessionId: held.sessionId,
          ...(held.worktreeSlug ? { worktreeSlug: held.worktreeSlug } : {}) }),
      }).catch((error: unknown) => console.warn("The desktop was not asked to focus this terminal:", error));
      return true;
    }
    const current = model.context;
    const namesCurrentSession = Boolean(requestedOption.sessionId)
      && (current.terminalTabs ?? []).some((tab) => tab.sessionId === requestedOption.sessionId && !tab.worktreeSlug);
    const sameWorktree = sameRemoteWorktree(current, {
      ...requestedOption,
      worktreePath: requestedOption.worktreePath ?? (namesCurrentSession ? current.worktreePath : null),
    });
    // Stepping between the desktop's published panes (swipe, the waiting badge, the tab strip) is
    // terminal navigation, even onto a pane of another worktree: it keeps the person's view.
    // Opening a worktree (its row, a desktop follow, an unpaned session) is what lands in Chat.
    const paneNavigation = Boolean(requestedOption.tabId)
      && (current.terminalTabs ?? []).some((tab) => tab.id === requestedOption.tabId);
    const ok = await selectContextOnce(requestedOption, createTerminal, source, capturedPublication, launchOptions);
    if (launchOptions?.startup?.kind === "agentLaunch") {
      if (viewModeRef.current !== "chat") setViewMode("chat");
      return ok;
    }
    if (!ok || source === "restore") return ok;
    // The desktop moving its focus within this worktree is not an open, and an active Terminal
    // view stays in Terminal while following the desktop even across worktree focus changes.
    if (source === "follow" && (sameWorktree || viewModeRef.current === "terminal")) return ok;
    const nextView = viewModeAfterOpen(viewModeRef.current, {
      sameWorktree: sameWorktree || paneNavigation,
      createTerminal,
      preferTerminal: Boolean(requestedOption.preferTerminal),
    });
    if (nextView !== viewModeRef.current) setViewMode(nextView);
    return ok;
  }, [activeTunnelConnection, model.context, selectContextOnce, setViewMode, token, transportBaseUrl]);

  // Account picker choices only record the target; the selection is issued here once the
  // committed token/connection for the chosen machine are visible to selectContext.
  const initialAccountSelectionAttemptedRef = useRef(false);
  const [initialRetry, setInitialRetry] = useState(0);
  const retryInitialSelection = useCallback(() => {
    if (!initialAccountTargetRef.current || pendingSelectionRef.current) return;
    retryableRestoreRef.current = null;
    initialAccountSelectionAttemptedRef.current = false;
    setInitialRetry((attempt) => attempt + 1);
  }, []);
  useEffect(() => {
    const retryAfterFailure = () => {
      const failure = retryableRestoreRef.current;
      if (failure && failure.target === initialAccountTargetRef.current &&
        failure.generation === accountSelectionGenerationRef.current) retryInitialSelection();
    };
    const failure = retryableRestoreRef.current;
    if (failure && accountDiscovery.sessionInventories[failure.target.machineId] !== failure.inventory) retryAfterFailure();
    window.addEventListener("online", retryAfterFailure);
    return () => window.removeEventListener("online", retryAfterFailure);
  }, [accountDiscovery.sessionInventories, retryInitialSelection]);
  const accountAcquireInFlightRef = useRef<{ source: "explicit" | "restore" } | null>(null);
  useEffect(() => {
    if (!token || !activeTunnelConnection || !initialAccountTarget) return;
    if (activeTunnelConnection.machine.machineId !== initialAccountTarget.machineId) return;
    if (initialAccountSelectionAttemptedRef.current) return;
    initialAccountSelectionAttemptedRef.current = true;
    const target = initialAccountTarget;
    const generation = accountSelectionGenerationRef.current;
    const account = accountSessionTokenRef.current;
    if (target.continuitySource === "restore") {
      restoreAttemptInFlightRef.current = true;
      exactContinuityRestoreRef.current = Boolean(target.sessionId && target.attachOnly);
    }
    void selectContext({
      machineId: target.machineId,
      workspaceId: target.workspaceId,
      worktreeSlug: target.worktreeSlug,
      worktreeLabel: target.worktreeLabel,
      ...(target.worktreePath ? { worktreePath: target.worktreePath } : {}),
      ...(target.sessionId ? { sessionId: target.sessionId } : {}),
      ...(target.daemonEpoch ? { daemonEpoch: target.daemonEpoch } : {}),
      ...(target.attachOnly ? { attachOnly: true } : {}),
      ...(target.preferTerminal ? { preferTerminal: true } : {}),
    }, Boolean(target.createTerminal), target.continuitySource ?? "explicit", target.continuityPublication, target.launchOptions).then((confirmed) => {
      // A refused switch beside an open session keeps that session and says why above it. A
      // failed agent launch on mobile also returns to the chat view so the failure banner, Retry,
      // and View terminal replace the connecting spinner.
      const isAgentLaunch = target.launchOptions?.startup?.kind === "agentLaunch";
      if (
        !confirmed &&
        generation === accountSelectionGenerationRef.current &&
        (isAgentLaunch ||
          (desktopSidebar && target.continuitySource === "explicit" && modelRef.current.context.activeTerminal))
      ) {
        setInitialAccountTarget(null);
      }
      if (target.continuitySource !== "restore" || generation !== accountSelectionGenerationRef.current ||
        account !== accountSessionTokenRef.current) return;
      restoreAttemptInFlightRef.current = false;
      if (confirmed && target.attachOnly && target.sessionId) {
        restoredFocusBaseline.current = activeTunnelConnection;
        // A retry on an existing connection need not have deferred a follow. Read its
        // baseline now rather than consuming the next desktop change as the baseline.
        desktopFollowDeferredRef.current = true;
      }
      releaseExactContinuityRestore();
      if (confirmed) {
        retryableRestoreRef.current = null;
        restoreAttemptedForTokenRef.current = account;
        setContinuityNotice(null);
      }
    });
  }, [token, activeTunnelConnection, desktopSidebar, initialAccountTarget, selectContext, initialRetry, releaseExactContinuityRestore]);

  /* Always-follow (account route): the machine's published desktop focus is the view.
     After a connection is established and whenever the desktop publishes a focus change,
     the browser re-reads the authoritative active context and follows it. The session is
     validated against the machine's own session list, which is also where its daemon epoch
     comes from: the workspace-state epoch path can answer null, and a follow must not
     depend on it. A manual pick stays until the desktop focus changes again.
     Read-only: never POSTs /workspace/select. */
  const selectContextRef = useRef(selectContext);
  selectContextRef.current = selectContext;
  useEffect(() => {
    if (!initialAccountTarget && !pending && desktopFollowDeferredRef.current) {
      desktopFollowDeferredRef.current = false;
      setDesktopFollowTick((tick) => tick + 1);
    }
  }, [initialAccountTarget, pending]);
  useEffect(() => {
    if (!token || !activeTunnelConnection) return;
    if (exactContinuityRestoreRef.current) {
      desktopFollowDeferredRef.current = true;
      return;
    }
    const connection = activeTunnelConnection;
    const machineId = connection.machine.machineId;
    // Decided before any await: a pick that is still settling when this connection comes
    // up is an explicit choice, and only a later desktop focus change may replace it.
    // The focus before this one may still be settling: that is no choice, and this one comes after it.
    const explicitPick = Boolean(initialAccountTargetRef.current ||
      (pendingSelectionRef.current && pendingSelectionRef.current !== followSelectionRef.current)) ||
      pickOverDeferredFollowRef.current;
    pickOverDeferredFollowRef.current = false;
    const picks = pickCountRef.current;
    const readingBaseline = restoredFocusBaseline.current === connection;
    let cancelled = false;
    void (async () => {
      try {
        const res = await connection.transport.fetchLike("/api/v1/workspace/state", {
          headers: { Authorization: `Bearer ${token}` },
        });
        if (cancelled || res.status < 200 || res.status >= 300) return;
        // A focus event invalidated this baseline while its request was in flight.
        if (readingBaseline && restoredFocusBaseline.current !== connection) return;
        const state = normalizeRemoteWorkspaceState(JSON.parse(new TextDecoder().decode(res.body)));
        const workspaceId = state.context.workspaceId;
        const worktreeSlug = state.context.worktreeSlug ?? null;
        const active = state.context.activeTerminal;
        const sessionId = active?.sessionId ?? null;
        const key = `${machineId}\u0000${workspaceId}\u0000${worktreeSlug ?? ""}\u0000${sessionId}`;
        // The desktop focus observed after restoring the phone is a baseline, not a new selection.
        if (restoredFocusBaseline.current === connection) {
          restoredFocusBaseline.current = null;
          lastFollowedRef.current = { connection, key: workspaceId && sessionId ? key : null };
          return;
        }
        if (!workspaceId || !sessionId) return;
        const last = lastFollowedRef.current;
        if (last && last.connection === connection && last.key === key) return;
        const sessRes = await connection.transport.fetchLike("/api/v1/sessions", {
          headers: { Authorization: `Bearer ${token}` },
        });
        if (cancelled || sessRes.status < 200 || sessRes.status >= 300) return;
        const parsed = parseSessionsPayload(machineId, JSON.parse(new TextDecoder().decode(sessRes.body)));
        if (!parsed.ok) return;
        // The machine's own list is the authority for identity, scope and liveness; its row
        // also carries the daemon epoch this client must fence the attach with.
        const entry = parsed.inventory.entries.find(
          (row) =>
            row.sessionId === sessionId &&
            row.machineId === machineId &&
            row.workspaceId === workspaceId &&
            row.worktreeSlug === worktreeSlug &&
            row.running,
        );
        if (!entry || cancelled) return;
        if (exactContinuityRestoreRef.current) {
          // The restore claimed the pane while these reads were in flight; replay, don't drop.
          desktopFollowDeferredRef.current = true;
          return;
        }
        const epoch = entry.daemonEpoch;
        if (explicitPick || picks !== pickCountRef.current) {
          lastFollowedRef.current = { connection, key };
          return;
        }
        if (initialAccountTargetRef.current || pendingSelectionRef.current) {
          // The automatic restore is settling; retry once it clears instead of racing it.
          desktopFollowDeferredRef.current = true;
          return;
        }
        accountDiscovery.noteContextTabs(machineId, state.context.terminalTabs);
        const current = modelRef.current.context;
        const alreadyShown =
          current.workspaceId === workspaceId &&
          (current.worktreeSlug ?? null) === worktreeSlug &&
          current.activeTerminal?.sessionId === sessionId;
        lastFollowedRef.current = { connection, key };
        // A newer desktop focus supersedes any timed-out attempt still waiting on its answer.
        lateSelectionRef.current = null;
        const handled = handledChatSessionRef.current;
        if (alreadyShown || (handled !== null && viewModeRef.current === "chat" && handled === current.activeTerminal?.sessionId)) return;
        const applied = await selectContextRef.current({
          machineId,
          workspaceId,
          worktreeSlug,
          worktreeLabel: state.context.worktreeLabel ?? worktreeSlug,
          sessionId,
          ...(epoch ? { daemonEpoch: epoch } : {}),
        } as RemoteContextOption, false, "follow");
        // A refused or failed apply is retried on the next focus change or reconnect.
        if (!applied && !cancelled && picks === pickCountRef.current) lastFollowedRef.current = { connection, key: null };
      } catch (error) {
        console.warn("[remote] desktop follow skipped", error);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [token, activeTunnelConnection, desktopFollowTick, accountDiscovery.noteContextTabs]);

  const activeMachineId = activeTunnelConnection?.machine.machineId ?? null;
  // Swipe order mirrors the inventory the sidebar renders, so the gesture, the position
  // header, and the aria-selected row describe one sequence. -1 means no rendered row
  // holds the selection: swipes are no-ops instead of first-row jumps.
  // Swipe follows the published tab order (terminalTabs), so a swipe can reach a tab whose
  // published worktree differs from the current one.
  const swipePanes = useMemo(() => model.context.terminalTabs ?? [], [model.context.terminalTabs]);
  const activeSwipeIndex = model.context.activeTabId
    ? swipePanes.findIndex((tab) => tab.id === model.context.activeTabId)
    : 0;
  const currentIndex = activeSwipeIndex >= 0 ? activeSwipeIndex : 0;

  const handleSwipePreviousTab = useCallback(() => {
    if (swipePanes.length <= 1 || currentIndex <= 0 || !model.context.workspaceId) return;
    const prevTab = swipePanes[currentIndex - 1];
    if (prevTab) {
      void selectContext({
        workspaceId: model.context.workspaceId,
        worktreeSlug: prevTab.worktreeSlug ?? model.context.worktreeSlug,
        worktreeLabel: tabWorktreeLabel(prevTab, model.context.worktreeLabel),
        worktreePath: prevTab.worktreePath ?? model.context.worktreePath ?? null,
        tabId: prevTab.id,
        sessionId: prevTab.sessionId,
      });
    }
  }, [currentIndex, model.context.workspaceId, model.context.worktreeLabel, model.context.worktreePath, model.context.worktreeSlug, selectContext, swipePanes]);

  const handleTakeOverTerminal = useCallback((sessionId: string, takeoverFrom: TakeoverFrom) => {
    // Keep the remount and its authority atomic even when React batches retry updates.
    // RemoteTerminal consumes the authority on its first dial, including a lazy mount.
    setTerminalRetry((current) => ({ generation: current.generation + 1, takeoverSessionId: sessionId, grantedAt: Date.now(), takeoverFrom }));
  }, []);

  const handleSwipeNextTab = useCallback(() => {
    if (swipePanes.length <= 1 || currentIndex >= swipePanes.length - 1 || !model.context.workspaceId) return;
    const nextTab = swipePanes[currentIndex + 1];
    if (nextTab) {
      void selectContext({
        workspaceId: model.context.workspaceId,
        worktreeSlug: nextTab.worktreeSlug ?? model.context.worktreeSlug,
        worktreeLabel: tabWorktreeLabel(nextTab, model.context.worktreeLabel),
        worktreePath: nextTab.worktreePath ?? model.context.worktreePath ?? null,
        tabId: nextTab.id,
        sessionId: nextTab.sessionId,
      });
    }
  }, [currentIndex, model.context.workspaceId, model.context.worktreeLabel, model.context.worktreePath, model.context.worktreeSlug, selectContext, swipePanes]);

  const activeTerminal = model.context.activeTerminal;
  const effectiveSessionId = initialAccountTarget
    ? null
    : (heldPick?.sessionId ?? optimisticSessionId ?? activeTerminal?.sessionId ?? null);

  useEffect(() => {
    if (!heldPick) return;
    if (activeTunnelConnection) { setHeldPick(null); return; }
    const tabId = model.context.activeTabId ?? null;
    // Only a desktop window names a tab. Without one the pick holds.
    if (!tabId) return;
    const sessionId = model.context.activeTerminal?.sessionId ?? null;
    const desktop = JSON.stringify([tabId, sessionId]);
    if (sessionId === heldPick.sessionId || (sessionId === null && tabId === heldPick.tabId)) {
      const running = directHostRows?.inventory.entries
        .some((entry) => entry.sessionId === heldPick.sessionId && entry.running);
      if (running) setHeldPick(null);
      else if (desktop !== heldPick.desktop) setHeldPick({ ...heldPick, desktop });
    } else if (desktop !== heldPick.desktop) {
      setHeldPick(null);
    }
  }, [activeTunnelConnection, directHostRows, heldPick, model.context.activeTabId, model.context.activeTerminal?.sessionId]);

  /* Once listed, a held pane is what its row says. The agent it had is remembered, so a pane that
     Retry restores as a plain shell is not taken for one that never had an agent. */
  useEffect(() => {
    if (!heldPick) return;
    const entry = directHostRows?.inventory.entries.find((row) => row.sessionId === heldPick.sessionId);
    if (!entry) return;
    const agentType = entry.agentType ?? heldPick.agentType;
    if (heldPick.started || agentType !== heldPick.agentType) setHeldPick({ ...heldPick, started: false, agentType });
  }, [directHostRows, heldPick]);

  /* Takeover authority belongs to the session it was granted for. If the user navigates away
     before the lazy mount dials, that authority must not survive and displace another holder
     the next time this session is mounted: only a fresh tap may steal it. */
  useEffect(() => {
    setTerminalRetry((current) =>
      current.takeoverSessionId !== null && current.takeoverSessionId !== effectiveSessionId
        ? { ...current, takeoverSessionId: null }
        : current);
  }, [effectiveSessionId]);





  /* -------------------------------------------------------------------------
     The reference chat lane: one target, one history, one prompt, one draft.

     Everything below speaks to the ORIGINAL session through the frozen reference-chat routes.
     The chat never opens a raw terminal socket: the explicit terminal mode owns that, and the
     chat would otherwise be a second writer into the same pane with no ordering between them.
     ------------------------------------------------------------------------- */
  /* Declared above the auth early return so the hook count is identical on the
     login screen and after pairing; a hook below the guard changes the order. */
  const isAccountMode = Boolean(accountSessionToken);
  // The supervisor-first phone home exists only for a signed-in account on a narrow layout.
  const phoneHome = !desktopSidebar && isAccountMode && planLimitNotice === null;
  const phoneNav = usePhoneNavigation(phoneHome, effectiveSessionId);
  phoneNavResetRef.current = phoneNav.reset;
  const supervisorFeedEnabled = phoneHome || (desktopSidebar && isAccountMode && planLimitNotice === null);
  const phoneSupervisor = usePhoneSupervisor({
    // The phone home and the wide sidebar's Supervisor tab both read it.
    enabled: supervisorFeedEnabled,
    discovery: accountDiscovery,
    active: activeTunnelConnection,
    bus: supervisorBus,
  });
  // Which of the account's supervisor bots is shown, and the computer that serves it.
  const phoneBots = usePhoneBots({
    enabled: supervisorFeedEnabled,
    machines: phoneSupervisor.machines,
    holderId: phoneSupervisor.host?.machineId ?? null,
    fetchFor: phoneSupervisor.fetchFor,
    bus: supervisorBus,
  });
  const stripChat = usePhoneChatPresence();
  // The panel lives on the computer serving the chosen bot. With only the default bot it is the
  // one live machine whose snapshot names a supervisor. Several claimants or none pin nothing
  // (the setup card shows): no first-live-host guess.
  const panelHostId = phoneBots.routed
    ? phoneBots.servingId
    : (pinPanelHost(phoneSupervisor.unified) ?? (phoneHome ? null : phoneBots.listedHolderId));
  const panelFetch = panelHostId ? phoneBots.fetchFor(panelHostId) : null;
  // Supervisor chat on the account's machines: the phone panel routes to the lease holder, or to a
  // reachable standby that queues the send.
  const phoneChat = useMemo<PhoneChatInputs | null>(
    () => supervisorFeedEnabled
      ? { machines: phoneBots.chatMachines, holderMachineId: phoneBots.chatHolderId, fetchFor: phoneBots.fetchFor, bus: supervisorBus, botId: phoneBots.bot?.id ?? null }
      : null,
    [supervisorFeedEnabled, phoneBots.chatMachines, phoneBots.chatHolderId, phoneBots.fetchFor, supervisorBus, phoneBots.bot?.id],
  );
  // A panel sessionRef's host part is that machine's own reference host id (`referenceHostId`
  // from /api/v1/capabilities), never its account machineId; until it answers, no ref resolves.
  // The same document says whether its decision cards take a written reply.
  const [panelReferenceHost, setPanelReferenceHost] = useState<{
    machineId: string;
    referenceHostId: string | null;
    decisionReply: boolean;
  } | null>(null);
  useEffect(() => {
    if (!supervisorFeedEnabled || !panelHostId || !panelFetch) {
      setPanelReferenceHost(null);
      return;
    }
    let cancelled = false;
    void readPanelHost(panelFetch).then((host) => {
      if (!cancelled) setPanelReferenceHost({ machineId: panelHostId, ...host });
    });
    return () => {
      cancelled = true;
    };
    // Only a new host or a new tunnel to it re-reads its identity.
  }, [supervisorFeedEnabled, panelHostId, panelFetch]);
  const phonePanel = usePhonePanel({
    hostId: panelHostId,
    fetchFor: phoneBots.fetchFor,
    bus: supervisorBus,
    enabled: supervisorFeedEnabled,
    scope: phoneBots.scope,
    decisionReply: panelReferenceHost?.machineId === panelHostId && panelReferenceHost.decisionReply,
  });
  // Done / Snooze / Undo, inbox answers (sealed secrets included) and held-draft clears go to the
  // pinned panel host's team route through its authenticated request function; `mutation.failed`
  // frames arrive on the same machine events bus the panel already reads.
  const panelFetchRef = useRef(panelFetch);
  panelFetchRef.current = panelFetch;
  const panelCanSend = supervisorFeedEnabled && panelFetch !== null;
  const botScopeRef = useRef(phoneBots.scope);
  botScopeRef.current = phoneBots.scope;
  const sessionTriagePort = useMemo<SessionTriagePort | undefined>(
    () => {
      // A port made for one bot sends nothing once another is shown.
      const scope = phoneBots.scope;
      return panelHostId && panelCanSend
        ? createSessionTriagePort(panelHostId, () => (botScopeRef.current === scope ? panelFetchRef.current : null), supervisorBus)
        : undefined;
    },
    [panelHostId, panelCanSend, supervisorBus, phoneBots.scope],
  );
  // The panel is the home with or without a hub: no pinned host is the setup card, not a fallback.
  const panelHostName = phoneSupervisor.machines.find((machine) => machine.machineId === panelHostId)?.label;
  // Memoized: the name is written into every session row, and the panel re-renders on identity.
  const panelSessionTitles = useMemo(
    () => new Map(Object.values(accountDiscovery.sessionInventories).flatMap((inventory) =>
      inventory.entries.flatMap((entry) => {
        const label = sessionLabel(entry, entry.workspaceId);
        // A plain terminal has no name of its own; the host's folder name says more.
        return label === "Terminal" ? [] : [[entry.sessionId, label] as const];
      }))),
    [accountDiscovery.sessionInventories],
  );
  const panelUnsettled = !phoneHome && panelHostId === null ? phoneBots.unsettled : null;
  const setupHost = pickSetupHost(panelHostId, phoneSupervisor.machines);
  // The supervisor runs on a computer this device cannot read yet: it is waited for, not set up again.
  const panelAway = panelHostId === null && setupHost.kind === "none" && supervisorHeld(phoneSupervisor.host, phoneSupervisor.machines);
  const panelState = useMemo<PanelState>(
    () => phoneBots.panelOverride ?? panelUnsettled ?? (panelAway ? { kind: "reconnecting" } : effectivePanelState(panelHostId, phonePanel.state, accountDiscovery.loading, panelHostName, panelSessionTitles)),
    [phoneBots.panelOverride, panelUnsettled, panelAway, panelHostId, phonePanel.state, accountDiscovery.loading, panelHostName, panelSessionTitles],
  );
  const onlineAccountMachines = accountDiscovery.machines.filter((m) => m.online);
  const panelComputerLabel =
    setupHost.kind === "host"
      ? setupHost.label
      : onlineAccountMachines.length === 1
        ? onlineAccountMachines[0].displayName
        : undefined;
  // "Turn on" starts the hub through the real route (`POST /api/v1/supervisor/start`) on the
  // host that would run it; with no single candidate it says so instead of pretending.
  const panelTurnOn = async (): Promise<PanelActionResult> => {
    if (panelHostId !== null) return phonePanel.actions.turnOn();
    if (setupHost.kind !== "host") {
      return { ok: false, stale: false, message: setupHost.kind === "none" ? NO_HUB_HOST_MESSAGE : SEVERAL_HUB_HOSTS_MESSAGE };
    }
    const result = await phoneSupervisor.startHub(setupHost.machineId);
    return result.kind === "ok" ? { ok: true } : { ok: false, stale: false, message: userFacingError(result, { lead: "Couldn't turn on the supervisor." }), code: result.code };
  };
  // The account supervisor lease. The wide remote shows the archived goals to adopt and the
  // connector warnings above the panel; the phone screen is only the chat, so there
  // the same news (and the archived goals to adopt) arrives as supervisor messages.
  // Lease news is about the computers that host the shown bot.
  const leaseSupervisor = phoneBots.routed
    ? {
        ...phoneSupervisor,
        machines: phoneBots.chatMachines.slice(),
        host: phoneSupervisor.host?.machineId === phoneBots.servingId ? phoneSupervisor.host : null,
      }
    : phoneSupervisor;
  const panelLease = phoneHome ? null : supervisorLeaseCards(leaseSupervisor, false);
  const [decisionGoneAtMs, setDecisionGoneAtMs] = useState<number | null>(null);
  const phoneLeaseNotices = phoneHome ? supervisorLeaseNotices(leaseSupervisor) : [];
  const botSwitcher = phoneBots.view && phoneBots.bot && phoneBots.directory ? (
    <BotSwitcher
      view={phoneBots.view}
      shownId={phoneBots.bot.id}
      directory={phoneBots.directory}
      onChanged={phoneBots.reload}
      here={phoneBots.here}
      touch
    />
  ) : null;
  // Lease news replaces the setup card, but archived goals alone do not say why there is nobody
  // to talk to: without this line the screen has no message box and no reason for it.
  if (panelState.kind === "ready" && panelHostId === null && setupHost.kind === "none" &&
    phoneLeaseNotices.length > 0 && !phoneLeaseNotices.some((notice) => notice.tone === "warning")) {
    phoneLeaseNotices.push({
      key: "no-supervisor-host",
      tone: "warning",
      body: <p data-testid="supervisor-no-host" className="text-phone-body text-chat-foreground">{NO_HUB_HOST_MESSAGE}</p>,
    });
  }
  if (phoneHome && decisionGoneAtMs !== null) {
    phoneLeaseNotices.push({
      key: `decision-gone:${decisionGoneAtMs}`,
      body: <p className="text-phone-body text-chat-foreground">The decision you opened isn't waiting anymore. It was answered, or its session ended.</p>,
    });
  }
  // Mirror Direct or Account credentials to the native mobile bridge for CarPlay and Android Auto.
  const carCredentials: CarCredentials | null = useMemo(() => {
    if (accountHostBaseUrl === null && activeHost && token) {
      return {
        mode: "direct",
        baseUrl: transportBaseUrl,
        token,
        label: activeHost.name,
      };
    }
    if (accountSessionToken && relayUrl) {
      return {
        mode: "account",
        accountOrigin: getStoredAccountTokenOrigin() || relayUrl,
        relayOrigin: relayUrl,
        accountSessionToken,
        installationId: getOrCreateInstallationId(),
        holderMachineId: phoneBots.chatHolderId ?? phoneSupervisor.host?.machineId ?? null,
        botId: phoneBots.bot?.id ?? null,
        machines: accountDiscovery.machines.map((machine) => ({
          machineId: machine.machineId,
          machineRecordId: machine.machineRecordId,
          displayName: machine.displayName,
          enrollmentEpoch: String(machine.enrollmentEpoch),
          attachPublicKey: machine.attachPublicKey,
          relayOrigin: machine.relayOrigin || null,
          homeRelayOrigin: machine.homeOrigin ?? null,
          online: machine.online,
        })),
      };
    }
    return null;
  }, [
    accountDiscovery.machines,
    accountHostBaseUrl,
    accountSessionToken,
    activeHost,
    phoneBots.bot?.id,
    phoneBots.chatHolderId,
    phoneSupervisor.host?.machineId,
    relayUrl,
    token,
    transportBaseUrl,
  ]);
  const carCredentialsKey = useMemo(
    () => (carCredentials ? JSON.stringify(carCredentials) : null),
    [carCredentials],
  );
  useEffect(() => {
    if (carCredentialsKey) {
      syncCarCredentials(JSON.parse(carCredentialsKey) as CarCredentials);
    } else {
      clearCarCredentials();
    }
  }, [carCredentialsKey]);

  // The phone's call entry: the same overlay as the desktop, carried by the host's own signed
  // fetch and Live Voice V2 audio transport (with native mobile Bluetooth/background audio).
  const phoneCallHost = !phoneBots.routed || phoneSupervisor.host?.machineId === phoneBots.servingId ? phoneSupervisor.host : null;
  const phoneCallHostId = phoneCallHost?.machineId ?? null;
  const phoneCallFetch = phoneCallHost ? phoneBots.fetchFor(phoneCallHost.machineId) : null;
  const openPhoneCallLiveWs = useCallback(
    async (path: string): Promise<WebSocket | TunnelWebSocket> => {
      if (!phoneCallHostId) throw new Error("No supervisor host is connected.");
      const active = resumeConnectionRef.current;
      const link =
        active && !active.isClosed && active.machine.machineId === phoneCallHostId
          ? { transport: active.transport, deviceToken: active.deviceToken }
          : accountDiscoveryRef.current.peekConnection(phoneCallHostId);
      if (link && !link.transport.isClosed) {
        return link.transport.openWebSocket(path, { Authorization: `Bearer ${link.deviceToken}` });
      }
      const machine = accountDiscoveryRef.current.machines.find((entry) => entry.machineId === phoneCallHostId);
      const acctToken = accountSessionTokenRef.current;
      if (machine && link?.deviceToken && acctToken) {
        return openAccountWebSocket({
          relayUrl,
          accountSessionToken: acctToken,
          machine,
          deviceToken: link.deviceToken,
          pathAndQuery: path,
        });
      }
      throw new Error("Supervisor host tunnel is not open.");
    },
    [phoneCallHostId, relayUrl],
  );
  const phoneCallLivePort = useMemo(
    () =>
      phoneCallFetch
        ? mobileNativeLiveVoicePort(remoteLiveVoicePort(phoneCallFetch, openPhoneCallLiveWs))
        : null,
    [openPhoneCallLiveWs, phoneCallFetch],
  );
  const phoneCallPort = useMemo(() => {
    if (!phoneCallFetch) return null;
    const voicePort = remoteVoicePort(phoneCallFetch);
    return phoneCallLivePort ? attachLiveVoicePort(voicePort, phoneCallLivePort) : voicePort;
  }, [phoneCallFetch, phoneCallLivePort]);
  const phoneCall =
    phoneCallHost && phoneCallHost.client && phoneCallPort
      ? {
          port: phoneCallPort,
          view: phoneCallHost.view,
          client: phoneCallHost.client,
          projectId: phoneCallHost.view.projects[0]?.projectId ?? null,
        }
      : null;
  const phoneOrchestration = phoneCallHost?.client
    ? {
        client: phoneCallHost.client,
        changed: phoneCallHost.view,
        messengers: phoneSupervisor.machines.find((machine) => machine.machineId === phoneCallHost.machineId)?.snapshot?.hub.messengers,
      }
    : null;
  // The events socket above runs only for the active connection; every other reachable machine
  // gets its own, so supervisor and sidebar changes reach a home that opened no worktree.
  const openMachineEvents = useCallback(
    (machine: AccountMachineView, deviceToken: string, control: { isAlive: () => boolean; onTunnel: (closeTunnel: () => void) => void }) =>
      openAccountWebSocket({ relayUrl, accountSessionToken: accountSessionToken ?? "", machine, deviceToken, pathAndQuery: "/api/v1/events", ...control }),
    [relayUrl, accountSessionToken],
  );
  useMachineEventSockets({
    enabled: supervisorFeedEnabled && Boolean(accountSessionToken),
    machines: accountDiscovery.machines,
    linkFor: accountDiscovery.peekConnection,
    skip: activeTunnelConnection && !activeTunnelConnection.isClosed ? activeTunnelConnection.machine.machineId : null,
    open: openMachineEvents,
    bus: supervisorBus,
    // Enabled only without a plan-limit notice, so the notice this sets closes every socket.
    onPlanLimit: handlePlanLimit,
  });
  /* A relay drops an idle tunnel (about 2 minutes) and a suspended phone can come back to a
     socket that died silently. Coming back to the foreground or back online probes the active
     tunnel and replaces a dead one before the user's next action meets STREAM_CLOSED. */
  const [tunnelResume, setTunnelResume] = useState<"idle" | "reconnecting" | "failed">("idle");
  /** Why the last reconnect failed; the strip words it and picks the one action that can help. */
  const [tunnelResumeFailure, setTunnelResumeFailure] = useState<ReconnectFailure | null>(null);
  const tunnelResumeInFlightRef = useRef(false);
  const resumeTunnel = useCallback(async (force: boolean) => {
    const current = activeTunnelConnection;
    if (!current || !accountSessionToken || tunnelResumeInFlightRef.current) return;
    if (typeof document !== "undefined" && document.visibilityState === "hidden") return;
    const selection = accountSelectionGenerationRef.current;
    const stillCurrent = () => resumeConnectionRef.current === current &&
      accountSelectionGenerationRef.current === selection && continuityOriginRef.current === relayUrl &&
      accountSessionTokenRef.current === accountSessionToken;
    tunnelResumeInFlightRef.current = true;
    try {
      let alive = !current.isClosed;
      if (alive && !force) {
        // The probe carries its own deadline on the shared, serial request queue. A failure that
        // reached the wire closes the transport; a probe that only waited behind a slow request
        // leaves it open, and a healthy tunnel must not be replaced for that.
        alive = await current.transport
          .fetchLike("/api/v1/health", {
            headers: { Authorization: `Bearer ${current.deviceToken}` },
            timeoutMs: TUNNEL_PROBE_TIMEOUT_MS,
          })
          .then(() => true, () => !current.isClosed);
      }
      recordDeviceDiagnostic("tunnel_resume_probe", { code: force ? "FORCED" : alive ? "ALIVE" : "DEAD" });
      if (!stillCurrent() || (alive && !force)) return;
      setTunnelResume("reconnecting");
      setTunnelResumeFailure(null);
      const machineId = current.machine.machineId;
      const outcome = await accountDiscoveryRef.current.acquireConnectionDetailed(machineId, { force });
      if (!stillCurrent()) {
        if (outcome.ok) outcome.connection.close();
        setTunnelResume("idle");
        setTunnelResumeFailure(null);
        return;
      }
      if (!outcome.ok) {
        recordDeviceDiagnostic("tunnel_resume_probe", { code: outcome.code });
        setTunnelResumeFailure(outcome);
        setTunnelResume("failed");
        return;
      }
      const conn = outcome.connection;
      if (conn.machine.machineId !== machineId) {
        conn.close();
        setTunnelResumeFailure({ ok: false, code: "MISSING_MACHINE", message: userFacingError({ code: "NOT_FOUND" }) });
        setTunnelResume("failed");
        return;
      }
      const replacement = createAccountConnection({
        relayUrl,
        accountSessionToken,
        machine: conn.machine,
        deviceToken: conn.deviceToken,
        httpTransport: conn.transport,
        httpClose: conn.close,
      });
      // Replacing this transport is not a desktop focus change. Compare the new
      // machine snapshot with the last desktop focus seen on this same login.
      const last = lastFollowedRef.current;
      if (last?.connection === current) lastFollowedRef.current = { connection: replacement, key: last.key };
      if (restoredFocusBaseline.current === current || (last?.connection !== current && independentSessionRef.current)) {
        restoredFocusBaseline.current = replacement;
      }
      setActiveTunnelConnection(replacement);
      setToken(conn.deviceToken);
      // A takeover the lost connection never got an answer to is still the person's.
      setTerminalRetry((current) => ({ ...current, generation: current.generation + 1 }));
      setTunnelResumeFailure(null);
      setTunnelResume("idle");
    } finally {
      tunnelResumeInFlightRef.current = false;
    }
  }, [activeTunnelConnection, accountSessionToken, relayUrl]);
  useEffect(() => {
    if (!activeTunnelConnection) {
      setTunnelResume("idle");
      return;
    }
    const onResume = () => void resumeTunnel(false);
    document.addEventListener("visibilitychange", onResume);
    window.addEventListener("online", onResume);
    return () => {
      document.removeEventListener("visibilitychange", onResume);
      window.removeEventListener("online", onResume);
    };
  }, [activeTunnelConnection, resumeTunnel]);
  const [browserOnline, setBrowserOnline] = useState(() => typeof navigator === "undefined" || navigator.onLine !== false);
  useEffect(() => {
    const update = () => setBrowserOnline(navigator.onLine !== false);
    window.addEventListener("online", update);
    window.addEventListener("offline", update);
    return () => {
      window.removeEventListener("online", update);
      window.removeEventListener("offline", update);
    };
  }, []);
  const tunnelAutoRetryAttemptRef = useRef(0);
  useEffect(() => {
    if (tunnelResume === "idle" || !activeTunnelConnection) {
      tunnelAutoRetryAttemptRef.current = 0;
      return;
    }
    if (tunnelResume !== "failed" || !tunnelResumeFailure || !browserOnline) return;
    const code = tunnelResumeFailure.code;
    if (code !== "MACHINE_OFFLINE" && code !== "TRANSPORT_ERROR" && code !== "RATE_LIMITED") return;
    const delayMs = tunnelAutoRetryDelayMs(tunnelAutoRetryAttemptRef.current, tunnelResumeFailure.retryAfterSeconds);
    const machineId = activeTunnelConnection.machine.machineId;
    const timer = setTimeout(() => {
      if (tunnelResumeInFlightRef.current) return;
      if (typeof document !== "undefined" && document.visibilityState === "hidden") return;
      tunnelAutoRetryAttemptRef.current = Math.min(tunnelAutoRetryAttemptRef.current + 1, 6);
      if (code === "MACHINE_OFFLINE") void accountDiscoveryRef.current.retryMachine(machineId);
      void resumeTunnel(true);
    }, delayMs);
    return () => clearTimeout(timer);
  }, [activeTunnelConnection, browserOnline, resumeTunnel, tunnelResume, tunnelResumeFailure]);
  const [eventsDownLong, setEventsDownLong] = useState(false);
  useEffect(() => {
    if (eventsDownSince === null) {
      setEventsDownLong(false);
      return;
    }
    const timer = setTimeout(() => setEventsDownLong(true), CONNECTION_STRIP_DELAY_MS);
    return () => clearTimeout(timer);
  }, [eventsDownSince]);
  const connectionHealth: "connected" | "reconnecting" | "offline" = !browserOnline
    ? "offline"
    : tunnelResume !== "idle" || eventsDownLong || directRouteFailure !== null
      ? "reconnecting"
      : "connected";
  const connectionMachineName = activeTunnelConnection
    ? machineDisplayLabel(activeTunnelConnection.machine)
    : "your computer";
  /* Several failures can be known at once (a refused resume, a forced direct route that did not
     answer); the strip names the one with the highest precedence. A transient one waits out its
     grace so a blip never flashes; a stale or changed credential shows at once. */
  const rankedFailure = useMemo<ReconnectFailure | null>(() => {
    const known = [tunnelResume === "failed" ? tunnelResumeFailure : null, directRouteFailure]
      .filter((failure): failure is ReconnectFailure => failure !== null);
    const code = rankConnectionFailure(known.map((failure) => failure.code));
    return known.find((failure) => failure.code === code) ?? null;
  }, [directRouteFailure, tunnelResume, tunnelResumeFailure]);
  const [graceElapsedFor, setGraceElapsedFor] = useState<ReconnectFailure | null>(null);
  useEffect(() => {
    if (rankedFailure === null) return;
    const graceMs = connectionFailureGraceMs(rankedFailure.code);
    if (graceMs === 0) return;
    const timer = setTimeout(() => setGraceElapsedFor(rankedFailure), graceMs);
    return () => clearTimeout(timer);
  }, [rankedFailure]);
  const visibleFailure = rankedFailure !== null
    && (connectionFailureGraceMs(rankedFailure.code) === 0 || graceElapsedFor === rankedFailure)
    ? rankedFailure
    : null;
  /* A paired/direct link has no account outcome to report: its events socket retries automatically
     with capped backoff while the strip shows the reconnecting spinner. */
  const connectionStripModel = rankedFailure !== null && visibleFailure === null
    ? null
    : connectionStrip({
      health: connectionHealth,
      machineName: connectionMachineName,
      failure: visibleFailure,
      directLinkDown: !isAccountMode && eventsDownLong,
    });
  /* The user's explicit route choice, stored per host. Choosing the relay switches to it now;
     auto or direct re-runs the authenticated race. */
  const changeTransportPreference = (next: TransportPreference) => {
    setTransportPreference(setHostTransportPreference(hostId, next));
    setDirectRouteFailure(null);
    if (next === "relay") setTransport((current) => current.url === relayUrl ? current : relayEndpoint(relayUrl));
  };
  const runConnectionStripAction = (action: ReconnectAction) => {
    switch (action.kind) {
      case "sign-in": {
        // Signing in again after a key change is the user's decision to trust the machine anew:
        // the native direct-route pin must not keep refusing the key the next pairing proves.
        const keyChangedMachineId = activeTunnelConnection?.machine.machineId ?? activeHost?.machineId;
        if (visibleFailure?.code === "MACHINE_KEY_CHANGED" && keyChangedMachineId) {
          clearNativeMachineAttachPin(keyChangedMachineId);
        }
        handleSignOut();
        return;
      }
      case "retry-direct":
        setDirectRouteFailure(null);
        setRouteRaceAttempt((attempt) => attempt + 1);
        eventsReconnectRef.current?.();
        return;
      case "use-relay":
        changeTransportPreference("relay");
        return;
      default: {
        const unreachable: never = action;
        return unreachable;
      }
    }
  };
  const phoneBack = phoneNav.back;
  const phoneHomeLayerRef = useRef<EdgeSwipeUnderlay>(null);
  /** The worktree a phone tap is opening while its tunnel is acquired; shown at once on the Session screen. */
  const [phoneOpening, setPhoneOpening] = useState<string | null>(null);
  const openPhoneSessionRef = useRef<(option: AccountWorktreeOption) => void>(() => {});
  const mobileNewChatRef = useRef<() => void>(() => undefined);
  const openPanelSessionRef = useRef<(sessionRef: string) => void>(() => {});
  /* A pane the supervisor's computer opened for the owner (a continued History chat) opens once
     its computer lists it. */
  const openListedPaneRef = useRef<(sessionId: string) => boolean>(() => false);
  usePaneToOpen(
    accountDiscovery.accountOptions,
    (sessionId) => openListedPaneRef.current(sessionId),
    () => toast.info("The pane opened on its computer but is not in its list yet. Open it from that computer's sessions."),
  );
  const phoneSessionLost = phoneHome && phoneNav.screen.kind === "session" && !token && !initialAccountTarget && phoneOpening === null;
  // A selection backed out of on the Session screen ("Back to Worktrees") leaves no session to
  // show, so the screen returns to the home it came from.
  useEffect(() => {
    if (phoneSessionLost) phoneBack();
  }, [phoneBack, phoneSessionLost]);
  /* Edge swipe back on the Session screen, only where the app owns the left edge. */
  const [edgeSwipeHost] = useState(edgeSwipeHostSupported);
  const sessionScreenRef = useEdgeSwipeBack({
    enabled: phoneHome && edgeSwipeHost,
    onBack: () => phoneBack({ instant: true }),
    underlayRef: phoneHomeLayerRef,
  });
  const activeMachineInventory = activeTunnelConnection
    ? accountDiscovery.sessionInventories[activeTunnelConnection.machine.machineId] ?? null
    : null;
  const selectedInventory = activeTunnelConnection
    ? activeMachineInventory
    : directHostRows?.connection === directConnectionRef.current ? directHostRows.inventory : null;
  const selectedSessionEntry = effectiveSessionId === null
    ? undefined
    : selectedInventory?.entries.find((entry) => entry.sessionId === effectiveSessionId);
  const selectedSessionRestoring = selectedSessionEntry?.continuity?.state === "restoring";
  const selectedContinuityNotice = selectedSessionEntry
    ? paneContinuityNotice({
        continuity: selectedSessionEntry.continuity,
        lifecycle: selectedSessionEntry.running ? "working" : "exited",
      })
    : null;
  inventoryRef.current = activeMachineInventory;
  const selectedSessionEnded = selectedSessionEntry?.running === false && isPaneEnded(selectedSessionEntry.continuity);
  const canRetrySelectedPane = selectedSessionEnded && canRetryPane(selectedSessionEntry?.continuity) &&
    chatGateway?.capabilities.includes(PANE_CONTINUITY_CAPABILITY) === true;
  const retrySelectedPane = async (sessionId: string): Promise<void> => {
    if (paneRetryInFlightRef.current === sessionId) return;
    paneRetryInFlightRef.current = sessionId;
    setPaneRetry({ sessionId, pending: true, error: null });
    let error: PlainError | string | null = null;
    let settledId = sessionId;
    const retryLead = "Couldn't retry that terminal.";
    try {
      const path = `/api/v1/sessions/${encodeURIComponent(sessionId)}/restore`;
      const init = { method: "POST", headers: { Authorization: `Bearer ${token}` } };
      const response = activeTunnelConnection
        ? tunnelRawToResponse(await activeTunnelConnection.transport.fetchLike(path, init))
        : await remoteFetch(transportBaseUrl, path, init);
      if (!response.ok) {
        const body = (await response.json().catch(() => null)) as {
          error?: { code?: unknown; details?: unknown; message?: unknown };
        } | null;
        const code = typeof body?.error?.code === "string" ? body.error.code : null;
        const rawFailure = {
          code: code ?? undefined,
          status: response.status,
          message: typeof body?.error?.message === "string" ? body.error.message : `HTTP ${response.status}`,
        };
        if (code === "PANE_NOT_RESTORABLE" || code === "AGENT_SESSION_CONFLICT") {
          error = {
            text: paneRetryRefusal(code, body?.error?.details, userFacingError(rawFailure, { lead: retryLead })),
            detail: errorDetail(rawFailure),
          };
        } else {
          error = plainError(rawFailure, retryLead);
        }
      } else {
        await refreshWorkspaceRef.current();
      }
    } catch (failure) {
      error = plainError(failure, retryLead);
    } finally {
      settledId = paneRetryInFlightRef.current ?? sessionId;
      paneRetryInFlightRef.current = null;
    }
    setPaneRetry({ sessionId: settledId, pending: false, error });
  };
  /* An ended pane can be retried from any machine; its terminal stopped dialling, so remount it
     once the owner reports it running again. */
  const endedPaneRef = useRef<string | null>(null);
  useEffect(() => {
    if (selectedSessionEnded) {
      endedPaneRef.current = effectiveSessionId;
    } else if (selectedSessionEntry?.running && endedPaneRef.current === effectiveSessionId) {
      endedPaneRef.current = null;
      setTerminalRetry((current) => ({ ...current, generation: current.generation + 1, takeoverSessionId: null }));
    }
  }, [effectiveSessionId, selectedSessionEnded, selectedSessionEntry?.running]);

  /* The sidebar draws each machine's desktop-published model with the desktop's own view. */
  const directSidebarFetch = useMemo<SidebarFetch | null>(
    () =>
      !isAccountMode && token
        ? async (path, init) => {
            const response = await remoteFetch(transportBaseUrl, path, {
              ...init,
              headers: { ...init?.headers, Authorization: `Bearer ${token}` },
            });
            return { status: response.status, body: await response.text() };
          }
        : null,
    [isAccountMode, token, transportBaseUrl],
  );
  const sidebarSelection = model.context.workspaceId
    ? {
        workspaceId: model.context.workspaceId,
        worktreeSlug: model.context.worktreeSlug,
        ...(model.context.worktreePath ? { worktreePath: model.context.worktreePath } : {}),
      }
    : null;
  const directInventory = useMemo(
    () => (isAccountMode ? null : directSidebarInventory(model, selectedInventory)),
    [isAccountMode, model, selectedInventory],
  );
  const sidebarMachines = useRemoteSidebarMachines(
    isAccountMode
      ? {
          kind: "account",
          machines: accountDiscovery.machines,
          linkFor: (machineId) =>
            activeTunnelConnection && !activeTunnelConnection.isClosed && activeTunnelConnection.machine.machineId === machineId
              ? { transport: activeTunnelConnection.transport, deviceToken: activeTunnelConnection.deviceToken }
              : accountDiscovery.peekConnection(machineId),
          inventories: accountDiscovery.sessionInventories,
          statuses: accountDiscovery.machineStatuses,
          activeMachineId: activeTunnelConnection?.machine.machineId ?? null,
          bus: supervisorBus,
          selection: sidebarSelection,
        }
      : {
          kind: "direct",
          fetchLike: directSidebarFetch,
          platform: chatGateway?.platform,
          connectionId: `${transportBaseUrl}\u0000${token ?? ""}`,
          inventory: directInventory,
          bus: supervisorBus,
          selection: sidebarSelection,
        },
  );
  const sidebarSupervisors = useMemo(() => Object.fromEntries(phoneSupervisor.machines.flatMap((machine) =>
    machine.snapshot ? [[machine.machineId, { snapshot: machine.snapshot, now: phoneSupervisor.now }]] : [])),
  [phoneSupervisor.machines, phoneSupervisor.now]);
  // The pinned hub's panel snapshot carries the daemon's attention group for its own and every
  // paired machine's sessions; each machine's sidebar rows draw it, exactly as the desktop does.
  const sidebarAttention = useMemo(
    () => sidebarAttentionByMachine(
      sidebarMachines.map((machine) => machine.machineId),
      panelHostId,
      panelHostId && panelState.kind === "ready" ? panelState.snapshot.sessions ?? [] : null,
    ),
    [sidebarMachines, panelHostId, panelState],
  );
  const [sidebarRefreshKey, setSidebarRefreshKey] = useState(0);
  const sidebarSections = useRemoteSidebarModel({ machines: sidebarMachines, accountMode: isAccountMode, supervisors: sidebarSupervisors, attention: sidebarAttention, refreshKey: sidebarRefreshKey });
  sidebarSectionsRef.current = sidebarSections;

  /* Pane rows render from the model's tab strip, which is a snapshot taken when the model
     was built. Observations arrive afterwards, so the live inventory wins over the snapshot
     for the matching epoch: a pane must not be frozen on the state it was built with.
     An observation whose epoch contradicts the pane is never applied. */
  const paneTabsWithObservedActivity = (tabs: RemoteTerminalTabInfo[] | undefined) => {
    if (!tabs || tabs.length === 0) return tabs;
    const entries = activeMachineInventory?.entries ?? [];
    if (entries.length === 0) return tabs;
    return tabs.map((tab) => {
      const sessionId = tab.sessionId;
      if (!sessionId) return tab;
      const entry = entries.find((row) => row.sessionId === sessionId);
      if (!entry) return tab;
      const paneEpoch = tab.daemonEpoch === null || tab.daemonEpoch === undefined ? null : String(tab.daemonEpoch);
      const entryEpoch = entry.daemonEpoch ?? null;
      if (paneEpoch && entryEpoch && paneEpoch !== entryEpoch) return tab;
      // A row without an activity says nothing about it (a /sessions row never carries one), so the
      // snapshot stands; the learned row value is cleared at its source when the agent goes idle.
      const observed = entry.activityState ?? null;
      const snapshot = tab.activityState ?? null;
      const nextActivity = observed ?? snapshot;
      const nextExplicitIdle = nextActivity ? undefined : (entry.explicitIdle ?? tab.explicitIdle);
      const nextAgent = entry.agentType ?? tab.agentType;
      const nextEpoch = entryEpoch ?? tab.daemonEpoch;
      if (
        nextActivity === snapshot &&
        nextExplicitIdle === tab.explicitIdle &&
        nextAgent === tab.agentType &&
        nextEpoch === tab.daemonEpoch
      ) {
        return tab;
      }
      const { explicitIdle: _prevExplicitIdle, ...restTab } = tab;
      return {
        ...restTab,
        ...(nextActivity ? { activityState: nextActivity } : {}),
        ...(nextExplicitIdle ? { explicitIdle: true } : {}),
        ...(nextAgent ? { agentType: nextAgent } : {}),
        ...(nextEpoch !== undefined && nextEpoch !== null ? { daemonEpoch: nextEpoch } : {}),
      };
    });
  };

  const effectiveModel: RemoteWorkspaceModel = isAccountMode && accountDiscovery.accountOptions.length > 0
    ? {
        ...model,
        options: accountDiscovery.accountOptions,
        context: {
          ...model.context,
          terminalTabs: paneTabsWithObservedActivity(model.context.terminalTabs),
        },
      }
    : model;

  // A held pick is the pane on screen, whatever tab a desktop window has open.
  const activeObservedTab = effectiveModel.context.terminalTabs?.find((tab) =>
    heldPick ? tab.sessionId === heldPick.sessionId : tab.id === model.context.activeTabId,
  );
  // The pane's own agent first; a session no pane shows (an inventory row) or a pane published
  // without one still names its agent through the machine's session row.
  const activeChatSessionId =
    heldPick?.sessionId ?? activeObservedTab?.sessionId ?? model.context.activeTerminal?.sessionId ?? null;
  const listedChatSession = activeChatSessionId
    ? selectedInventory?.entries.find((entry) => entry.sessionId === activeChatSessionId)
    : undefined;
  // For a held pick the list decides as soon as it names the pane; the remembered agent only stands in.
  const chatAgentType = (heldPick
    ? listedChatSession ? listedChatSession.agentType : heldPick.agentType
    : activeObservedTab?.agentType ?? listedChatSession?.agentType) ?? null;
  const shownChatSessionId = activeChatSessionId === effectiveSessionId ? activeChatSessionId : null;
  // A pane launched here names the agent that was asked for, which no list has confirmed yet.
  if (shownChatSessionId !== null && chatAgentType && !launchPendingSessionsRef.current.has(shownChatSessionId)) {
    agentSessionsRef.current.add(shownChatSessionId);
  }
  /** The shown pane had an agent and names none now: chat text would run as a command or start
      another agent. The next list that names its agent ends this. */
  const paneLostAgent =
    !chatAgentType &&
    (Boolean(heldPick?.agentType) || (shownChatSessionId !== null && agentSessionsRef.current.has(shownChatSessionId)));
  const chatActivity = activeObservedTab?.activityState ?? (activeObservedTab?.explicitIdle ? "idle" : null);
  // The gateway's own capabilities answer is the exact value the route compares a target
  // against, so it wins for existing sessions; a freshly launched session prefers the epoch
  // returned by POST /api/v1/sessions so a lagging gateway cache never drops its first message.
  const sessionDaemonEpoch = effectiveSessionId
    ? sessionEpochs[effectiveSessionId] ?? sessionEpochsRef.current.get(effectiveSessionId) ?? null
    : null;
  const chatDaemonEpoch =
    (effectiveSessionId !== null && launchPendingSessionsRef.current.has(effectiveSessionId)
      ? sessionDaemonEpoch ?? chatGateway?.daemonEpoch
      : chatGateway?.daemonEpoch ?? sessionDaemonEpoch) ?? null;
  const chatAgentIsNative = referenceNativeKindIsNative(
    referenceNativeKindFromRegistryId(chatAgentType ?? ""),
  );
  const chatReferenceTarget = useMemo<ReferenceTargetRef | null>(() => {
    // The owner is the authority the gateway PUBLISHED, on the same instance lifetime as the
    // epoch. The workspace this UI happens to be showing is not a substitute: with no published
    // owner there is no target, and the lane reports unavailable instead of asserting one this
    // client invented. A changed owner is a different target key, so the lane resets and a
    // target that outlived its authority earns the same TARGET_EXPIRED a stale epoch earns.
    const referenceOwnerId = chatGateway?.referenceOwnerId ?? null;
    if (!effectiveSessionId || !referenceOwnerId || !chatDaemonEpoch) return null;
    return {
      target: {
        // The id the host publishes for itself, else its documented default. Never the machine
        // identity, which is a different value, and never another host's name.
        hostId: chatGateway?.referenceHostId ?? REFERENCE_CHAT_DEFAULT_HOST_ID,
        ownerId: referenceOwnerId,
        epoch: chatDaemonEpoch,
        backendSessionId: effectiveSessionId,
      },
      // Only the provider session the owning host published for this pane. Absent means unknown,
      // and the reader then binds the conversation by the host's own owner/source rules.
      ...(chatProviderSession !== null ? { providerSessionId: chatProviderSession } : {}),
    };
  }, [chatDaemonEpoch, chatGateway, chatProviderSession, effectiveSessionId]);
  const chatTargetKey = chatReferenceTarget === null ? null : referenceTargetKey(chatReferenceTarget);
  // The pane's own liveness signal, as the workspace mirror publishes it. Nothing here invents
  // a turn: a running pane simply offers Stop instead of Send.
  // Existing panes treat omitted activityState as idle; a freshly launched pane waits for an
  // explicit idle/done mark so its first message is never typed before the agent finishes starting.
  const chatIsRunning = chatActivity === "working" || chatPrompt !== null;
  // A freshly launched pane is settled once it is explicitly idle or done with no prompt open,
  // or once it has started working or opened an interactive prompt.
  const chatObservedIdle =
    activeObservedTab != null &&
    chatPrompt === null &&
    chatPromptKnown &&
    (chatActivity === "idle" || chatActivity === "done");
  if (
    effectiveSessionId !== null &&
    launchPendingSessionsRef.current.has(effectiveSessionId) &&
    (chatObservedIdle || chatActivity === "working" || chatPrompt !== null)
  ) {
    launchPendingSessionsRef.current.delete(effectiveSessionId);
  }
  useEffect(() => {
    if (activeTunnelConnection || !token) return;
    if (launchPendingSessionsRef.current.size === 0) return;
    const startedAt = Date.now();
    const timer = setInterval(() => {
      if (launchPendingSessionsRef.current.size === 0 || Date.now() - startedAt >= 30_000) {
        clearInterval(timer);
        return;
      }
      void refreshWorkspaceRef.current();
    }, 1_500);
    return () => clearInterval(timer);
  }, [activeTunnelConnection, chatObservedIdle, directLaunchPollNonce, token]);
  chatActivityRef.current = chatActivity;
  chatPromptRef.current = chatPrompt;
  chatPageRef.current = chatPage;
  chatDeltaCapableRef.current = chatGateway?.capabilities.includes(REFERENCE_HISTORY_DELTA_V1) === true;
  // Settings -> Chat (t3code activity-log.md): tool-row visibility and the announcement level are
  // device-local preferences; the remote surface reads the same ones the desktop pane does, so a
  // setting changed in Settings applies to both without a per-surface copy.
  const paneChatPreferences = usePaneChatPreferences();
  // t3code activity-log.md "Open an image": the lightbox saves or copies the bytes it shows. The
  // web client has no native save dialog, so the save is a download of the same URL and the copy
  // is the async clipboard, which is what a browser can hand another app.
  const chatImageActions = useMemo(() => imageActionHandlers(), []);
  // Read through refs so a poll closure never runs against a pane it was not started for.
  const chatTargetRef = useRef<ReferenceTargetRef | null>(null);
  chatTargetRef.current = chatReferenceTarget;

  const chatQueueCall = useCallback<SendQueueCall>(async (target, params, requestId) => {
    const bearer = chatTokenRef.current;
    if (!bearer) return { ok: false, code: "UNAUTHORIZED", message: CHAT_NO_SESSION_WARNING };
    // A launch prompt names its agent itself: the pane may not be detected yet.
    const sessionId = target.target.backendSessionId;
    const agentType = launchAgentsRef.current.get(sessionId)
      ?? (sessionId === chatSessionIdRef.current
        ? chatAgentTypeRef.current
        : modelRef.current.context.terminalTabs?.find((tab) => tab.sessionId === sessionId)?.agentType);
    return postChatMutation(
      chatBaseUrlRef.current,
      target.target.backendSessionId,
      bearer,
      "queue",
      {
        requestId,
        target: target.target,
        ...(target.providerSessionId != null ? { providerSessionId: target.providerSessionId } : {}),
        ...(agentType ? { registryId: canonicalReferenceRegistryId(agentType) } : {}),
        params,
      },
      undefined,
      chatTransportRef.current,
    );
  }, []);
  const { rows: chatQueued, run: runChatQueue } = useSendQueue({
    target: chatReferenceTarget,
    call: chatQueueCall,
    // Also outside the chat view and on an exited pane: an unknown or failed row must stay shown.
    enabled: chatGateway?.capabilities.includes(SEND_QUEUE_CAPABILITY) === true,
    pollMs: CHAT_QUEUE_POLL_MS,
    onMigrationRefused: () => setChatWarnings((prev) => withChatWarning(
      prev,
      "Couldn't move queued messages to that computer.",
    )),
  });
  // Every pane of this host with an on-device queue has it moved on connect, shown or not.
  const chatMigrationTargets: ReferenceTargetRef[] =
    chatGateway?.referenceOwnerId && chatGateway.daemonEpoch
      ? legacyFollowUpTargets({
          hostId: chatGateway.referenceHostId ?? REFERENCE_CHAT_DEFAULT_HOST_ID,
          ownerId: chatGateway.referenceOwnerId,
          epoch: chatGateway.daemonEpoch,
        })
      : [];
  // Rows of the open pane move through the lane above; this covers all the others.
  useLegacyFollowUpMigration({
    targets: chatMigrationTargets,
    call: chatQueueCall,
    enabled: chatGateway?.capabilities.includes(SEND_QUEUE_CAPABILITY) === true,
    onRefused: () => setChatWarnings((prev) => withChatWarning(
      prev,
      "Couldn't move queued messages to that computer.",
    )),
  });
  /** Says why nothing happened right above the message box, where the press was; the notes at the
      top of the conversation are off screen for a reader at its end. */
  const showChatRefusal = useCallback((message: string) => {
    setChatComposerNotice(message);
    setChatWarnings((prev) => withChatWarning(prev, message));
  }, []);
  const clearChatRefusals = useCallback((messages: readonly string[]) => {
    setChatComposerNotice((notice) => (notice !== null && messages.includes(notice) ? null : notice));
    setChatWarnings((prev) => (prev.some((warning) => messages.includes(warning))
      ? prev.filter((warning) => !messages.includes(warning))
      : prev));
  }, []);
  const chatQueueRefusalsRef = useRef(new Set<string>());
  /** Runs one queue request and says why when the host refuses it. */
  const requestChatQueue = useCallback(async (
    target: ReferenceTargetRef,
    params: SendQueueParams,
    requestId?: string,
  ) => {
    const reply = await runChatQueue(target, params, requestId);
    if (!reply.ok) {
      const refusal =
        reply.code === "FORBIDDEN"
          ? CHAT_VIEW_ONLY_WARNING
          : userFacingError(
              { code: reply.code },
              { lead: "Couldn't update the message queue." },
            );
      chatQueueRefusalsRef.current.add(refusal);
      if (chatTargetRef.current && sameReferenceTarget(chatTargetRef.current, target)) showChatRefusal(refusal);
      else setChatWarnings((prev) => withChatWarning(prev, refusal));
    } else {
      clearChatRefusals([...chatQueueRefusalsRef.current, SEND_QUEUE_UNSUPPORTED]);
      chatQueueRefusalsRef.current.clear();
    }
    return reply;
  }, [clearChatRefusals, runChatQueue, showChatRefusal]);
  /** Queues a new chat's first message; the host types it once the agent is first idle. */
  const deliverLaunchPrompt = useCallback((target: ReferenceTargetRef, agentType: HarnessId, text: string) => {
    const keepInComposer = () => {
      // No launch prompt is held in the host queue; unblock the composer so the person can send it.
      launchPendingSessionsRef.current.delete(target.target.backendSessionId);
      const current = referenceDrafts.read(target).text;
      if (current.length === 0) referenceDrafts.set(target, text);
      else if (!current.startsWith(text)) referenceDrafts.set(target, `${text}\n${current}`);
      if (chatTargetRef.current && sameReferenceTarget(chatTargetRef.current, target)) {
        setChatDraftText(referenceDrafts.read(target).text);
      }
    };
    // A host without a queue still starts the chat; the person sends the first message.
    if (chatGatewayRef.current?.capabilities.includes(SEND_QUEUE_CAPABILITY) !== true) {
      keepInComposer();
      setChatWarnings((prev) => withChatWarning(prev, SEND_QUEUE_UNSUPPORTED));
      return;
    }
    launchAgentsRef.current.set(target.target.backendSessionId, agentType);
    // Back in the composer only when the host certainly queued nothing: after an unknown
    // outcome the message may be queued, and sending it again would type it twice.
    void requestChatQueue(target, { action: "enqueue", text }).then((reply) => {
      if (queuedNothing(reply)) keepInComposer();
    });
  }, [requestChatQueue]);
  const chatSessionIdRef = useRef<string | null>(null);
  chatSessionIdRef.current = effectiveSessionId;
  const chatBaseUrlRef = useRef(transportBaseUrl);
  chatBaseUrlRef.current = transportBaseUrl;
  const chatTokenRef = useRef(token);
  chatTokenRef.current = token;
  const chatComputer: ChatLaneComputer | null = activeTunnelConnection && accountHostBaseUrl
    ? { kind: "account", machineId: activeTunnelConnection.machine.machineId }
    : e2eRelayOrigin && e2eMachineId && e2eEnrollmentEpoch && e2eMachineKey
      ? {
          kind: "relay",
          relayOrigin: e2eRelayOrigin,
          machineId: e2eMachineId,
          enrollmentEpoch: e2eEnrollmentEpoch,
          machineAttachPublicKey: e2eMachineKey,
        }
      : null;
  const chatComputerRef = useRef(chatComputer);
  chatComputerRef.current = chatComputer;
  const chatAgentTypeRef = useRef<string | null>(null);
  chatAgentTypeRef.current = chatAgentType;
  const chatStagedFilesRef = useRef<readonly ReferenceFileReceipt[]>([]);
  chatStagedFilesRef.current = chatStagedFiles;
  // A dispatched mention may already be in the PTY before its HTTP acknowledgement arrives.
  // Keep its bytes out of every cleanup path until all sends definitely refused it.
  const chatSubmittedFilesRef = useRef(new Map<string, {
    file: ReferenceFileReceipt;
    pending: number;
    retained: boolean;
  }>());
  /** The target the lane was last reset to: the owner of whatever the lane still holds. */
  const chatLaneTargetRef = useRef<ReferenceTargetRef | null>(null);
  /**
   * The base URL and bearer that reach the lane target's host. Refreshed only while the live
   * target IS the lane target (a live target always pairs with the current base and token), so
   * once another host's target replaces it, this still names the host that holds its files.
   */
  const chatLaneRouteRef = useRef<ChatLaneRoute>({ baseUrl: transportBaseUrl, token, computer: chatComputer });
  if (
    chatReferenceTarget !== null &&
    chatLaneTargetRef.current !== null &&
    sameReferenceTarget(chatReferenceTarget, chatLaneTargetRef.current)
  ) {
    chatLaneRouteRef.current = { baseUrl: transportBaseUrl, token, computer: chatComputer };
  }
  /** Aborted when the lane resets, so nothing started for one pane lands in another. */
  const chatLaneAbortRef = useRef(new AbortController());
  /**
   * Is this lane still the one `target` was started for? Asked after every await. The lane owner
   * decides: a target that is only briefly null (a new token or transport not yet re-answered)
   * resets nothing, so a request settling in that gap still belongs here. Only a DIFFERENT
   * target - live already, or bound by the lane - makes it someone else's. Starting a NEW request
   * still needs a live target, and checks `chatTargetRef` for that itself.
   */
  const chatTargetIsCurrent = useCallback((target: ReferenceTargetRef): boolean => {
    const owner = chatLaneTargetRef.current;
    const live = chatTargetRef.current;
    return (
      owner !== null &&
      sameReferenceTarget(target, owner) &&
      (live === null || sameReferenceTarget(target, live))
    );
  }, []);




  // The gateway's own identity: the daemon incarnation every reference-chat request must name,
  // and the host id it publishes. Both come from the one authenticated route that answers them on
  // every transport, so the chat lane is not tied to a single connection mode.
  const chatTransportRef = useRef<TunnelTransport | null>(activeTunnelConnection?.transport ?? null);
  chatTransportRef.current = activeTunnelConnection?.transport ?? null;

  /** Re-read the owning host's identity: a restarted daemon answers a new incarnation. */
  const refreshChatIdentity = useCallback(async () => {
    const bearer = chatTokenRef.current;
    if (!bearer) return;
    const baseUrl = chatBaseUrlRef.current;
    const identity = await readChatGatewayIdentity({
      baseUrl,
      token: bearer,
      transport: chatTransportRef.current,
    });
    if (identity !== null) setChatGatewayAnswer({ scope: chatGatewayScope(bearer, baseUrl), identity });
  }, []);

  /** A pasted terminal image is staged on the host this connection shows, over its own transport. */
  const uploadPastedTerminalImage = useMemo(() => {
    if (!token) return undefined;
    const fetchLike: SupervisorFetch = activeTunnelConnection
      ? tunnelSupervisorFetch(activeTunnelConnection.transport, activeTunnelConnection.deviceToken)
      : async (path, init) => {
          const response = await remoteFetch(transportBaseUrl, path, { ...init, headers: { ...init?.headers, Authorization: `Bearer ${token}` } });
          return { status: response.status, body: await response.text() };
        };
    return (image: Blob) => uploadTerminalImage(fetchLike, image);
  }, [activeTunnelConnection, token, transportBaseUrl]);

  const terminalCreateWebSocket = useMemo(() => {
    if (!activeTunnelConnection) {
      // A relay-paired host reached through its encrypted transport: the gateway terminal route
      // inside the tunnel, bearer in the tunnel instead of a socket ticket.
      if (!token || relayE2EBase === null || relayE2EBase !== transportBaseUrl) return undefined;
      const base = relayE2EBase;
      // The base is registered, so remoteOpenSocket answers with a tunnel socket.
      return (path: string) => remoteOpenSocket(base, path, token) as Promise<TunnelWebSocket>;
    }
    return async (path: string) => {
      let targetPath = path;
      if (!targetPath.includes("daemonEpoch=") && effectiveSessionId) {
        const epoch = await getSessionDaemonEpoch(effectiveSessionId);
        if (!epoch) {
          throw new SelectionFailure("EPOCH_UNKNOWN");
        }
        const sep = targetPath.includes("?") ? "&" : "?";
        targetPath = `${targetPath}${sep}daemonEpoch=${encodeURIComponent(epoch)}`;
      }
      return activeTunnelConnection.openWebSocket(targetPath);
    };
  }, [activeTunnelConnection, effectiveSessionId, getSessionDaemonEpoch, relayE2EBase, token, transportBaseUrl]);

  const activeTunnelMachineId = activeTunnelConnection?.machine.machineId ?? null;
  const sessionEpochsActiveMachine = activeTunnelMachineId;
  useEffect(() => {
    /* Epochs are keyed by session id only, so they must not survive a machine change:
       the same id on another machine is a different terminal. */
    sessionEpochsRef.current.clear();
    setSessionEpochs({});
  }, [sessionEpochsActiveMachine]);

  /* The incarnation the terminal attach names. A session picked from the Sessions sheet or the
     tab strip is often a desktop pane whose epoch no session-list read recorded yet; its pane row,
     the machine inventory and the gateway's own answer (the value the route compares against, as
     for chat) all carry it. Missing every one of those, the attach used to dead-end on
     "Connecting" with a Retry that could not help. */
  const terminalDaemonEpoch = effectiveSessionId
    ? sessionEpochs[effectiveSessionId] ??
      sessionEpochsRef.current.get(effectiveSessionId) ??
      (model.context.activeTerminal?.sessionId === effectiveSessionId ? model.context.daemonEpoch : undefined) ??
      model.context.terminalTabs?.find((tab) => tab.sessionId === effectiveSessionId)?.daemonEpoch ??
      activeMachineInventory?.entries.find((entry) => entry.sessionId === effectiveSessionId)?.daemonEpoch ??
      chatGateway?.daemonEpoch ??
      undefined
    : undefined;
  /** Asked by the terminal when it still has no epoch: look it up now (a Retry is a fresh ask). */
  const resolveTerminalEpoch = useCallback((sessionId: string) => {
    sessionEpochMissesRef.current.delete(sessionId);
    void getSessionDaemonEpoch(sessionId);
  }, [getSessionDaemonEpoch]);

  const noteMachineAgentState = useCallback((machineId: string, raw: unknown) => {
    const frame = parseMachineAgentStateFrame(raw);
    if (!frame || (frame.machineId && frame.machineId !== machineId)) return;
    noteSessionActivity(machineId, {
      sessionId: frame.sessionId,
      state: frame.state,
      ...(frame.explicitIdle ? { explicitIdle: true } : {}),
      source: "agent_state",
      machineId,
      daemonEpoch: frame.daemonEpoch,
      agentType: frame.agent,
      outcome: frame.outcome ?? null,
      kind: frame.kind ?? null,
    });
  }, [noteSessionActivity]);
  const handleMachineAgentStateFrame = useCallback((raw: string) => {
    if (!activeTunnelMachineId) return;
    const frame = parseMachineAgentStateFrame(raw);
    const knownEpoch =
      inventoryRef.current?.entries.find((entry) => entry.sessionId === frame?.sessionId)?.daemonEpoch ?? null;
    if (frame?.daemonEpoch && knownEpoch && frame.daemonEpoch !== knownEpoch) return;
    noteMachineAgentState(activeTunnelMachineId, raw);
  }, [activeTunnelMachineId, noteMachineAgentState]);
  handleMachineAgentStateFrameRef.current = handleMachineAgentStateFrame;
  // The home lists the sessions of every machine, also of those no open worktree connects to:
  // their states arrive on the machine's own events socket.
  const otherMachineIds = accountDiscovery.machines
    .map((machine) => machine.machineId)
    .filter((machineId) => machineId !== activeTunnelMachineId)
    .join("\n");
  useEffect(() => {
    if (!otherMachineIds) return;
    const stops = otherMachineIds.split("\n").map((machineId) =>
      supervisorBus.subscribe(machineId, (frame) => noteMachineAgentState(machineId, frame)));
    return () => stops.forEach((stop) => stop());
  }, [otherMachineIds, noteMachineAgentState, supervisorBus]);

  useEffect(() => {
    if (activeTunnelMachineId && effectiveSessionId) acknowledgeOutcome(activeTunnelMachineId, effectiveSessionId);
  }, [acknowledgeOutcome, activeTunnelMachineId, effectiveSessionId]);

  const acknowledgeChatOutcome = useCallback(async (target: ReferenceTargetRef, signal: AbortSignal) => {
    if (!token || signal.aborted) return;
    const sessionId = target.target.backendSessionId;
    const query = referenceChatReadQuery(target, "");
    const path = `/api/v1/reference-chat/${encodeURIComponent(sessionId)}/acknowledge-outcome?${query}`;
    const init = {
      method: "POST",
      headers: { Authorization: `Bearer ${token}` },
      signal,
    };
    const request = activeTunnelConnection
      ? activeTunnelConnection.transport.fetchLike(path, init)
      : remoteFetch(transportBaseUrl, path, init);
    await request.then((response) => {
      if (response.status < 200 || response.status >= 300) {
        throw new Error(`Outcome acknowledgement failed: ${response.status}`);
      }
    }).catch((error: unknown) => {
      if (!signal.aborted) console.warn("Could not acknowledge the agent outcome", { sessionId, error });
    });
  }, [activeTunnelConnection, token, transportBaseUrl]);

  useEffect(() => {
    const target = chatTargetRef.current;
    if (viewMode !== "chat" || !target) return;
    const controller = new AbortController();
    void acknowledgeChatOutcome(target, controller.signal);
    return () => controller.abort();
  }, [acknowledgeChatOutcome, chatTargetKey, viewMode]);

  useEffect(() => {
    // The identity belongs to the host that answered it: a new token or transport has none yet.
    setChatGatewayAnswer(null);
    if (!token) return;
    // Wait for E2E relay registration before probing capabilities on a relay-paired host so the
    // probe never hits the relay in plaintext before registerRelayE2E runs.
    if (!activeTunnelConnection && e2eHost !== null && relayE2EBase !== transportBaseUrl) return;
    const scope = chatGatewayScope(token, transportBaseUrl);
    const controller = new AbortController();
    let retryTimer: ReturnType<typeof setInterval> | null = null;
    let inFlight = false;
    let resolved = false;
    // Exponential backoff measured in 3s ticks: 1 -> 2 -> 4 -> 8 -> 10 (3s -> 30s), while
    // keeping a single setInterval so fake-interval tests advance the first 3s retry cleanly.
    let retryStepTicks = 1;
    let ticksRemaining = 0;
    let warned = false;
    const clearRetry = () => {
      if (retryTimer !== null) {
        clearInterval(retryTimer);
        retryTimer = null;
      }
    };
    const ensureRetry = () => {
      if (controller.signal.aborted || resolved) return;
      ticksRemaining = retryStepTicks;
      retryStepTicks = Math.min(10, retryStepTicks * 2);
      if (retryTimer !== null) return;
      if (typeof document !== "undefined" && document.hidden) return;
      retryTimer = setInterval(() => {
        if (controller.signal.aborted || resolved || inFlight) return;
        if (typeof document !== "undefined" && document.hidden) return;
        ticksRemaining = Math.max(0, ticksRemaining - 1);
        if (ticksRemaining === 0) void readIdentity();
      }, 3000);
    };
    // A transient capabilities failure answers null: it keeps the identity this lane already had,
    // says so, and backs off (3s -> 30s) until the host answers or the document becomes visible.
    const readIdentity = async () => {
      if (controller.signal.aborted || inFlight || resolved) return;
      if (typeof document !== "undefined" && document.hidden) return;
      inFlight = true;
      try {
        const identity = await readChatGatewayIdentity({
          baseUrl: transportBaseUrl,
          token,
          signal: controller.signal,
          transport: activeTunnelConnection?.transport,
        });
        if (controller.signal.aborted) return;
        if (identity !== null) {
          resolved = true;
          setChatGatewayAnswer({ scope, identity });
          clearRetry();
          retryStepTicks = 1;
          ticksRemaining = 0;
          if (warned) setChatWarnings((prev) => prev.filter((warning) => warning !== CHAT_UNAVAILABLE_WARNING));
          warned = false;
          return;
        }
        warned = true;
        setChatWarnings((prev) => withChatWarning(prev, CHAT_UNAVAILABLE_WARNING));
        ensureRetry();
      } finally {
        inFlight = false;
      }
    };
    const onVisibilityChange = () => {
      if (controller.signal.aborted || resolved) return;
      if (typeof document !== "undefined" && document.hidden) {
        clearRetry();
        return;
      }
      if (!inFlight && retryTimer === null) {
        retryStepTicks = 1;
        ticksRemaining = 0;
        void readIdentity();
      }
    };
    void readIdentity();
    if (typeof document !== "undefined") document.addEventListener("visibilitychange", onVisibilityChange);
    return () => {
      controller.abort();
      clearRetry();
      if (typeof document !== "undefined") document.removeEventListener("visibilitychange", onVisibilityChange);
    };
  }, [activeTunnelConnection, e2eHost, relayE2EBase, token, transportBaseUrl]);

  // The pane's own facts, from the host's session list: its daemon incarnation and the provider
  // session the host published for it. Absence is unknown; a disagreement between rows is
  // ambiguous, and both stay unknown rather than being guessed.
  useEffect(() => {
    setChatProviderSession(null);
    setChatSessionRows([]);
    setChatControlNotice(null);
    setContinuationBusy(false);
  }, [activeTunnelConnection, effectiveSessionId, token, transportBaseUrl]);
  // A refresh tick re-reads the same pane's rows without first forgetting its provider session, so
  // a rotated session (e.g. after /new) replaces the old one in place.
  useEffect(() => {
    if (!effectiveSessionId || !token) {
      return;
    }
    let cancelled = false;
    const controller = new AbortController();
    void fetchChatSessionRows({
      baseUrl: transportBaseUrl,
      token,
      tunnel: activeTunnelConnection,
      signal: controller.signal,
    })
      .then((rows) => {
        if (cancelled) return;
        const epoch = chatDaemonEpochFromRows(rows, effectiveSessionId);
        if (epoch !== null) {
          sessionEpochsRef.current.set(effectiveSessionId, epoch);
          setSessionEpochs((prev) =>
            prev[effectiveSessionId] === epoch ? prev : { ...prev, [effectiveSessionId]: epoch },
          );
        }
        setChatProviderSession((held) => nextChatProviderSession(rows, effectiveSessionId, held));
        setChatSessionRows(rows);
      })
      .catch(() => {
        /* the terminal path resolves the epoch for itself; this lane simply stays idle */
      });
    return () => {
      cancelled = true;
      controller.abort();
    };
  }, [activeTunnelConnection, chatSessionRowsTick, effectiveSessionId, token, transportBaseUrl]);

  /**
   * Runs `use` with a DELETE sender for the host `route` names. Leaving a relay host closes its
   * tunnel and the relay carries no plaintext, so a departed host is reached through a tunnel again.
   */
  const withReleaseChannel = useCallback(async <T,>(
    route: ChatLaneRoute,
    bearer: string,
    use: (release: (path: string) => Promise<boolean>) => Promise<T>,
  ): Promise<T | null> => {
    const overTunnel = (link: MachineLink) => use(async (path) => {
      const { status } = await link.transport.fetchLike(path, { method: "DELETE", headers: { Authorization: `Bearer ${link.deviceToken}` } });
      return status >= 200 && status < 300;
    });
    const { computer } = route;
    if (!computer || relayE2EFor(route.baseUrl)) {
      return use(async (path) =>
        (await remoteFetch(route.baseUrl, path, { method: "DELETE", headers: { Authorization: `Bearer ${bearer}` } })).ok);
    }
    if (computer.kind === "account") return overMachineLink(accountDiscoveryRef.current, computer.machineId, overTunnel);
    const tunnel = openRelayE2ETransport({ ...computer, attachKey: getOrCreateAttachKey(), bearer });
    try {
      return await overTunnel({ transport: tunnel, deviceToken: bearer });
    } finally {
      tunnel.close();
    }
  }, []);

  /**
   * Release files staged for a target and never sent, on the host `route` reaches. The route is
   * the owning pane's own, so this never depends on which pane is current by the time it runs.
   * Resolves to the ids the host confirmed it let go of.
   */
  const releaseStagedChatFiles = useCallback(
    async (
      target: ReferenceTargetRef,
      files: readonly ReferenceFileReceipt[],
      route: ChatLaneRoute,
    ): Promise<ReadonlySet<string>> => {
      const bearer = route.token;
      if (!bearer || files.length === 0) return new Set();
      const query = referenceChatReadQuery({ target: target.target }, canonicalReferenceRegistryId(chatAgentTypeRef.current ?? ""), undefined, null);
      const releaseEach = (release: (path: string) => Promise<boolean>) => Promise.all(
        files.map(async (file) => {
          const id = file.receipt.attachmentId;
          // Both departure and a late definite submit refusal reach this path. Read the owning
          // target's live queue, not the displayed rows (which a pane switch already cleared).
          if (heldChatFileIsReferenced(target, file)) return null;
          const path = `${referenceChatRoute(target.target.backendSessionId, `files/${encodeURIComponent(id)}`)}?${query}`;
          /* the host prunes what it was not told about on its own schedule */
          return (await release(path).catch(() => false)) ? id : null;
        }),
      );
      const answers = await withReleaseChannel(route, bearer, releaseEach).catch(() => null);
      return new Set((answers ?? []).filter((id): id is string => id !== null));
    },
    [withReleaseChannel],
  );

  /** The transcript side of the lane: what the pane's history and prompt said. */
  const clearChatTranscript = useCallback(() => {
    setChatMessages([]);
    setChatOlderMessages([]);
    setChatOlderLoading(false);
    setChatOlderFailed(false);
    setChatLoadedOlder(false);
    setChatPage(null);
    setChatOlderCursor(null);
    setChatHasOlder(false);
    chatLoadedOlderRef.current = false;
    chatNewestStartRef.current = null;
    chatNewestTurnsRef.current = [];
    chatOlderGenerationRef.current += 1;
    chatPromptGenerationRef.current += 1;
    setChatPrompt(null);
    setChatPromptKnown(false);
    chatPromptIdRef.current = null;
    chatPromptRevisionRef.current = null;
    setChatScreenRevision(null);
    setChatTypedAnswer(null);
    setChatPromptError(null);
    chatFenceRef.current = null;
    chatRetentionTruncatedRef.current = false;
  }, []);

  /** Everything that belongs to ONE pane: another target starts from a clean lane. */
  const resetChatLane = useCallback(() => {
    chatLaneAbortRef.current.abort();
    chatLaneAbortRef.current = new AbortController();
    payloadFlightRef.current = null;
    setLoadingPayloadRef(null);
    bindReferencePayloadRoute(null);
    const previous = chatLaneTargetRef.current;
    if (previous !== null) {
      const released = chatStagedFilesRef.current.filter(
        (file) => !chatSubmittedFilesRef.current.has(submittedFileKey(previous, file.receipt.attachmentId)),
      );
      // A released file no longer exists on the host: its mention leaves the pane's saved draft
      // with it, as removing the chip does, so returning to the pane never sends a dead mention.
      // A file the host did not confirm releasing is still staged there, and keeps its mention.
      void releaseStagedChatFiles(previous, released, chatLaneRouteRef.current).then((confirmed) => {
        const home = paneHome(previous);
        const draft = referenceDrafts.read(home).text;
        let stripped = draft;
        for (const file of released) {
          if (!confirmed.has(file.receipt.attachmentId)) continue;
          const path = referenceMentionPathOf(file.mentionText);
          if (path !== null) stripped = stripped.split(referenceMentionFor(path)).join("");
        }
        if (stripped === draft) return;
        referenceDrafts.set(home, stripped);
        if (chatTargetIsCurrent(home)) setChatDraftText(stripped);
      });
    }
    chatStagedFilesRef.current = [];
    clearChatTranscript();
    setChatWarnings([]);
    setChatComposerNotice(null);
    setChatDraftText("");
    setChatStagedFiles([]);
    setChatAttaching(false);
    setChatAttachError(null);
    setChatHeld([]);
    // A held row's send stays in flight across a pane switch, and its id is unique to the row: the
    // set is kept, so returning to the pane before it settles cannot send the same row twice.
  }, [chatTargetIsCurrent, clearChatTranscript, paneHome, releaseStagedChatFiles]);

  /* The draft and the held rows belong to the TARGET, not to this component instance: switching
     panes reads that target's own rows back, and never carries them across. */
  useEffect(() => {
    // A null target is a gap, not a departure: a new token or transport has no gateway answer
    // until the host re-answers, and the same pane usually comes right back. Leaving the lane
    // target in place means the files staged for it stay staged and its draft keeps their
    // mentions; only a DIFFERENT target replacing it releases them.
    if (chatReferenceTarget === null) return;
    const previous = chatLaneTargetRef.current;
    if (previous !== null && sameReferenceTarget(previous, chatReferenceTarget)) return;
    resetChatLane();
    chatLaneTargetRef.current = chatReferenceTarget;
    chatLaneRouteRef.current = { baseUrl: chatBaseUrlRef.current, token: chatTokenRef.current, computer: chatComputerRef.current };
    referenceDrafts.refresh(chatReferenceTarget);
    referenceQueues.refresh(chatReferenceTarget);
    setChatDraftText(referenceDrafts.read(chatReferenceTarget).text);
    setChatHeld([...referenceQueues.read(chatReferenceTarget)]);
    const pendingLaunch = pendingLaunchDeliveryRef.current;
    if (pendingLaunch?.sessionId === chatReferenceTarget.target.backendSessionId) {
      pendingLaunchDeliveryRef.current = null;
      deliverLaunchPrompt(chatReferenceTarget, pendingLaunch.agentType, pendingLaunch.text);
    }
    // Files the owning host still holds staged for this pane - an upload whose response was lost
    // to an abort, or a reload - come back into the lane, so they can be seen and released
    // instead of holding the per-turn slots until the host's TTL.
    const rehydrateTarget = chatReferenceTarget;
    const bearer = chatTokenRef.current;
    if (!bearer) return;
    const signal = chatLaneAbortRef.current.signal;
    const query = referenceChatReadQuery(
      { target: rehydrateTarget.target },
      canonicalReferenceRegistryId(chatAgentTypeRef.current ?? ""),
      undefined,
      null,
    );
    void remoteFetch(
      chatBaseUrlRef.current,
      `${referenceChatRoute(rehydrateTarget.target.backendSessionId, "files")}?${query}`,
      { headers: { Authorization: `Bearer ${bearer}` }, signal },
    )
      .then(async (response) => (response.ok ? response.json() : null))
      .then((raw: unknown) => {
        if (signal.aborted || !chatTargetIsCurrent(rehydrateTarget)) return;
        const listed = parseReferenceStagedFileList(raw, rehydrateTarget);
        if (listed.length === 0) return;
        const known = new Set(chatStagedFilesRef.current.map((file) => file.receipt.attachmentId));
        const fresh = listed.filter((file) =>
          !known.has(file.receipt.attachmentId) &&
          !chatSubmittedFilesRef.current.has(submittedFileKey(rehydrateTarget, file.receipt.attachmentId)),
        );
        if (fresh.length === 0) return;
        chatStagedFilesRef.current = [...chatStagedFilesRef.current, ...fresh];
        setChatStagedFiles((prev) => [
          ...prev,
          ...fresh.filter((file) => !prev.some((entry) => entry.receipt.attachmentId === file.receipt.attachmentId)),
        ]);
      })
      .catch(() => {
        /* the host prunes what the lane could not list on its own schedule */
      });
  }, [chatTargetKey, chatTargetIsCurrent, resetChatLane]);

  /* The newest page. A late answer for another generation is dropped, and an identity refusal
     clears the lane rather than browsing another transcript. The provider session the owning
     host published for this pane is part of the binding tuple, so learning it re-reads the page
     under the identity the route compares against instead of waiting for the next poll. */
  useEffect(() => {
    if (viewMode !== "chat") return;
    const target = chatReferenceTarget;
    const sessionId = effectiveSessionId;
    if (!target || !sessionId || !token) return;
    // The history route requires the pane's registry id; a pane with no agent has none, so the
    // read would only ever be refused. Say so once instead of polling into a refresh failure.
    if (!chatAgentType) {
      clearChatTranscript();
      setChatWarnings((prev) =>
        withChatWarning(
          prev.filter((warning) => warning !== CHAT_REFRESH_WARNING && warning !== CHAT_UNAVAILABLE_WARNING),
          chatNoReaderText(),
        ),
      );
      return;
    }
    const registryId = chatAgentType;
    const sync = historySyncRef.current ??= createReferenceHistorySync();
    sync.setDeltaEnabled(chatDeltaCapableRef.current);
    sync.bind(target);
    let cancelled = false;
    let pendingFollowUp: HistoryReadTicket | null = null;
    let activeTicket: HistoryReadTicket | null = null;
    const controller = new AbortController();
    let openingRefused = false;
    let lastAppliedPage: ReferenceHistoryPage | null = null;

    const readNewest = async (reason: HistoryReadReason, preset?: HistoryReadTicket): Promise<void> => {
      if (cancelled) return;
      if (!preset && reason === "poll" && typeof document !== "undefined" && document.hidden) return;
      sync.setDeltaEnabled(chatDeltaCapableRef.current);
      const ticket = preset ?? sync.begin(reason);
      if (!ticket) return;
      activeTicket = ticket;
      try {
        const body = await readChatHistory({
          baseUrl: transportBaseUrl,
          sessionId,
          token,
          target,
          registryId,
          limit: CHAT_HISTORY_PAGE_LIMIT,
          after: ticket.after,
          signal: controller.signal,
          transport: activeTunnelConnection?.transport,
        });
        if (cancelled) {
          sync.settle(ticket, { kind: "dropped" });
          return;
        }
        const liveTarget = chatTargetRef.current;
        if (liveTarget === null || referenceTargetKey(liveTarget) !== ticket.targetKey) {
          sync.settle(ticket, { kind: "dropped" });
          return;
        }
        const settled = sync.settle(ticket, body.kind === "page"
          ? { kind: "page", page: body.page, fingerprints: body.fingerprints }
          : body.kind === "delta"
            ? { kind: "delta", delta: body.delta }
            : { kind: "reset" });
        if (cancelled || settled.kind === "stale") return;
        if (settled.kind === "full") {
          await readNewest("full", settled.ticket);
          return;
        }
        if (settled.kind !== "page") {
          if (settled.followUp && !cancelled) await readNewest("frame", settled.followUp);
          return;
        }
        const read = {
          page: settled.page,
          fence: referenceHistoryFence(sessionId, target, settled.page.generation),
        };
        pendingFollowUp = settled.followUp;
        chatFenceRef.current = read.fence;
        chatPageRegistryRef.current = registryId;

        const start = read.page.cursor ?? null;
        const anchor = chatNewestStartRef.current;
        const cursorUnchanged =
          (start?.streamId ?? null) === (anchor?.streamId ?? null) &&
          (start?.offset ?? null) === (anchor?.offset ?? null);
        const hasPendingEcho =
          chatEchoBaselineRef.current.size > 0 ||
          chatMessagesRef.current.some((message) => message.id.startsWith("pending-"));
        const pageUnchanged =
          lastAppliedPage !== null &&
          cursorUnchanged &&
          !hasPendingEcho &&
          isSameChatHistoryPage(lastAppliedPage, read.page);

        if (!pageUnchanged) {
          lastAppliedPage = read.page;
          // An unchanged page keeps its object, so the disclosure derived from it is not recomputed.
          setChatPage((prev) => (isSameChatHistoryPage(prev, read.page) ? prev : read.page));
          const mapped = mapReferenceTurns(read.page);
          const previousTurns = chatNewestTurnsRef.current;
          chatNewestTurnsRef.current = mapped;
          // The window slid forward on the same stream: the turns it slid past join the end of the
          // older block, so the older pages stay and nothing goes missing between them. That holds
          // only while the new window still starts inside the old one; past that the gap is unknown.
          let slidOut: MobileChatMessageProps[] | null = null;
          if (
            chatLoadedOlderRef.current &&
            start !== null &&
            anchor !== null &&
            start.streamId === anchor.streamId &&
            start.offset > anchor.offset &&
            mapped.length > 0
          ) {
            const joinAt = chatSlideJoin(previousTurns, mapped);
            if (joinAt >= 0) slidOut = previousTurns.slice(0, joinAt);
          }
          if (slidOut !== null) {
            chatNewestStartRef.current = start;
            const absorbed = slidOut;
            if (absorbed.length > 0) setChatOlderMessages((prev) => [...prev, ...absorbed]);
          }
          const moved =
            slidOut === null &&
            (start === null || anchor === null || start.streamId !== anchor.streamId || start.offset !== anchor.offset);
          if (moved) {
            // an older read still out started from the old anchor: its page no longer joins this one
            chatOlderGenerationRef.current += 1;
            setChatOlderLoading(false);
          }
          if (chatLoadedOlderRef.current && moved) {
            chatLoadedOlderRef.current = false;
            setChatLoadedOlder(false);
            setChatOlderMessages([]);
            setChatOlderFailed(false);
          }
          if (!chatLoadedOlderRef.current) {
            chatNewestStartRef.current = start;
            setChatOlderCursor(read.page.cursor ?? null);
            setChatHasOlder(read.page.hasMore && read.page.cursor != null);
          }
          setChatMessages((prev) => {
            const pending = prev.filter((message) => message.id.startsWith("pending-"));
            // An echo retires only against a turn that is new since it was sent: an earlier turn with
            // the same words is not its delivery. A turn is new when its id was not on screen at send
            // time (the window may have slid the earlier one out) or when the count grew past the
            // baseline. Each new matching turn retires at most one echo.
            const spent = new Map<string, number>();
            const kept = pending.filter((echo) => {
              const words = referenceSentWords(echo.content);
              const key = `${echo.role}\u0000${words}`;
              const matching = mapped.filter((turn) => turn.role === echo.role && referenceSentWords(turn.content) === words);
              const baseline = chatEchoBaselineRef.current.get(echo.id) ?? { ids: new Set<string>(), count: 0 };
              const fresh = Math.max(
                matching.filter((turn) => !baseline.ids.has(turn.id)).length,
                matching.length - baseline.count,
              );
              const used = spent.get(key) ?? 0;
              if (fresh > used) {
                spent.set(key, used + 1);
                chatEchoBaselineRef.current.delete(echo.id);
                return false;
              }
              return true;
            });
            // A turn that reads the same as the one on screen keeps its object, so it is not redrawn.
            const previousById = new Map<string, MobileChatMessageProps>();
            for (const message of prev) previousById.set(message.id, message);
            const reused = mapped.map((turn) => {
              const previous = previousById.get(turn.id);
              return previous !== undefined && chatTurnSignature(previous) === chatTurnSignature(turn)
                ? previous
                : turn;
            });
            const { messages: capped, truncated } = capRetainedMessages([...reused, ...kept]);
            if (truncated) chatRetentionTruncatedRef.current = true;
            return capped.length === prev.length && capped.every((message, index) => message === prev[index])
              ? prev
              : capped;
          });
        }
        setChatWarnings((prev) => {
          // The page's own disclosure is drawn by the page banner from `chatPage`, which follows
          // every read; repeating it here would draw it twice and outlive the page that said it.
          const cleared = prev.filter(
            (warning) =>
              warning !== CHAT_REFRESH_WARNING &&
              warning !== CHAT_UNAVAILABLE_WARNING &&
              warning !== CHAT_NOT_STARTED_WARNING &&
              warning !== chatNoReaderText() &&
              warning !== CHAT_RETENTION_WARNING,
          );
          const next = chatRetentionTruncatedRef.current
            ? withChatWarning(cleared, CHAT_RETENTION_WARNING)
            : cleared;
          return next.length === prev.length && next.every((warning, index) => warning === prev[index]) ? prev : next;
        });
        if (pendingFollowUp && !cancelled) {
          const next = pendingFollowUp;
          pendingFollowUp = null;
          await readNewest("frame", next);
        }
      } catch (error) {
        if (cancelled) return;
        const ticket = activeTicket;
        if (ticket?.after && error instanceof ReferenceHistoryFetchError && error.code === "MALFORMED_RESPONSE") {
          const settled = sync.settle(ticket, { kind: "malformed" });
          if (settled.kind === "full" && !cancelled) {
            await readNewest("full", settled.ticket);
            return;
          }
        } else if (ticket) {
          const failed = sync.settle(ticket, { kind: "failed" });
          if (
            failed.kind === "idle" &&
            failed.followUp &&
            !(error instanceof ReferenceHistoryFetchError && referenceHistoryErrorIsIdentity(error.code))
          ) {
            await readNewest("frame", failed.followUp);
          }
        }
        if (error instanceof ReferenceHistoryFetchError && referenceHistoryErrorIsIdentity(error.code)) {
          sync.noteCleared();
          // A refusal is an answer, not permission to look somewhere else. A stale incarnation or
          // a superseded owner authority is the one refusal that can be repaired: re-read the
          // host's identity and let the next poll speak to the incarnation that is live now.
          // Everything else clears the lane.
          if (error.code === "TARGET_EXPIRED" || error.code === "FORBIDDEN") {
            await refreshChatIdentity();
            // the user may have moved to another pane while the identity was being re-read
            if (cancelled) return;
            // The pane's provider session may have rotated (e.g. /new): re-read its session rows
            // once per refusal; the poll cadence bounds how often that can happen.
            if (error.code === "TARGET_EXPIRED") setChatSessionRowsTick((tick) => tick + 1);
          }
          // Only what the pane's transcript said is withdrawn: the draft, held rows and staged
          // files are the user's own and stay. A changed target resets those through its key.
          // A pane with no conversation on record yet had nothing read to withdraw: the message just
          // sent into it and the question it asks before its first turn stay on screen.
          const notStarted = error.code === "NOT_FOUND" && chatFenceRef.current === null;
          if (!notStarted) clearChatTranscript();
          setChatWarnings([error.code === "NOT_FOUND" ? CHAT_NOT_STARTED_WARNING : CHAT_UNAVAILABLE_WARNING]);
          return;
        }
        // An agent that is still starting has not named its conversation, so beside another chat in
        // the same folder the host refuses to guess. The next poll reads it; only a second refusal shows.
        if (
          !openingRefused && chatFenceRef.current === null &&
          error instanceof ReferenceHistoryFetchError && error.code === "CONTROL_CONFLICT"
        ) {
          openingRefused = true;
          return;
        }
        setChatWarnings((prev) => withChatWarning(prev, CHAT_REFRESH_WARNING));
      }
    };

    void readNewest("poll");
    const timer = setInterval(() => {
      void readNewest("poll");
    }, 3000);
    const onVisible = () => {
      if (typeof document !== "undefined" && document.visibilityState === "visible") void readNewest("visibility");
    };
    chatHistoryPushRef.current = (raw: unknown) => {
      if (cancelled) return;
      sync.setDeltaEnabled(chatDeltaCapableRef.current);
      if (typeof document !== "undefined" && document.hidden) {
        if (sync.acceptsFrame(raw)) sync.noteDeferred();
        return;
      }
      const ticket = sync.onFrame(raw);
      if (ticket) void readNewest("frame", ticket);
    };
    chatHistoryReconnectRef.current = () => {
      if (!cancelled) void readNewest("reconnect");
    };
    document.addEventListener("visibilitychange", onVisible);
    return () => {
      cancelled = true;
      sync.invalidateFlight();
      chatHistoryPushRef.current = null;
      chatHistoryReconnectRef.current = null;
      controller.abort();
      clearInterval(timer);
      document.removeEventListener("visibilitychange", onVisible);
    };
  }, [chatAgentType, chatProviderSession, chatTargetKey, clearChatTranscript, effectiveSessionId, refreshChatIdentity, token, transportBaseUrl, viewMode]);

  /* The prompt the original pane waits on. A pane whose reader the reference does not have keeps
     no card: an unknown menu is answered in the terminal, never guessed from here. */
  useEffect(() => {
    if (viewMode !== "chat") return;
    const target = chatReferenceTarget;
    const sessionId = effectiveSessionId;
    if (!target || !sessionId || !token) return;
    if (!chatAgentType || !chatAgentIsNative) {
      chatPromptGenerationRef.current += 1;
      chatPromptIdRef.current = null;
      chatPromptRevisionRef.current = null;
      setChatPrompt(null);
      setChatScreenRevision(null);
      setChatPromptKnown(true);
      return;
    }
    let cancelled = false;
    let fetching = false;
    // A push that lands while a read is in flight: that read's answer may predate it.
    let pushedDuringRead = false;
    // Track the last prompt/screen revision acknowledged so unchanged 3s polls skip redundant POSTs.
    let lastAckKey: string | null = null;
    const controller = new AbortController();

    const readPrompt = async (source: "init" | "poll" | "push") => {
      if (cancelled || fetching) return;
      if (typeof document !== "undefined" && document.hidden) return;
      fetching = true;
      pushedDuringRead = false;
      try {
        const path = `${referenceChatRoute(sessionId, "prompt")}?${referenceChatReadQuery(target, chatAgentType)}`;
        const response = await remoteFetch(transportBaseUrl, path, {
          headers: { Authorization: `Bearer ${token}` },
          signal: controller.signal,
        });
        if (cancelled) return;
        if (!response.ok) {
          const code = await readChatErrorCode(response);
          if (code === "REQUEST_CONFLICT" || code === "UNSUPPORTED") {
            // The screen could not be reconstructed, so nothing may be answered from it: the
            // message box is held instead of being typed into a menu nobody read.
            setChatWarnings((prev) => withChatWarning(prev, CHAT_HELD_WARNING));
          }
          return;
        }
        const body: unknown = await response.json();
        if (cancelled || pushedDuringRead) return;
        const prompt = parseChatPrompt(body);
        const promptId = prompt?.id ?? null;
        const rawRevision = parseChatScreenRevision(body);
        const revision = prompt === null ? null : rawRevision;
        // The same occurrence on the same screen is the card already drawn; it is not replaced.
        const promptUnchanged =
          promptId === chatPromptIdRef.current &&
          revision === chatPromptRevisionRef.current &&
          (prompt === null || revision !== null);
        // Each card owns its picks, typed answer and error. The id names the card, not the screen:
        // a timer beside a waiting card changes the revision on every read.
        if (promptId !== chatPromptIdRef.current) {
          chatPromptGenerationRef.current += 1;
          setChatTypedAnswer(null);
          setChatPromptError(null);
        }
        chatPromptIdRef.current = promptId;
        chatPromptRevisionRef.current = revision;
        if (!promptUnchanged) setChatPrompt(prompt);
        setChatScreenRevision(revision);
        setChatPromptKnown(true);
        setChatWarnings((prev) => {
          const next = prev.filter((warning) => warning !== CHAT_HELD_WARNING);
          return next.length === prev.length ? prev : next;
        });
        // Acknowledge only when a new prompt/screen revision is observed or a push notified us of a
        // fresh screen event; unchanged 3s fallback polls must not POST acknowledge-outcome repeatedly.
        const ackKey = `${promptId ?? ""}|${rawRevision ?? ""}`;
        if (source === "push" || lastAckKey === null || ackKey !== lastAckKey) {
          await acknowledgeChatOutcome(target, controller.signal);
          if (!controller.signal.aborted) lastAckKey = ackKey;
        }
      } catch {
        /* a transient prompt read keeps the card the user is looking at */
      } finally {
        fetching = false;
        if (pushedDuringRead && !cancelled) void readPrompt("push");
      }
    };

    void readPrompt("init");
    const timer = setInterval(() => {
      void readPrompt("poll");
    }, 3000);
    // A card answered on another device closes here at once: the push drops a card the frame
    // says is gone, then the read confirms the screen. The 3s poll stays as the fallback.
    chatPromptPushRef.current = (change) => {
      if (cancelled || change.sessionId !== sessionId) return;
      if (chatPromptIdRef.current !== null && change.promptId !== chatPromptIdRef.current) {
        chatPromptGenerationRef.current += 1;
        chatPromptIdRef.current = null;
        chatPromptRevisionRef.current = null;
        setChatTypedAnswer(null);
        setChatPromptError(null);
        setChatPrompt(null);
        setChatScreenRevision(null);
      }
      if (fetching) pushedDuringRead = true;
      else void readPrompt("push");
    };
    return () => {
      cancelled = true;
      controller.abort();
      clearInterval(timer);
      chatPromptPushRef.current = null;
    };
  }, [acknowledgeChatOutcome, chatAgentIsNative, chatAgentType, chatPromptRefresh, chatProviderSession, chatTargetKey, effectiveSessionId, token, transportBaseUrl, viewMode]);

  /** One older page, on an explicit request only: nothing fetches backwards on its own. */
  const loadChatOlderPage = useCallback(async () => {
    const target = chatTargetRef.current;
    const sessionId = chatSessionIdRef.current;
    const bearer = chatTokenRef.current;
    const cursor = chatOlderCursor;
    if (!target || !sessionId || !bearer || cursor === null) return;
    const signal = chatLaneAbortRef.current.signal;
    const generation = chatOlderGenerationRef.current;
    const superseded = () => generation !== chatOlderGenerationRef.current;
    setChatOlderLoading(true);
    setChatOlderFailed(false);
    try {
      const read = await readChatHistory({
        baseUrl: chatBaseUrlRef.current,
        sessionId,
        token: bearer,
        target,
        registryId: chatAgentTypeRef.current ?? "",
        limit: CHAT_HISTORY_PAGE_LIMIT,
        cursor,
        signal,
      });
      // A page for a pane that is no longer current belongs to nobody on screen.
      if (signal.aborted || !chatTargetIsCurrent(target)) return;
      if (read.kind !== "page") {
        setChatOlderFailed(true);
        setChatWarnings((prev) => withChatWarning(prev, CHAT_OLDER_FAILED_WARNING));
        return;
      }
      // The newest page re-anchored while this read was out: its turns end before the old anchor
      // and would join the new page with a silent gap, so the chain restarts from the new anchor.
      if (superseded()) return;
      // A cursor only names a position while its stream is still the live one: a foreign one is
      // dropped rather than re-anchored, and the control then says there is no more to reach.
      // The stream is the one the newest page's cursor named, which this request carried.
      const nextCursor =
        read.page.cursor == null
          ? null
          : referenceHistoryCursorForStream(read.page.cursor, cursor.streamId);
      chatLoadedOlderRef.current = true;
      setChatLoadedOlder(true);
      setChatOlderCursor(nextCursor);
      setChatHasOlder(read.page.hasMore && nextCursor !== null);
      const mapped = mapReferenceTurns(read.page);
      setChatOlderMessages((prev) => [...mapped, ...prev]);
      // The oldest page a capped tail window holds is not the conversation's start: say so.
      const disclosed = referenceHistoryNotice(read.page);
      setChatWarnings((prev) => {
        const cleared = prev.filter((warning) => warning !== CHAT_OLDER_FAILED_WARNING);
        return disclosed === null ? cleared : withChatWarning(cleared, disclosed);
      });
    } catch {
      if (signal.aborted || !chatTargetIsCurrent(target) || superseded()) return;
      setChatOlderFailed(true);
      setChatWarnings((prev) => withChatWarning(prev, CHAT_OLDER_FAILED_WARNING));
    } finally {
      // A target change aborts the lane and a re-anchor bumps the generation: both clear the flag
      // themselves. A target that is only briefly null does neither, so this read clears it.
      if (!signal.aborted && !superseded()) setChatOlderLoading(false);
    }
  }, [chatOlderCursor, chatTargetIsCurrent]);

  /**
   * One mutation, as the frozen envelope carries it: target, request id, payload.
   *
   * The target echoes the gateway's published owner and epoch rather than anything this client
   * decided, so a mutation whose authority moved is refused TARGET_EXPIRED on the same path an
   * epoch change is - never re-attributed to another owner.
   */
  const chatMutationBody = useCallback(
    (target: ReferenceTargetRef, params: unknown) => ({
      requestId: newChatRequestId(),
      target: target.target,
      ...(chatAgentTypeRef.current ? { registryId: canonicalReferenceRegistryId(chatAgentTypeRef.current) } : {}),
      params,
    }),
    [],
  );

  /**
   * Send one message into the original pane. The echo is the user's own words — never an
   * assistant turn — and a send that was not accepted puts the text back in the box.
   */
  const sendChatMessage = useCallback(
    async (rawText: string, heldId?: string, fromBox = true): Promise<boolean> => {
      const target = chatTargetRef.current;
      const sessionId = chatSessionIdRef.current;
      const bearer = chatTokenRef.current;
      const text = rawText.trim();
      if (!text) return false;
      if (!target || !sessionId || !bearer) {
        showChatRefusal(CHAT_NO_SESSION_WARNING);
        return false;
      }
      if (text.length > REFERENCE_SUBMIT_MAX_CHARS) {
        showChatRefusal(CHAT_SUBMIT_TOO_LONG_WARNING);
        return false;
      }
      if (heldId !== undefined) {
        if (chatHeldSendingRef.current.has(heldId)) return false;
        chatHeldSendingRef.current.add(heldId);
        setChatHeldSendingIds([...chatHeldSendingRef.current]);
      }
      unusedLaunchedChatsRef.current.delete(sessionId);
      const endHeldSend = (): void => {
        if (heldId === undefined || !chatHeldSendingRef.current.delete(heldId)) return;
        setChatHeldSendingIds([...chatHeldSendingRef.current]);
      };
      // One id for the echo and the POST.
      const requestId = newChatRequestId();
      setChatControlNotice((prev) => (prev?.status === "applied" ? null : prev));
      const pending: MobileChatMessageProps = {
        id: `pending-${requestId}`,
        role: "user",
        content: text,
        timestamp: Date.now(),
      };
      setChatMessages((prev) => {
        const matching = prev.filter(
          (message) =>
            !message.id.startsWith("pending-") &&
            message.role === "user" &&
            referenceSentWords(message.content) === referenceSentWords(text),
        );
        chatEchoBaselineRef.current.set(pending.id, {
          ids: new Set(matching.map((message) => message.id)),
          count: matching.length,
        });
        return [...prev, pending];
      });
      const payload: ReferenceSubmitPayload = { text, attachmentIds: [], origin: "chat" };
      const route: ChatLaneRoute = { baseUrl: chatBaseUrlRef.current, token: bearer, computer: chatComputerRef.current };
      const mentioned = (entry: ReferenceFileReceipt): boolean => {
        const path = referenceMentionPathOf(entry.mentionText);
        return path !== null && text.includes(referenceMentionFor(path).trimEnd());
      };
      const submitted = new Map<string, ReferenceFileReceipt>();
      for (const file of chatStagedFilesRef.current) {
        if (mentioned(file)) submitted.set(submittedFileKey(target, file.receipt.attachmentId), file);
      }
      for (const [key, entry] of chatSubmittedFilesRef.current) {
        if (key === submittedFileKey(target, entry.file.receipt.attachmentId) && mentioned(entry.file)) {
          submitted.set(key, entry.file);
        }
      }
      for (const [key, file] of submitted) {
        const entry = chatSubmittedFilesRef.current.get(key) ?? { file, pending: 0, retained: false };
        entry.pending += 1;
        chatSubmittedFilesRef.current.set(key, entry);
      }
      const outcome = await postChatMutation(
        route.baseUrl,
        sessionId,
        bearer,
        "submit",
        {
          requestId,
          target: target.target,
          ...(chatAgentTypeRef.current ? { registryId: canonicalReferenceRegistryId(chatAgentTypeRef.current) } : {}),
          params: payload,
        },
        undefined,
        chatTransportRef.current,
      );
      // The pane may have been replaced while the request was out: what it holds is there now.
      const home = paneHome(target);
      const stillCurrent = home === target
        ? chatTargetIsCurrent(target)
        : chatTargetRef.current?.target.backendSessionId === home.target.backendSessionId;
      const unsent: ReferenceFileReceipt[] = [];
      for (const [key] of submitted) {
        const entry = chatSubmittedFilesRef.current.get(key);
        if (!entry) continue;
        entry.pending -= 1;
        entry.retained ||= outcome.ok || referenceIsOutcomeUnknown(outcome.code);
        if (entry.pending === 0 && !entry.retained) {
          chatSubmittedFilesRef.current.delete(key);
          unsent.push(entry.file);
        }
      }
      if (!stillCurrent || home !== target) void releaseStagedChatFiles(target, unsent, route).then((confirmed) => {
        let draft = referenceDrafts.read(home).text;
        for (const file of unsent) {
          if (!confirmed.has(file.receipt.attachmentId)) continue;
          const path = referenceMentionPathOf(file.mentionText);
          if (path !== null) draft = draft.split(referenceMentionFor(path)).join("");
        }
        referenceDrafts.set(home, draft);
        if (chatTargetIsCurrent(home)) setChatDraftText(draft);
      });
      else if (unsent.length > 0) {
        const known = new Set(chatStagedFilesRef.current.map((file) => file.receipt.attachmentId));
        const restored = unsent.filter((file) => !known.has(file.receipt.attachmentId));
        chatStagedFilesRef.current = [...chatStagedFilesRef.current, ...restored];
        setChatStagedFiles((prev) => [...prev, ...restored]);
      }
      if (outcome.ok) {
        // Accepted is delivered: the echo stops saying Sending even when no transcript read
        // follows (a pane without a history reader never retires it against a turn), and even when
        // the person switched sessions meanwhile - the id is this request's own, so it can only
        // ever match this echo.
        setChatMessages((prev) =>
          prev.map((message) => (message.id === pending.id ? { ...message, pending: false } : message)),
        );
        if (stillCurrent) {
          // The mentions this text carried were delivered: those files are the agent's now, not
          // staged ones the user may still remove or that count against the next turn.
          const remaining = chatStagedFilesRef.current.filter((entry) => !mentioned(entry));
          chatStagedFilesRef.current = remaining;
          setChatStagedFiles((prev) => prev.filter((entry) => !mentioned(entry)));
          setChatWarnings((prev) =>
            prev.filter(
              (warning) =>
                warning !== CHAT_SEND_FAILED_WARNING &&
                warning !== CHAT_NO_SESSION_WARNING &&
                warning !== CHAT_SUBMIT_TOO_LONG_WARNING &&
                warning !== CHAT_AMBIGUOUS_ANSWER_WARNING &&
                warning !== CHAT_HELD_WARNING &&
                warning !== chatNoAgentText() &&
                warning !== CHAT_OUTCOME_UNKNOWN_WARNING &&
                warning !== SEND_QUEUE_UNSUPPORTED &&
                warning !== CHAT_VIEW_ONLY_WARNING &&
                warning !== CHAT_ROW_SEND_FAILED_WARNING &&
                warning !== CHAT_ROW_NO_AGENT_WARNING &&
                warning !== CHAT_ROW_OUTCOME_UNKNOWN_WARNING &&
                warning !== CHAT_ROW_VIEW_ONLY_WARNING,
            ),
          );
        }
        if (heldId === undefined) {
          // the acknowledgement settles the SENT PREFIX only: an edit made while it was in
          // flight survives, and so does everything typed after it. Text that never was in the
          // box has no prefix there to clear.
          if (fromBox) referenceDrafts.settle(home, text);
          referenceDrafts.end(home, text);
          if (stillCurrent) setChatDraftText(referenceDrafts.read(home).text);
        } else {
          referenceQueues.remove(home, heldId);
          endHeldSend();
          if (!stillCurrent) return true;
          setChatHeld([...referenceQueues.read(home)]);
        }
        if (stillCurrent) setChatComposerNotice(null);
        return true;
      }
      const unknown = referenceIsOutcomeUnknown(outcome.code);
      /** The box was cleared when the text left it, and a row's text was never in it: whatever the
          target's draft holds now is the person's own, also when it begins with the same words. */
      const restoreUnsentDraft = (): void =>
        referenceDrafts.set(home, (current) => (current.length === 0 ? text : `${text}\n${current}`));
      // Unknown stays held on the durable draft: do not end it, or a later begin would mint a
      // new operation. A settled rejection ends so an explicit retry can.
      if (unknown && heldId === undefined) referenceDrafts.holdUnknown(home);
      if (!stillCurrent) {
        endHeldSend();
        if (heldId === undefined) {
          restoreUnsentDraft();
          if (!unknown) referenceDrafts.end(home, text);
        }
        return false;
      }
      // A refusal or an uncertain outcome removes the unconfirmed echo and restores the draft.
      // FORBIDDEN is the host's role refusal, whatever the pane runs, so it names the View role.
      const isRow = heldId !== undefined;
      const refusal =
        outcome.code === "FORBIDDEN"
          ? isRow ? CHAT_ROW_VIEW_ONLY_WARNING : CHAT_VIEW_ONLY_WARNING
          : unknown
            ? isRow ? CHAT_ROW_OUTCOME_UNKNOWN_WARNING : CHAT_OUTCOME_UNKNOWN_WARNING
            : chatRefusedWithoutAgent(outcome)
              ? isRow ? CHAT_ROW_NO_AGENT_WARNING : chatNoAgentText()
              : isRow ? CHAT_ROW_SEND_FAILED_WARNING : CHAT_SEND_FAILED_WARNING;
      setChatComposerNotice(refusal);
      setChatMessages((prev) => prev.filter((message) => message.id !== pending.id));
      if (heldId === undefined) {
        restoreUnsentDraft();
        if (!unknown) referenceDrafts.end(home, text);
        setChatDraftText(referenceDrafts.read(home).text);
      } else {
        // Unknown too: the row waits for the person to send it again or remove it.
        endHeldSend();
      }
      setChatWarnings((prev) => withChatWarning(prev, refusal));
      return false;
    },
    [chatTargetIsCurrent, paneHome, releaseStagedChatFiles, showChatRefusal],
  );

  /**
   * Stop the pane's own turn. `refused` is an answer, not a reason to send a killing signal: an
   * unknown capability sends nothing and says so, and the explicit terminal keeps Ctrl-C.
   */
  const chatStopInFlightRef = useRef(new Set<string>());
  const stopChatExecution = useCallback(async () => {
    const target = chatTargetRef.current;
    const sessionId = chatSessionIdRef.current;
    const bearer = chatTokenRef.current;
    if (!target || !sessionId || !bearer) {
      showChatRefusal(CHAT_NO_SESSION_WARNING);
      return;
    }
    const capability = chatStopCapabilityFor(chatAgentTypeRef.current);
    if (capability === "refused") {
      showChatRefusal(CHAT_STOP_REFUSED_WARNING);
      return;
    }
    // Each request carries a fresh requestId, so the host would send a second interrupt for a
    // second tap; in Claude Code that second Escape opens the rewind picker on the idle prompt.
    const stopKey = referenceTargetKey(target);
    if (chatStopInFlightRef.current.has(stopKey)) return;
    chatStopInFlightRef.current.add(stopKey);
    const payload: ReferenceStopPayload = { capability };
    let outcome: Awaited<ReturnType<typeof postChatMutation>>;
    try {
      outcome = await postChatMutation(
        chatBaseUrlRef.current,
        sessionId,
        bearer,
        "stop",
        chatMutationBody(target, payload),
        undefined,
        chatTransportRef.current,
      );
    } finally {
      chatStopInFlightRef.current.delete(stopKey);
    }
    if (!chatTargetIsCurrent(target)) return;
    if (outcome.ok) clearChatRefusals(CHAT_STOP_WARNINGS);
    else showChatRefusal(CHAT_STOP_FAILED_WARNING);
  }, [chatMutationBody, chatTargetIsCurrent, clearChatRefusals, showChatRefusal]);
  // A stop that did not go through no longer matters once the turn is over.
  useEffect(() => {
    if (!chatIsRunning) clearChatRefusals(CHAT_STOP_WARNINGS);
  }, [chatIsRunning, clearChatRefusals]);

  /**
   * Answer the prompt the user is looking at. The card owns the press/focus rules; this only
   * carries the frozen payload and reports a moved screen back to the card as a typed refusal.
   */
  const answerChatPrompt = useCallback(
    async (payload: ReferencePromptAnswerPayload): Promise<boolean> => {
      const target = chatTargetRef.current;
      const sessionId = chatSessionIdRef.current;
      const bearer = chatTokenRef.current;
      if (!target || !sessionId || !bearer) {
        throw new ReferencePromptRefused("UNAUTHORIZED", CHAT_NO_SESSION_WARNING);
      }
      const promptGeneration = chatPromptGenerationRef.current;
      const outcome = await postChatMutation(
        chatBaseUrlRef.current,
        sessionId,
        bearer,
        "answer",
        {
          ...chatMutationBody(target, payload),
          // The card's id depends on the conversation it was read from, so the answer names the
          // same conversation the read did.
          ...(target.providerSessionId ? { providerSessionId: target.providerSessionId } : {}),
        },
        undefined,
        chatTransportRef.current,
      );
      // A later prompt in the same pane also owns its own input and errors. Settle the old
      // request truthfully without touching the current occurrence or interrupting its poll.
      if (
        !chatTargetIsCurrent(target) ||
        chatPromptGenerationRef.current !== promptGeneration ||
        chatPromptIdRef.current !== payload.promptId
      ) {
        if (!outcome.ok) throw new ReferencePromptRefused(outcome.code, outcome.message);
        return true;
      }
      if (!outcome.ok) {
        console.warn("Prompt answer refused", outcome.code);
        setChatPromptError(
          userFacingError({ code: outcome.code }, { lead: "Couldn't send your answer." }),
        );
        throw new ReferencePromptRefused(outcome.code, outcome.message);
      }
      setChatTypedAnswer(null);
      setChatPromptError(null);
      chatPromptGenerationRef.current += 1;
      setChatPrompt(null);
      chatPromptIdRef.current = null;
      chatPromptRevisionRef.current = null;
      setChatScreenRevision(null);
      setChatPromptRefresh((generation) => generation + 1);
      return true;
    },
    [chatMutationBody, chatTargetIsCurrent],
  );

  /** The owning host's own routes, as the file lane's transport. Nothing is staged locally. */
  const chatFileTransport = useMemo<ReferenceFileStagingTransport>(
    () => ({
      stage: async (target, payload, signal) => {
        const sessionId = chatSessionIdRef.current;
        const bearer = chatTokenRef.current;
        if (!sessionId || !bearer) {
          throw new ReferenceFileError("UNAUTHORIZED", "no session is attached to stage a file");
        }
        const outcome = await postChatMutation(
          chatBaseUrlRef.current,
          sessionId,
          bearer,
          "files",
          chatMutationBody({ target }, payload),
          signal,
          chatTransportRef.current,
        );
        if (!outcome.ok) {
          throw new ReferenceFileError(outcome.code as never, outcome.message, outcome.retryable);
        }
        return outcome.data;
      },
      cancel: async (target, attachmentId) => {
        const sessionId = chatSessionIdRef.current;
        const bearer = chatTokenRef.current;
        if (!sessionId || !bearer) return false;
        const query = referenceChatReadQuery(
          { target },
          canonicalReferenceRegistryId(chatAgentTypeRef.current ?? ""),
          undefined,
          null,
        );
        try {
          const response = await remoteFetch(
            chatBaseUrlRef.current,
            `${referenceChatRoute(sessionId, `files/${encodeURIComponent(attachmentId)}`)}?${query}`,
            { method: "DELETE", headers: { Authorization: `Bearer ${bearer}` } },
          );
          return response.ok;
        } catch {
          return false;
        }
      },
      remove: async (target, attachmentId) => {
        const sessionId = chatSessionIdRef.current;
        const bearer = chatTokenRef.current;
        if (!sessionId || !bearer) return false;
        const query = referenceChatReadQuery({ target }, canonicalReferenceRegistryId(chatAgentTypeRef.current ?? ""), undefined, null);
        try {
          const response = await remoteFetch(
            chatBaseUrlRef.current,
            `${referenceChatRoute(sessionId, `files/${encodeURIComponent(attachmentId)}`)}?${query}`,
            { method: "DELETE", headers: { Authorization: `Bearer ${bearer}` } },
          );
          return response.ok;
        } catch {
          return false;
        }
      },
    }),
    [chatMutationBody],
  );

  const stagedPreviews = useStagedAttachmentPreviews(chatStagedFiles);

  /** Stage files on the owning host and put their mentions at the head of the draft; the composer shows them as tiles. */
  const attachChatFiles = useCallback(
    async (files: readonly File[]) => {
      const target = chatTargetRef.current;
      if (!target) {
        showChatRefusal(CHAT_NO_SESSION_WARNING);
        return;
      }
      setChatAttaching(true);
      setChatAttachError(null);
      // The host these upload to: an abandoned upload is released there, not on whatever host
      // the lane has moved to by then.
      const route: ChatLaneRoute = { baseUrl: chatBaseUrlRef.current, token: chatTokenRef.current, computer: chatComputerRef.current };
      const staged: ReferenceFileReceipt[] = [];
      const stagedPairs: Array<{ readonly receipt: ReferenceFileReceipt; readonly file: File }> = [];
      const skipped: string[] = [];
      const reasons = new Set<string>();
      const signal = chatLaneAbortRef.current.signal;
      for (const [at, file] of files.entries()) {
        try {
          const used = [...chatStagedFiles, ...staged].reduce((sum, entry) => sum + entry.receipt.sizeBytes, 0);
          const receipt = await stageReferenceChatFile(
            { transport: chatFileTransport },
            target,
            file,
            signal,
            { fileCount: chatStagedFiles.length + staged.length, turnBytes: used },
          );
          staged.push(receipt);
          stagedPairs.push({ receipt, file });
        } catch (error) {
          console.warn("Staging a chat file failed", error);
          const failure = chatAttachFailure(error);
          reasons.add(failure.message);
          if (!failure.fileOnly) {
            skipped.push(...files.slice(at).map((left) => left.name));
            break;
          }
          skipped.push(file.name);
        }
        if (!chatTargetIsCurrent(target)) break;
      }
      if (signal.aborted || !chatTargetIsCurrent(target)) {
        // The pane changed while these uploaded: the lane they were for is gone, so nothing is
        // inserted anywhere and the host is told to let them go.
        void releaseStagedChatFiles(target, staged, route);
        // A target that is only briefly null resets nothing, so this upload clears its own flag;
        // a real target change aborted the lane and already reset it.
        if (!signal.aborted) setChatAttaching(false);
        return;
      }
      setChatAttaching(false);
      if (skipped.length > 0) setChatAttachError(chatAttachErrorText(files.length, skipped, reasons));
      if (staged.length === 0) return;
      for (const { receipt, file } of stagedPairs) {
        stagedPreviews.registerPreview(receipt.receipt.attachmentId, file);
      }
      chatStagedFilesRef.current = [...chatStagedFilesRef.current, ...staged];
      setChatStagedFiles((prev) => [...prev, ...staged]);
      const paths = staged.map((entry) => referenceMentionPathOf(entry.mentionText));
      const usable = paths.filter((path): path is string => path !== null);
      if (usable.length === 0) return;
      let inserted = referenceDrafts.read(target).text;
      let at = 0;
      for (const path of usable) {
        const next = referenceMentionInsertion(inserted, path, at);
        inserted = next.text;
        at = next.caret;
      }
      referenceDrafts.set(target, inserted);
      setChatDraftText(inserted);
    },
    [chatFileTransport, chatStagedFiles, chatTargetIsCurrent, releaseStagedChatFiles, showChatRefusal, stagedPreviews.registerPreview],
  );

  /** Delete a staged file. Explicit, and the only path that removes one. */
  const removeChatStagedFile = useCallback(
    async (attachmentId: string) => {
      const target = chatTargetRef.current;
      if (!target) return;
      if (chatSubmittedFilesRef.current.has(submittedFileKey(target, attachmentId))) return;
      const entry = chatStagedFiles.find((file) => file.receipt.attachmentId === attachmentId);
      if (!entry) return;
      if (heldChatFileIsReferenced(target, entry)) {
        setChatAttachError("A held message uses this file. Edit or remove that message first.");
        return;
      }
      const cleaned = await cancelReferenceChatFile({ transport: chatFileTransport }, target, entry);
      const stillCurrent = chatTargetIsCurrent(target);
      if (!cleaned.cleaned) {
        if (stillCurrent) setChatAttachError("Your computer didn't confirm the file was removed. Try again.");
        return;
      }
      if (stillCurrent) {
        setChatAttachError(null);
        stagedPreviews.revokePreview(attachmentId);
        chatStagedFilesRef.current = chatStagedFilesRef.current.filter(
          (file) => file.receipt.attachmentId !== attachmentId,
        );
        setChatStagedFiles((prev) =>
          prev.filter((file) => file.receipt.attachmentId !== attachmentId),
        );
      }
      const path = referenceMentionPathOf(entry.mentionText);
      if (path === null) return;
      const mention = referenceMentionFor(path);
      const current = referenceDrafts.read(target).text;
      const next = current.split(mention).join("");
      if (next !== current) {
        // The draft is the target's own: it is updated there, and shown only while it is current.
        referenceDrafts.set(target, next);
        if (stillCurrent) setChatDraftText(next);
      }
    },
    [chatFileTransport, chatStagedFiles, chatTargetIsCurrent, stagedPreviews.revokePreview],
  );

  /** The person's own release of a send with no confirmed outcome; nothing is sent by it. */
  const releaseChatUnknown = useCallback(() => {
    const target = chatTargetRef.current;
    if (!target) return;
    referenceDrafts.end(target);
    setChatComposerNotice(null);
    setChatWarnings((prev) => prev.filter((warning) => warning !== CHAT_OUTCOME_UNKNOWN_WARNING));
  }, []);

  /** Hold a message the prompt's menu cannot take, for the user to send later. */
  const holdChatMessage = useCallback((text: string) => {
    const target = chatTargetRef.current;
    if (!target) return;
    // The box keeps its text, so a second try holds the same message again: one row is enough.
    if (!referenceQueues.read(target).some((held) => held.text === text)) referenceQueues.add(target, text);
    setChatComposerNotice(CHAT_HELD_WARNING);
    setChatHeld([...referenceQueues.read(target)]);
  }, []);

  const editChatHeld = useCallback((id: string, text: string) => {
    const target = chatTargetRef.current;
    if (!target) return;
    referenceQueues.edit(target, id, text);
    setChatHeld([...referenceQueues.read(target)]);
  }, []);

  /* Removing a held message is undoable for a few seconds: the row leaves the list at once and
     is written back (as a new held entry with the same text) if the user taps Undo in time. */
  const chatHeldUndoTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  useEffect(() => () => {
    if (chatHeldUndoTimerRef.current !== null) clearTimeout(chatHeldUndoTimerRef.current);
  }, []);
  const removeChatHeld = useCallback((id: string) => {
    const target = chatTargetRef.current;
    if (!target) return;
    const removed = referenceQueues.read(target).find((message) => message.id === id);
    referenceQueues.remove(target, id);
    setChatHeld([...referenceQueues.read(target)]);
    if (!removed) return;
    if (chatHeldUndoTimerRef.current !== null) clearTimeout(chatHeldUndoTimerRef.current);
    setChatComposerNotice(CHAT_HELD_REMOVED_NOTICE);
    setChatComposerNoticeAction({
      label: "Undo",
      onAction: () => {
        if (chatHeldUndoTimerRef.current !== null) clearTimeout(chatHeldUndoTimerRef.current);
        chatHeldUndoTimerRef.current = null;
        const home = paneHome(target);
        referenceQueues.add(home, removed.text);
        setChatComposerNoticeAction(null);
        if (chatTargetIsCurrent(home)) {
          setChatHeld([...referenceQueues.read(home)]);
          setChatComposerNotice(null);
        }
      },
    });
    chatHeldUndoTimerRef.current = setTimeout(() => {
      chatHeldUndoTimerRef.current = null;
      setChatComposerNoticeAction(null);
      setChatComposerNotice((notice) => (notice === CHAT_HELD_REMOVED_NOTICE ? null : notice));
    }, CHAT_HELD_UNDO_MS);
  }, [chatTargetIsCurrent, paneHome]);

  /** The composer's own send: a prompt turns the text into an answer, or holds it. `fromBox` is
      false for a queued row's text and for speech, which the message box never held. */
  const handleChatComposerSend = useCallback(
    (text: string, fromBox = true): boolean => {
      if (chatPrompt !== null) {
        const typed = referenceAnswerFromText(chatPrompt, text);
        if (typed === null) {
          // The menu takes its own options only: the text is held for the user, never guessed
          // into a key press, and never silently dropped. `false` keeps it in the message box.
          holdChatMessage(text);
          setChatWarnings((prev) => withChatWarning(prev, CHAT_HELD_WARNING));
          return false;
        }
        // An answer with no live session would be refused before it is sent: keep the text.
        if (!chatTargetRef.current || !chatSessionIdRef.current || !chatTokenRef.current) {
          showChatRefusal(CHAT_NO_SESSION_WARNING);
          return false;
        }
        if (referencePromptNeedsConfirmation(chatPrompt, typed)) {
          // A typed pick of an approval, a plan or a menu waits for the card's Confirm.
          setChatTypedAnswer(typed);
          return true;
        }
        if (!referenceAnswerIsSingleChoice(typed)) {
          // An answer naming two options is ambiguous: it is neither sent nor held.
          showChatRefusal(CHAT_AMBIGUOUS_ANSWER_WARNING);
          return false;
        }
        const revision = chatScreenRevision;
        if (revision === null) {
          setChatPromptError(CHAT_PROMPT_CHANGED_MESSAGE);
          return false;
        }
        const target = chatTargetRef.current;
        void answerChatPrompt({
          promptId: chatPrompt.id,
          screenRevision: revision,
          answer: typed,
        }).catch(() => {
          // The card reports the refusal it was given; the composer cleared the box on send, so
          // the typed answer comes back in front of anything typed since.
          // The draft is the target's own: a pane left meanwhile gets it back in its store.
          if (target === null) return;
          const home = paneHome(target);
          const current = referenceDrafts.read(home).text;
          if (current.startsWith(text)) return;
          const restored = current.length === 0 ? text : `${text}\n${current}`;
          referenceDrafts.set(home, restored);
          if (chatTargetIsCurrent(home)) setChatDraftText(restored);
        });
        return true;
      }
      // the checks that refuse before anything is sent answer here, so the box keeps its text
      const trimmed = text.trim();
      if (!trimmed) return false;
      if (!chatTargetRef.current || !chatSessionIdRef.current || !chatTokenRef.current) {
        showChatRefusal(CHAT_NO_SESSION_WARNING);
        return false;
      }
      if (trimmed.length > REFERENCE_SUBMIT_MAX_CHARS) {
        showChatRefusal(CHAT_SUBMIT_TOO_LONG_WARNING);
        return false;
      }
      const target = chatTargetRef.current;
      // Honor the atomic begin: a second click or Enter before this send settles gets false
      // and must not allocate a request id or POST. An outcome-unknown hold refuses too.
      if (!target || !referenceDrafts.begin(target, trimmed)) return false;
      // The same text held while a prompt was open is this message: it must not go out twice.
      const held = referenceQueues.read(target).find((message) => message.text === text);
      if (held) {
        referenceQueues.remove(target, held.id);
        setChatHeld([...referenceQueues.read(target)]);
        setChatComposerNotice(null);
      }
      setChatAttachError(null);
      void sendChatMessage(text, undefined, fromBox);
      return true;
    },
    [answerChatPrompt, chatPrompt, chatScreenRevision, chatTargetIsCurrent, holdChatMessage, paneHome, sendChatMessage, showChatRefusal],
  );
  /** The ids of messages whose enqueue was not confirmed, so queuing one again cannot double it. */
  const pendingEnqueues = useRef(new Map<string, string>());
  const queueChatFollowUp = useCallback((text: string): boolean => {
    const target = chatTargetRef.current;
    const trimmed = text.trim();
    if (!target || !trimmed) return false;
    if (chatPageRef.current?.composer?.followUp.queue !== true) return false;
    if (chatActivityRef.current !== "working" || chatPromptRef.current !== null) return false;
    if (trimmed.length > REFERENCE_SUBMIT_MAX_CHARS) {
      showChatRefusal(CHAT_SUBMIT_TOO_LONG_WARNING);
      return false;
    }
    if (chatGatewayRef.current?.capabilities.includes(SEND_QUEUE_CAPABILITY) !== true) {
      showChatRefusal(SEND_QUEUE_UNSUPPORTED);
      return false;
    }
    if (!referenceDrafts.begin(target, trimmed)) return false;
    const pending = pendingEnqueue(pendingEnqueues.current, referenceTargetKey(target), trimmed);
    void requestChatQueue(target, { action: "enqueue", text: trimmed }, pending.id).then((reply) => {
      // The text leaves the composer only once the host holds the row.
      if (reply.ok) {
        pending.settle();
        const settled = referenceDrafts.settle(target, trimmed);
        if (chatTargetIsCurrent(target)) {
          const mentioned = (entry: ReferenceFileReceipt) => trimmed.includes(entry.mentionText.trimEnd());
          chatStagedFilesRef.current = chatStagedFilesRef.current.filter((entry) => !mentioned(entry));
          setChatStagedFiles((prev) => prev.filter((entry) => !mentioned(entry)));
          setChatDraftText(settled.text);
        }
        referenceDrafts.end(target, trimmed);
        return;
      }
      if (queuedNothing(reply)) {
        pending.settle();
        referenceDrafts.end(target, trimmed);
        return;
      }
      // Ambiguous enqueue (e.g. OPERATION_OUTCOME_UNKNOWN): keep the draft held so a follow-up
      // send cannot mint a fresh requestId and deliver the same message twice.
      referenceDrafts.holdUnknown(target);
      if (chatTargetIsCurrent(target)) setChatDraftText(referenceDrafts.read(target).text);
    });
    return false;
  }, [chatTargetIsCurrent, requestChatQueue, showChatRefusal]);

  const steerChatMessage = useCallback((text: string): boolean => {
    if (chatPageRef.current?.composer?.followUp.steer !== true) return false;
    if (chatActivityRef.current !== "working" || chatPromptRef.current !== null) return false;
    return handleChatComposerSend(text);
  }, [handleChatComposerSend]);

  const actOnChatQueued = useCallback((params: SendQueueParams) => {
    const target = chatTargetRef.current;
    if (target) void requestChatQueue(target, params);
  }, [requestChatQueue]);
  const cancelChatFollowUp = useCallback((id: string) => actOnChatQueued({ action: "remove", id }), [actOnChatQueued]);
  const editChatQueued = useCallback((id: string, text: string) => {
    const trimmed = text.trim();
    if (trimmed) actOnChatQueued({ action: "edit", id, text: trimmed });
  }, [actOnChatQueued]);
  const retryChatQueued = useCallback((id: string) => actOnChatQueued({ action: "retry", id }), [actOnChatQueued]);
  const sendChatQueuedNow = useCallback((id: string) => {
    // Queued text was not written for the open question, so it never answers one.
    if (chatPromptRef.current !== null) {
      showChatRefusal(CHAT_HELD_WARNING);
      return;
    }
    actOnChatQueued({ action: "sendNow", id });
  }, [actOnChatQueued, showChatRefusal]);

  const [chatLaunchingAgent, setChatLaunchingAgent] = useState<HarnessId | null>(null);
  const [chatLaunchFailure, setChatLaunchFailure] = useState<{
    readonly agentType: HarnessId;
    readonly prompt: string | null;
    readonly message: string;
    readonly unknownOutcome: boolean;
    readonly retryable: boolean;
  } | null>(null);
  const chatLaunchingRef = useRef(false);
  const [preferredNewChatProvider, setPreferredNewChatProvider] = useState<HarnessId>(() => {
    try {
      const saved = localStorage.getItem("ferryx.mobile.preferredHarness.v1");
      const norm = normalizeLaunchAgentId(saved);
      if (norm && LAUNCHABLE_CHAT_AGENTS.has(norm)) return norm as HarnessId;
    } catch {
      // Ignore storage failures.
    }
    return "omo";
  });
  const [preferredModelId, setPreferredModelId] = useState<string | null>(null);
  const [preferredEffort, setPreferredEffort] = useState<ReasoningEffortId>(() => {
    try {
      const saved = localStorage.getItem("ferryx.mobile.preferredEffort.v1");
      if (saved && REASONING_EFFORTS.some((item) => item.id === saved)) return saved as ReasoningEffortId;
    } catch {
      // Ignore storage failures.
    }
    return "standard";
  });
  const [preferredPermissionMode, setPreferredPermissionMode] = useState<ChatPermissionMode>(() => {
    try {
      const saved = localStorage.getItem("ferryx.mobile.preferredPermissionMode.v1");
      if (isChatPermissionMode(saved)) return saved;
    } catch {
      // Ignore storage failures.
    }
    return "full-access";
  });
  const [modelSheetOpen, setModelSheetOpen] = useState(false);
  /** An agent was picked in the open sheet. Once it closes, an empty new chat restarts on that agent. */
  const swapChatAgentRef = useRef(false);
  const swapUnusedChatRef = useRef<() => void>(() => undefined);
  useEffect(() => {
    if (modelSheetOpen || !swapChatAgentRef.current) return;
    swapChatAgentRef.current = false;
    swapUnusedChatRef.current();
  }, [modelSheetOpen]);
  const [modelSheetHarness, setModelSheetHarness] = useState<HarnessId | null>(null);
  const [cachedHarnessModels, setCachedHarnessModels] = useState<Record<string, readonly ChatModelInfo[]>>(
    () => readCachedHarnessModels(),
  );

  const chatLaunchContextKey = `${effectiveSessionId ?? ""}\u0000${activeMachineId ?? ""}\u0000${model.context.workspaceId ?? ""}\u0000${model.context.worktreeSlug ?? ""}\u0000${normalizeRemoteWorktreePath(model.context.worktreePath) ?? ""}`;
  const prevChatLaunchContextKeyRef = useRef(chatLaunchContextKey);
  useEffect(() => {
    if (prevChatLaunchContextKeyRef.current === chatLaunchContextKey) return;
    prevChatLaunchContextKeyRef.current = chatLaunchContextKey;
    if (preserveLaunchFailureOnceRef.current) {
      preserveLaunchFailureOnceRef.current = false;
      return;
    }
    setChatLaunchFailure(null);
  }, [chatLaunchContextKey]);
  useEffect(() => {
    preserveLaunchFailureOnceRef.current = false;
  }, [chatLaunchFailure]);

  const normalizedChatProvider = (chatAgentType ?? "").trim().toLowerCase();
  const hostSupportsAgentLaunch = chatGateway?.capabilities.includes(SESSION_AGENT_LAUNCH_CAPABILITY) === true;
  const chatHostDisplayName =
    (activeTunnelConnection ? machineDisplayLabel(activeTunnelConnection.machine) : null) ||
    activeHost?.name?.trim() ||
    chatGateway?.machineId ||
    "your computer";
  /** Why the shown pane takes no text now. A pane that ended or is still starting is no plain
      shell, so text typed there must not start another agent either. */
  const chatPaneBlock = ((): "ended" | "starting" | "noAgent" | null => {
    if (selectedSessionEnded) return "ended";
    if (!heldPick) return paneLostAgent ? "noAgent" : null;
    if (!selectedSessionEntry) return heldPick.started || !selectedInventory ? "starting" : "ended";
    if (!selectedSessionEntry.running) return selectedSessionRestoring ? "starting" : "ended";
    if (paneLostAgent) return "noAgent";
    // The first message still waits for the agent; a second one must not overtake it.
    return effectiveSessionId !== null && launchPendingSessionsRef.current.has(effectiveSessionId)
      && !chatObservedIdle && chatActivity !== "working" && chatPrompt === null
      ? "starting"
      : null;
  })();
  const canLaunchChatOnPlainShell =
    chatPaneBlock === null && !normalizedChatProvider && Boolean(model.context.workspaceId) && hostSupportsAgentLaunch;
  const runningChatHarnessId: HarnessId | null = normalizedChatProvider
    ? harnessDescriptor(normalizedChatProvider).id
    : null;
  /* The lane is reset by an effect, one render after the pane changes; until then its warnings
     speak of the pane just left ("no conversation yet") and must not be shown for this one. */
  const chatLaneTarget = chatLaneTargetRef.current;
  const shownChatWarnings =
    chatReferenceTarget !== null && chatLaneTarget !== null && !sameReferenceTarget(chatLaneTarget, chatReferenceTarget)
      ? NO_CHAT_WARNINGS
      : chatWarnings;
  /* An agent pane whose history has not been read yet is not an empty chat: its starters would
     stand in for a conversation that is still on its way. */
  const chatHistoryPending =
    Boolean(normalizedChatProvider) &&
    effectiveSessionId !== null &&
    chatPage === null &&
    (chatGateway === null ||
      (chatReferenceTarget !== null &&
        !shownChatWarnings.includes(CHAT_NOT_STARTED_WARNING) &&
        !shownChatWarnings.includes(CHAT_UNAVAILABLE_WARNING)));
  const openModelSheet = useCallback(() => {
    setModelSheetHarness(runningChatHarnessId ?? preferredNewChatProvider);
    setModelSheetOpen(true);
  }, [preferredNewChatProvider, runningChatHarnessId]);
  const modelCacheHostKey =
    activeTunnelConnection?.machine.machineId ?? chatGateway?.machineId ?? hostId;
  useEffect(() => {
    if (!runningChatHarnessId) return;
    const choices = chatPage?.composer?.models?.choices;
    if (!choices || choices.length === 0) return;
    // A page still on screen from the chat just left lists the other agent's models.
    if (!chatPageRegistryRef.current || harnessDescriptor(chatPageRegistryRef.current).id !== runningChatHarnessId) return;
    const normalized: ChatModelInfo[] = choices.map((choice) => ({
      id: choice.id,
      label: choice.label || choice.id,
      efforts: choice.efforts,
    }));
    const cacheKey = `${modelCacheHostKey}\u0000${runningChatHarnessId}`;
    setCachedHarnessModels((prev) => {
      const existing = prev[cacheKey];
      if (
        existing &&
        existing.length === normalized.length &&
        existing.every((item, index) => item.id === normalized[index]?.id && item.label === normalized[index]?.label)
      ) {
        return prev;
      }
      const next = { ...prev, [cacheKey]: normalized };
      writeCachedHarnessModels(next);
      return next;
    });
  }, [chatPage?.composer?.models?.choices, modelCacheHostKey, runningChatHarnessId]);
  const availableChatHarnesses = useMemo<readonly HarnessId[] | undefined>(() => {
    const advertised = chatGateway?.installedAgents;
    if (!advertised || advertised.length === 0) return undefined;
    const ids: HarnessId[] = [];
    const seen = new Set<string>();
    for (const raw of advertised) {
      const norm = normalizeLaunchAgentId(raw);
      if (norm && LAUNCHABLE_CHAT_AGENTS.has(norm) && !seen.has(norm)) {
        seen.add(norm);
        ids.push(norm as HarnessId);
      }
    }
    if (runningChatHarnessId && !seen.has(runningChatHarnessId)) {
      ids.unshift(runningChatHarnessId);
    }
    return ids.length > 0 ? ids : undefined;
  }, [chatGateway?.installedAgents, runningChatHarnessId]);

  const payloadCapable = chatGateway?.capabilities.includes(REFERENCE_PAYLOAD_V1) === true;
  const imageCapable = chatGateway?.capabilities.includes(REFERENCE_IMAGE_V1) === true;
  useEffect(() => {
    if (viewMode !== "chat" || !token || !chatAgentType || !payloadCapable) {
      bindReferencePayloadRoute(null);
      return;
    }
    bindReferencePayloadRoute({
      baseUrl: transportBaseUrl,
      token,
      registryId: canonicalReferenceRegistryId(chatAgentType),
    });
    return () => bindReferencePayloadRoute(null);
  }, [chatAgentType, chatTargetKey, payloadCapable, token, transportBaseUrl, viewMode]);

  const resolveChatImageUrl = useReferenceImageCache({
    enabled:
      imageCapable &&
      viewMode === "chat" &&
      Boolean(token) &&
      Boolean(chatAgentType) &&
      chatReferenceTarget !== null,
    targetKey: chatTargetKey,
    loadImage: async (image: ReferenceImageRef, signal: AbortSignal, original: boolean): Promise<ReferenceImageResponse | null> => {
      const live = chatTargetRef.current;
      const sessionId = chatSessionIdRef.current;
      const bearer = chatTokenRef.current;
      const registryId = chatAgentTypeRef.current;
      if (!live || !sessionId || !bearer || !registryId || signal.aborted) return null;
      const params = new URLSearchParams(referenceChatReadQuery(live, canonicalReferenceRegistryId(registryId)));
      params.set("ref", image.ref);
      if (!original) params.set("thumbnail", "true");
      const path = `${referenceChatRoute(sessionId, "image")}?${params.toString()}`;
      const response = await remoteFetch(chatBaseUrlRef.current, path, {
        headers: { Authorization: `Bearer ${bearer}` },
        signal,
      });
      if (!response.ok) return null;
      const body = (await response.json()) as Partial<ReferenceImageResponse> | null;
      if (!body || typeof body.contentBase64 !== "string" || body.contentBase64.length === 0) return null;
      return {
        mediaType: typeof body.mediaType === "string" && body.mediaType ? body.mediaType : image.mediaType,
        contentBase64: body.contentBase64,
        byteLength: typeof body.byteLength === "number" ? body.byteLength : 0,
        thumbnail: body.thumbnail === true,
      };
    },
  });

  const chatPartContext = useMemo<ReferencePartRenderContext>(
    () => payloadCapable ? ({
      resolveImageUrl: resolveChatImageUrl,
      onLoadPayload: (payload: ReferencePayloadRef) => {
        const live = chatTargetRef.current;
        const sessionId = chatSessionIdRef.current;
        const signal = chatLaneAbortRef.current.signal;
        if (!live || !sessionId || signal.aborted) return;
        if (payloadFlightRef.current === payload.ref) return;
        payloadFlightRef.current = payload.ref;
        setLoadingPayloadRef(payload.ref);
        void loadReferencePayload(sessionId, live, payload, signal).finally(() => {
          if (payloadFlightRef.current === payload.ref) payloadFlightRef.current = null;
          setLoadingPayloadRef((current) => (current === payload.ref ? null : current));
        });
      },
      loadingPayloadRef,
    }) : ({
      resolveImageUrl: resolveChatImageUrl,
    }),
    [loadingPayloadRef, payloadCapable, resolveChatImageUrl],
  );

  /** The disclosure for this page's source; null when the page is a native transcript. */
  const chatPageDisclosure = useMemo<string | null>(
    () => (chatPage === null ? null : referenceHistoryNotice(chatPage)),
    [chatPage],
  );

  const continuationAffordance = useMemo(() => {
    // A held pick keeps its own project, also beside a desktop window that shows another.
    const workspaceId = heldPick?.place.workspaceId ?? model.context.workspaceId;
    if (!effectiveSessionId || !chatAgentType || !workspaceId) return null;
    const tabs = effectiveModel.context.terminalTabs;
    const publishedTab = tabs?.find((tab) => tab.sessionId === effectiveSessionId);
    const fromRows = remoteContinuationSessions(chatSessionRows, tabs, workspaceId);
    const rowSelected = fromRows.find((session) => session.id === effectiveSessionId);
    const tabProvider = providerSessionFromPublishedTab(publishedTab, chatAgentType);
    const selected = rowSelected
      ? (rowSelected.providerSession
        ? rowSelected
        : { ...rowSelected, providerSession: tabProvider ?? publishedProviderSession(chatProviderSession, chatAgentType) })
      : remoteContinuationSession({
      sessionId: effectiveSessionId,
      workspaceId,
      agentType: chatAgentType,
      running: typeof publishedTab?.running === "boolean"
        ? publishedTab.running
        : (selectedSessionEntry?.running ?? model.context.activeTerminal?.running) !== false,
      activity: activeObservedTab?.activityState ?? null,
      providerSession: chatProviderSessionFromRows(chatSessionRows, effectiveSessionId, chatAgentType)
        ?? tabProvider
        ?? publishedProviderSession(chatProviderSession, chatAgentType),
    });
    const others = fromRows.some((session) => session.id === selected.id) ? fromRows : [...fromRows, selected];
    return getContinuationAffordance(selected, {
      sessions: others,
      remoteOwner: true,
      terminalContinueV1: chatGateway?.capabilities.includes(TERMINAL_CONTINUE_V1) === true,
      ...(chatPage === null ? {} : { nativeHistory: chatPage.availability === "native" }),
      ...(chatActivity === "working" || chatActivity === "waiting" || chatActivity === "done"
        ? { activityState: chatActivity }
        : {}),
    });
  }, [
    activeObservedTab?.activityState,
    chatActivity,
    chatAgentType,
    chatGateway?.capabilities,
    chatPage,
    chatProviderSession,
    chatSessionRows,
    effectiveModel.context.terminalTabs,
    effectiveSessionId,
    heldPick?.place.workspaceId,
    model.context.activeTerminal?.running,
    model.context.workspaceId,
    selectedSessionEntry?.running,
  ]);

  const chatDraftUnsaved =
    chatReferenceTarget === null ? false : referenceDrafts.isUnsaved(chatReferenceTarget);
  const chatHeldUnsaved =
    chatReferenceTarget === null ? false : referenceQueues.isUnsaved(chatReferenceTarget);

  /** Every draft edit goes to the target's own store, so it survives a mode switch. */
  const handleChatDraftChange = useCallback((text: string) => {
    const target = chatTargetRef.current;
    setChatDraftText(text);
    // The box can still show a pane whose draft has already moved to its replacement.
    if (target !== null) referenceDrafts.set(paneHome(target), text);
  }, [paneHome]);

  const applyChatControl = useCallback((change: ComposerControlChange) => {
    const target = chatTargetRef.current;
    const sessionId = chatSessionIdRef.current;
    const bearer = chatTokenRef.current;
    const registryId = chatAgentTypeRef.current;
    if (!target || !sessionId || !bearer || !registryId) {
      setChatControlNotice({ status: "rejected", message: "Not changed: this chat is still connecting. Try again." });
      return;
    }
    const holdKey = `${referenceTargetKey(target)}\u0000${change.controlId}`;
    // Only the unconfirmed value is held: choosing another one is a new decision.
    if (change.apply === "command" && controlUnknownRef.current.get(holdKey) === change.valueId) {
      setChatControlNotice({ status: "unknown", message: "Unverified. This control was not applied again." });
      return;
    }
    if (change.apply === "command" && controlFlightRef.current !== null) {
      setChatControlNotice({ status: "rejected", message: "Not changed: the previous change is still being applied. Try again." });
      return;
    }
    if (change.apply === "command") controlFlightRef.current = referenceTargetKey(target);
    const requestId = newChatRequestId();
    void applyReferenceControl({
      sessionId,
      apply: change.apply,
      body: {
        requestId,
        target: target.target,
        registryId,
        controlId: change.controlId,
        valueId: change.valueId,
      },
      post: (path, init) => remoteFetch(chatBaseUrlRef.current, path, {
        method: "POST",
        headers: { Authorization: `Bearer ${bearer}`, "Content-Type": "application/json" },
        body: init.body,
        signal: init.signal,
      }),
    }).then((result) => {
      if (change.apply === "command" && controlFlightRef.current === referenceTargetKey(target)) {
        controlFlightRef.current = null;
      }
      if (!chatTargetIsCurrent(target)) return;
      if (result.status === "picker") {
        const prompt = chatPrompt;
        const revision = chatScreenRevision;
        const index = prompt?.options.findIndex((option) => option.label === change.label || option.label === change.valueId) ?? -1;
        if (prompt && revision && index >= 0) {
          void answerChatPrompt({
            promptId: prompt.id,
            screenRevision: revision,
            answer: { optionIndex: index },
          }).catch(() => {
            if (chatTargetIsCurrent(target)) {
              setChatControlNotice({ status: "rejected", message: "The agent prompt did not take that choice." });
            }
          });
          return;
        }
        setChatControlNotice({ status: "picker", message: "Answer the agent prompt to apply this." });
        return;
      }
      if (result.status === "unknown") {
        controlUnknownRef.current.set(holdKey, change.valueId);
        setChatControlNotice({ status: "unknown", message: "Unverified. This control was not applied again." });
        return;
      }
      if (result.status === "rejected") {
        setChatControlNotice({
          status: "rejected",
          message: result.code === "START_ONLY"
            ? "This option applies only when the session starts."
            : userFacingError(
                { code: result.code },
                { lead: "Couldn't apply that setting." },
              ),
        });
        return;
      }
      setChatControlNotice({ status: "applied", message: "Applied." });
      chatHistoryReconnectRef.current?.();
    });
  }, [answerChatPrompt, chatPrompt, chatScreenRevision, chatTargetIsCurrent]);

  const continueInNewPane = useCallback((mode: AgentContinueMode) => {
    const affordance = continuationAffordance;
    const startup = affordance?.startup(mode) ?? null;
    const sourceSessionId = chatSessionIdRef.current;
    // Where the conversation is: a held pick's own place, else what the header names.
    const { workspaceId, worktreeSlug, worktreeLabel, worktreePath: shownPath } =
      heldPickRef.current?.place ?? model.context;
    const besideHeldPick = heldPickRef.current !== null;
    const agentType = chatAgentTypeRef.current;
    const bearer = chatTokenRef.current;
    if (!startup || !sourceSessionId || !workspaceId || !bearer) return;
    if (continuationUnknownHeld(startup) || continuationFlightRef.current) return;
    if (chatGateway?.capabilities.includes(TERMINAL_CONTINUE_V1) !== true) return;
    const requestId = newChatRequestId();
    continuationFlightRef.current = true;
    setContinuationBusy(true);
    const worktreePath =
      !worktreeSlug && shownPath && chatGateway?.capabilities.includes(EXTERNAL_WORKTREE_SPAWN_V1)
        ? shownPath
        : null;
    const payload = {
      requestId,
      workspaceId,
      worktree: worktreeSlug ? { wsId: workspaceId, slug: worktreeSlug } : null,
      ...(worktreePath ? { worktreePath } : {}),
      cols: 80,
      rows: CHAT_SESSION_ROWS,
      inheritFromSessionId: null,
      cwdRelative: null,
      startup,
      ...phoneOpener(chatGateway.capabilities),
    };
    const post = activeTunnelConnection
      ? activeTunnelConnection.transport.fetchLike("/api/v1/sessions", {
          method: "POST",
          headers: { Authorization: `Bearer ${bearer}`, "Content-Type": "application/json" },
          body: JSON.stringify(payload),
        }).then((response) => ({
          status: response.status,
          body: JSON.parse(new TextDecoder().decode(response.body)) as unknown,
        }))
      : remoteFetch(chatBaseUrlRef.current, "/api/v1/sessions", {
          method: "POST",
          headers: { Authorization: `Bearer ${bearer}`, "Content-Type": "application/json" },
          body: JSON.stringify(payload),
        }).then(async (response) => ({ status: response.status, body: await response.json() as unknown }));
    void post.then(
      (response) => {
        const disposition = continuationCreateDisposition(response.status, response.body);
        if (disposition === "unknown") {
          holdContinuationUnknown(startup);
          setChatControlNotice({ status: "unknown", message: "Continuation was not confirmed. It will not be started again." });
          return;
        }
        if (disposition === "rejected") {
          setChatControlNotice({ status: "rejected", message: "Continuation was rejected." });
          return;
        }
        const created = createdSessionIdentity(response.body);
        if (created === null) return;
        if (created.daemonEpoch) {
          sessionEpochsRef.current.set(created.sessionId, created.daemonEpoch);
          setSessionEpochs((prev) => ({ ...prev, [created.sessionId]: created.daemonEpoch as string }));
        }
        if (besideHeldPick) {
          // Unless another pane was picked meanwhile, the new pane is held in the source's place.
          setHeldPick((pick) => pick?.sessionId === sourceSessionId
            ? { ...pick, sessionId: created.sessionId, tabId: null, started: true, agentType }
            : pick);
          scheduleInventoryRefreshRef.current();
          return;
        }
        const tabId = `continue-${created.sessionId}`;
        const active: RemoteTerminalItem = {
          sessionId: created.sessionId,
          running: true,
          title: "Continued",
          workspaceId,
          worktreeLabel,
          ...(created.daemonEpoch ? { daemonEpoch: created.daemonEpoch } : {}),
        };
        independentSessionRef.current = true;
        localSessionRef.current = { workspaceId, tabId, terminal: active };
        pendingDirectLaunchRef.current = null;
        const apply = (prev: RemoteWorkspaceModel): RemoteWorkspaceModel => {
          if (prev.context.workspaceId !== workspaceId) return prev;
          const tabs = prev.context.terminalTabs ?? [];
          const nextTab: RemoteTerminalTabInfo = {
            id: tabId,
            sessionId: created.sessionId,
            label: "Continued",
            unnamed: true,
            ...(chatAgentTypeRef.current ? { agentType: chatAgentTypeRef.current } : {}),
            ...(created.daemonEpoch ? { daemonEpoch: created.daemonEpoch } : {}),
          };
          const terminalTabs = tabs.some((tab) => tab.sessionId === created.sessionId)
            ? tabs.map((tab) => tab.sessionId === created.sessionId ? { ...tab, ...nextTab } : tab)
            : [...tabs, nextTab];
          return {
            ...prev,
            context: { ...prev.context, activeTabId: tabId, activeTerminal: active, terminalTabs },
          };
        };
        modelRef.current = apply(modelRef.current);
        setModel(apply);
      },
      (error: unknown) => {
        if (continuationOutcomeUnknown(error)) holdContinuationUnknown(startup);
        else holdContinuationUnknown(startup);
        setChatControlNotice({ status: "unknown", message: "Continuation was not confirmed. It will not be started again." });
      },
    ).finally(() => {
      continuationFlightRef.current = false;
      setContinuationBusy(false);
    });
  }, [activeTunnelConnection, chatGateway?.capabilities, continuationAffordance, model.context]);

  /**
   * A prompt's answer files: the same host route and receipt as the composer's, with none of the
   * composer's state (lane G6's `onAttachAnswerFiles`). The card owns the answer set; a refusal
   * reaches it as a throw. The remote surface stages through the owning host's `files` route.
   */
  const attachChatAnswerFiles = useCallback(
    async (files: readonly File[]): Promise<readonly ReferenceFileReceipt[]> => {
      const target = chatTargetRef.current;
      if (target === null || files.length === 0) return [];
      const signal = chatLaneAbortRef.current.signal;
      const receipts: ReferenceFileReceipt[] = [];
      for (const file of files) {
        signal.throwIfAborted();
        receipts.push(
          await stageReferenceChatFile({ transport: chatFileTransport }, target, file, signal, {
            fileCount: receipts.length,
            turnBytes: receipts.reduce((sum, entry) => sum + entry.receipt.sizeBytes, 0),
          }),
        );
      }
      return receipts;
    },
    [chatFileTransport],
  );

  /** The card the original pane is waiting on. Its press and focus rules are the card's own. */
  const chatPromptCard = useMemo(() => {
    if (chatPrompt === null || chatScreenRevision === null) return null;
    return (
      <ReferencePromptCard
        // Returning to identical content after a clear or transition is still a new card.
        key={chatPromptGenerationRef.current}
        prompt={chatPrompt}
        screenRevision={chatScreenRevision}
        typedAnswer={chatTypedAnswer}
        error={chatPromptError}
        onAnswer={answerChatPrompt}
        onPromptChanged={() => {
          // The screen moved under the answer: say so and re-read it before anything else.
          setChatPromptError(CHAT_PROMPT_CHANGED_MESSAGE);
          setChatPromptRefresh((generation) => generation + 1);
        }}
        onAnswered={(toMessageBox) => {
          setChatTypedAnswer(null);
          if (toMessageBox) chatComposerRef.current?.focus();
        }}
        onTypedAnswerDone={() => setChatTypedAnswer(null)}
        onOpenTerminal={() => setViewMode("terminal")}
        /* Lane G6 parity with DesktopChatPane: the card keys its answer set by this pane's own
           target, and stages through the owning host's files route. */
        {...answerAttachSeam(attachChatAnswerFiles, chatTargetKey)}
      />
    );
  }, [answerChatPrompt, attachChatAnswerFiles, chatPrompt, chatPromptError, chatScreenRevision, chatTargetKey, chatTypedAnswer, setViewMode]);

  // The pane's requests resolved: the answer sets staged under it belong to a question the thread
  // has moved past, so they are pruned rather than kept for a card that will not return.
  useEffect(() => {
    if (chatTargetKey === null || chatPrompt !== null) return;
    referenceAnswerAttachmentStore.clearScope(chatTargetKey);
  }, [chatPrompt, chatTargetKey]);

  /** Older pages first, then the newest page and the user's own pending echoes. */
  const chatTranscript = useMemo(
    () => {
      const all = collapseAgentFailureTurns(
        chatOlderMessages.length === 0 ? chatMessages : [...chatOlderMessages, ...chatMessages],
      );
      // A turn id is its content, so a repeated turn repeats it: each repeat gets its own key.
      const seen = new Map<string, number>();
      return all.map((message) => {
        const repeat = seen.get(message.id) ?? 0;
        seen.set(message.id, repeat + 1);
        return repeat === 0 ? message : { ...message, id: `${message.id}~${repeat}` };
      });
    },
    [chatMessages, chatOlderMessages],
  );

  // Said beside the message box: at the top of the transcript it is scrolled out of sight.
  const chatStaleWarning =
    chatWarnings.includes(CHAT_REFRESH_WARNING) && chatTranscript.some((message) => !message.id.startsWith("pending-"))
      ? CHAT_REFRESH_WARNING
      : null;
  /* A tunnel that died while the chat is on screen meets no foreground or online event: the failed
     read replaces it. Once a replacement was refused, the link discovery opens when the computer
     answers again is taken over instead of waiting for a tap on Retry. */
  const activeLinkDead = activeTunnelConnection?.isClosed === true && chatWarnings.includes(CHAT_REFRESH_WARNING);
  const spareLinkOpen = activeTunnelConnection
    ? accountDiscovery.peekConnection(activeTunnelConnection.machine.machineId) !== null
    : false;
  useEffect(() => {
    if (tunnelResume === "idle" && activeLinkDead) void resumeTunnel(false);
    if (tunnelResume === "failed" && spareLinkOpen) void resumeTunnel(true);
  }, [activeLinkDead, resumeTunnel, spareLinkOpen, tunnelResume]);

  const chatSentPrompts = useMemo(() => {
    const seen = new Set<string>();
    const prompts: string[] = [];
    for (const message of chatTranscript) {
      if (message.role !== "user" || message.pending || message.id.startsWith("pending-")) continue;
      const text = message.content.trim();
      if (!text || seen.has(text)) continue;
      seen.add(text);
      prompts.push(text);
    }
    return prompts;
  }, [chatTranscript]);

  const chatThreadChips = useMemo(
    () =>
      (model.context.terminalTabs ?? []).map((tab) => ({
        id: tab.id,
        kind: "thread" as const,
        label: tab.label,
        ...(tab.worktreeLabel ? { detail: tab.worktreeLabel } : {}),
      })),
    [model.context.terminalTabs],
  );

  const chatDerivedControls = useMemo(
    () =>
      composerControlsFromCapabilities(chatPage?.composer ?? null, {
        onControlChange: (controlId, valueId, apply) => {
          applyChatControl({ controlId, valueId, label: valueId, apply });
        },
        threads: chatThreadChips,
      }),
    [applyChatControl, chatPage?.composer, chatThreadChips],
  );

  const workspaceFilesCapable = chatGateway?.capabilities.includes(REFERENCE_WORKSPACE_FILES_V1) === true;
  const searchChatWorkspaceFiles = useCallback(async (query: string): Promise<readonly ChipItem[]> => {
    const live = chatTargetRef.current;
    const sessionId = chatSessionIdRef.current;
    const bearer = chatTokenRef.current;
    if (!live || !sessionId || !bearer) return [];
    const params = new URLSearchParams();
    params.set("ownerId", live.target.ownerId);
    params.set("epoch", live.target.epoch);
    params.set("backendSessionId", live.target.backendSessionId);
    params.set("q", query);
    params.set("limit", "40");
    const path = `${referenceChatRoute(sessionId, "workspace-files")}?${params.toString()}`;
    try {
      const response = await remoteFetch(chatBaseUrlRef.current, path, {
        headers: { Authorization: `Bearer ${bearer}` },
        signal: chatLaneAbortRef.current.signal,
      });
      if (!response.ok) return [];
      const body = (await response.json()) as Partial<ReferenceWorkspaceFilesResponse> | null;
      const files = Array.isArray(body?.files) ? body.files : [];
      return files
        .filter((entry): entry is string => typeof entry === "string" && entry.length > 0)
        .map((filePath) => ({
          id: filePath,
          kind: "file" as const,
          label: filePath,
        }));
    } catch {
      return [];
    }
  }, []);

  const chatChipSources = useMemo<ChipSources | undefined>(() => {
    const base = chatDerivedControls.chipSources;
    if (!workspaceFilesCapable || chatReferenceTarget === null) return base;
    return {
      ...base,
      files: searchChatWorkspaceFiles,
    };
  }, [chatDerivedControls.chipSources, chatReferenceTarget, searchChatWorkspaceFiles, workspaceFilesCapable]);

  const chatVoiceFetch = useMemo<VoiceFetch | null>(() => {
    const base = transportBaseUrl;
    const bearer = token;
    if (!base || !bearer) return null;
    return async (path, init) => {
      const response = await remoteFetch(base, path, {
        method: init?.method ?? "GET",
        headers: { Authorization: `Bearer ${bearer}`, ...(init?.body === undefined ? {} : { "Content-Type": "application/json" }) },
        body: init?.body,
      });
      const body = new Uint8Array(await response.arrayBuffer());
      return { status: response.status, body };
    };
  }, [token, transportBaseUrl]);
  const openChatLiveWs = useCallback(
    async (path: string): Promise<WebSocket | TunnelWebSocket> => {
      if (!transportBaseUrl || !token) throw new Error("No chat host connection is open.");
      return remoteOpenSocket(transportBaseUrl, path, token);
    },
    [token, transportBaseUrl],
  );
  const chatLiveVoicePort = useMemo(
    () =>
      chatVoiceFetch
        ? mobileNativeLiveVoicePort(remoteLiveVoicePort(chatVoiceFetch, openChatLiveWs))
        : null,
    [chatVoiceFetch, openChatLiveWs],
  );
  const chatVoicePort = useMemo(() => {
    if (!chatVoiceFetch) return null;
    const voicePort = remoteVoicePort(chatVoiceFetch);
    return chatLiveVoicePort ? attachLiveVoicePort(voicePort, chatLiveVoicePort) : voicePort;
  }, [chatLiveVoicePort, chatVoiceFetch]);
  const chatVoiceConversation = useVoiceConversation({
    port: chatVoicePort,
    send: (text) => handleChatComposerSend(text, false),
    messages: chatTranscript,
  });
  const chatHostStt = useMemo<HostSttOption | null>(() => {
    if (!chatVoicePort || !chatVoiceConversation?.status) return null;
    return {
      port: chatVoicePort,
      enabled: chatVoiceConversation.status.available === true,
    };
  }, [chatVoiceConversation?.status, chatVoicePort]);
  const mobileKeyboardOpen = softKeyboardOpen && !desktopSidebar;

  /** What the message box says while a prompt waits, so the user knows what typing does. */
  const chatComposerPlaceholder =
    chatPrompt !== null ? referenceAnswerHint(chatPrompt) : undefined;

  const [newWorktreeOpen, setNewWorktreeOpen] = useState(false);
  const [newWorktreeName, setNewWorktreeName] = useState("");
  const [newWorktreeError, setNewWorktreeError] = useState<PlainError | string | null>(null);
  /** Why the open project cannot take a new worktree from here; the sheet shows only this. */
  const [newWorktreeRefusal, setNewWorktreeRefusal] = useState<string | null>(null);
  const [newWorktreeBusy, setNewWorktreeBusy] = useState(false);
  const [worktreeFilterMachineId, setWorktreeFilterMachineId] = useState<string | "all">("all");
  const [worktreeSearchQuery, setWorktreeSearchQuery] = useState("");
  const [worktreeFilterOpen, setWorktreeFilterOpen] = useState(false);
  const [newWorktreeTarget, setNewWorktreeTarget] = useState<{
    machineId: string | null;
    workspaceId: string;
    machineDisplayName?: string;
  } | null>(null);
  const newWorktreeSlug = worktreeSlugFrom(newWorktreeName);
  const newWorktreeProject = checkoutProjectLabel(
    sidebarSections.find((section) =>
      section.model?.projects.some((project) =>
        project.members.some((member) => member.workspaceId === newWorktreeTarget?.workspaceId)),
    )?.model,
    newWorktreeTarget?.workspaceId,
  );
  const newWorktreeTargetLabel = [
    newWorktreeProject ? `In ${newWorktreeProject}` : null,
    newWorktreeTarget?.machineDisplayName ? `on ${newWorktreeTarget.machineDisplayName}` : null,
  ].filter(Boolean).join(" ");
  const openWorktreeDialogFor = useCallback((target: { machineId: string | null; workspaceId: string; machineDisplayName?: string } | null) => {
    if (!target?.workspaceId || target.workspaceId.startsWith("ssh:")) return;
    setNewWorktreeTarget(target);
    setNewWorktreeName("");
    setNewWorktreeError(null);
    setNewWorktreeRefusal(null);
    setNewWorktreeOpen(true);
  }, []);
  /* An SSH project's worktrees are made on the paired computer that hosts the checkout, the same
     way New terminal routes there; the computer reaching it over SSH cannot. With no such computer
     online the sheet says so and why, instead of the action doing nothing. */
  const createWorktree = useCallback(() => {
    const { workspaceId, worktreeSlug, worktreePath } = model.context;
    if (!workspaceId || !token) return;
    if (!workspaceId.startsWith("ssh:")) {
      openWorktreeDialogFor({ machineId: activeMachineId, workspaceId });
      return;
    }
    const owned = isAccountMode && activeMachineId
      ? sshOwnerTarget(sidebarSections, activeMachineId, workspaceId, worktreeSlug, worktreePath)
      : null;
    if (owned && !owned.node.workspaceId.startsWith("ssh:")) {
      openWorktreeDialogFor({
        machineId: owned.machineId,
        workspaceId: owned.node.workspaceId,
        machineDisplayName: sidebarSections.find((section) => section.machineId === owned.machineId)?.label,
      });
      return;
    }
    const via = activeTunnelConnection ? machineDisplayLabel(activeTunnelConnection.machine) : null;
    setNewWorktreeTarget(null);
    setNewWorktreeName("");
    setNewWorktreeError(null);
    setNewWorktreeRefusal(
      `${via || "This computer"} reaches this project over SSH and can't add worktrees to it. Open the project under the computer that hosts it, then add the worktree there.`,
    );
    setNewWorktreeOpen(true);
  }, [activeMachineId, activeTunnelConnection, isAccountMode, model.context, openWorktreeDialogFor, sidebarSections, token]);
  /** One request to a worktree route on `machineId`: the active link when it is that machine, then
   * the discovery tunnel the sidebar already reads through, otherwise a fresh account connection
   * that is closed afterwards. Null when it is unreachable. */
  const worktreeRequest = useCallback(async (
    machineId: string | null,
    path: string,
    init: { readonly method: "GET" | "POST" | "DELETE"; readonly body?: string; readonly signal?: AbortSignal },
  ): Promise<WorktreeResponse | null> => {
    // A limited or suspended account opens no new session on any computer.
    if (planLimitSuspendedRef.current) return null;
    const headers = (bearer: string) => ({
      Authorization: `Bearer ${bearer}`,
      ...(init.body === undefined ? {} : { "Content-Type": "application/json" }),
    });
    if (token && (!isAccountMode || !machineId || machineId === activeMachineId)) {
      const response = await remoteFetch(transportBaseUrl, path, {
        method: init.method,
        headers: headers(token),
        body: init.body,
        signal: init.signal,
      });
      return { status: response.status, body: await response.text() };
    }
    if (!isAccountMode || !machineId) return null;
    const send = async (link: { transport: Pick<TunnelTransport, "fetchLike">; deviceToken: string }) => {
      const response = await link.transport.fetchLike(path, {
        method: init.method,
        headers: headers(link.deviceToken),
        ...(init.body === undefined ? {} : { body: init.body }),
        ...(init.signal === undefined ? {} : { signal: init.signal }),
      });
      return { status: response.status, body: new TextDecoder().decode(response.body) };
    };
    return overMachineLink(accountDiscoveryRef.current, machineId, send, init.signal);
  }, [activeMachineId, isAccountMode, token, transportBaseUrl]);
  const submitNewWorktree = useCallback(async () => {
    const target = newWorktreeTarget ?? (model.context.workspaceId ? { machineId: activeMachineId, workspaceId: model.context.workspaceId } : null);
    const workspaceId = target?.workspaceId ?? null;
    if (!workspaceId || newWorktreeBusy) return;
    const slug = worktreeSlugFrom(newWorktreeName);
    if (!slug) {
      setNewWorktreeError("Use letters, numbers or dashes.");
      return;
    }
    setNewWorktreeError(null);
    setCreationError(null);
    setNewWorktreeBusy(true);
    try {
      const targetMachineId = target?.machineId ?? null;
      const useActive = Boolean(token) && (!isAccountMode || !targetMachineId || targetMachineId === activeMachineId);
      if (!useActive && !(isAccountMode && targetMachineId)) return;
      const response = await worktreeRequest(targetMachineId, WORKTREES_ROUTE, {
        method: "POST",
        body: JSON.stringify({
          requestId: crypto.randomUUID(),
          workspaceId,
          worktree: { wsId: workspaceId, slug },
        }),
      });
      if (!response) {
        setNewWorktreeError(
          "Couldn't reach that computer. Check that Ferryx is running on it.",
        );
        return;
      }
      if (response.status < 200 || response.status >= 300) {
        console.warn("Worktree creation refused", response.status);
        setNewWorktreeError(
          response.status === 409
            ? "A worktree with that name already exists."
            : plainError(
                { status: response.status, message: `HTTP ${response.status}` },
                "Couldn't create the worktree.",
              ),
        );
        return;
      }
      setNewWorktreeOpen(false);
      if (!useActive && targetMachineId) {
        const machineMeta = accountDiscovery.machines.find((m) => m.machineId === targetMachineId);
        openPhoneSessionRef.current({
          machineId: targetMachineId,
          machineDisplayName: target?.machineDisplayName ?? machineMeta?.displayName ?? "",
          machinePlatform: machineMeta?.platform ?? "",
          machineOnline: machineMeta?.online ?? true,
          workspaceId,
          worktreeSlug: slug,
          worktreeLabel: slug,
          sessionId: null,
        });
      } else {
        await selectContext({ workspaceId, worktreeSlug: slug, worktreeLabel: null });
        if (phoneHome) phoneNav.openSession();
      }
    } catch (error) {
      console.warn("Worktree creation failed", error);
      setNewWorktreeError(plainError(error, "Couldn't create the worktree."));
    } finally {
      setNewWorktreeBusy(false);
    }
  }, [accountDiscovery.machines, activeMachineId, isAccountMode, model.context.workspaceId, newWorktreeBusy, newWorktreeName, newWorktreeTarget, phoneHome, phoneNav, selectContext, token, worktreeRequest]);

  /* Chat and terminal file links open the read-only viewer under the active session (or managed
     worktree when a chat runs without a PTY). The target pins the owning machine so a machine
     switch never reads from the wrong computer, and any context switch or disconnect dismisses
     the sheet. */
  const [fileViewerTarget, setFileViewerTarget] = useState<FileViewerTarget | null>(null);
  const fileViewerScopeKey = `${token ? "1" : "0"}\u0000${activeMachineId ?? ""}\u0000${effectiveSessionId ?? ""}\u0000${model.context.workspaceId ?? ""}\u0000${model.context.worktreeSlug ?? ""}\u0000${normalizeRemoteWorktreePath(model.context.worktreePath) ?? ""}\u0000${phoneHome ? phoneNav.screen.kind : "wide"}`;
  useEffect(() => {
    setFileViewerTarget(null);
  }, [fileViewerScopeKey]);
  const canOpenFile = Boolean(effectiveSessionId || (model.context.workspaceId && model.context.worktreeSlug));
  const openChatFile = useCallback((path: string, line?: number) => {
    if (effectiveSessionId) {
      setFileViewerTarget({
        sessionId: effectiveSessionId,
        path,
        machineId: activeMachineId,
        ...(line ? { line } : {}),
        ...(chatAgentTypeRef.current ? { registryId: canonicalReferenceRegistryId(chatAgentTypeRef.current) } : {}),
      });
      return;
    }
    if (model.context.workspaceId && model.context.worktreeSlug) {
      setFileViewerTarget({
        worktreeId: `${model.context.workspaceId}/${model.context.worktreeSlug}`,
        path,
        machineId: activeMachineId,
        ...(line ? { line } : {}),
      });
    }
  }, [activeMachineId, effectiveSessionId, model.context.workspaceId, model.context.worktreeSlug]);
  /* The gateway resolves a session's paths against its registered root and falls back to the
     shell's live working directory inside that root; forwarding the token directly avoids
     double-prefixing sessions spawned in a subdirectory of the checkout. */
  const openTerminalFile = useCallback((path: string, line?: number) => {
    openChatFile(path, line);
  }, [openChatFile]);
  const closeFileViewer = useCallback(() => setFileViewerTarget(null), []);
  const readWorktreeFile = useCallback(
    (body: string, options?: FileReadSendOptions) =>
      worktreeRequest(
        options?.machineId !== undefined ? options.machineId : activeMachineId,
        WORKTREE_FILE_READ_ROUTE,
        { method: "POST", body, signal: options?.signal },
      ),
    [activeMachineId, worktreeRequest],
  );
  const mediaStreamTransport = useMemo<MediaStreamTransport>(() => {
    const fetchStreamRange: MediaStreamTransport["fetchStreamRange"] = async (
      streamToken,
      rangeHeader,
      options,
    ) => {
      const targetMachineId = options?.machineId !== undefined ? options.machineId : activeMachineId;
      const path = `${WORKTREE_FILE_STREAM_PREFIX}${encodeURIComponent(streamToken)}`;
      if (activeTunnelConnection && (!isAccountMode || !targetMachineId || targetMachineId === activeMachineId)) {
        const res = await activeTunnelConnection.transport.fetchLike(path, {
          method: "GET",
          headers: { Range: rangeHeader },
          signal: options?.signal,
        });
        return { status: res.status, body: res.body };
      }
      if (!isAccountMode || !targetMachineId) {
        const res = await remoteFetch(transportBaseUrl, path, {
          method: "GET",
          headers: { Range: rangeHeader },
          signal: options?.signal,
        });
        return { status: res.status, body: new Uint8Array(await res.arrayBuffer()) };
      }
      return overMachineLink(
        accountDiscoveryRef.current,
        targetMachineId,
        async (link) => {
          const res = await link.transport.fetchLike(path, {
            method: "GET",
            headers: { Range: rangeHeader },
            signal: options?.signal,
          });
          return { status: res.status, body: res.body };
        },
        options?.signal,
      );
    };

    return {
      openStream: (body, options) =>
        worktreeRequest(
          options?.machineId !== undefined ? options.machineId : activeMachineId,
          WORKTREE_FILE_STREAM_OPEN_ROUTE,
          { method: "POST", body, signal: options?.signal },
        ),
      closeStream: async (streamToken, machineId) => {
        await worktreeRequest(
          machineId !== undefined ? machineId : activeMachineId,
          `${WORKTREE_FILE_STREAM_PREFIX}${encodeURIComponent(streamToken)}`,
          { method: "DELETE" },
        ).catch(() => undefined);
      },
      resolveDirectUrl: (streamToken, machineId) => {
        // Native mobile webviews route through the loopback proxy (avoids CSP and Android cleartext blocks).
        if (detectPreviewRuntime() === "native") return null;
        if (activeTunnelConnection || transport.type === "relay" || isAccountMode) return null;
        if (machineId && machineId !== activeMachineId) return null;
        const base = transportBaseUrl.replace(/\/+$/, "");
        if (!base.startsWith("http://") && !base.startsWith("https://")) return null;
        if (relayE2EFor(base)) return null;
        if (
          typeof window !== "undefined" &&
          window.location.protocol === "https:" &&
          base.startsWith("http://")
        ) {
          return null;
        }
        return `${base}${WORKTREE_FILE_STREAM_PREFIX}${encodeURIComponent(streamToken)}`;
      },
      startNativeProxy: detectPreviewRuntime() === "native"
        ? async (streamToken, machineId, signal) => {
            const isOtherMachine = Boolean(machineId && machineId !== activeMachineId);
            const peerMachine = isOtherMachine
              ? accountDiscoveryRef.current.machines.find((m) => m.machineId === machineId) ?? null
              : null;
            if (isOtherMachine && !peerMachine) return null;
            const targetMachineId =
              peerMachine?.machineId ??
              activeTunnelConnection?.machine.machineId ??
              activeHost?.machineId ??
              null;
            const epoch = peerMachine
              ? String(peerMachine.enrollmentEpoch)
              : activeTunnelConnection
                ? String(activeTunnelConnection.machine.enrollmentEpoch)
                : activeHost?.enrollmentEpoch ?? null;
            const attachKey =
              peerMachine?.attachPublicKey ??
              activeTunnelConnection?.machine.attachPublicKey ??
              activeHost?.attachPublicKey ??
              null;
            const targetRelayOrigin = peerMachine
              ? peerMachine.relayOrigin || relayUrl
              : activeTunnelConnection
                ? activeTunnelConnection.machine.relayOrigin || relayUrl
                : activeHost?.relayOrigin ?? null;
            const directWsUrl =
              !peerMachine && !activeTunnelConnection && transport.type !== "relay" ? transport.url : null;
            if ((!token && !accountSessionToken) || !targetMachineId || !epoch || !attachKey) return null;
            const session: { relayOrigin: string | null; sessionId: string } | null = directWsUrl
              ? { relayOrigin: targetRelayOrigin, sessionId: "direct" }
              : peerMachine || activeTunnelConnection
                ? await dialRelay({
                    relayOrigin: relayUrl,
                    machineId: targetMachineId,
                    route: accountHomeRelayRoute(relayUrl, targetMachineId),
                    allocate: (origin, s) =>
                      allocateSession(origin, accountSessionToken ?? "", targetMachineId, s),
                    open: (origin, sessionId) => ({
                      relayOrigin: origin === relayUrl ? targetRelayOrigin ?? relayUrl : origin,
                      sessionId,
                    }),
                  })
                : targetRelayOrigin && token
                  ? await dialRelay({
                      relayOrigin: targetRelayOrigin,
                      machineId: targetMachineId,
                      route: hostHomeRelayRoute(hostId),
                      allocate: (origin, s) =>
                        allocateE2ESession(origin, token, targetMachineId, undefined, s),
                      open: (origin, sessionId) => ({ relayOrigin: origin, sessionId }),
                    })
                  : null;
            if (!session || signal?.aborted) return null;
            const { invoke } = await import("@tauri-apps/api/core");
            const started = await invoke<{ streamId: string; port: number; url: string }>(
              "media_stream_start",
              {
                request: {
                  machineId: targetMachineId,
                  sessionId: session.sessionId,
                  enrollmentEpoch: epoch,
                  pinnedMachineAttachPublicKey: attachKey,
                  relayOrigin: session.relayOrigin,
                  directWsUrl,
                  streamToken,
                },
              },
            );
            return started?.streamId && started?.url ? started : null;
          }
        : undefined,
      stopNativeProxy: detectPreviewRuntime() === "native"
        ? async (streamId) => {
            const { invoke } = await import("@tauri-apps/api/core");
            await invoke("media_stream_stop", { streamId }).catch(() => undefined);
          }
        : undefined,
      fetchStreamRange,
      withStreamLink: async (machineId, signal, run) => {
        const targetMachineId = machineId !== undefined ? machineId : activeMachineId;
        if (
          !isAccountMode ||
          !targetMachineId ||
          (activeTunnelConnection && targetMachineId === activeMachineId)
        ) {
          return run(fetchStreamRange);
        }
        return overMachineLink(
          accountDiscoveryRef.current,
          targetMachineId,
          (link) =>
            run(async (streamToken, rangeHeader, opts) => {
              const path = `${WORKTREE_FILE_STREAM_PREFIX}${encodeURIComponent(streamToken)}`;
              const res = await link.transport.fetchLike(path, {
                method: "GET",
                headers: { Range: rangeHeader },
                signal: opts?.signal ?? signal,
              });
              return { status: res.status, body: res.body };
            }),
          signal,
        );
      },
    };
  }, [
    accountSessionToken,
    activeHost,
    activeMachineId,
    activeTunnelConnection,
    hostId,
    isAccountMode,
    relayUrl,
    token,
    transport.type,
    transport.url,
    transportBaseUrl,
    worktreeRequest,
  ]);

  /* Phone worktree delete: the row's Delete opens the confirm sheet; success refetches the list. */
  const [deleteWorktreeTarget, setDeleteWorktreeTarget] = useState<WorktreeDeleteTarget | null>(null);
  const openDeleteWorktree = useCallback(({ machineId, node }: RemoteSidebarTarget) => {
    if (!node.worktreeSlug) return;
    // A managed row's lifecycle key is `w:<wsId>/<slug>` (`w:<machineId>~<wsId>/<slug>` under key
    // format 2): the branch's own workspace id, which can differ from the project group that lists
    // the row. The computer deletes by its own workspace id, so the machine part is dropped.
    const suffix = `/${node.worktreeSlug}`;
    const wsId = node.lifecycleKey.startsWith("w:") && node.lifecycleKey.endsWith(suffix)
      ? plainLaneWorkspaceId(node.lifecycleKey.slice(2, -suffix.length))
      : node.workspaceId;
    setDeleteWorktreeTarget({
      machineId: isAccountMode ? machineId : null,
      workspaceId: node.workspaceId,
      wsId: wsId || node.workspaceId,
      slug: node.worktreeSlug,
      label: node.label,
    });
  }, [isAccountMode]);
  const retryAccountMachine = accountDiscovery.retryMachine;
  const onSidebarChanged = useCallback((machineId: string | null) => {
    setSidebarRefreshKey((key) => key + 1);
    // An account computer's rows come from discovery, which the sidebar refresh alone does not
    // re-read: without an open tunnel a deleted row stayed until a reload. Re-probe it the way
    // pull to refresh does.
    if (machineId) void retryAccountMachine(machineId);
  }, [retryAccountMachine]);
  const worktreeParity = useRemoteWorktreeActions({
    sections: sidebarSections,
    send: worktreeRequest,
    onChanged: onSidebarChanged,
    onAddWorktree: openWorktreeDialogFor,
  });
  const onWorktreeDeleted = useCallback((
    target: WorktreeDeleteTarget,
    note: string | null,
    receipt?: WorktreeRetirementReceipt | null,
  ) => {
    setDeleteWorktreeTarget(null);
    onSidebarChanged(target.machineId);
    toast.success(`Deleted ${target.label}`, {
      ...(note ? { description: note } : {}),
      // Restore has no other surface, so its toast stays until dismissed.
      ...(receipt ? { action: worktreeParity.restoreAction(target, receipt), duration: Infinity, closeButton: true } : {}),
    });
  }, [onSidebarChanged, worktreeParity.restoreAction]);

  /* Phone alerts and session mute/panel presence speak to the paired gateway with this device's bearer. */
  const phonePushRequest = useCallback<PushRequest>((path, init = {}) => {
    if (!token) return Promise.reject(new Error("This device is not paired."));
    return remoteFetch(transportBaseUrl, path, {
      ...init,
      headers: { ...(init.headers as Record<string, string> | undefined), Authorization: `Bearer ${token}` },
    });
  }, [token, transportBaseUrl]);

  /* A search hit names a session that is opened once it appears in the model. Account mode has no
     device token until a worktree opens, so there it resolves through the account inventory. A
     session that never appears is reported once its wait runs out. */
  const [requestedSessionId, setRequestedSessionId] = useState<string | null>(null);
  const openPhoneScreen = phoneNav.openSession;
  const requestedSessionRef = useRef<string | null>(null);
  requestedSessionRef.current = requestedSessionId;
  useEffect(() => {
    if (!requestedSessionId) return;
    const timer = setTimeout(() => {
      if (requestedSessionRef.current !== requestedSessionId) return;
      setRequestedSessionId(null);
      toast.error("That session isn't available anymore", {
        description: "It may have ended, or its computer is offline.",
      });
    }, REQUESTED_SESSION_TIMEOUT_MS);
    return () => clearTimeout(timer);
  }, [requestedSessionId]);
  useEffect(() => {
    if (!requestedSessionId || token || !accountSessionToken) return;
    const option = accountDiscovery.accountOptions.find((row) => row.sessionId === requestedSessionId && !row.unavailable);
    if (!option) return;
    setRequestedSessionId(null);
    openPhoneSessionRef.current(option);
  }, [requestedSessionId, token, accountSessionToken, accountDiscovery.accountOptions]);
  useEffect(() => {
    if (!requestedSessionId || !token || pending) return;
    const workspaceId = model.context.workspaceId;
    if (model.context.activeTerminal?.sessionId === requestedSessionId) {
      setRequestedSessionId(null);
      return;
    }
    const tab = model.context.terminalTabs?.find((row) => row.sessionId === requestedSessionId);
    const option = model.options.find((row) => row.sessionId === requestedSessionId && !row.unavailable);
    const target: RemoteContextOption | null = option
      ?? (tab && workspaceId
        ? {
            workspaceId: tab.workspaceId ?? workspaceId,
            worktreeSlug: tab.worktreeSlug ?? model.context.worktreeSlug,
            worktreeLabel: tabWorktreeLabel(tab, model.context.worktreeLabel),
            tabId: tab.id,
            sessionId: requestedSessionId,
          }
        : null);
    if (!target) return;
    setRequestedSessionId(null);
    void selectContext(target).then((ok) => {
      if (ok && phoneHome) openPhoneScreen();
    });
  }, [requestedSessionId, token, pending, model, selectContext, phoneHome, openPhoneScreen]);

  /* A tapped decision alert opens `/?panel=decision&session=<sessionRef>`. The panel is brought up on the surface in use (the
     phone's Supervisor home, the wide layout's Supervisor tab) and the card is focused by its
     exact sessionRef; a focus no card claims expires with a note instead of landing later. */
  const [sidebarView, setSidebarView] = useState<SidebarViewId>("supervisor");
  const [requestedSidebarView, setRequestedSidebarView] = useState<{ view: SidebarViewId; nonce: number } | null>(null);
  const showPanelForDecision = useCallback((_focus: DecisionFocus) => {
    if (phoneHome) phoneNav.selectTab("supervisor");
    else if (desktopSidebar) setRequestedSidebarView((prev) => ({ view: "supervisor", nonce: (prev?.nonce ?? 0) + 1 }));
  }, [phoneHome, phoneNav.selectTab, desktopSidebar]);
  const terminalPendingQuestionCount = useMemo(() => {
    const decisions = panelState.kind === "ready" ? panelState.snapshot.decisions : [];
    const currentInPanel = Boolean(
      effectiveSessionId &&
      decisions.some((decision) => backendSessionId(decision.sessionRef) === effectiveSessionId),
    );
    return decisions.length + (chatPrompt !== null && !currentInPanel ? 1 : 0);
  }, [chatPrompt, effectiveSessionId, panelState]);
  const handleJumpToPendingQuestions = useCallback(() => {
    if (chatPrompt !== null) {
      setViewMode("chat");
      return;
    }
    const firstDecision = panelState.kind === "ready" ? panelState.snapshot.decisions[0] : undefined;
    if (firstDecision) {
      showPanelForDecision({ sessionRef: firstDecision.sessionRef, seq: Date.now(), panel: "decision" });
      return;
    }
    setViewMode("chat");
  }, [chatPrompt, panelState, showPanelForDecision]);
  const decisionFocus = useDecisionDeepLink(showPanelForDecision, (expired) => {
    if (!expired.sessionRef) return;
    // The phone's Supervisor screen is only the chat: the supervisor says it there.
    if (phoneHome) setDecisionGoneAtMs(Date.now());
    else {
      toast.error("That decision isn't waiting anymore", {
        description: "It was answered, or its session ended.",
      });
    }
  }, Boolean(token || accountSessionToken));
  const decisionFocusApi = useMemo(
    () => ({ focus: decisionFocus.focus, acknowledge: decisionFocus.acknowledge }),
    [decisionFocus.focus, decisionFocus.acknowledge],
  );
  // A chat push opens its thread in the chat panel of whichever surface is in use.
  const chatThreadId = decisionFocus.focus?.panel === "chat" ? (decisionFocus.focus.threadId ?? null) : null;
  const supervisorSettings = panelFetch ? <PhoneSupervisorSettings key={JSON.stringify([phoneBots.scope, panelHostId])} fetchLike={panelFetch} /> : null;
  const panelBody = (
    <WidePanel
      // Keyed by the shown bot: nothing typed or read for another one survives a switch.
      key={phoneBots.scope}
      switcher={botSwitcher}
      lease={panelLease}
      state={panelState}
      now={phoneSupervisor.now}
      computerLabel={panelComputerLabel}
      transcript={phonePanel.transcript}
      actions={{ ...phonePanel.actions, turnOn: panelTurnOn, openSession: (ref) => openPanelSessionRef.current(ref) }}
      chat={phoneChat}
      chatThreadId={chatThreadId}
      orchestration={phoneOrchestration}
      settings={supervisorSettings}
    />
  );
  // The wide remote's Supervisor tab is the same panel the phone home shows: the pinned host's
  // PanelSurface, setup card included when no hub is running. No lanes list, no second surface.
  const sidebarSupervisor = isAccountMode && desktopSidebar
    ? {
        content: (
          <div data-testid="remote-sidebar-supervisor" className="flex min-h-0 flex-1 flex-col overflow-y-auto px-3 pb-3 pt-1 text-xs">
            {panelBody}
          </div>
        ),
      }
    : undefined;
  /* The panel is the screen: tell the gateway, so decision pushes are held back. */
  const { settings: remoteNotificationSettings } = useNotificationSettings();
  const panelIsScreen = (phoneHome && phoneNav.screen.kind === "home" && phoneNav.destination === "supervisor")
    || (desktopSidebar && isAccountMode && sidebarView === "supervisor");
  usePanelPresence(
    token ? phonePushRequest : null,
    panelIsScreen,
    undefined,
    remoteNotificationSettings.privacySilence,
  );
  const sessionMute = useMemo<SessionMute | null>(
    () => (token ? (sessionRef, muted) => muteSessionPush(phonePushRequest, sessionRef, muted) : null),
    [token, phonePushRequest],
  );

  /* The account inventory's first read is bounded: after 10 s it is reported as stalled, naming
     what timed out and offering Retry and the connection details instead of a spinner. */
  const accountInventoryReading = isAccountMode && (accountDiscovery.loading
    || Object.values(accountDiscovery.machineStatuses).some((status) => status.status === "tunneling"));
  const [accountReadAttempt, setAccountReadAttempt] = useState(0);
  const accountInventoryRead = useBoundedRead(
    accountInventoryReading ? `accountWorktrees:${accountReadAttempt}` : null,
    !accountInventoryReading,
  );
  useEffect(() => {
    if (accountInventoryRead === "stalled") recordDeviceDiagnostic("stalled_read", { read: "accountWorktrees" });
  }, [accountInventoryRead]);
  const retryStalledAccountRead = () => {
    setAccountReadAttempt((attempt) => attempt + 1);
    for (const machine of accountDiscovery.machines) void accountDiscovery.retryMachine(machine.machineId);
  };

  /* History search runs only inside the paired end-to-end channel, against a host that advertises
     it. A hit opens its session's chat and then jumps to the matched message. */
  const [searchOpen, setSearchOpen] = useState(false);
  const historySearchAvailable = e2eChannelUp && chatGateway?.capabilities.includes(HISTORY_SEARCH_CAPABILITY) === true;
  const searchHistory = useCallback((request: RemoteHistorySearchRequest, signal: AbortSignal) => {
    if (!token) return Promise.reject(new Error("NOT_CONNECTED"));
    return searchRemoteHistory({ baseUrl: transportBaseUrl, token, request, signal });
  }, [token, transportBaseUrl]);
  const openSearchHitSession = useCallback((hit: RemoteHistoryHit): boolean => {
    const sessionId = sessionIdForProviderSession(chatSessionRows, hit.providerSessionId);
    if (!sessionId) {
      toast.error("That conversation isn't open in a session on this computer.");
      return false;
    }
    setSearchOpen(false);
    setViewMode("chat");
    if (model.context.activeTerminal?.sessionId !== sessionId) setRequestedSessionId(sessionId);
    return true;
  }, [chatSessionRows, model.context.activeTerminal?.sessionId, setViewMode]);
  const [pendingJumpMessageId, setPendingJumpMessageId] = useState<string | null>(null);
  useEffect(() => {
    if (!pendingJumpMessageId || viewMode !== "chat") return;
    const target = document.querySelector<HTMLElement>(`[data-message-id="${CSS.escape(pendingJumpMessageId)}"]`);
    if (!target) return;
    target.scrollIntoView({ block: "start" });
    setPendingJumpMessageId(null);
  }, [chatMessages, chatOlderMessages, pendingJumpMessageId, viewMode]);

  /* The paired computer's dev-server preview sheet on the phone (native companion only; the web
     app shows the companion-required card). */
  const [previewOpen, setPreviewOpen] = useState(false);
  const [previewMachine, setPreviewMachine] = useState<PreviewMachine | null>(null);
  const previewRelayOrigin = activeTunnelConnection
    ? activeTunnelConnection.machine.relayOrigin || relayUrl
    : activeHost?.relayOrigin ?? null;
  const previewMachineId = activeTunnelConnection?.machine.machineId ?? activeHost?.machineId ?? null;
  const previewEpoch = activeTunnelConnection
    ? String(activeTunnelConnection.machine.enrollmentEpoch)
    : activeHost?.enrollmentEpoch ?? null;
  const previewAttachKey = activeTunnelConnection?.machine.attachPublicKey ?? activeHost?.attachPublicKey ?? null;
  const previewDirectUrl = !activeTunnelConnection && transport.type !== "relay" ? transport.url : null;
  useEffect(() => {
    setPreviewMachine(null);
    if (!previewOpen || !token || !previewMachineId || !previewEpoch || !previewAttachKey) return;
    const pinned = { machineId: previewMachineId, enrollmentEpoch: previewEpoch, machineAttachPublicKey: previewAttachKey };
    // The web app only names the machine (for the CLI forward); it never opens a preview stream.
    if (detectPreviewRuntime() !== "native") {
      setPreviewMachine({ ...pinned, sessionId: "", relayOrigin: previewRelayOrigin, directWsUrl: previewDirectUrl });
      return;
    }
    let cancelled = false;
    // A session is only valid on the relay that issued it, so the bridge dials that one.
    const open = (relayOrigin: string, sessionId: string) => ({ relayOrigin, sessionId });
    const session: Promise<{ relayOrigin: string | null; sessionId: string }> = previewDirectUrl
      ? Promise.resolve({ relayOrigin: previewRelayOrigin, sessionId: "direct" })
      : activeTunnelConnection
        ? dialRelay({
          relayOrigin: relayUrl,
          machineId: previewMachineId,
          route: accountHomeRelayRoute(relayUrl, previewMachineId),
          allocate: (origin, signal) => allocateSession(origin, accountSessionToken ?? "", previewMachineId, signal),
          open: (origin, sessionId) => open(origin === relayUrl ? previewRelayOrigin ?? relayUrl : origin, sessionId),
        })
        : previewRelayOrigin
          ? dialRelay({
            relayOrigin: previewRelayOrigin,
            machineId: previewMachineId,
            route: hostHomeRelayRoute(hostId),
            allocate: (origin, signal) => allocateE2ESession(origin, token, previewMachineId, undefined, signal),
            open,
          })
          : Promise.reject(new Error("This computer has no relay or direct route for a preview."));
    session.then(
      (opened) => {
        if (!cancelled) setPreviewMachine({ ...pinned, ...opened, directWsUrl: previewDirectUrl });
      },
      (error: unknown) => {
        if (!cancelled) console.warn("Preview session allocation failed", error);
      },
    );
    return () => {
      cancelled = true;
    };
  }, [
    accountSessionToken,
    activeTunnelConnection,
    hostId,
    previewAttachKey,
    previewDirectUrl,
    previewEpoch,
    previewMachineId,
    previewOpen,
    previewRelayOrigin,
    relayUrl,
    token,
  ]);
  const mintPreviewTicket = useCallback(() => {
    if (!token) return Promise.reject(new Error("This device is not paired."));
    return mintPreviewSocketTicket(transportBaseUrl, token);
  }, [token, transportBaseUrl]);
  const previewAccessScope: PreviewAccessScope = activeTunnelConnection ? "machine" : activeHost?.grantScope ?? "machine";
  const routeViaRelay = Boolean(activeTunnelConnection) || Boolean(activeHost?.relayOrigin);
  const mailRequiresE2E = routeViaRelay || transportBaseUrl.includes("/host/");
  /* Mail is offered whenever the host advertises it. A dropped secure channel is transient: an open
     Mail stays mounted and says it is reconnecting, and entry points stay visible but disabled. */
  const mailSupported =
    Boolean(token && transportBaseUrl) &&
    chatGateway?.capabilities.includes(REMOTE_MAIL_CAPABILITY) === true;
  const mailReconnecting = mailSupported && mailRequiresE2E && !e2eChannelUp;
  const canOpenMail = mailSupported && !mailReconnecting;
  const mailLabels = remoteMailLabels();
  const [mailUnreadCount, setMailUnreadCount] = useState(0);
  const [remoteMailTransport, setRemoteMailTransport] = useState<ReturnType<typeof createRemoteMailTransport> | null>(null);

  /* The phone app's own mail needs no computer. A paired computer's mail stays a separate, named source. */
  const openLocalMailRef = useRef<() => void>(() => {});
  const localMail = useLocalMail(() => openLocalMailRef.current());
  const [addingMail, setAddingMail] = useState<"first" | "another" | null>(null);
  const [mailSourceChoice, setMailSourceChoice] = useState<MailSourceKind | null>(null);
  const [unpairedMailOpen, setUnpairedMailOpen] = useState(false);
  const localMailAvailable = localMail.hasAccounts || addingMail !== null;
  const mailAvailable = mailSupported || localMailAvailable;
  const mailSource: MailSourceKind = mailSourceChoice ?? (localMailAvailable ? "local" : "paired");
  openLocalMailRef.current = () => {
    setMailSourceChoice("local");
    if (!token && !accountSessionToken) setUnpairedMailOpen(true);
    else if (phoneHome) phoneNav.selectTab("mail");
    else setViewMode("mail");
  };
  const addMailAccount = () => {
    setAddingMail(localMail.hasAccounts ? "another" : "first");
    openLocalMailRef.current();
    // An already mounted mail view takes this; a new one gets `initialSettingsPane`.
    if (localMail.hasAccounts) {
      window.dispatchEvent(new CustomEvent("ferryx:mail-open-settings", { detail: { pane: "mail-accounts" } }));
    }
  };
  const mailShown = phoneHome ? phoneNav.destination === "mail" : viewMode === "mail";
  /* A scheduled send coming due asks in front wherever the app is; Mail's own prompt covers the
     case where this phone's mail is on screen. */
  const dueSendPrompt = (localMailShown: boolean, computer: ScheduleComputer | null) =>
    localMail.transport && localMail.state === "ready" && !localMailShown ? (
      <Suspense fallback={null}>
        <ShellScheduledSendPrompt mail={localMail.transport} computer={computer} />
      </Suspense>
    ) : null;

  useEffect(() => {
    if (!mailShown) setAddingMail(null);
  }, [mailShown]);

  useEffect(() => {
    if (!mailAvailable && localMail.state !== "checking" && viewMode === "mail") {
      setViewMode("chat");
    }
  }, [localMail.state, mailAvailable, setViewMode, viewMode]);

  useEffect(() => {
    if (!phoneHome || phoneNav.destination !== "mail") return;
    const gone = localMail.transport ? !localMailAvailable && localMail.state !== "checking" : !mailSupported;
    if (gone) phoneNav.selectTab("supervisor");
  }, [localMail.state, localMail.transport, localMailAvailable, mailSupported, phoneHome, phoneNav.destination, phoneNav.selectTab]);

  useEffect(() => {
    if (!mailSupported || !token || !transportBaseUrl) {
      setRemoteMailTransport(null);
      return;
    }
    const mailTransport = createRemoteMailTransport({
      baseUrl: transportBaseUrl,
      token,
      requireE2E: mailRequiresE2E,
    });
    // The mail view binds this itself (MailSourceProvider), only while it shows this computer.
    setRemoteMailTransport(mailTransport);
    return () => setRemoteMailTransport(null);
  }, [mailSupported, mailRequiresE2E, token, transportBaseUrl]);

  useEffect(() => {
    if (!remoteMailTransport) {
      setMailUnreadCount(0);
      return;
    }
    // While reconnecting keep the last known count; the channel coming back refreshes it.
    if (!canOpenMail) return;
    const mailTransport = remoteMailTransport;
    let disposed = false;

    const refreshUnread = async () => {
      try {
        const res = await mailTransport.call("GetUnreadSummary", []);
        if (disposed || !res.ok) return;
        const parsed = JSON.parse(res.resultJson) as Partial<MailUnreadSummary> | null;
        if (parsed && typeof parsed.total_unread === "number" && Number.isFinite(parsed.total_unread)) {
          setMailUnreadCount(Math.max(0, parsed.total_unread));
        }
      } catch {
        // Non-fatal: keep last known unread badge count.
      }
    };

    void mailTransport.status().then((status) => {
      if (disposed) return;
      if (status.configured) {
        void refreshUnread();
      } else {
        setMailUnreadCount(0);
      }
    });

    const unsubscribe = mailTransport.subscribe(
      (event) => {
        if (disposed) return;
        if (event.kind === "unreadChanged" || event.kind === "newMail" || event.kind === "accountsChanged") {
          void refreshUnread();
        }
      },
      { passive: true },
    );

    return () => {
      disposed = true;
      unsubscribe();
    };
  }, [canOpenMail, remoteMailTransport]);

  const showPhoneHome = phoneHome
    && (phoneNav.screen.kind === "home" || (!token && !initialAccountTarget && phoneOpening === null));
  // The sign-in, incompatible-host and no-worktree-chosen screens show no pane.
  const paneScreen = Boolean(token) && !schemaBlocked;
  const shownMachineId = activeMachineId ?? DIRECT_SIDEBAR_MACHINE;
  const shownSection = sidebarSections.find((section) => section.machineId === shownMachineId);
  useSharedTabPanes(
    paneScreen ? sidebarMachines.find((machine) => machine.machineId === shownMachineId) ?? null : null,
    withWorktreePath(sidebarSelection, shownSection),
    setSharedTabPanes,
  );
  useRemotePaneMarks({
    machine: paneScreen ? sidebarMachines.find((machine) => machine.machineId === shownMachineId) ?? null : null,
    selection: paneSelection(selectedSessionEntry, sidebarSelection, shownSection),
    sessionId: effectiveSessionId,
    supported: chatGateway?.capabilities.includes(WORKSPACE_VIEW_CAPABILITY) === true,
    viewing: paneScreen && !showPhoneHome && phoneOpening === null && planLimitNotice === null
      && (viewMode === "chat" || viewMode === "terminal"),
  });

  // Every hook of this component sits above this line: the screens below return early.
  if (!token && !accountSessionToken) {
    return (
      <>
      {dueSendPrompt(unpairedMailOpen, null)}
      <UnpairedMailStart local={localMail} open={unpairedMailOpen} onOpenChange={setUnpairedMailOpen}>
        <AccountLoginPage
          relayUrl={relayUrl}
          notice={signedOutNotice}
          onLoginSuccess={(tok, email) => {
            setSignedOutNotice(null);
            storeAccountEmail(email);
            setAccountEmail(email || null);
            setAccountSessionToken(tok);
          }}
        />
      </UnpairedMailStart>
      </>
    );
  }

  if (schemaBlocked) {
    return (
      <>
      {dueSendPrompt(false, null)}
      <div
        data-testid="remote-schema-incompatible"
        className="flex min-h-dvh flex-col items-center justify-center gap-3 bg-chat-screen p-6 text-center text-chat-foreground"
      >
        <p role="alert" className="max-w-sm text-sm leading-relaxed">
          Client and host versions are incompatible — update Ferryx to reconnect safely.
        </p>
        <button
          type="button"
          onClick={() => void refreshChatIdentity()}
          className="flex h-11 items-center rounded-lg bg-chat-surface-raised px-4 text-sm font-medium transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
        >
          Check again
        </button>
      </div>
      </>
    );
  }

  const waitingTargets = collectWaitingTargets(model);
  const firstWaiting = waitingTargets.length > 0 ? waitingTargets[0] : null;
  const waitingCount = waitingTargets.length;
  const attentionAriaLabel = firstWaiting
    ? formatAttentionAriaLabel(firstWaiting, model.context, waitingCount)
    : "";
  // Signed in to the account but no worktree chosen yet: only the collapsed top picker
  // is shown and the body stays blank until an explicit choice.
  const accountPreselection = isAccountMode && !token;

  // Inventory status, one sentence per failed computer: the host chips name every machine, so
  // a failure that does not name its own leaves the person guessing which one to retry.
  const accountStatuses = Object.values(accountDiscovery.machineStatuses);
  const accountInventoryLoading =
    accountDiscovery.loading || accountStatuses.some((status) => status.status === "tunneling");
  // Once any worktree is listed, a computer still connecting is shown in its own section;
  // a page-level skeleton or "taking longer" banner above a full list is noise.
  // The same goes while the list itself is showing its own loading state.
  const accountInventoryBlocking =
    accountInventoryLoading &&
    accountDiscovery.accountOptions.length === 0 &&
    !sidebarSections.some((section) => section.state === "loading");
  const failedStatuses = accountStatuses.filter((status) => status.status === "error");
  const failedMachineIds = failedStatuses.map((status) => status.machine.machineId);
  // Machines already rendered as their own sidebar section show a single per-machine status card
  // via SectionState; suppress the duplicate top-level failure banner for those machines.
  const sectionHandledFailureIds = new Set(
    sidebarSections
      .filter((section) => section.state === "error" || section.state === "offline")
      .map((section) => section.machineId),
  );
  const unlistedFailedStatuses = failedStatuses.filter(
    (status) => !sectionHandledFailureIds.has(status.machine.machineId),
  );
  const unlistedFailedMachineIds = unlistedFailedStatuses.map((status) => status.machine.machineId);
  const failureMessages = [
    ...new Set(
      unlistedFailedStatuses.map((status) => pickerFailureMessage(status)),
    ),
  ];
  const accountInventorySettled =
    isAccountMode && !accountInventoryLoading && !accountDiscovery.error && accountDiscovery.accountOptions.length === 0;
  // Name the known cause of an empty picker instead of a generic line; never names machines.
  const accountEmptyReason = !accountInventorySettled || failedMachineIds.length > 0
    ? null
    : accountDiscovery.machines.length === 0
      ? "No computers linked to this account yet. Open Ferryx on your computer and sign in with the same email."
      : accountStatuses.some((status) => status.status === "offline")
        ? "Your computer is offline. Open Ferryx on it, then try again."
        : null;
  const accountPickerStatus =
    isAccountMode &&
    (accountInventoryBlocking || accountDiscovery.error || unlistedFailedMachineIds.length > 0 || accountEmptyReason || continuityNotice || !continuityLoaded) ? (
    <div data-testid="remote-account-inventory-status" className="space-y-1 pb-1">
      {continuityNotice || !continuityLoaded ? (
        <div className="mx-3 mt-1 mb-2 space-y-2 rounded-xl border border-chat-border bg-chat-surface-raised/60 px-3.5 py-2.5">
          <p role="status" className="text-sm leading-snug text-chat-foreground">{continuityNotice ?? continuityRestoreMessages.loading}</p>
          {currentRead?.kind === "failed" ? (
            <button
              type="button"
              aria-label="Retry session restore"
              onClick={() => retryPointerRead.current?.()}
              className="inline-flex min-h-11 items-center rounded-lg border border-chat-border bg-chat-surface px-3.5 text-sm font-medium text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            >
              Retry session restore
            </button>
          ) : null}
        </div>
      ) : null}
      {accountInventoryBlocking && accountInventoryRead !== "stalled" ? (
        <div role="status" aria-label="Loading worktrees" className="flex justify-center px-2 py-16">
          <LoaderCircle aria-hidden="true" className="size-6 animate-spin text-chat-foreground-tertiary motion-reduce:animate-none" />
        </div>
      ) : null}
      {accountInventoryBlocking && accountInventoryRead === "stalled" ? (
        <div data-testid="remote-account-inventory-stalled" className="space-y-1 px-2 py-1 text-sm text-chat-foreground">
          <p role="status">Loading worktrees from your computers is taking longer than expected.</p>
          <div className="flex flex-wrap gap-2">
            <button
              type="button"
              onClick={retryStalledAccountRead}
              className="flex h-11 items-center rounded-lg px-3 text-sm font-medium hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            >
              Retry
            </button>
            <button
              type="button"
              onClick={() => setMenuOpen(true)}
              className="flex h-11 items-center rounded-lg px-3 text-sm font-medium hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            >
              View connection details
            </button>
          </div>
        </div>
      ) : null}
      {accountDiscovery.error ? (
        <p role="alert" className="px-2 py-1 text-sm text-chat-foreground">{accountDiscovery.error}</p>
      ) : null}
      {accountEmptyReason ? (
        <p className="px-2 py-6 text-center text-sm text-chat-foreground-secondary">{accountEmptyReason}</p>
      ) : null}
      {unlistedFailedMachineIds.length > 0 ? (
        <div className="flex items-center gap-2 px-2 text-sm text-chat-foreground">
          <span role="alert" className="min-w-0 flex-1 break-words">
            {failureMessages.join(" ")}
          </span>
          <button
            type="button"
            aria-label="Retry loading worktrees"
            onClick={() => {
              for (const machineId of unlistedFailedMachineIds) void accountDiscovery.retryMachine(machineId);
            }}
            className="flex h-11 shrink-0 items-center rounded-lg px-3 text-sm font-medium text-worktree-sidebar-foreground transition-colors hover:bg-worktree-sidebar-accent focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          >
            Retry
          </button>
        </div>
      ) : null}
    </div>
  ) : null;

  const selectAccountOption = async (accountOpt: AccountWorktreeOption, source: "explicit" | "restore" = "explicit", createTerminal = false, launchOptions?: SelectContextLaunchOptions): Promise<boolean> => {
    if (planLimitSuspendedRef.current) return false;
    if (accountAcquireInFlightRef.current && !(source === "explicit" && accountAcquireInFlightRef.current.source === "restore")) return false;
    if (pendingSelectionRef.current) {
      if (source !== "explicit" || !selectsByItself(pendingSelectionRef.current)) return false;
      clearPendingSelection();
    }
    const continuityPublication = source === "explicit" ? beginContinuityPublication() : null;
    if (source === "explicit") {
      noteExplicitPick();
      exactContinuityRestoreRef.current = false;
      restoreAttemptInFlightRef.current = false;
      restoreAttemptedForTokenRef.current = accountSessionToken;
      setContinuityNotice(null);
    }
    // A new pick supersedes a timed-out attempt before the effect issues the new selection.
    lateSelectionRef.current = null;
    accountSelectionGenerationRef.current += 1;
    const currentSelectionGen = accountSelectionGenerationRef.current;
    const expectedToken = accountSessionToken;

    const target = {
      machineId: accountOpt.machineId,
      workspaceId: accountOpt.workspaceId,
      worktreeSlug: accountOpt.worktreeSlug,
      worktreeLabel: accountOpt.worktreeLabel,
      ...(accountOpt.worktreePath ? { worktreePath: accountOpt.worktreePath } : {}),
    };
    /* The exact-terminal identity is captured while the row is still trusted: the option
       may carry it, and the inventory snapshot from the same moment is the fallback. A
       later machine answer is compared against this, never used to define it. */
    const inventoryEpoch = accountOpt.sessionId
      ? accountDiscoveryRef.current.sessionInventories[accountOpt.machineId]?.entries.find(
          (entry) => entry.sessionId === accountOpt.sessionId,
        )?.daemonEpoch ?? null
      : null;
    const selectionTarget = {
      ...target,
      continuitySource: source,
      continuityPublication,
      sessionId: accountOpt.sessionId ?? null,
      daemonEpoch: (accountOpt as { daemonEpoch?: string | null }).daemonEpoch ?? inventoryEpoch,
      ...(accountOpt.attachOnly ? { attachOnly: true } : {}),
      ...(accountOpt.preferTerminal ? { preferTerminal: true } : {}),
      ...(createTerminal ? { createTerminal: true } : {}),
      ...(launchOptions ? { launchOptions } : {}),
    };
    setCreationError(null);

    // A relay drops an idle tunnel (about 2 minutes without traffic); a closed connection must be
    // reacquired, never reused, or every request on it fails with STREAM_CLOSED.
    if (activeTunnelConnection && !activeTunnelConnection.isClosed && token && activeMachineId === accountOpt.machineId) {
      // Same machine: keep the connection, gate the body until the exact target confirms.
      initialAccountSelectionAttemptedRef.current = false;
      setInitialAccountTarget(selectionTarget);
      if (source === "explicit") setAccountLastSelectedTarget(relayUrl, target);
      return true;
    }

    const acquisition = { source };
    accountAcquireInFlightRef.current = acquisition;
    let conn;
    try {
      conn = await accountDiscovery.acquireConnection(accountOpt.machineId);
    } finally {
      if (accountAcquireInFlightRef.current === acquisition) accountAcquireInFlightRef.current = null;
    }

    if (
      accountSelectionGenerationRef.current !== currentSelectionGen ||
      accountSessionTokenRef.current !== expectedToken ||
      !expectedToken
    ) {
      // Selection was invalidated while acquire was in flight (e.g. user logged out or switched selection).
      if (conn) {
        try {
          conn.close();
        } catch {}
      }
      return false;
    }
    if (planLimitSuspendedRef.current) {
      conn?.close();
      return false;
    }

    if (!conn) {
      if (source === "restore") {
        // The last session's computer is not answering: say so in the status line, not as an error banner.
        setContinuityNotice(continuityRestoreMessages["machine-offline"]);
        return false;
      }
      setCreationError(`Couldn't reach ${accountOpt.machineDisplayName || "your computer"}. Check that Ferryx is running on it, then try again.`);
      return false;
    }

    // Everything below belonged to the previous machine; the replaced connection is
    // closed by the activeTunnelConnection effect cleanup.
    clearPendingSelection();
    workspaceRefreshVersionRef.current += 1;
    setModel(EMPTY_MODEL);
    sessionEpochsRef.current.clear();
    sessionEpochMissesRef.current.clear();
    setSessionEpochs({});
    setActiveTunnelConnection(createAccountConnection({
      relayUrl,
      accountSessionToken: accountSessionToken!,
      machine: conn.machine,
      deviceToken: conn.deviceToken,
      httpTransport: conn.transport,
      httpClose: conn.close,
    }));
    setToken(conn.deviceToken);
    initialAccountSelectionAttemptedRef.current = false;
    setInitialAccountTarget(selectionTarget);
    if (source === "explicit") setAccountLastSelectedTarget(relayUrl, target);
    return true;
  };

  const renderLazy = (node: React.ReactNode) => (
    <Suspense
      fallback={
        <div
          data-testid="remote-workspace-loading"
          aria-live="polite"
          className="flex-1 flex flex-col items-center justify-center p-6 text-center space-y-2 bg-background text-foreground"
        >
          <LoaderCircle aria-hidden="true" className="size-5 animate-spin text-muted-foreground motion-reduce:animate-none" />
          <span className="text-sm text-muted-foreground">Loading...</span>
        </div>
      }
    >
      {node}
    </Suspense>
  );

  const offlineLastTarget = isAccountMode && !token && continuityLoaded
    ? resolveWaitingLastTarget(continuityPointer, accountDiscovery, getAccountLastSelectedTarget(relayUrl))
    : null;
  const headlessBrowserSupported = chatGateway?.capabilities.includes(HEADLESS_BROWSER_CAPABILITY) === true;
  const canOpenBrowser = canOpenBrowserView(Boolean(token), browserSessions.length, chatGateway?.capabilities);
  /* Only the iOS shell registers a push token (`request_push_permission` answers null elsewhere). */
  const phoneAlertsSupported = isIosCompanion();
  const CONNECTION_SHORT: Record<string, string> = {
    relay: "Relay",
    lan: "LAN",
    tailscale: "Tailscale",
  };
  const accountDirect = activeTunnelConnection ? directRouteStats : null;
  const activeRouteKind: CandidateEndpointType | "direct" | null = activeTunnelConnection
    ? accountDirect?.route === "direct" ? "direct" : "relay"
    : transport.type !== "relay"
      ? transport.type
      : routeViaRelay ? "relay" : null;
  const activeRouteLabel = activeRouteKind === null
    ? null
    : activeRouteKind === "direct"
      ? "Direct"
      : ROUTE_LABEL[activeRouteKind];
  const activeRouteReason = accountDirect && accountDirect.route !== "direct" ? accountDirect.reason : null;
  const activeRouteTitle = accountDirect
    ? accountDirect.route === "direct"
      ? "Connected directly to your computer (WebRTC)."
      : accountDirect.route === "attempting"
        ? "Trying a direct connection; traffic stays on the relay meanwhile."
        : `Through the relay${activeRouteReason ? ` (${activeRouteReason.replace(/_/g, " ")})` : ""}.`
    : undefined;

  const terminalTabs =
    effectiveModel.context.terminalTabs ?? model.context.terminalTabs ?? [];
  // Every desktop pane plus the running sessions of this worktree no pane shows.
  const sessionStripTabs = stripTabs(mirrorInventory(effectiveModel, activeMachineId), model.context.activeTabId ?? null, {
    workspaceId: model.context.workspaceId,
    worktreeSlug: model.context.worktreeSlug,
    worktreeLabel: model.context.worktreeLabel,
    activeMachineId,
    activeSessionId: effectiveSessionId,
    sharedPanes: sharedTabPanes,
  });
  // The phone's Sessions sheet lists what its home counts under this worktree: the home places a
  // session by its folder, so the strip alone misses shells another workspace id reported.
  const directPhone = !desktopSidebar && !isAccountMode;
  const listedSessions = phoneHome
    ? listedWorktreeSessions(sidebarSections.find((section) => section.machineId === activeMachineId), model.context)
    // A direct connection has one computer, and with no desktop window no worktree either.
    // Without a desktop tab the gateway only names its first project as open, so list every session.
    : directPhone ? listedWorktreeSessions(sidebarSections[0],
      model.context.activeTabId ? model.context : { workspaceId: null, worktreeSlug: null }) : null;
  // A direct connection's rows can miss sessions the strip knows (SSH), so they only add to it.
  const sheetStripTabs = listedSessions && phoneHome
    ? sessionStripTabs.filter((tab) =>
        tab.pane
          ? tab.active || !tab.sessionId || !listedSessions.elsewhere.has(tab.sessionId)
          : tab.active && !listedSessions.sessions.some((session) => session.sessionId === tab.sessionId))
    : sessionStripTabs;
  const sheetOnlySessions = listedSessions
    ? listedSessions.sessions.filter((session) => !sheetStripTabs.some((tab) => tab.sessionId === session.sessionId))
    : [];
  const placedTab = (tab: RemoteTerminalTabInfo): RemoteTerminalTabInfo => {
    const place = tab.sessionId ? listedSessions?.placeOf(tab.sessionId) : null;
    return place ? { ...tab, worktreeLabel: place } : tab;
  };
  const sessionSheetTabs: RemoteTerminalTabInfo[] = orderBySharedLayout<RemoteTerminalTabInfo>([...sheetStripTabs.map((tab) => placedTab(tab.pane ?? {
    id: tab.key,
    label: tab.label,
    ...(tab.givenName ? { givenName: tab.givenName } : {}),
    ...(tab.tabLabel ? { tabLabel: tab.tabLabel } : {}),
    ...(tab.sessionId ? { sessionId: tab.sessionId } : {}),
    ...(tab.agentType ? { agentType: tab.agentType } : {}),
    ...(tab.activity && tab.activity !== "failed" ? { activityState: tab.activity } : {}),
  })), ...arrangeBySharedLayout<RemoteTerminalTabInfo>(sheetOnlySessions.map((session) => placedTab({
    id: `session:${session.sessionId}`,
    label: sessionLabel(session, model.context.worktreeLabel),
    ...(hasOwnName(session, model.context.worktreeLabel) ? {} : { unnamed: true as const }),
    sessionId: session.sessionId,
    ...(session.agentType ? { agentType: session.agentType } : {}),
    ...(session.activityState ? { activityState: session.activityState } : {}),
  })), sharedTabPanes)], sharedTabPanes);
  const activeSessionSheetTab = sheetStripTabs.find((tab) => tab.active);
  const activeSessionSheetId = activeSessionSheetTab
    ? (activeSessionSheetTab.pane?.id ?? activeSessionSheetTab.key)
    : sessionSheetTabs.find((tab) => tab.sessionId && tab.sessionId === effectiveSessionId)?.id ?? null;
  /** New terminal in the open worktree. An SSH project's checkout is started on the paired
      machine that hosts it when that machine is online here (the computer reaching it over SSH
      cannot spawn there); otherwise the refusal names the computer. */
  const createTerminalHere = () => {
    const { workspaceId, worktreeSlug, worktreeLabel } = model.context;
    if (!workspaceId) return;
    const owned = isAccountMode && activeMachineId && workspaceId.startsWith("ssh:")
      ? sshOwnerTarget(sidebarSections, activeMachineId, workspaceId, worktreeSlug, model.context.worktreePath)
      : null;
    if (owned) {
      const option = sidebarRowOption(effectiveModel, owned);
      if ((option as Partial<AccountWorktreeOption>).machineId) {
        void selectAccountOption(option as AccountWorktreeOption, "explicit", true);
        return;
      }
    }
    void selectContext({ workspaceId, worktreeSlug, worktreeLabel, worktreePath: model.context.worktreePath ?? null }, true);
  };
  /** One pick from the worktree list, the tab strip or the Sessions sheet. */
  const selectMirrorOption = (option: RemoteContextOption) => {
    const accountOpt = (option as Partial<AccountWorktreeOption>).machineId
      ? (option as AccountWorktreeOption)
      : null;
    if (accountOpt) {
      void selectAccountOption(accountOpt).then((ok) => {
        // Pre-selection failures are reported inside the reopened picker, not the body.
        if (!ok) setSelectorOpen(true);
      });
      return;
    }
    void selectContext(option);
  };
  const activeTerminalTab = terminalTabs.find(
    (tab) => tab.id === model.context.activeTabId,
  );
  // A plain shell's tab label is its own OSC title (`user@host:/long/path`), which says nothing
  // a phone header can use; the header names the worktree instead. So does an agent pane: its
  // label is whatever title the agent sets (Claude writes the repo name, so starting it renamed a
  // worktree header to "ferryx"), and the agent itself is shown by the header's logo. The same
  // holds for a session no pane shows and for a context without a worktree label: the checkout's
  // own name - label, slug, path basename - stands in, and an agent's title only when none exists.
  const checkoutName =
    model.context.worktreeLabel ??
    model.context.worktreeSlug ??
    (model.context.worktreePath ?? "").split(/[\\/]/).filter(Boolean).pop() ??
    null;
  const agentTitle = activeTerminalTab?.agentType ? activeTerminalTab.label : null;
  /* The header names the checkout, never a pane's own title: a plain shell titles itself with
     user@host:path (a local path the phone must not show) and an agent often titles its pane with
     the repo name. Which session is open is the Sessions sheet's job. */
  const openSidebarModel = sidebarSections.find(
    (section) => section.machineId === (isAccountMode ? activeMachineId : DIRECT_SIDEBAR_MACHINE),
  )?.model;
  const openProjectLabel = checkoutProjectLabel(openSidebarModel, model.context.workspaceId);
  const openContextName = contextName(
    // An SSH or paired-host id is already left out of the name in favour of the checkout.
    model.context.workspaceId?.startsWith("project-") && openProjectLabel
      ? { ...model.context, workspaceId: openProjectLabel }
      : model.context,
  );
  const mobileTitle = checkoutName ?? agentTitle ?? openProjectLabel ?? "Ferryx";
  // Under the checkout the phone names its project: "main" alone is the same in every one.
  const mobileContextLabel = phoneHome ? openProjectLabel ?? "" : checkoutName ?? openContextName;
  const mobileAgentType = activeTerminalTab?.agentType ?? null;
  const mobileActivityState = (activeTerminalTab?.activityState as MobileTopBarActivityState) ?? null;
  const mobileHostBadge = accountPreselection
    ? undefined
    : {
        label:
          (activeTunnelConnection ? machineDisplayLabel(activeTunnelConnection.machine) : null) ||
          activeHost?.name?.trim() ||
          CONNECTION_SHORT[transport.type] ||
          transport.type,
        transport: activeRouteKind ?? transport.type,
        ariaLabel: `${CONNECTION_HEALTH_LABEL[connectionHealth]} ${
          activeRouteKind === "direct" ? "Direct" : CONNECTION_BADGE_LABEL[transport.type]}`,
      };
  type UnusedChat = {
    sessionId: string;
    daemonEpoch: string;
    baseUrl: string;
    bearer: string;
    tunnel: typeof activeTunnelConnection;
    /** The chat's own machine drops the closed pane from its layouts; an older one refuses the key. */
    removePanes: boolean;
  };
  /** End a chat that was replaced before anyone wrote to it, so its agent does not stay running. */
  const closeUnusedChat = ({ sessionId, daemonEpoch, baseUrl, bearer, tunnel, removePanes }: UnusedChat) => {
    unusedLaunchedChatsRef.current.delete(sessionId);
    const path = `/api/v1/sessions/${encodeURIComponent(sessionId)}`;
    const init = {
      method: "DELETE",
      headers: { Authorization: `Bearer ${bearer}`, "Content-Type": "application/json" },
      body: JSON.stringify({ requestId: newChatRequestId(), daemonEpoch, ...(removePanes ? { removePanes } : {}) }),
    };
    void (tunnel ? tunnel.transport.fetchLike(path, init) : remoteFetch(baseUrl, path, init)).then(
      ({ status }) => {
        if (status < 200 || status >= 300) console.warn("[remote] replaced chat was not closed", status);
      },
      (error: unknown) => console.warn("[remote] replaced chat was not closed", error),
    );
  };
  /** The open chat when choosing another agent may replace it: started here, empty, nothing typed. */
  const replaceableChat: UnusedChat | null =
    effectiveSessionId !== null && chatDaemonEpoch !== null && token && hostSupportsAgentLaunch &&
    unusedLaunchedChatsRef.current.has(effectiveSessionId) && chatTranscript.length === 0 &&
    chatQueued.length === 0 && chatStagedFiles.length === 0 && chatDraftText.trim() === ""
      ? {
          sessionId: effectiveSessionId,
          daemonEpoch: chatDaemonEpoch,
          baseUrl: transportBaseUrl,
          bearer: token,
          tunnel: activeTunnelConnection,
          removePanes: chatGateway?.capabilities.includes(PANE_CONTINUITY_CAPABILITY) === true,
        }
      : null;
  const launchAgentChat = async (
    providerOverride?: HarnessId,
    initialPrompt?: string,
    targetOverride?: RemoteContextOption,
    replaces?: UnusedChat,
  ): Promise<boolean> => {
    const accountOverride = targetOverride && (targetOverride as Partial<AccountWorktreeOption>).machineId
      ? (targetOverride as AccountWorktreeOption)
      : null;
    const workspaceId = targetOverride ? targetOverride.workspaceId : model.context.workspaceId;
    const worktreeSlug = targetOverride ? targetOverride.worktreeSlug : model.context.worktreeSlug;
    const worktreeLabel = targetOverride ? targetOverride.worktreeLabel : model.context.worktreeLabel;
    const worktreePath = targetOverride ? (targetOverride.worktreePath ?? null) : (model.context.worktreePath ?? null);
    if (chatLaunchingRef.current || !workspaceId || (!accountOverride && !token)) return false;
    const agentType = harnessDescriptor(providerOverride ?? preferredNewChatProvider).id;
    const startup = buildSessionAgentLaunchStartup({
      agentType,
      model: preferredModelId,
      effort: preferredEffort,
      permissionMode: preferredPermissionMode,
    });
    const trimmedPrompt = initialPrompt?.trim() ? initialPrompt.trim() : null;
    const previousTarget = chatTargetRef.current;
    if (trimmedPrompt !== null) {
      if (previousTarget !== null) referenceDrafts.set(previousTarget, trimmedPrompt);
      setChatDraftText(trimmedPrompt);
    }
    if (!startup) {
      setChatLaunchFailure({
        agentType,
        prompt: trimmedPrompt,
        message: `${harnessDescriptor(agentType).label} can't be started from chat.`,
        unknownOutcome: false,
        retryable: false,
      });
      return false;
    }

    const owned = !accountOverride && isAccountMode && activeMachineId && workspaceId.startsWith("ssh:")
      ? sshOwnerTarget(sidebarSections, activeMachineId, workspaceId, worktreeSlug, worktreePath)
      : null;
    const targetMachineName = accountOverride?.machineDisplayName?.trim() || chatHostDisplayName;
    const routingToAccountTarget = Boolean(accountOverride || owned);

    if (!routingToAccountTarget && token) {
      let gateway = chatGatewayRef.current;
      if (gateway === null) {
        gateway = await readChatGatewayIdentity({
          baseUrl: chatBaseUrlRef.current,
          token,
          transport: activeTunnelConnection?.transport,
        });
        if (gateway !== null) {
          chatGatewayRef.current = gateway;
          setChatGatewayAnswer({ scope: chatGatewayScope(token, chatBaseUrlRef.current), identity: gateway });
        }
      }
      if (!gateway?.capabilities.includes(SESSION_AGENT_LAUNCH_CAPABILITY)) {
        setChatLaunchFailure({
          agentType,
          prompt: trimmedPrompt,
          message: `Update Ferryx on ${targetMachineName} to start a chat`,
          unknownOutcome: false,
          retryable: false,
        });
        return false;
      }
    }

    chatLaunchingRef.current = true;
    setChatLaunchingAgent(agentType);
    setChatLaunchFailure(null);

    const requestId = newChatRequestId();
    let replacementReady = false;
    const finishLaunch = () => {
      chatLaunchingRef.current = false;
      setChatLaunchingAgent(null);
      if (replacementReady && replaces) closeUnusedChat(replaces);
    };
    const launchOptions: SelectContextLaunchOptions = {
      startup,
      requestId,
      onCreatedSession: (created) => {
        if (trimmedPrompt !== null) {
          launchPendingSessionsRef.current.add(created.sessionId);
          setDirectLaunchPollNonce((nonce) => nonce + 1);
        } else {
          unusedLaunchedChatsRef.current.add(created.sessionId);
        }
        replacementReady = true;
        if (created.daemonEpoch) {
          sessionEpochsRef.current.set(created.sessionId, created.daemonEpoch);
          setSessionEpochs((prev) =>
            prev[created.sessionId] === created.daemonEpoch
              ? prev
              : { ...prev, [created.sessionId]: created.daemonEpoch as string },
          );
          const currentToken = chatTokenRef.current;
          if (currentToken) {
            const scope = chatGatewayScope(currentToken, chatBaseUrlRef.current);
            if (chatGatewayRef.current && chatGatewayRef.current.daemonEpoch !== created.daemonEpoch) {
              chatGatewayRef.current = { ...chatGatewayRef.current, daemonEpoch: created.daemonEpoch };
            }
            setChatGatewayAnswer((prev) =>
              prev && prev.scope === scope && prev.identity.daemonEpoch !== created.daemonEpoch
                ? { scope, identity: { ...prev.identity, daemonEpoch: created.daemonEpoch as string } }
                : prev,
            );
          }
        }
        if (trimmedPrompt !== null) {
          const gw = chatGatewayRef.current;
          const resolvedEpoch = created.daemonEpoch ?? gw?.daemonEpoch ?? null;
          // Without a queue the message goes to the composer, after the lane has switched panes.
          const queues = gw?.capabilities.includes(SEND_QUEUE_CAPABILITY) === true;
          if (queues && gw?.referenceOwnerId && resolvedEpoch && !routingToAccountTarget) {
            const newTarget: ReferenceTargetRef = {
              target: {
                hostId: gw.referenceHostId ?? REFERENCE_CHAT_DEFAULT_HOST_ID,
                ownerId: gw.referenceOwnerId,
                epoch: resolvedEpoch,
                backendSessionId: created.sessionId,
              },
            };
            pendingLaunchDeliveryRef.current = null;
            deliverLaunchPrompt(newTarget, agentType, trimmedPrompt);
          } else {
            pendingLaunchDeliveryRef.current = { sessionId: created.sessionId, agentType, text: trimmedPrompt };
          }
          if (previousTarget !== null) referenceDrafts.set(previousTarget, "");
          setChatDraftText("");
        }
        setChatLaunchFailure(null);
      },
      onFailure: (error) => {
        if (trimmedPrompt !== null) {
          if (previousTarget !== null) referenceDrafts.set(previousTarget, trimmedPrompt);
          setChatDraftText(trimmedPrompt);
        }
        const failureCode = error instanceof SelectionFailure ? error.code : null;
        const unknownOutcome = failureCode === "OUTCOME_UNKNOWN";
        const retryable = failureCode === null || !NON_RETRYABLE_LAUNCH_CODES.has(failureCode);
        setChatLaunchFailure({
          agentType,
          prompt: trimmedPrompt,
          message: selectionErrorMessage(error, targetMachineName),
          unknownOutcome,
          retryable,
        });
      },
      onSettled: finishLaunch,
    };

    if (accountOverride) {
      setViewMode("chat");
      openPhoneSession(accountOverride, true, launchOptions);
      return true;
    }

    if (owned) {
      const option = sidebarRowOption(effectiveModel, owned);
      if ((option as Partial<AccountWorktreeOption>).machineId) {
        const handedOff = await selectAccountOption(
          option as AccountWorktreeOption,
          "explicit",
          true,
          launchOptions,
        );
        if (!handedOff) {
          finishLaunch();
          setCreationError(null);
          setChatLaunchFailure({
            agentType,
            prompt: trimmedPrompt,
            message: `Couldn't reach ${(option as AccountWorktreeOption).machineDisplayName || "your computer"} to start a chat.`,
            unknownOutcome: false,
            retryable: true,
          });
        }
        return handedOff;
      }
    }

    return selectContext(
      { workspaceId, worktreeSlug, worktreeLabel, worktreePath: worktreePath ?? null },
      true,
      "explicit",
      undefined,
      launchOptions,
    );
  };
  const retryLaunchAgentChat = () => {
    if (!chatLaunchFailure || !chatLaunchFailure.retryable || chatLaunchFailure.unknownOutcome) return;
    const retryPrompt = chatDraftText.trim() || chatLaunchFailure.prompt || undefined;
    void launchAgentChat(chatLaunchFailure.agentType, retryPrompt);
  };
  const handleMobileNewChat = () => {
    setViewMode("chat");
    void launchAgentChat(preferredNewChatProvider);
  };
  // The notice after a model choice outlives the render that showed it, so its button starts the
  // chat with the choice as it is when pressed.
  mobileNewChatRef.current = handleMobileNewChat;
  swapUnusedChatRef.current = () => {
    if (!replaceableChat || runningChatHarnessId === preferredNewChatProvider) return;
    setViewMode("chat");
    void launchAgentChat(preferredNewChatProvider, undefined, undefined, replaceableChat);
  };
  const mobileAttention = firstWaiting
    ? {
        label: firstWaiting.label,
        count: waitingCount,
        ariaLabel: attentionAriaLabel,
        disabled: pending !== null,
        onPress: () => {
          void selectContext({
            workspaceId: firstWaiting.workspaceId,
            worktreeSlug: firstWaiting.worktreeSlug,
            worktreeLabel: firstWaiting.worktreeLabel,
            tabId: firstWaiting.tabId,
            sessionId: firstWaiting.sessionId,
          });
          focusSessionInput();
        },
      }
    : null;

  /* Phone home wiring. Every destination opens a session through the same account selection
     the worktree picker uses, then pushes the Session screen once the selection is under way. */
  const openPhoneSession = (
    option: AccountWorktreeOption,
    createTerminal = false,
    launchOptions?: SelectContextLaunchOptions,
  ) => {
    if (phoneOpening !== null) {
      launchOptions?.onSettled?.();
      return;
    }
    let resolvedOption = option;
    // When opening a worktree from phone Home without an explicit sessionId, attach directly
    // to an existing running agent session in that worktree (waiting > working > idle agent)
    // instead of landing on an idle zsh tab.
    if (!option.sessionId && !createTerminal) {
      const entries = accountDiscoveryRef.current.sessionInventories[option.machineId]?.entries ?? [];
      const optPath = normalizeRemoteWorktreePath(option.worktreePath ?? null);
      const matchingAgents = entries.filter((entry) => {
        if (!entry.running || !entry.agentType || !entry.agentType.trim()) return false;
        const entryPath = normalizeRemoteWorktreePath(entry.cwd ?? null);
        if (optPath && entryPath) return entryPath === optPath;
        return entry.workspaceId === option.workspaceId && entry.worktreeSlug === option.worktreeSlug;
      });
      if (matchingAgents.length > 0) {
        const rank = (state: string | null) => (state === "waiting" ? 0 : state === "working" ? 1 : 2);
        const best = [...matchingAgents].sort((a, b) => rank(a.activityState) - rank(b.activityState))[0]!;
        resolvedOption = {
          ...option,
          sessionId: best.sessionId,
          ...(best.daemonEpoch ? { daemonEpoch: best.daemonEpoch } : {}),
        } as AccountWorktreeOption;
      }
    }
    setPhoneOpening(resolvedOption.worktreeLabel ?? resolvedOption.worktreeSlug ?? resolvedOption.machineDisplayName ?? "your worktree");
    phoneNav.openSession();
    const generationBefore = accountSelectionGenerationRef.current;
    const attempt = selectAccountOption(resolvedOption, "explicit", createTerminal, launchOptions);
    const generation = accountSelectionGenerationRef.current;
    void attempt.then((ok) => {
      setPhoneOpening(null);
      if (!ok) launchOptions?.onSettled?.();
      // A refused start leaves no target, so phoneSessionLost returns the screen to home.
      if (generation === generationBefore) return;
      if (!ok && accountSelectionGenerationRef.current === generation) {
        toast.error("Couldn't open that session", {
          description: `Check that ${option.machineDisplayName || "your computer"} is awake and running Ferryx, then try again.`,
        });
      }
    });
  };
  openPhoneSessionRef.current = openPhoneSession;
  const cancelOpening = () => {
    accountSelectionGenerationRef.current += 1;
    restoreAttemptedForTokenRef.current = accountSessionTokenRef.current;
    restoreAttemptInFlightRef.current = false;
    retryableRestoreRef.current = null;
    releaseExactContinuityRestore();
    setPhoneOpening(null);
    setCreationError(null);
    setInitialAccountTarget(null);
    clearPendingSelection();
    workspaceRefreshVersionRef.current += 1;
    setModel(EMPTY_MODEL);
    if (activeTunnelConnection) {
      activeTunnelConnection.close();
      setActiveTunnelConnection(null);
    }
    setToken(null);
    if (phoneHome) phoneNav.back();
    else setSelectorOpen(true);
  };
  /* A panel row names its session as `<hostId>:<backendSessionId>`. It opens only when that host is
     the pinned panel machine's own reference host id; the target is then that machine's session. */
  const openPanelSession = (sessionRef: string) => {
    const target = panelSessionTarget(sessionRef, panelReferenceHost);
    const option = target ? optionForSession(accountDiscovery.accountOptions, target.machineId, target.sessionId) : null;
    if (!option) {
      toast.error("This session is not available right now", {
        description: "Its computer is offline or has not listed it yet.",
      });
      return;
    }
    if (phoneHome) openPhoneSession(option);
    else void selectAccountOption(option);
  };
  openPanelSessionRef.current = openPanelSession;
  openListedPaneRef.current = (sessionId) => {
    const option = accountDiscovery.accountOptions.find((candidate) => candidate.sessionId === sessionId && !candidate.unavailable);
    if (!option) return false;
    if (phoneHome) openPhoneSession(option);
    else void selectAccountOption(option);
    return true;
  };
  const activeSupervisorSnapshot = phoneHome && activeMachineId
    ? phoneSupervisor.machines.find((machine) => machine.machineId === activeMachineId)?.snapshot ?? null
    : null;
  const sessionSupervision = activeSupervisorSnapshot
    ? paneSupervision(activeSupervisorSnapshot, effectiveSessionId, phoneSupervisor.now, chatActivity === "waiting")
    : null;
  const focusSessionInput = () => {
    if (viewMode === "chat" && chatComposerRef.current) {
      chatComposerRef.current.focus();
      return;
    }
    document
      .querySelector<HTMLTextAreaElement>('textarea[data-testid="remote-terminal-input-sink"]')
      ?.focus({ preventScroll: true });
  };
  const phoneResume =
    token && model.context.workspaceId
      ? { title: mobileTitle, subtitle: openContextName, onOpen: phoneNav.openSession }
      : offlineLastTarget
        ? {
            title: offlineLastTarget.worktreeLabel ?? offlineLastTarget.worktreeSlug ?? "Your last worktree",
            subtitle: offlineLastTarget.offline
              ? `${offlineLastTarget.machineName} is offline. Open Ferryx on it to continue.`
              : `Couldn't reach ${offlineLastTarget.machineName}. Tap to retry.`,
            onOpen: () => {
              void accountDiscovery.retryMachine(offlineLastTarget.machineId);
            },
          }
        : null;
  /* The open context can outlive its worktree (deleted from this phone or on the computer). Once
     the machine's own list names that project but not the worktree, the phone home stops showing
     it and stops aiming New terminal and New worktree at it. An unknown list keeps it. */
  const contextWorktreeListed = (() => {
    const { workspaceId, worktreeSlug } = model.context;
    if (!workspaceId || !worktreeSlug) return true;
    const section = sidebarSections.find((candidate) => candidate.machineId === activeMachineId);
    if (!section?.model || section.state !== "ok") return true;
    const rows = section.model.projects
      .flatMap((project) => project.worktrees)
      .filter((node) => node.workspaceId === workspaceId);
    return rows.length === 0 || rows.some((node) => node.worktreeSlug === worktreeSlug);
  })();
  const phoneWorktreeTarget = (() => {
    const isEligible = (wsId: string | null | undefined): wsId is string => Boolean(wsId && !wsId.startsWith("ssh:"));
    const findInMachine = (machineId: string | null) => {
      if (machineId && activeMachineId === machineId && contextWorktreeListed && isEligible(model.context.workspaceId)) {
        return {
          machineId,
          machineDisplayName: activeTunnelConnection?.machine.displayName ?? "",
          workspaceId: model.context.workspaceId,
          worktreeSlug: model.context.worktreeSlug,
          worktreeLabel: model.context.worktreeLabel,
          worktreePath: model.context.worktreePath ?? null,
        };
      }
      const candidateSections = machineId
        ? sidebarSections.filter((s) => s.machineId === machineId)
        : sidebarSections;
      for (const sec of candidateSections) {
        if (sec.state === "offline" || sec.state === "error" || !sec.model) continue;
        for (const project of sec.model.projects) {
          for (const node of project.worktrees) {
            if (!node.stale && isEligible(node.workspaceId)) {
              const rootNode = project.worktrees.find(
                (w) => w.workspaceId === node.workspaceId && w.worktreeSlug === null,
              );
              const knownRepoRoot =
                accountDiscovery.machineStatuses[sec.machineId]?.projectRepoRoots?.[node.workspaceId] ??
                rootNode?.path ??
                null;
              const isNonRootExternal =
                node.worktreeSlug === null &&
                Boolean(node.path) &&
                knownRepoRoot !== null &&
                normalizeRemoteWorktreePath(node.path) !== normalizeRemoteWorktreePath(knownRepoRoot);
              return {
                machineId: sec.machineId,
                machineDisplayName: sec.label,
                workspaceId: node.workspaceId,
                worktreeSlug: node.worktreeSlug,
                worktreeLabel: node.worktreeSlug ?? node.label,
                worktreePath: isNonRootExternal ? (node.path ?? null) : null,
              };
            }
          }
        }
      }
      const opt = accountDiscovery.accountOptions.find(
        (row) => (!machineId || row.machineId === machineId) && !row.unavailable && isEligible(row.workspaceId),
      );
      if (opt) {
        return {
          machineId: opt.machineId,
          machineDisplayName: opt.machineDisplayName,
          workspaceId: opt.workspaceId,
          worktreeSlug: opt.worktreeSlug,
          worktreeLabel: opt.worktreeLabel,
          worktreePath: opt.worktreePath ?? null,
        };
      }
      return null;
    };
    if (worktreeFilterMachineId !== "all") return findInMachine(worktreeFilterMachineId);
    if (contextWorktreeListed && isEligible(model.context.workspaceId)) {
      return {
        machineId: activeMachineId,
        machineDisplayName: activeTunnelConnection?.machine.displayName ?? "",
        workspaceId: model.context.workspaceId,
        worktreeSlug: model.context.worktreeSlug,
        worktreeLabel: model.context.worktreeLabel,
        worktreePath: model.context.worktreePath ?? null,
      };
    }
    return findInMachine(null);
  })();

  const worktreeFilterMachines = sidebarSections.map((section) => ({
    machineId: section.machineId,
    label: section.label,
    online: section.state !== "offline",
  }));
  const hasWorktreeFilter = worktreeSearchQuery.trim().length > 0 || worktreeFilterMachineId !== "all";

  const phoneWorktrees = (
    <WorktreesHome
      headerAction={
        <>
          <WorktreesFilterButton
            open={worktreeFilterOpen}
            hasActiveFilter={hasWorktreeFilter}
            onToggle={() => setWorktreeFilterOpen((open) => !open)}
          />
          <button
            type="button"
            aria-label="New worktree"
            title="New worktree"
            disabled={pending !== null || !phoneWorktreeTarget}
            onClick={() => openWorktreeDialogFor(phoneWorktreeTarget)}
            className={HOME_HEADER_ICON}
          >
            <Plus aria-hidden="true" className="size-[21px]" />
          </button>
          <AccountButton onOpen={() => setAccountSheetOpen(true)} />
        </>
      }
      loading={isAccountMode && accountInventoryLoading}
    >
      <WorktreesFilterPopover
        open={worktreeFilterOpen}
        onClose={() => setWorktreeFilterOpen(false)}
        query={worktreeSearchQuery}
        onQueryChange={setWorktreeSearchQuery}
        machines={worktreeFilterMachines}
        selectedMachineId={worktreeFilterMachineId}
        onSelectedMachineChange={setWorktreeFilterMachineId}
      />
      <RemoteWorkspaceMirror
        inline
        model={effectiveModel}
        // A selection the page makes by itself does not lock the list: a tap goes first.
        pending={selectsByItself(pending) ? null : pending}
        selectorOpen
        onSelectorOpenChange={() => {}}
        activeMachineId={activeMachineId}
        sidebarSections={worktreeParity.sections}
        onRetrySection={isAccountMode ? (id) => void accountDiscovery.retryMachine(id) : undefined}
        onDeleteWorktree={openDeleteWorktree}
        worktreeActions={worktreeParity.actions}
        onSelectedMachineChange={setWorktreeFilterMachineId}
        externalFilter={{ query: worktreeSearchQuery, selectedMachineId: worktreeFilterMachineId }}
        canCreateTerminal={Boolean(phoneWorktreeTarget)}
        pickerStatus={accountPickerStatus}
        onSelect={(option) => {
          const accountOpt = (option as Partial<AccountWorktreeOption>).machineId
            ? (option as AccountWorktreeOption)
            : null;
          if (accountOpt) {
            openPhoneSession(accountOpt);
            return;
          }
          void selectContext(option).then((ok) => {
            if (ok) phoneNav.openSession();
          });
        }}
        onNewChatInWorktree={(option) => {
          const accountOpt = (option as Partial<AccountWorktreeOption>).machineId
            ? (option as AccountWorktreeOption)
            : null;
          if (accountOpt) {
            void launchAgentChat(preferredNewChatProvider, undefined, accountOpt);
            return;
          }
          setViewMode("chat");
          void launchAgentChat(preferredNewChatProvider, undefined, option).then((ok) => {
            if (ok) phoneNav.openSession();
          });
        }}
        onCreateTerminal={() => {
          if (!phoneWorktreeTarget) return;
          if (isAccountMode && phoneWorktreeTarget.machineId && (!token || pending || activeMachineId !== phoneWorktreeTarget.machineId)) {
            const machineMeta = accountDiscovery.machines.find((m) => m.machineId === phoneWorktreeTarget.machineId);
            openPhoneSession({
              machineId: phoneWorktreeTarget.machineId,
              machineDisplayName: phoneWorktreeTarget.machineDisplayName ?? machineMeta?.displayName ?? "",
              machinePlatform: machineMeta?.platform ?? "",
              machineOnline: machineMeta?.online ?? true,
              workspaceId: phoneWorktreeTarget.workspaceId,
              worktreeSlug: phoneWorktreeTarget.worktreeSlug,
              worktreeLabel: phoneWorktreeTarget.worktreeLabel,
              worktreePath: phoneWorktreeTarget.worktreePath ?? null,
              sessionId: null,
            }, true);
            return;
          }
          void selectContext({ workspaceId: phoneWorktreeTarget.workspaceId, worktreeSlug: phoneWorktreeTarget.worktreeSlug, worktreeLabel: phoneWorktreeTarget.worktreeLabel, worktreePath: phoneWorktreeTarget.worktreePath ?? null }, true).then((ok) => {
            if (ok) phoneNav.openSession();
          });
        }}
        onCreateWorktree={() => openWorktreeDialogFor(phoneWorktreeTarget)}
        // A refused open is already explained on its own screen, with its own Try again.
        creationError={initialAccountTarget ? null : creationError}
      />
    </WorktreesHome>
  );

  const pairedMail = mailSupported && remoteMailTransport
    ? {
      key: `paired:${previewMachineId ?? hostId}`,
      label: (activeTunnelConnection ? machineDisplayLabel(activeTunnelConnection.machine) : activeHost?.name?.trim()) || mailLabels.computer,
      transport: remoteMailTransport,
      alertWatcher: remoteMailTransport.alertWatcher,
      takesSchedules: chatGateway?.capabilities.includes(SCHEDULE_HANDOFF_CAPABILITY) === true,
    }
    : null;
  const localMailShown = (showPhoneHome ? phoneNav.destination === "mail" : viewMode === "mail" && mailAvailable)
    && (!pairedMail || mailSource === "local");

  const mailPane = (host: "remote-phone" | "remote-web", visible: boolean) => (
    <MailSourcePane
      local={localMail}
      paired={pairedMail}
      selected={mailSource}
      onSelect={setMailSourceChoice}
      pairedReconnecting={mailReconnecting}
      host={host}
      visible={visible}
      initialSettingsPane={addingMail === "another" ? "mail-accounts" : undefined}
    />
  );

  return (
    <DecisionFocusContext.Provider value={decisionFocusApi}>
    <SessionMuteContext.Provider value={sessionMute}>
    <div ref={setRoot} className="flex h-[100dvh] min-h-0 min-w-0 flex-col overflow-hidden remote-app-root bg-background text-foreground">
      <Toaster />
      <StopSupervisorDialog />
      {dueSendPrompt(localMailShown, pairedMail?.takesSchedules ? pairedMail : null)}
      {/* The phone home stays mounted beneath the Session screen, which lies on top of it. */}
      <div className="relative flex min-h-0 min-w-0 flex-1 flex-col">
      {phoneHome ? (
        <PhoneHomeLayer ref={phoneHomeLayerRef} covered={!showPhoneHome}>
        <PhoneHomeView
          panel={{
            state: panelState,
            botScope: phoneBots.scope,
            switcher: botSwitcher,
            noCall: phoneBots.routed && !phoneCallHost,
            now: phoneSupervisor.now,
            actions: { ...phonePanel.actions, turnOn: panelTurnOn, openSession: openPanelSession },
            transcript: phonePanel.transcript,
            prLane: phonePanel.prLane,
            onStartSession: () => phoneNav.selectTab("worktrees"),
            computerLabel: panelComputerLabel,
            // The pinned panel host's account machineId (the attach-key pin key), never a sessionRef host id.
            machineId: panelHostId,
            triage: sessionTriagePort,
            onRefresh: () =>
              Promise.allSettled([
                phonePanel.refresh(),
                ...accountDiscovery.machines.map((machine) => accountDiscovery.retryMachine(machine.machineId)),
              ]),
            onOpenAccount: () => setAccountSheetOpen(true),
            resume: phoneResume,
            notices: phoneLeaseNotices,
            suppressSetupCard: panelHostId === null && setupHost.kind === "none" && phoneLeaseNotices.length > 0,
            voice: phoneCall,
            orchestration: phoneOrchestration,
            chat: phoneChat,
            chatThreadId,
            settings: supervisorSettings,
          }}
          destination={phoneNav.destination}
          onSelectTab={phoneNav.selectTab}
          worktrees={phoneWorktrees}
          mail={localMail.transport && localMailAvailable ? mailPane("remote-phone", showPhoneHome && phoneNav.destination === "mail") : undefined}
          mailUnreadCount={localMail.unread}
          onRefresh={() =>
            // The Worktrees list reads account discovery, so a pull re-probes each computer.
            Promise.allSettled(accountDiscovery.machines.map((machine) => accountDiscovery.retryMachine(machine.machineId)))
          }
        />
        </PhoneHomeLayer>
      ) : null}
      {showPhoneHome ? null : (
      <div ref={sessionScreenRef} data-testid="phone-session-screen" className="relative z-[1] flex min-h-0 min-w-0 flex-1 flex-col bg-background">
      {desktopSidebar ? (
      <header className="flex h-7 min-h-11 [@media(pointer:coarse)]:h-14 shrink-0 items-center justify-between border-b border-chat-border bg-chat-surface px-2.5">
        <RemoteAppearanceButton open={appearanceOpen} onOpen={() => setAppearanceOpen(true)} />
        <button type="button" onClick={() => setChatPreferencesOpen(true)} className="min-h-11 shrink-0 rounded px-2 text-sm text-chat-foreground hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring">Chat preferences</button>
        <button
          type="button"
          aria-label="Change workspace context"
          aria-expanded={selectorOpen}
          onClick={() => setSelectorOpen((open) => !open)}
          className="flex min-w-0 flex-1 items-center gap-1.5 overflow-hidden rounded px-1 py-0.5 -mx-1 [@media(pointer:coarse)]:min-h-11 text-left transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
        >
          <img src="/icon-192.png" alt="Ferryx" width={16} height={16} className="size-4 shrink-0 rounded object-contain" />
          {/* The brand word is the first thing to go when the status cluster grows;
              the workspace context stays legible longer than the app name. */}
          <span className="hidden shrink-0 text-xs font-semibold leading-none sm:inline">Ferryx Remote</span>
          <span className="min-w-0 truncate font-mono text-xs leading-none text-chat-foreground-secondary [@media(pointer:coarse)]:text-sm" data-testid="remote-context-label">{contextName(model.context)}</span>
          <ChevronDown aria-hidden="true" className={`size-3 shrink-0 text-chat-foreground-secondary transition-transform ${selectorOpen ? "rotate-180" : ""}`} />
        </button>
        {accountPreselection ? null : (
        <div className="flex shrink-0 items-center gap-1.5">
          <span
            data-testid="remote-connection-badge"
            data-connection={transport.type}
            data-health={connectionHealth}
            title={`${CONNECTION_HEALTH_LABEL[connectionHealth]} ${CONNECTION_BADGE_LABEL[transport.type]}`}
            className="hidden h-5 shrink-0 items-center gap-1 rounded px-1.5 text-xs font-medium leading-none text-chat-foreground-secondary sm:flex"
          >
            <span
              className={`size-1.5 shrink-0 rounded-full ${
                connectionHealth === "connected" ? "bg-status-success" : connectionHealth === "offline" ? "bg-destructive" : "bg-status-warning"}`}
              aria-hidden="true"
            />
            <span>{CONNECTION_HEALTH_LABEL[connectionHealth]}</span>
            <span className="sr-only">{CONNECTION_BADGE_LABEL[transport.type]}</span>
          </span>
          {firstWaiting ? (
            <button
              type="button"
              data-testid="remote-attention-badge"
              aria-label={attentionAriaLabel}
              disabled={pending !== null}
              onClick={() => {
                void selectContext({
                  workspaceId: firstWaiting.workspaceId,
                  worktreeSlug: firstWaiting.worktreeSlug,
                  worktreeLabel: firstWaiting.worktreeLabel,
                  tabId: firstWaiting.tabId,
                  sessionId: firstWaiting.sessionId,
                });
                focusSessionInput();
              }}
              className="flex h-5 [@media(pointer:coarse)]:h-11 items-center gap-1 rounded bg-status-warning-container px-1.5 [@media(pointer:coarse)]:px-3 text-xs font-medium text-status-warning-on transition-colors hover:bg-status-warning/25 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-60"
            >
              <span className="size-1.5 rounded-full bg-status-warning" aria-hidden="true" />
              <span className="truncate max-w-28 sm:max-w-40">{firstWaiting.label}</span>
              {waitingCount > 1 ? (
                <span className="rounded bg-status-warning/20 px-1 text-xs font-mono leading-tight">
                  {waitingCount}
                </span>
              ) : null}
            </button>
          ) : null}

          <div role="group" aria-label="View" className="flex items-center gap-1 [@media(pointer:coarse)]:gap-2 border-l border-chat-border/40 pl-2">
            <button
              type="button"
              data-testid="remote-view-mode-chat"
              aria-pressed={viewMode === "chat"}
              onClick={() => setViewMode("chat")}
              className={`flex h-5 [@media(pointer:coarse)]:h-11 items-center rounded px-1.5 [@media(pointer:coarse)]:px-3 text-xs font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring ${
                viewMode === "chat"
                  ? "bg-chat-surface-raised text-chat-foreground"
                  : "text-chat-foreground-secondary hover:text-chat-foreground"}`}
            >
              Chat
            </button>
            <button
              type="button"
              data-testid="remote-view-mode-terminal"
              aria-pressed={viewMode === "terminal"}
              onClick={() => setViewMode("terminal")}
              className={`flex h-5 [@media(pointer:coarse)]:h-11 items-center rounded px-1.5 [@media(pointer:coarse)]:px-3 text-xs font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring ${
                viewMode === "terminal"
                  ? "bg-chat-surface-raised text-chat-foreground"
                  : "text-chat-foreground-secondary hover:text-chat-foreground"}`}
            >
              Terminal
            </button>
            {canOpenBrowser ? (
              <button
                type="button"
                data-testid="remote-view-mode-browser"
                aria-pressed={viewMode === "browser"}
                onClick={() => setViewMode("browser")}
                className={`flex h-5 [@media(pointer:coarse)]:h-11 items-center rounded px-1.5 [@media(pointer:coarse)]:px-3 text-xs font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring ${
                  viewMode === "browser"
                    ? "bg-chat-surface-raised text-chat-foreground"
                    : "text-chat-foreground-secondary hover:text-chat-foreground"}`}
              >
                Browser
              </button>
            ) : null}
            {mailAvailable ? (
              <button
                type="button"
                data-testid="remote-view-mode-mail"
                aria-pressed={viewMode === "mail"}
                disabled={mailReconnecting && !localMailAvailable && viewMode !== "mail"}
                title={mailReconnecting && !localMailAvailable ? mailLabels.unavailable : undefined}
                onClick={() => setViewMode("mail")}
                className={`flex h-5 [@media(pointer:coarse)]:h-11 items-center gap-1 rounded px-1.5 [@media(pointer:coarse)]:px-3 text-xs font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:cursor-not-allowed disabled:opacity-50 ${
                  viewMode === "mail"
                    ? "bg-chat-surface-raised text-chat-foreground"
                    : "text-chat-foreground-secondary hover:text-chat-foreground"}`}
              >
                <span>{mailLabels.tab}</span>
                <MailUnreadBadge count={localMail.hasAccounts ? localMail.unread : mailUnreadCount} testId="remote-view-mode-mail-badge" />
              </button>
            ) : null}
            {localMail.transport && !localMail.hasAccounts ? (
              <button
                type="button"
                data-testid="remote-add-mail"
                aria-label={mailLabels.addAccount}
                title={mailLabels.addAccount}
                onClick={addMailAccount}
                className="flex h-5 [@media(pointer:coarse)]:h-11 items-center rounded px-1.5 [@media(pointer:coarse)]:px-3 text-chat-foreground-secondary hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
              >
                <MailPlus aria-hidden="true" className="size-4" />
              </button>
            ) : null}
          </div>
        </div>
        )}
      </header>
      ) : (
        <div className="flex shrink-0 items-center bg-chat-header">
          <div className="min-w-0 flex-1">
        <MobileTopBar
          title={mobileTitle}
          agentType={mobileAgentType}
          activityState={mobileActivityState}
          contextLabel={mobileContextLabel}
          hostBadge={mobileHostBadge}
          pickerOpen={selectorOpen}
          onTogglePicker={() => setSelectorOpen((open) => !open)}
          attention={phoneHome ? null : mobileAttention}
          viewMode={viewMode === "chat" || viewMode === "terminal" ? viewMode : null}
          onViewModeChange={setViewMode}
          sessionCount={phoneHome ? undefined : (sessionSheetTabs.length >= 1 ? sessionSheetTabs.length : undefined)}
          canSwitchSessions={phoneHome && sessionSheetTabs.length >= 1}
          switcherOpen={switcherOpen}
          onOpenSwitcher={() => setSwitcherOpen(true)}
          onNewChat={!desktopSidebar && hostSupportsAgentLaunch ? handleMobileNewChat : undefined}
          newChatDisabled={chatLaunchingAgent !== null || pending !== null || !model.context.workspaceId}
          menuOpen={menuOpen}
          onOpenMenu={() => setMenuOpen(true)}
          hideControls={accountPreselection}
          onBack={phoneHome ? phoneNav.back : undefined}
        />
          </div>
          {/* The phone row has no room beside the top bar's own actions (at 390px they pushed the view
              switch and More actions out of reach); these live in the overflow sheet instead, and stay
              here only while the top bar hides its controls. */}
          {accountPreselection && desktopSidebar ? (
            <>
              <RemoteAppearanceButton open={appearanceOpen} onOpen={() => setAppearanceOpen(true)} />
              <button type="button" onClick={() => setChatPreferencesOpen(true)} className="min-h-11 shrink-0 rounded px-2 text-sm text-chat-foreground hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring">Chat preferences</button>
            </>
          ) : null}
        </div>
      )}
      {phoneHome && sessionSupervision && activeMachineId ? (
        <SupervisorSessionStrip
          state={sessionSupervision}
          now={phoneSupervisor.now}
          onSetPaused={(laneKey, paused) => phoneSupervisor.setPaused(activeMachineId, laneKey, paused)}
          onFocusInput={focusSessionInput}
          chat={phoneChat ? stripChat : null}
        />
      ) : null}

      {!phoneHome && token && !accountPreselection && (activeRouteLabel !== null || historySearchAvailable) ? (
        <div data-testid="remote-route-row" className="mx-3 mt-1 flex min-h-8 items-center gap-2 text-xs text-chat-foreground-secondary">
          {activeRouteLabel !== null ? (
            <span
              data-testid="remote-active-route"
              data-route={activeRouteKind}
              data-reason={activeRouteReason ?? undefined}
              title={activeRouteTitle}
              className={accountDirect
                ? cn(
                  "shrink-0 rounded-full border px-2 py-0.5 text-[10.5px] font-medium leading-none",
                  activeRouteKind === "direct"
                    ? "border-status-success-border/40 bg-status-success-container text-status-success-on"
                    : "border-status-warning-border/40 bg-status-warning-container text-status-warning-on",
                )
                : undefined}
            >
              {activeRouteLabel}
            </span>
          ) : null}
          {activeRouteReason && activeRouteReason !== "disabled" ? (
            <span data-testid="remote-active-route-reason" className="truncate text-[11px] text-chat-foreground-secondary">
              {activeRouteReason.replace(/_/g, " ")}
            </span>
          ) : null}
          {activeTunnelConnection ? (
            <select
              aria-label="Connection route"
              data-testid="remote-direct-path-setting"
              value={directPathOn ? "auto" : "relay"}
              onChange={(event) => changeDirectPath(event.target.value === "auto")}
              className="h-8 rounded border border-chat-border bg-chat-surface px-1 text-xs text-chat-foreground"
            >
              <option value="auto">Auto</option>
              <option value="relay">Relay</option>
            </select>
          ) : null}
          {directRuntime === "native-mobile" && !isAccountMode ? (
            <select
              aria-label="Connection route"
              data-testid="remote-transport-preference"
              value={transportPreference}
              onChange={(event) => changeTransportPreference(event.target.value as TransportPreference)}
              className="h-8 rounded border border-chat-border bg-chat-surface px-1 text-xs text-chat-foreground"
            >
              <option value="auto">Auto</option>
              <option value="relay">Relay</option>
              <option value="direct">Direct</option>
            </select>
          ) : null}
          {historySearchAvailable ? (
            <button
              type="button"
              data-testid="remote-open-history-search"
              onClick={() => setSearchOpen(true)}
              className="ml-auto flex h-8 items-center rounded px-2 font-medium text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            >
              Search history
            </button>
          ) : null}
        </div>
      ) : null}

      {selectedContinuityNotice ? (
        <div data-testid="remote-pane-continuity" role="status" className="mx-3 mt-2 rounded-lg bg-chat-surface-raised px-3 py-2 text-sm text-chat-foreground">
          {selectedContinuityNotice}
          {canRetrySelectedPane && effectiveSessionId !== null ? (
            <div className="mt-1 flex items-center gap-3">
              <button
                type="button"
                disabled={paneRetry?.sessionId === effectiveSessionId && paneRetry.pending}
                onClick={() => { void retrySelectedPane(effectiveSessionId); }}
                className="inline-flex min-h-11 items-center rounded-lg border border-chat-border bg-chat-surface px-3.5 text-sm font-medium text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50"
              >
                Retry
              </button>
              {paneRetry?.sessionId === effectiveSessionId && paneRetry.error ? (
                <ErrorNote error={paneRetry.error} />
              ) : null}
            </div>
          ) : null}
        </div>
      ) : null}

      {connectionStripModel && token ? (
        <div
          data-testid="remote-connection-strip"
          data-health={connectionHealth}
          data-reason={visibleFailure?.code ?? null}
          role="status"
          className="mx-3 mt-2 flex min-h-11 items-center gap-3 rounded-lg bg-chat-surface-raised px-3 py-2 text-sm text-chat-foreground"
        >
          {connectionStripModel.spinner ? (
            <LoaderCircle
              aria-hidden="true"
              data-testid="remote-connection-spinner"
              className="size-3.5 shrink-0 animate-spin motion-reduce:animate-none"
            />
          ) : null}
          <span className="min-w-0 flex-1">
            {connectionStripModel.text}
          </span>
          {connectionStripModel.action ? (
            <button
              type="button"
              data-testid="remote-connection-reconnect"
              data-action={connectionStripModel.action.kind}
              onClick={() => {
                const action = connectionStripModel.action;
                if (action) runConnectionStripAction(action);
              }}
              className="flex h-11 shrink-0 items-center rounded-lg px-3 text-sm font-medium text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            >
              {connectionStripModel.action.label}
            </button>
          ) : null}
          {connectionStripModel.secondaryAction ? (
            <button
              type="button"
              data-testid="remote-connection-secondary-action"
              data-action={connectionStripModel.secondaryAction.kind}
              onClick={() => {
                const action = connectionStripModel.secondaryAction;
                if (action) runConnectionStripAction(action);
              }}
              className="flex h-11 shrink-0 items-center rounded-lg px-3 text-sm font-medium text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            >
              {connectionStripModel.secondaryAction.label}
            </button>
          ) : null}
        </div>
      ) : null}

      {showRelayRepairNotice ? (
        <div
          data-testid="relay-repair-notice"
          role={relayRepairError ? "alert" : "status"}
          data-code={REPAIR_REQUIRED}
          className="mx-3 mt-2 rounded-lg bg-chat-surface-raised px-3 py-2 text-sm text-chat-foreground"
        >
          <p>
            {relayRepairConfirming
              ? "Signing in again removes this phone's current pairing. You'll pick your computer again after you sign in."
              : relayRepairError
                ? "This computer was added in a way Ferryx no longer supports, so this phone can't connect to it. Sign in to your Ferryx account to add it again."
                : "This computer was added in a way Ferryx no longer supports. Sign in to your Ferryx account to add it again."}
          </p>
          <div className="mt-2 flex flex-wrap gap-2">
            <button
              type="button"
              className="flex h-11 items-center rounded-lg bg-primary px-4 text-sm font-medium text-primary-foreground transition-colors hover:bg-primary/90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
              onClick={() => {
                if (!relayRepairConfirming) {
                  setRelayRepairConfirming(true);
                  return;
                }
                setRelayRepairConfirming(false);
                setRelayRepairErrorBase(null);
                disconnect();
              }}
            >
              {relayRepairConfirming ? "Sign in again" : "Sign in"}
            </button>
            {relayRepairConfirming ? (
              <button
                type="button"
                className="flex h-11 items-center rounded-lg px-4 text-sm font-medium text-chat-foreground-secondary transition-colors hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                onClick={() => setRelayRepairConfirming(false)}
              >
                Cancel
              </button>
            ) : !relayRepairError ? (
              <button
                type="button"
                className="flex h-11 items-center rounded-lg px-4 text-sm font-medium text-chat-foreground-secondary transition-colors hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                onClick={() => setRelayRepairDismissedBase(transportBaseUrl)}
              >
                Not now
              </button>
            ) : null}
          </div>
        </div>
      ) : null}
      {relayE2EStopCode !== null ? (
        <div
          data-testid="relay-e2e-refused-notice"
          role="alert"
          data-code={relayE2EStopCode}
          className="mx-3 mt-2 rounded-lg bg-chat-surface-raised px-3 py-2 text-sm text-chat-foreground"
        >
          <p>{userFacingError({ code: relayE2EStopCode })}</p>
          {relayE2EStopCode === "UNAUTHORIZED" ? (
            <div className="mt-2 flex flex-wrap gap-2">
              <button
                type="button"
                className="flex h-11 items-center rounded-lg bg-primary px-4 text-sm font-medium text-primary-foreground transition-colors hover:bg-primary/90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                onClick={disconnect}
              >
                Pair again
              </button>
            </div>
          ) : null}
        </div>
      ) : null}
      <RemoteBrowserHandoffBanner
        handoffs={browserHandoffs}
        busyBrowserId={handoffBusyBrowserId}
        errorMessage={handoffErrorMessage}
        onTakeOver={handleBrowserHandoffTakeOver}
        onDone={(id) => handleBrowserHandoffResolve(id, "complete")}
        onCancel={(id) => handleBrowserHandoffResolve(id, "cancel")}
      />
      <RemoteWorkspaceMirror
        model={effectiveModel}
        pending={selectsByItself(pending) ? null : pending}
        selectorOpen={selectorOpen}
        onSelectorOpenChange={setSelectorOpen}
        // Account mode never exposes a machine chooser; sign-out stays reachable in the picker.
        onOpenHosts={isAccountMode ? undefined : () => setHostDrawerOpen(true)}
        onSignOut={isAccountMode ? handleSignOut : undefined}
        activeMachineId={activeMachineId}
        sidebarSections={sidebarSections}
        onRetrySection={isAccountMode ? (id) => void accountDiscovery.retryMachine(id) : undefined}
        supervisor={sidebarSupervisor}
        onSidebarViewChange={setSidebarView}
        requestedView={requestedSidebarView}
        pickerStatus={
          accountPreselection && creationError ? (
            <>
              {accountPickerStatus}
              <p role="alert" className="px-2 py-1 text-sm text-chat-foreground">{creationError}</p>
            </>
          ) : accountPickerStatus
        }
        onSelect={selectMirrorOption}
        onCreateTerminal={createTerminalHere}
        onCreateWorktree={createWorktree}
        // No terminal to mirror: the mirror draws its own empty state with these actions.
        onBackToChat={() => setViewMode("chat")}
        // The phone switches sessions from the top bar's Sessions sheet only.
        showTabStrip={desktopSidebar}
        sharedPanes={sharedTabPanes}
        creationError={initialAccountTarget || accountPreselection ? null : creationError}
      >
        {planLimitNotice ? (
          <PlanLimitNotice
            state={planLimitNotice}
            onRetry={() => {
              // Clearing the notice re-enables discovery, so this retry is a full
              // rediscovery for both the machine-less and the machine-scoped refusal.
              setPlanLimitNotice(null);
              workspaceRefreshVersionRef.current += 1;
            }}
            onSignOut={handleSignOut}
          />
        ) : accountPreselection ? (
          <div data-testid="remote-account-empty-body" className="flex-1 flex flex-col items-center justify-center gap-3 p-6 text-center">
            {accountEmptyReason || accountInventoryLoading ? null : (
              <>
                <p className="text-sm text-muted-foreground">Pick a worktree to follow its agent.</p>
                <button
                  type="button"
                  onClick={() => setSelectorOpen(true)}
                  className="flex h-11 items-center rounded-lg bg-primary px-4 text-sm font-medium text-primary-foreground transition-colors hover:bg-primary/90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                >
                  Choose a worktree
                </button>
              </>
            )}
            {accountPickerStatus}
          </div>
        ) : initialAccountTarget || phoneOpening !== null ? (
            <ConnectingBody
              label={initialAccountTarget?.worktreeLabel ?? initialAccountTarget?.worktreeSlug ?? phoneOpening ?? initialAccountTarget?.workspaceId ?? "your worktree"}
              error={creationError}
              onRetry={initialAccountTarget ? retryInitialSelection : undefined}
              onCancel={cancelOpening}
            />
          ) : viewMode === "chat" ? renderLazy(
            <div className="flex-1 flex flex-col min-h-0 bg-chat-screen overflow-hidden">
              {chatLaunchingAgent !== null ? (
                <div
                  data-testid="remote-chat-launch-status"
                  role="status"
                  className="mx-3 mt-2 flex items-center gap-2 rounded-lg bg-chat-surface-raised px-3 py-2 text-xs text-chat-foreground-secondary"
                >
                  <LoaderCircle aria-hidden="true" className="size-3.5 animate-spin motion-reduce:animate-none" />
                  <span>{`Starting ${harnessDescriptor(chatLaunchingAgent).label}...`}</span>
                </div>
              ) : null}
              {chatLaunchFailure !== null ? (
                <div
                  data-testid="remote-chat-launch-error"
                  role="alert"
                  data-unknown-outcome={chatLaunchFailure.unknownOutcome ? "true" : undefined}
                  className="mx-3 mt-2 flex flex-wrap items-center justify-between gap-2 rounded-lg bg-chat-surface-raised px-3 py-2 text-xs text-chat-foreground"
                >
                  <span className="min-w-0 flex-1">{chatLaunchFailure.message}</span>
                  <div className="flex shrink-0 items-center gap-1.5">
                    {chatLaunchFailure.retryable ? (
                      <button
                        type="button"
                        data-testid="remote-chat-launch-retry"
                        onClick={retryLaunchAgentChat}
                        className="min-h-8 [@media(pointer:coarse)]:min-h-11 rounded-lg border border-chat-border bg-chat-surface px-3 py-1 text-xs font-medium text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                      >
                        Retry
                      </button>
                    ) : null}
                    <button
                      type="button"
                      data-testid="remote-chat-launch-view-terminal"
                      onClick={() => setViewMode("terminal")}
                      className="min-h-8 [@media(pointer:coarse)]:min-h-11 rounded-lg border border-chat-border bg-chat-surface px-3 py-1 text-xs font-medium text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                    >
                      View terminal
                    </button>
                  </div>
                </div>
              ) : null}
              <ChatDensityProvider value={desktopSidebar ? "desktop" : "mobile"}>
              {(() => {
                const activeHarness = harnessDescriptor(normalizedChatProvider || preferredNewChatProvider);
                const effortLabel = REASONING_EFFORTS.find((e) => e.id === preferredEffort)?.label ?? "Standard";
                const runningModel = chatPage?.composer?.models;
                const runningModelName =
                  (runningModel?.choices.find((choice) => choice.id === runningModel.current)?.label ?? runningModel?.current)
                    ?.split("/")
                    .pop() ?? null;
                const mobileHarnessTrigger = !desktopSidebar && Boolean(model.context.workspaceId) && hostSupportsAgentLaunch ? (
                  <button
                    type="button"
                    data-testid="composer-harness-trigger"
                    aria-label={`${tr("Model and reasoning", "모델과 추론")} (${[activeHarness.label, runningModelName].filter(Boolean).join(", ")})`}
                    title={`${activeHarness.label} · ${runningModelName ?? effortLabel}`}
                    onClick={openModelSheet}
                    className="inline-flex h-11 min-w-0 items-center gap-1.5 rounded-full px-2 text-sm text-chat-foreground-secondary transition-colors hover:bg-chat-row-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                  >
                    <HarnessIcon id={activeHarness.id} className="size-4 shrink-0" />
                    <span className="truncate text-chat-foreground">{runningModelName ?? activeHarness.label}</span>
                  </button>
                ) : undefined;
                return (
              <MobileChatWorkspace
                showHeader={desktopSidebar}
                {...checkoutBadges(openSidebarModel, model.context)}
                headerTitle={
                  model.context.terminalTabs?.find((t) => t.id === model.context.activeTabId)?.label ??
                  model.context.activeTerminal?.title ??
                  openProjectLabel ??
                  undefined
                }
                headerSubtitle={model.context.worktreeLabel ?? openProjectLabel ?? undefined}
                workspaceLabel={openProjectLabel ?? undefined}
                worktreeLabel={model.context.worktreeLabel ?? undefined}
                agentType={chatAgentType}
                onBack={() => setSelectorOpen(true)}
                messages={
                  canLaunchChatOnPlainShell && chatPage?.availability === "scrollback"
                    ? []
                    : chatTranscript
                }
                // Only a message the pane itself produced proves a reader: the user's own optimistic echo
                // (`pending-` ids) appears on a plain shell too, where the banner must stay.
                // On instant-chat-ready plain shells, hide the no-reader warning so the clean launch hero renders.
                warnings={
                  canLaunchChatOnPlainShell ||
                  chatTranscript.some((message) => !message.id.startsWith("pending-"))
                    ? shownChatWarnings.filter((warning) => warning !== chatNoReaderText() && warning !== chatStaleWarning)
                    : shownChatWarnings
                        // The first message is on its way: the reader can see the conversation starting.
                        .filter((warning) => warning !== CHAT_NOT_STARTED_WARNING || chatTranscript.length === 0)
                        .map((warning) => warning === CHAT_REFRESH_WARNING ? CHAT_LOAD_WARNING : warning)
                }
                isRunning={canLaunchChatOnPlainShell ? false : chatIsRunning}
                activityState={
                  canLaunchChatOnPlainShell
                    ? "idle"
                    : chatActivity === "working"
                      ? "thinking"
                      : "idle"
                }
                onSendMessage={(text) => {
                  setChatRefused(chatPaneBlock === null ? null : { sessionId: effectiveSessionId, keptInRow: false });
                  if (chatPaneBlock !== null) return false;
                  if (!normalizedChatProvider && model.context.workspaceId) {
                    const trimmed = text.trim();
                    if (!trimmed || chatLaunchingAgent !== null) return false;
                    void launchAgentChat(preferredNewChatProvider, trimmed);
                    return false;
                  }
                  return handleChatComposerSend(text);
                }}
                voiceConversation={chatVoiceConversation}
                hostStt={chatHostStt}
                keyboardOpen={mobileKeyboardOpen}
                findOpenRequest={findOpenRequest}
                onStopExecution={() => void stopChatExecution()}
                onInterrupt={() => void stopChatExecution()}
                onOpenFile={canOpenFile ? openChatFile : undefined}
                continuationOffers={continuationAffordance?.modes}
                onContinueInNewPane={continuationAffordance ? continueInNewPane : undefined}
                continuationHeld={
                  continuationBusy || (continuationAffordance?.availableModes.some((mode) => {
                    const startup = continuationAffordance.startup(mode);
                    return startup !== null && continuationUnknownHeld(startup);
                  }) ?? false)
                }
                pageDisclosure={
                  ((!desktopSidebar &&
                    chatPage?.availability === "scrollback" &&
                    (!normalizedChatProvider || chatTranscript.length > 0)) ||
                    canLaunchChatOnPlainShell)
                    ? null
                    : chatPageDisclosure
                }
                hasOlderPage={chatHasOlder}
                loadedOlder={chatLoadedOlder}
                olderState={chatOlderLoading ? "loading" : chatOlderFailed ? "failed" : "idle"}
                onLoadOlder={() => void loadChatOlderPage()}
                draft={chatDraftText}
                onDraftChange={handleChatDraftChange}
                draftUnsaved={chatDraftUnsaved}
                stagedFiles={chatStagedFiles}
                attachmentPreviewUrl={stagedPreviews.previewUrl}
                onAttachFiles={(files) => void attachChatFiles(files)}
                onRemoveStagedFile={(attachmentId) => void removeChatStagedFile(attachmentId)}
                attaching={chatAttaching}
                attachError={chatAttachError}
                heldMessages={chatHeld}
                heldSendingIds={chatHeldSendingIds}
                heldUnsaved={chatHeldUnsaved}
                queuedMessages={chatQueued}
                onCancelQueued={cancelChatFollowUp}
                onEditQueued={editChatQueued}
                onSendQueuedNow={(id) => {
                  const refused = chatPaneBlock === "noAgent" || chatPaneBlock === "ended";
                  setChatRefused(refused ? { sessionId: effectiveSessionId, keptInRow: true } : null);
                  if (!refused) sendChatQueuedNow(id);
                }}
                onRetryQueued={retryChatQueued}
                onInterruptQueued={() => void stopChatExecution()}
                onQueueMessage={(text) => {
                  const refused = chatPaneBlock === "noAgent" || chatPaneBlock === "ended";
                  setChatRefused(refused ? { sessionId: effectiveSessionId, keptInRow: false } : null);
                  return refused ? false : queueChatFollowUp(text);
                }}
                onSteerMessage={(text) => {
                  const refused = chatPaneBlock === "noAgent" || chatPaneBlock === "ended";
                  setChatRefused(refused ? { sessionId: effectiveSessionId, keptInRow: false } : null);
                  return refused ? false : steerChatMessage(text);
                }}
                onEditHeld={editChatHeld}
                onSendHeld={(id) => {
                  if (chatHeldSendingRef.current.has(id)) return;
                  setChatRefused(chatPaneBlock === null ? null : { sessionId: effectiveSessionId, keptInRow: true });
                  if (chatPaneBlock !== null) return;
                  const held = chatHeld.find((message) => message.id === id);
                  if (held) void sendChatMessage(held.text, id);
                }}
                onRemoveHeld={removeChatHeld}
                promptCard={chatPromptCard}
                composerHandleRef={chatComposerRef}
                composerWarning={
                  chatReferenceTarget !== null && referenceDrafts.isUnknownHeld(chatReferenceTarget)
                    ? CHAT_OUTCOME_UNKNOWN_WARNING
                    : chatPaneBlock !== null && chatRefused?.sessionId === effectiveSessionId
                      ? chatPaneBlock === "starting"
                        ? CHAT_PANE_STARTING_WARNING
                        : chatPaneBlock === "noAgent" ? (chatRefused?.keptInRow ? CHAT_ROW_NO_AGENT_WARNING : chatNoAgentText())
                        : `This terminal has ended, so nothing was sent. ${
                            canRetrySelectedPane
                              ? "Press Retry to bring it back."
                              : continuationAffordance?.availableModes.length
                                ? "Press Continue in new pane to go on."
                                : "Start a new chat to go on."}`
                      : chatComposerNotice ?? (connectionStripModel ? null : chatStaleWarning)
                }
                composerWarningAction={
                  chatReferenceTarget !== null && referenceDrafts.isUnknownHeld(chatReferenceTarget)
                    ? { label: CHAT_ALLOW_RESEND_LABEL, onAction: releaseChatUnknown }
                    : chatComposerNotice === CHAT_HELD_REMOVED_NOTICE ? chatComposerNoticeAction : null
                }
                composerPlaceholder={
                  canLaunchChatOnPlainShell
                    ? `Message ${activeHarness.label}...`
                    : chatComposerPlaceholder
                }
                harnessTrigger={mobileHarnessTrigger}
                hostLabel={activeTunnelConnection ? machineDisplayLabel(activeTunnelConnection.machine) : undefined}
                onOpenWorkspaces={() => setSelectorOpen(true)}
                onOpenTerminal={() => setViewMode("terminal")}
                minimalEmptyState={false}
                emptyState={
                  chatHistoryPending ? (
                    <div
                      data-testid="chat-history-loading"
                      role="status"
                      className="flex flex-1 items-center justify-center gap-2 text-sm text-chat-foreground-secondary"
                    >
                      <LoaderCircle aria-hidden="true" className="size-4 animate-spin motion-reduce:animate-none" />
                      Loading this chat...
                    </div>
                  ) : undefined
                }
                composerCapabilities={chatDerivedControls.capabilities}
                chipSources={chatChipSources}
                permissionControl={chatDerivedControls.permissionControl}
                executionModeControl={chatDerivedControls.executionModeControl}
                thinkingControl={chatDerivedControls.thinkingControl}
                sentPrompts={chatSentPrompts}
                onApplyControl={applyChatControl}
                controlNotice={chatControlNotice}
                dictationFence={chatTargetKey ?? ""}
                dictationSuspended={viewMode !== "chat"}
                referenceContext={chatPartContext}
                active={viewMode === "chat"}
                emptyStateActions={
                  canLaunchChatOnPlainShell ? (
                    <button
                      type="button"
                      data-testid="remote-chat-open-model-sheet"
                      disabled={chatLaunchingAgent !== null}
                      onClick={openModelSheet}
                      className="inline-flex min-h-10 items-center gap-2 rounded-full border border-chat-border bg-chat-surface-raised px-4 py-1.5 text-xs font-medium text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50"
                    >
                      <HarnessIcon id={activeHarness.id} className="size-4" />
                      <span>
                        {chatLaunchingAgent !== null
                          ? `Starting ${harnessDescriptor(chatLaunchingAgent).label}...`
                          : `${activeHarness.label} · ${preferredModelId ?? `${activeHarness.label} default`} · ${effortLabel}`}
                      </span>
                      <ChevronDown aria-hidden="true" className="size-3.5 text-chat-foreground-tertiary" />
                    </button>
                  ) : undefined
                }
                toolCallVisibility={paneChatPreferences.toolCallVisibility}
                announceLevel={paneChatPreferences.announceLevel}
                onSaveImage={chatImageActions.onSaveImage}
                onCopyImage={chatImageActions.onCopyImage}
                disabled={
                  chatLaunchingAgent !== null ||
                  (chatReferenceTarget !== null &&
                    chatPrompt === null &&
                    referenceDrafts.isUnknownHeld(chatReferenceTarget))
                }
              />
                );
              })()}
              </ChatDensityProvider>
            </div>
          ) : viewMode === "browser" ? renderLazy(
            <div className="flex-1 flex flex-col min-h-0 bg-chat-screen overflow-hidden">
              {browserSessions.length > 1 && (
                <div role="group" aria-label="Browsers" className="flex shrink-0 items-center gap-2 overflow-x-auto border-b border-chat-border bg-chat-surface px-2 py-1">
                  {browserSessions.map((session) => (
                    <button
                      key={session.browserId}
                      type="button"
                      data-testid={`select-browser-${session.browserId}`}
                      aria-pressed={selectedBrowserId === session.browserId}
                      onClick={() => setSelectedBrowserId(session.browserId)}
                      className={`flex h-11 shrink-0 items-center rounded-lg px-3 text-sm font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring ${
                        selectedBrowserId === session.browserId
                          ? "bg-chat-surface-raised text-chat-foreground"
                          : "text-chat-foreground-secondary hover:bg-chat-surface-hover hover:text-chat-foreground"}`}
                    >
                      {session.title || "Browser"}
                    </button>
                  ))}
                </div>
              )}

              {selectedBrowserId && token ? (
                <RemoteBrowserWorkspace
                  baseUrl={transportBaseUrl}
                  browserId={selectedBrowserId}
                  deviceToken={token}
                  onBack={() => setViewMode("chat")}
                  onCloseTab={isHeadlessBrowserId(selectedBrowserId) ? () => closeBrowserTab(selectedBrowserId) : undefined}
                />
              ) : (
                <RemoteBrowserNoTab
                  headlessSupported={headlessBrowserSupported}
                  request={browserHostRequest}
                  subscribeEvents={subscribeBrowserEvents}
                  onOpened={handleBrowserTabOpened}
                  listFailed={browserListFailed}
                  onRefresh={() => void fetchBrowserSessions()}
                  onBack={() => setViewMode("chat")}
                />
              )}
            </div>
          ) : viewMode === "mail" && mailAvailable ? (
            mailPane(desktopSidebar ? "remote-web" : "remote-phone", true)
          ) : effectiveSessionId && token ? renderLazy(
            <RemoteTerminal
              key={`${effectiveSessionId}:${terminalRetry.generation}`}
              showTitleBar={desktopSidebar}
              sessionId={effectiveSessionId}
              token={token}
              title={model.context.worktreeLabel ?? openProjectLabel ?? undefined}
              transportUrl={transportBaseUrl}
              onTransportFailure={rollbackTransport}
              activeTabId={model.context.activeTabId}
              onBack={() => setViewMode("chat")}
              // A path the terminal printed opens in the same read-only viewer as a chat file link.
              onOpenFile={openTerminalFile}
              embedded
              onSwipePreviousTab={handleSwipePreviousTab}
              onSwipeNextTab={handleSwipeNextTab}
              onSocketLifecycle={handleTerminalSocketLifecycle}
              isAccountSession={Boolean(activeTunnelConnection)}
              daemonEpoch={terminalDaemonEpoch}
              onEpochUnknown={resolveTerminalEpoch}
              onAgentStateFrame={handleMachineAgentStateFrame}
              lineDrafts={terminalLineDrafts}
              createWebSocket={terminalCreateWebSocket}
              // Opened from the chat much later, the terminal may be in use on a desktop by then.
              takeover={terminalRetry.takeoverSessionId === effectiveSessionId &&
                Date.now() - terminalRetry.grantedAt < TAKEOVER_PRESS_LIFETIME_MS}
              takeoverFrom={terminalRetry.takeoverFrom}
              takeoverAsked={terminalRetry.isAsked === true}
              takeoverUntil={terminalRetry.grantedAt + TAKEOVER_PRESS_LIFETIME_MS}
              onTakeoverAsked={() => setTerminalRetry((current) => current.grantedAt === terminalRetry.grantedAt
                ? { ...current, isAsked: true } : current)}
              onTakeoverConsumed={() => setTerminalRetry((current) => current.grantedAt === terminalRetry.grantedAt
                ? { ...current, takeoverSessionId: null } : current)}
              onTakeOver={(from) => handleTakeOverTerminal(effectiveSessionId, from)}
              connectionNoticeShown={Boolean(connectionStripModel && token)}
              ownerRestoresPanes={chatGateway?.capabilities.includes(PANE_CONTINUITY_CAPABILITY) === true}
              restoring={selectedSessionRestoring}
              onOwnerLost={() => { void refreshWorkspaceRef.current(); }}
              optionsContainer={desktopSidebar ? undefined : terminalOptionsSlot}
              onOptionsClose={() => setMenuOpen(false)}
              pendingQuestionCount={terminalPendingQuestionCount}
              onJumpToPendingQuestions={handleJumpToPendingQuestions}
              uploadPastedImage={uploadPastedTerminalImage}
            />
          ) : null}
      </RemoteWorkspaceMirror>
      </div>
      )}
      </div>

      {isAccountMode ? null : (
        <MobileHostDrawer
          open={hostDrawerOpen}
          onOpenChange={setHostDrawerOpen}
          onDisconnect={disconnect}
          onSignOut={handleSignOut}
          isAccountSession={false}
        />
      )}

      <MobileSessionSwitcherSheet
        open={switcherOpen}
        onOpenChange={setSwitcherOpen}
        tabs={sessionSheetTabs}
        activeTabId={activeSessionSheetId}
        worktreeLabel={model.context.worktreeLabel}
        pending={selectsByItself(pending) ? null : pending}
        disabled={pending !== null || !model.context.workspaceId}
        onSelectTab={(picked) => {
          const tab = sessionStripTabs.find((candidate) => (candidate.pane?.id ?? candidate.key) === picked.id);
          const session = sheetOnlySessions.find((candidate) => `session:${candidate.sessionId}` === picked.id);
          const option = tab
            ? (tab.pane ? paneSelectionOption(effectiveModel, tab.pane) : tab.option)
            : session && listedSessions
              ? sidebarSessionOption(effectiveModel, sidebarSections, { ...listedSessions.targetOf(session), session })
              : null;
          if (option) selectMirrorOption(option);
          setSwitcherOpen(false);
        }}
        onNewChat={!desktopSidebar && hostSupportsAgentLaunch ? handleMobileNewChat : undefined}
        onNewTerminal={createTerminalHere}
      />

      <MobileOverflowSheet
        open={menuOpen}
        onOpenChange={setMenuOpen}
        onOpenSearch={historySearchAvailable ? () => setSearchOpen(true) : undefined}
        onOpenFindInThread={viewMode === "chat" ? () => setFindOpenRequest((n) => n + 1) : undefined}
        onOpenChat={viewMode !== "chat" ? () => setViewMode("chat") : undefined}
        onOpenTerminal={viewMode !== "terminal" ? () => setViewMode("terminal") : undefined}
        terminalOptionsRef={!desktopSidebar && viewMode === "terminal" ? setTerminalOptionsSlot : undefined}
        onNewTerminal={phoneHome ? undefined : createTerminalHere}
        onNewWorktree={phoneHome ? undefined : createWorktree}
        onOpenMachines={phoneHome || isAccountMode ? undefined : () => setHostDrawerOpen(true)}
        onOpenBrowser={phoneHome ? undefined : (canOpenBrowser ? () => setViewMode("browser") : undefined)}
        onOpenPhoneAlerts={phoneHome ? undefined : token && phoneAlertsSupported ? () => setPhoneAlertsOpen(true) : undefined}
        onOpenMail={!phoneHome && localMail.hasAccounts && viewMode !== "mail" ? () => openLocalMailRef.current() : undefined}
        mailUnreadCount={localMail.unread}
        onAddMailAccount={!phoneHome && localMail.transport && !localMail.hasAccounts ? addMailAccount : undefined}
        onOpenPreview={phoneHome ? undefined : (token ? () => setPreviewOpen(true) : undefined)}
        onOpenAppearance={phoneHome ? undefined : () => setAppearanceOpen(true)}
        onOpenChatPreferences={() => setChatPreferencesOpen(true)}
        onSignOut={phoneHome ? undefined : (isAccountMode ? handleSignOut : undefined)}
        connectionLabel={
          accountPreselection
            ? undefined
            : (activeTunnelConnection ? machineDisplayLabel(activeTunnelConnection.machine) : null) ||
              CONNECTION_SHORT[transport.type] ||
              transport.type
        }
        buildStamp={!desktopSidebar ? undefined : BUILD_STAMP}
        disabled={pending !== null || !model.context.workspaceId}
      />

      <RemoteAppearanceSheet open={appearanceOpen} onOpenChange={setAppearanceOpen} />

      <MobileDevPreviewSheet
        open={previewOpen}
        onClose={() => setPreviewOpen(false)}
        machine={previewMachine}
        accessScope={previewAccessScope}
        mintPreviewTicket={mintPreviewTicket}
      />

      <RemoteSearchSheet
        open={searchOpen}
        available={historySearchAvailable}
        search={searchHistory}
        resolveSessionId={(hit) => sessionIdForProviderSession(chatSessionRows, hit.providerSessionId)}
        readByEntryKey={
          chatGateway?.capabilities.includes(HISTORY_READ_CAPABILITY)
            ? (entryKey, cursor, signal) => {
                if (!token) return Promise.reject(new Error("NOT_CONNECTED"));
                return readRemoteHistoryByEntryKey({ baseUrl: transportBaseUrl, token, entryKey, cursor, signal });
              }
            : undefined
        }
        readConversation={(sessionId, signal) => {
          if (!token) return Promise.reject(new Error("NOT_CONNECTED"));
          return readRemoteHistoryConversation({ baseUrl: transportBaseUrl, token, sessionId, signal });
        }}
        onOpenHit={(hit) => {
          if (openSearchHitSession(hit)) setPendingJumpMessageId(hit.messageId);
        }}
        onClose={() => setSearchOpen(false)}
      />

      {(() => {
        const activeSheetHarness: HarnessId =
          modelSheetHarness ?? runningChatHarnessId ?? preferredNewChatProvider;
        const liveChoices: readonly ChatModelInfo[] = (chatPage?.composer?.models?.choices ?? []).map((choice) => ({
          id: choice.id,
          label: choice.label || choice.id,
          efforts: choice.efforts,
        }));
        const cachedChoices =
          cachedHarnessModels[`${modelCacheHostKey}\u0000${activeSheetHarness}`] ??
          chatGateway?.agentModels?.[activeSheetHarness] ??
          [];
        const sheetLiveModels =
          runningChatHarnessId === activeSheetHarness && liveChoices.length > 0
            ? liveChoices
            : cachedChoices;
        const sheetLiveHarnessId: HarnessId | null =
          runningChatHarnessId === activeSheetHarness
            ? runningChatHarnessId
            : cachedChoices.length > 0
              ? activeSheetHarness
              : runningChatHarnessId;
        const sheetSelectedModelId =
          runningChatHarnessId === activeSheetHarness
            ? (chatPage?.composer?.models?.current ?? null)
            : activeSheetHarness === preferredNewChatProvider
              ? preferredModelId
              : null;
        return (
          <ModelReasoningSheet
            open={modelSheetOpen}
            onClose={() => {
              setModelSheetOpen(false);
              setModelSheetHarness(null);
            }}
            availableHarnesses={availableChatHarnesses}
            selectedHarness={activeSheetHarness}
            selectedModelId={sheetSelectedModelId}
            selectedEffort={
              (runningChatHarnessId === activeSheetHarness
                ? sheetEffortFor(chatPage?.composer?.options.find((option) => option.id === REFERENCE_CONTROL_EFFORT_ID)?.current)
                : null) ?? preferredEffort
            }
            selectedPermissionMode={
              (runningChatHarnessId === activeSheetHarness ? chatDerivedControls.permissionControl?.current : null) ?? preferredPermissionMode
            }
            permissionAppliesToNextChat={runningChatHarnessId === activeSheetHarness && !chatDerivedControls.permissionControl}
            liveModels={sheetLiveModels}
            liveHarnessId={sheetLiveHarnessId}
            loadingModels={false}
            onSelectHarness={(nextHarness) => {
              setModelSheetHarness(nextHarness);
              if (nextHarness !== preferredNewChatProvider) {
                setPreferredModelId(null);
              }
              setPreferredNewChatProvider(nextHarness);
              swapChatAgentRef.current = true;
              try {
                localStorage.setItem("ferryx.mobile.preferredHarness.v1", nextHarness);
              } catch {
                // Ignore storage failures.
              }
            }}
            onSelectModel={(nextHarness, nextModelId) => {
              setModelSheetHarness(nextHarness);
              setPreferredNewChatProvider(nextHarness);
              setPreferredModelId(nextModelId);
              swapChatAgentRef.current = true;
              try {
                localStorage.setItem("ferryx.mobile.preferredHarness.v1", nextHarness);
              } catch {
                // Ignore storage failures.
              }
              if (runningChatHarnessId === nextHarness && nextModelId && chatPage?.composer?.models) {
                applyChatControl({
                  controlId: "model",
                  valueId: nextModelId,
                  label: nextModelId,
                  apply: chatPage.composer.models.apply,
                });
              } else if (runningChatHarnessId && runningChatHarnessId !== nextHarness && !replaceableChat) {
                // The open chat keeps its agent, so without a word the choice would look ignored.
                const agentLabel = getChatAgentLaunchCapabilities(nextHarness)?.label ?? nextHarness;
                toast(tr(`Your next chat uses ${agentLabel}`, `다음 대화는 ${agentLabel}을(를) 사용합니다`), {
                  id: "next-chat-agent",
                  description: tr("This chat keeps its agent.", "이 대화는 지금 에이전트를 그대로 씁니다."),
                  ...(hostSupportsAgentLaunch
                    ? { action: { label: tr("New chat", "새 대화"), onClick: () => mobileNewChatRef.current() } }
                    : {}),
                });
              }
            }}
            onSelectEffort={(nextEffort) => {
              setPreferredEffort(nextEffort);
              try {
                localStorage.setItem("ferryx.mobile.preferredEffort.v1", nextEffort);
              } catch {
                // Ignore storage failures.
              }
              if (runningChatHarnessId === activeSheetHarness && chatPage?.composer) {
                const effortOption = chatPage.composer.options.find(
                  (opt) => opt.id === REFERENCE_CONTROL_EFFORT_ID && opt.apply !== "start-only" && opt.values.length > 0,
                );
                const thinkingLevels = chatDerivedControls.thinkingControl?.levels ?? [];
                const levels = thinkingLevels.length > 0 ? thinkingLevels : (effortOption?.values ?? []);
                const applyKind =
                  thinkingLevels.length > 0
                    ? (chatPage.composer.models?.apply ?? "command")
                    : effortOption?.apply;
                if (levels.length > 0 && applyKind) {
                  const launchMapped = resolveLaunchEffort(runningChatHarnessId, nextEffort);
                  const resolvedLevel = levels.includes(nextEffort)
                    ? nextEffort
                    : nextEffort === "standard" && levels.includes("medium")
                      ? "medium"
                      : nextEffort === "max" && levels.includes("xhigh")
                        ? "xhigh"
                        : launchMapped && levels.includes(launchMapped)
                          ? launchMapped
                          : null;
                  if (resolvedLevel !== null) {
                    applyChatControl({
                      controlId: REFERENCE_CONTROL_EFFORT_ID,
                      valueId: resolvedLevel,
                      label: resolvedLevel,
                      apply: applyKind,
                    });
                  }
                }
              }
            }}
            onSelectPermissionMode={(nextMode) => {
              setPreferredPermissionMode(nextMode);
              // The choice is this agent's, so the next chat starts with this agent too.
              if (activeSheetHarness !== preferredNewChatProvider) setPreferredModelId(null);
              setPreferredNewChatProvider(activeSheetHarness);
              try {
                localStorage.setItem("ferryx.mobile.preferredHarness.v1", activeSheetHarness);
                localStorage.setItem("ferryx.mobile.preferredPermissionMode.v1", nextMode);
              } catch {
                // Ignore storage failures.
              }
              if (
                runningChatHarnessId === activeSheetHarness &&
                chatDerivedControls.permissionControl?.modes.includes(nextMode)
              ) {
                chatDerivedControls.permissionControl.onChange(nextMode);
              }
            }}
          />
        );
      })()}

      <MobileSheet open={chatPreferencesOpen} onOpenChange={setChatPreferencesOpen} title="Chat preferences" ariaLabel="Chat preferences" testId="remote-chat-preferences-sheet">
        <div className="space-y-4 px-1 pb-2">
          <div className="space-y-1">
            <p className="px-3 text-xs font-medium text-chat-foreground-secondary">Chat display</p>
            <label className="flex min-h-11 cursor-pointer items-center justify-between gap-3 rounded-xl px-3 py-2 text-sm text-chat-foreground transition-colors hover:bg-chat-surface-hover">
              <span className="min-w-0 flex-1">
                <span className="block font-medium">Render math in chat</span>
                <span className="block text-xs text-chat-foreground-secondary">
                  Display formulas in assistant messages as formatted math.
                </span>
              </span>
              <input
                type="checkbox"
                aria-label="Render math in chat"
                className="size-4 shrink-0"
                checked={paneChatPreferences.renderMath}
                onChange={(event) => saveRenderMath(event.target.checked)}
              />
            </label>
          </div>

          <fieldset className="space-y-1 border-t border-chat-border/60 pt-3">
            <legend className="px-3 text-xs font-medium text-chat-foreground-secondary">
              Tool calls in chat
            </legend>
            <p className="px-3 pb-1 text-xs text-chat-foreground-tertiary">
              Applies to this browser or device only. Approvals, questions, and errors always show.
            </p>
            {TOOL_CALL_VISIBILITIES.map((mode) => (
              <label
                key={mode}
                className="flex min-h-11 cursor-pointer items-center justify-between gap-3 rounded-xl px-3 py-2 text-sm text-chat-foreground transition-colors hover:bg-chat-surface-hover"
              >
                <span className="min-w-0 flex-1">
                  <span className="block font-medium">{TOOL_CALL_VISIBILITY_LABEL[mode]}</span>
                  <span className="block text-xs text-chat-foreground-secondary">
                    {TOOL_CALL_VISIBILITY_DESCRIPTION[mode]}
                  </span>
                </span>
                <input
                  type="radio"
                  name="pane-chat-tool-call-visibility"
                  aria-label={TOOL_CALL_VISIBILITY_LABEL[mode]}
                  data-testid={`pane-chat-tool-call-visibility-${mode}`}
                  className="size-4 shrink-0"
                  checked={paneChatPreferences.toolCallVisibility === mode}
                  onChange={() => saveToolCallVisibility(mode)}
                />
              </label>
            ))}
          </fieldset>

          <fieldset className="space-y-1 border-t border-chat-border/60 pt-3">
            <legend className="px-3 text-xs font-medium text-chat-foreground-secondary">
              Screen reader announcements
            </legend>
            <p className="px-3 pb-1 text-xs text-chat-foreground-tertiary">
              What a screen reader hears while the open thread&apos;s turn runs. Applies to this browser or device only.
            </p>
            {ANNOUNCE_LEVELS.map((level) => (
              <label
                key={level}
                className="flex min-h-11 cursor-pointer items-center justify-between gap-3 rounded-xl px-3 py-2 text-sm text-chat-foreground transition-colors hover:bg-chat-surface-hover"
              >
                <span className="min-w-0 flex-1">
                  <span className="block font-medium">{ANNOUNCE_LEVEL_LABEL[level]}</span>
                  <span className="block text-xs text-chat-foreground-secondary">
                    {level === DEFAULT_ANNOUNCE_LEVEL
                      ? `${ANNOUNCE_LEVEL_DESCRIPTION[level]} (default)`
                      : ANNOUNCE_LEVEL_DESCRIPTION[level]}
                  </span>
                </span>
                <input
                  type="radio"
                  name="pane-chat-announce-level"
                  aria-label={ANNOUNCE_LEVEL_LABEL[level]}
                  data-testid={`pane-chat-announce-level-${level}`}
                  className="size-4 shrink-0"
                  checked={paneChatPreferences.announceLevel === level}
                  onChange={() => saveAnnounceLevel(level)}
                />
              </label>
            ))}
          </fieldset>
        </div>
      </MobileSheet>

      {token && isMobileCompanion() ? (
        <PhoneVaultApprovals
          key={activeTunnelConnection?.machine.machineId ?? hostId}
          request={browserHostRequest}
          hostLabel={activeTunnelConnection?.machine.displayName ?? "your computer"}
        />
      ) : null}

      {token ? (
        <MobileSheet
          open={phoneAlertsOpen}
          onOpenChange={setPhoneAlertsOpen}
          title="Phone alerts"
          ariaLabel="Phone alerts"
          testId="phone-alerts-sheet"
        >
          <div className="px-2 pb-3">
            {/* The computer the request reaches: an account connection names its machine. */}
            <PhoneAlertsSettings
              hostId={activeTunnelConnection?.machine.machineId ?? hostId}
              request={phonePushRequest}
              showPrivacySilence
            />
          </div>
        </MobileSheet>
      ) : null}

      <MobileSheet
        open={newWorktreeOpen}
        onOpenChange={setNewWorktreeOpen}
        title="New worktree"
        ariaLabel="New worktree"
        testId="new-worktree-sheet"
      >
        {newWorktreeRefusal ? (
          <p role="alert" data-testid="new-worktree-refusal" className="mx-2 mb-3 rounded-lg bg-chat-surface p-3 text-sm text-chat-foreground">
            {newWorktreeRefusal}
          </p>
        ) : (
          <form
            className="space-y-3 px-2 pb-3"
            onSubmit={(event) => {
              event.preventDefault();
              void submitNewWorktree();
            }}
          >
            {newWorktreeTargetLabel ? (
              <p data-testid="new-worktree-target" className="text-sm text-chat-foreground-secondary">{newWorktreeTargetLabel}</p>
            ) : null}
            <label htmlFor="new-worktree-name" className="block text-sm font-medium text-chat-foreground">
              Worktree name
            </label>
            <input
              id="new-worktree-name"
              type="text"
              value={newWorktreeName}
              onChange={(event) => setNewWorktreeName(event.target.value)}
              autoCapitalize="none"
              autoComplete="off"
              spellCheck={false}
              aria-describedby="new-worktree-hint"
              aria-invalid={newWorktreeError !== null}
              disabled={newWorktreeBusy}
              className="h-11 w-full rounded-lg border border-chat-border bg-chat-surface px-3.5 text-base text-chat-foreground focus:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50"
            />
            <p id="new-worktree-hint" className="text-sm text-chat-foreground-secondary">
              {newWorktreeSlug ? `Will be created as ${newWorktreeSlug}` : "Letters, numbers and dashes."}
            </p>
            {newWorktreeError ? (
              <ErrorNote error={newWorktreeError} className="rounded-lg bg-destructive/10 p-3 text-sm text-chat-foreground" />
            ) : null}
            <button
              type="submit"
              disabled={newWorktreeBusy || !newWorktreeSlug}
              className="flex h-11 w-full items-center justify-center rounded-lg bg-primary px-4 text-sm font-medium text-primary-foreground transition-colors hover:bg-primary/90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:pointer-events-none disabled:opacity-50"
            >
              {newWorktreeBusy ? "Creating…" : "Create worktree"}
            </button>
          </form>
        )}
      </MobileSheet>

      <RemoteWorktreeDeleteSheet
        target={deleteWorktreeTarget}
        send={worktreeRequest}
        retireCapable={worktreeParity.capabilitiesOf(deleteWorktreeTarget?.machineId ?? null).includes("worktreeRetireV1")}
        sshPanesCapable={worktreeParity.capabilitiesOf(deleteWorktreeTarget?.machineId ?? null).includes("sshWorktreeDeletePanesV1")}
        onClose={() => setDeleteWorktreeTarget(null)}
        onDeleted={onWorktreeDeleted}
        onListStale={() => setSidebarRefreshKey((key) => key + 1)}
      />

      {worktreeParity.element}

      <RemoteFileViewerSheet
        target={fileViewerTarget}
        send={readWorktreeFile}
        streamMedia={mediaStreamTransport}
        onClose={closeFileViewer}
        onOpenFile={openChatFile}
        edgeSwipe={!desktopSidebar && edgeSwipeHost}
      />

      {isAccountMode ? (
        <AccountSheet
          open={accountSheetOpen}
          onOpenChange={setAccountSheetOpen}
          email={accountEmail}
          onOpenAppearance={() => setAppearanceOpen(true)}
          onOpenPhoneAlerts={token && phoneAlertsSupported ? () => setPhoneAlertsOpen(true) : undefined}
          onAddMailAccount={localMail.transport ? addMailAccount : undefined}
          onSignOut={handleSignOut}
          onDelete={(confirmEmail) =>
            deleteAccount(getStoredAccountTokenOrigin() || relayUrl, accountSessionToken ?? "", confirmEmail)
          }
          onDeleted={handleLogout}
        />
      ) : null}
    </div>
    </SessionMuteContext.Provider>
    </DecisionFocusContext.Provider>
  );
};
