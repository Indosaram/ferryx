import { exit as exitApp } from "@tauri-apps/plugin-process";
import { Suspense, lazy, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore, type ComponentProps, type CSSProperties } from "react";
import { getCurrentWindow } from "@tauri-apps/api/window";

import { STARTUP_TIMEOUT_MS } from "./lib/startupTimeout";
import { BROWSER_ENGINE_CHANGED_EVENT, OPEN_SETTINGS_EVENT, type OpenSettingsDetail } from "./lib/browserExtensions";
import { withTimeout } from "./lib/withTimeout";
import { onOpenPaneRequest } from "./lib/openPaneRequest";
import { placePane } from "./lib/continuedPanePlace";
import { useDesktopContinuity } from "./lib/useDesktopContinuity";
import { deriveContinuitySelection } from "./lib/continuitySelection";

import { BootSplash } from "./components/BootSplash";
import { DemoModeBanner } from "./components/DemoModeBanner";
import { createDemoWorkspaceFixture, isDemoModeSearch } from "./lib/demoMode";
import { ACTIVITY_BAR_MODES, DesktopActivityBar, MAC_TRAFFIC_LIGHT_OVERHANG } from "./components/activity/DesktopActivityBar";
import { BrowserAgentApprovalCard } from "./components/BrowserAgentApprovalCard";
import { VaultApprovalCard } from "./components/VaultApprovalCard";
import { EmptyWorkspaceView } from "./components/EmptyWorkspaceView";
import { SshWorkspaceStatus } from "./components/SshWorkspaceStatus";
import { AddProjectDialog, AddWorktreeDialog, deriveWorkspaceId, RemoveProjectDialog, type WorktreeAgentLaunch } from "./components/ProjectDialogs";
import { ExternalWorktreeImportDialog } from "./components/ExternalWorktreeImportDialog";
import { useExternalWorktreePrompt } from "./state/useExternalWorktreePrompt";
import { Sidebar, type SidebarShortcutViewState } from "./components/Sidebar";
import { SupervisorBotHost } from "./components/supervisorBots/SupervisorBotHost";
import { ShortcutHints } from "./components/ShortcutHints";
import { TerminalSplitView, type RenderChatPane } from "./components/TerminalSplitView";
const LocalChatPane = lazy(() =>
  import("./components/LocalChatPane").then((m) => ({ default: m.LocalChatPane })),
);
import { useDesktopQueueMigration } from "./components/useDesktopQueueMigration";
import { MailPane } from "./components/MailPane";
import { DesktopCommandPalette } from "./components/DesktopCommandPalette";
import { RemoteBrowserPickerDialog } from "./components/RemoteBrowserPickerDialog";
import { RestartPaneDialog } from "./components/RestartPaneDialog";
import { WorkspaceActionConfirmDialog } from "./components/WorkspaceActionConfirmDialog";
import { agentDisplayNameForType } from "./lib/agentTitle";
import { TERMINAL_COPY_MODE_EVENT, type TerminalCopyModeEventDetail } from "./components/TerminalCopyMode";
import { TerminalDictationBadge } from "./components/TerminalDictationBadge";
import {
  TERMINAL_DICTATION_PASTE_EVENT,
  TOGGLE_CHAT_DICTATION_EVENT,
  useTerminalDictation,
  type TerminalDictationPasteDetail,
  type ToggleChatDictationDetail,
} from "./lib/useTerminalDictation";
import { VOICE_SETTINGS_CHANGED_EVENT } from "./lib/voiceCall";
import { desktopVoicePort } from "./lib/voiceCallPort";
import { RemoteBrowserSharingIndicator } from "./components/RemoteBrowserSharingIndicator";
import { remoteHostStore, selectActiveHost, selectHostList } from "./state/remoteHostStore";
import { pairedHostInventory } from "./lib/pairedHostInventory";
import { WorktreeDeleteDialog } from "./components/WorktreeDeleteDialog";
import { isSameWorktreePath } from "./components/sidebar/sidebarSupervisor";
import { sidebarSyncStatus } from "./components/sidebar/sidebarSyncStatus";
import { effectiveCollapsedGroupIds, seedCollapsedProjects } from "./components/sidebar/sidebarRows";
import { liveAccountCollapse, useAccountCollapse } from "./components/sidebar/useAccountCollapse";
import { getAccountSidebarView } from "./lib/accountSidebarView";
import { WorkspaceContextChip } from "./components/sidebar/WorkspaceContextChip";
import { WorktreeCheckpointsButton } from "./components/WorktreeCheckpointsPopover";
import { agentHistoryProviderLabel, type AgentHistoryEntry } from "./lib/agentHistory";
import { ConfirmCloseTabDialog } from "./components/ConfirmCloseTabDialog";
import { StopSupervisorDialog } from "./components/StopSupervisorDialog";
import { TerminalLinkActions } from "./components/TerminalLinkActions";
import { TerminalFileLinkActions } from "./components/TerminalFileLinkActions";
import { Toaster, toast } from "./components/ui/sonner";
import { cn } from "./lib/cn";
import {
  loadActivityMode,
  loadCollapsedProjects,
  loadCollapseOverrides,
  loadWorktreeOrder,
  saveActivityMode,
  subscribeSidebarPersistence,
  type ActivityMode,
  type WorktreeOrder,
} from "./lib/sidebarPersistence";
import { deduplicateSidebarProjects } from "./components/sidebar/sidebarDedup";
import { projectDisplayLabel } from "./components/sidebar/sidebarLabels";
import { registerSplitBrowserForwardOpener } from "./lib/remoteLocalhostForward";
import { pairedDuplicateMatcher } from "./lib/projectPromotion";
import { liveSshWorkspaceKey, useSshProjectPromotion } from "./state/sshProjectPromotion";
import { Button } from "./components/ui/button";
import { copyTextToClipboard } from "./lib/clipboard";
import { cycleAppearanceTheme, openAppearanceSurface } from "./lib/appearanceCommands";
import { useAppearanceSettings, useApplyAppearanceSettings } from "./lib/appearanceSettings";
import { collectDagWatchRoots, isLocalDagProject, remoteProjectsWatchKey } from "./lib/dagWatchRoots";
import { isPrivateBrowserProfileId, loadBrowserSettings, newBrowserTabUrl } from "./lib/browserSettings";
import { BROWSER_SHORTCUT_EVENT, browserActivityModeIndex, browserTabIdForBrowserId, closeBrowser, declineNativePopup, isSupersededBrowserClose, pendingBrowserCreate, navigateBrowser, onBrowserLinkClicked, onBrowserNewWindowOffer, onBrowserOpenRequested, onBrowserPopupCloseRequested, onBrowserSessionCreated, onBrowserShortcutRequested, onBrowserTabSwitch, syncChromiumEngineAvailability, dismissNewWindowOffer, openExternalScheme, openExternalUrl, popupOpenerLink, reportBrowserAdoption, browserTabSelectIndex, browserWorkspaceSelectIndex, type BrowserCloseRequestedPayload, type BrowserReloadOptions, type BrowserShortcutAction, type BrowserShortcutDomEvent } from "./lib/browserTauri";
import { startInboundUrlDelivery } from "./lib/inboundUrls";
import { openMailtoCompose } from "./mail/shellTransport";
import { parseMailtoUrl } from "./mail/mailto";
import { printBrowser, stepBrowserZoom } from "./lib/browserSystem";
import { startBrowserSyncBridge } from "./lib/browserSync";
import { browserTabNavigation } from "./lib/browserTabNavigation";
import { useBrowserLibrarySync } from "./lib/browserLibrarySync";
import { listen } from "@tauri-apps/api/event";
import { CLI_OPEN_FILE_EVENT, parseCliOpenFilePayload } from "./lib/cliOpenFile";
import { CLI_OPEN_RD_SHARE_EVENT, parseCliOpenRdSharePayload } from "./lib/cliOpenRdShare";
import {
  registerBuiltInBrowserLinkOpener,
  registerRemoteLocalhostLinkOpener,
  registerWorktreePathOpener,
  routeContextualLink,
  type LinkClickMeta,
} from "./lib/linkRouting";
import { resolveWorkspaceLinkOrigin } from "./lib/linkOrigin";
import { routeRemoteLocalhostLink } from "./lib/remoteLocalhostRouter";
import {
  adoptCliBrowserSession,
  detachBrowserFromWorktreeSplit,
  releaseHostClosedBrowserSession,
  focusAdoptedBrowser,
  handleWorktreeDeletedForBrowsers,
  resolveBrowserTabSwitch,
} from "./lib/worktreeBrowserBridge";
import { browserStore, selectFocusedBrowserId, useBrowserStore } from "./state/browserStore";
import {
  BROWSER_MODE_SHORTCUT_EVENT,
  createMahoBrowserTab,
  MahoBrowserMiniPane,
  reopenClosedTabInBrowserMode,
  useMahoBrowserRuntime,
  useMahoBrowserShell,
  type BrowserModeShortcutDetail,
} from "./components/browser/maho/MahoBrowserShell";
import { useBrowserAgentActivity } from "./components/browser/maho/MahoAgentControl";
import { attachBrowserAgentController, getBrowserPageContext } from "./lib/browserAgent";
import {
  buildPageAgentInstruction,
  collectPageContexts,
  registerBrowserAgentAttachHost,
  type AttachTabInfo,
} from "./lib/browserAgentAttach";
import { desktopChatTargetFor } from "./lib/desktopChat";
import { desktopChatIdentity } from "./lib/desktopChatIpc";
import { referenceDrafts } from "./remote/chat/referenceDraft";
import { findBrowserLeaf, planAttachedAgentSplit } from "./state/browserAgentPlacement";
import { safeRandomUUID } from "./lib/uuid";
import { activateMahoTab, closeMahoTab, landOnMahoTab } from "./components/browser/maho/mahoBrowserTabActions";
import { loadRevealOnWorktreeCreate, loadSidebarShowWorktrees, useGeneralSettings } from "./lib/generalSettings";
import { startSupervisorFeed } from "./lib/supervisor";
import { useAttentionStore } from "./lib/attentionStore";
import { useAttentionNavigation } from "./lib/attentionNavigation";
import type { AttentionItem } from "./lib/attentionTypes";
import { getSetupStatus, setupFinished, setupProjectsFrom } from "./lib/supervisorSetup";
import { DesktopSupervisorSetupBanner } from "./components/supervisor/DesktopSupervisorSetupBanner";
import { getNativeWindowFocused, startNativeWindowFocusTracking } from "./lib/nativeWindowFocus";
import { NativeTerminalVisibilityProvider } from "./lib/nativeTerminalVisibility";
import { listenForNativeQaTabActivation } from "./lib/nativeQaReceipts";
import { currentWindowLabel, isPrimaryWindow, windowScopedStorageKey } from "./lib/windowIdentity";
import { adoptionCanPlan, planOrphanAdoption } from "./state/orphanAdoption";
import { movedEverySession, planTabMove } from "./state/windowMove";
import { persistedSessionFingerprint, serializeWorkspaceState, sessionPersistenceKey } from "./lib/sessionPersistence";
import { setLocalSplitPersistence } from "./lib/localSplitLifecycle";
import { buildNativeMenuTable, isBrowserModeBlockedByModal, isBrowserModeLayoutAction, isMacShortcutPlatform, isRemoteDesktopCapturingKeys, NATIVE_BROWSER_MODE_SWALLOW, resolvedShortcuts, routeBrowserModeShortcut, routeNativeBrowserModeShortcut, shortcutLabel, useShortcuts, type ShortcutActionId, type ShortcutBinding, type ShortcutCommandContext } from "./lib/shortcuts";
import { pushNativeMenuTable } from "./lib/nativeShortcutTable";
import { executePaletteOpenInSplit, planPaletteOpenInSplit } from "./lib/paletteSplit";
import { markStartupSettled, requirePairedHosts, useStartupSettled } from "./state/startupSettled";
import {
  broadcastInputToLeaves,
  paneBroadcastStore,
  usePaneBroadcastSelection,
  type BroadcastPayload,
  type BroadcastReceipt,
  type ResolvedBroadcastTarget,
} from "./state/paneBroadcast";
import { BroadcastBanner } from "./components/BroadcastBanner";
import { useShortcutOverrides, useShortcutPreset } from "./lib/shortcutOverrides";
import { useAdvancedFeatures } from "./lib/advancedFeatures";
import { initUpdateToasts } from "./lib/updateToast";
// Wave 3a cross-platform onboarding, release notes, and getting started checklist
import {
  OPEN_ONBOARDING_EVENT,
  dismissOnboarding,
  initialWizardStepIndex,
  loadOnboardingState,
  markOnboardingStepsCompleted,
  satisfiedOnboardingSteps,
  shouldAutoOpenOnboarding,
  visiblePermissionKeys,
  wizardSteps,
  type OnboardingContext,
  type OnboardingStepId,
} from "./lib/onboarding";
import {
  markWhatsNewSeen,
  resolveWhatsNew,
  startWhatsNewRecorder,
  type WhatsNewEntry,
} from "./lib/whatsNew";
import { getCurrentVersion } from "./lib/updater";
import { installCliLauncher } from "./lib/tauri";
import { setSupervisorChatLink } from "./lib/supervisorChatLink";
import { SupervisorTerminalView } from "./components/supervisorChat/SupervisorTerminalView";
import { supervisorViewHandlers, supervisorViewTakes } from "./lib/supervisorViewShortcuts";
import { isMachineUnreachable, projectConnectFailureCopy, recoveryReasonCopy, spawnFailureReason } from "./lib/recoveryReasonCopy";
import { isSupervisorConnectionFailure, RECONNECT_RETRY_MS, reconnectingText } from "./lib/supervisorConnection";
import { toastError } from "./lib/toastError";
import { userFacingError } from "./lib/userFacingError";
import { machineLossCount, machineRefusalCount, machineSuccessCount, noteMachineAnswered, noteMachineAsked, noteMachineFailure, onMachineReturned, pairedMachineKey, sshMachineKey } from "./lib/machineContact";
import { watchSshPaneContact } from "./state/sshPaneContact";
import { usePairedHostReachability } from "./lib/pairedHostReachability";
import { LAUNCH_PROFILE_HUB_ONLY } from "./lib/rolePanes";
import { AgentValueMomentObserver } from "./components/star-nag/AgentValueMomentObserver";
import { FeatureTipDialog } from "./components/feature-tips/FeatureTipDialog";
import { StarNagCard } from "./components/star-nag/StarNagCard";
import { showStarNagToast } from "./components/star-nag/StarNagToast";
import { type CompletedFeatureTipState, type FeatureTipAction } from "./lib/featureTips";

import { useTipAndStarNag } from "./state/useTipAndStarNag";
import { GettingStartedChecklist } from "./components/onboarding/GettingStartedChecklist";
import { SetupProgressPanel } from "./components/onboarding/SetupProgressPanel";
import { buildSetupProgress } from "./lib/setupProgress";
import { DAEMON_RECONNECTING_CODES, DaemonConnectionBanner } from "./components/DaemonConnectionBanner";
import { DaemonSupervisionBanner } from "./components/DaemonSupervisionBanner";
import { RemoteDesktopConsentDialog } from "./components/settings/remote/RemoteDesktopHostSection";
import { GlobalRemoteDesktopCanvas, liveRemoteDesktopSessionCount } from "./components/remoteDesktop/GlobalRemoteDesktopCanvas";
import { RemoteDesktopActivitySidebar } from "./components/remoteDesktop/RemoteDesktopActivitySidebar";
import { remoteDesktopStore } from "./state/remoteDesktopStore";
import { forwardCapturedRemoteDesktopShortcut } from "./lib/remoteDesktop";
import { InsecureTransportBanner } from "./components/InsecureTransportBanner";
import { SETTINGS_NAV_SECTIONS } from "./components/settings/sections";
import type { SectionId } from "./components/settings/types";
import type { MachineProjectTarget, RemoteContext } from "./lib/machineNavigation";
import {
  AGENTS_SETTINGS_CHANGED_EVENT,
  detectionTargets,
  getLaunchableAgents,
  loadAgentSettings,
  mergeDetections,
  splitAgentArgs,
  type AgentSettings,
} from "./lib/agentsSettings";
import { chatSupportedAgents, isChatSupportedAgent, loadLastChatAgentId, pickChatAgent, saveLastChatAgentId } from "./lib/paneChatPreferences";
import {
  ACTIVE_PROJECT_STORAGE_KEY,
  getMailItem,
  getMigratedItem,
  MAIL_BEHAVIOR_PREFS_CACHE_STORAGE_KEY,
  PROJECTS_STORAGE_KEY,
  SETUP_PROGRESS_HINT_STORAGE_KEY,
  SIDEBAR_OPEN_STORAGE_KEY,
} from "./lib/storageKeys";
import {
  DEFAULT_WORKSPACE_ID,
  detectAgents,
  getCliLauncherStatus,
  getAccountEnrollmentStatus,
  getInitialProject,
  listRemoteDevices,
  getSystemPermissionsStatus,
  isDemoMode,
  isTauriRuntime,
  listWorktrees,
  loadSession,
  onSessionCorrupted,
  onWorktreeChanged,
  onCloseTabMenu,
  onSelectWorktreeMenu,
  onSelectTabMenu,
  onNextTabMenu,
  onPrevTabMenu,
  onCycleNextTabMenu,
  onCyclePrevTabMenu,
  onSplitRightMenu,
  onSplitDownMenu,
  onCommandPaletteMenu,
  onToggleSidebarMenu,
  onOpenSettingsMenu,
  onSelectActivityModeMenu,
  onNewWindowMenu,
  onNewTerminalTabMenu,
  onRemoteSelectionRequested,
  publishFocusedTerminal,
  onTerminalRemoteStatus,
  registerProject,
  syncDesktopLocalProjects,
  unregisterProject,
  closeProjectSessions,
  projectCloseSessionsSupported,
  saveSession,
  observeAttention,
  dispatchAttentionAction,
  spawnTerminalDetailed,
  closeTerminal,
  retryPairedSession,
  retryTerminalRemoteSession,
  getTerminalRemoteStatus,
  listTerminalSessions,
  listTerminalInventory,
  discardWindowSession,
  loadClosedWindowSession,
  claimClosedWindowSessions,
  type ClosedWindowSession,
  listAppWindows,
  moveSessionsToWindow,
  onWindowSessionsOrphaned,
  onWindowSessionsAdopt,
  openNewWindow,
  takePendingWindowAdoptions,
  type WindowSessionsAdoptPayload,
  toIpcError,
  bootTrace,
  browserRemoteReclaim,
  discoverDagWatchRoots,
  listWorkspaceActions,
  type AgentDetection,
  type FocusedTerminalPayload,
  type RegisteredProject,
  type RemoteSelectionRequestedPayload,
  type SpawnTerminalRequest,
  type HotkeyRegistrationStatus,
  type WorkspaceAction as ProjectWorkspaceAction,
  type WorkspaceActionsManifest,
} from "./lib/tauri";
import {
  isWorkspaceActionRepoTrusted,
  requiresWorkspaceActionConfirmation,
  resolveWorkspaceActionCwd,
  trustWorkspaceActionRepo,
  workspaceActionStartup,
} from "./lib/workspaceActions";
import * as tauriApi from "./lib/tauri";
import { dagRemoteWatchTargets, useDagWatchLifecycle } from "./lib/useDagWatchLifecycle";
import { getCachedSshHosts, useSshHosts } from "./lib/sshHosts";
import { useTailscaleTargetsByHost } from "./lib/tailscaleDiscovery";
import { createPairedDaemonProjectAdapter } from "./lib/pairedDaemonProject";
import { isUnadoptedPane, retryUnadoptedPane, settleExitedPairedPane, settleLostPairedPane } from "./lib/pairedPaneRebind";
import { createTakeoverPresses } from "./lib/takeoverPresses";
import { isOwnerManagedPane } from "./lib/paneContinuity";
import { beginConversationAttempt, reconnectAgentSession, type ConversationAttempt } from "./lib/agentReconnect";
import { isChatCapablePane, isPairedProxySessionId, isPairedWorkspaceId, isRemoteProject, isRemoteWorkspaceId, registerRemoteProject, toRegisteredProject } from "./lib/remoteProject";
import { previewRequestForSource } from "./lib/filePreviewTabRegistry";
import { healMissingSshRegistrations } from "./lib/sshRegistrationHeal";
import { hasValidProjectTarget, projectRootWorktree, sshProjectWorktrees } from "./lib/projectIdentity";
import { groupProjects } from "./lib/projectGrouping";
import { useAccountProjects } from "./lib/useAccountProjects";
import { markSessionsKeptOnRemove, type SessionsKeptEntry } from "./lib/sessionsKeptOnRemove";
import { accountSidebarCacheIsSource } from "./lib/accountSidebarSync";
import { isAccountPlaceholderWorkspaceId, releaseEffectiveProjects, setEffectiveProjects } from "./lib/effectiveProjects";
import { getStoredAccount } from "./remote/accountSession";
import { scheduleAgentAutoResume, startAgentAutoResumeWatcher } from "./lib/agentAutoResume";
import { chatBindingNotice, chatBindingOf, isStandbyBackendSessionId, REMOTE_SESSION_GONE_REASON, setSessionRebindHandler, setSessionSleeping } from "./lib/sessionLifecycle";
import { flashPane } from "./lib/paneFlash";
import { findSessionByBackendId, localBackendSessionId } from "./components/supervisorPanel/findSession";
import { isAgentReplacement } from "./lib/agentResume";
import { extractNormalizedProviderSession, getAgentReconnectAffordance, getContinuationAffordance, getInPlaceRestartStartup, isExitedContinuationSource } from "./lib/agentResumeAffordance";
import { persistActiveProjectId, persistProjects, persistSidebarOpen } from "./lib/appShellPersistence";
import { createAppReconnectDependencies } from "./lib/appReconnectDependencies";
import { endedForGood, pairedRecoveryStatus, SSH_PAUSED_PROBE_INTERVAL_MS, startSshRecovery } from "./lib/sshRecovery";
import { startParkedRemoteRecovery } from "./lib/parkedRemoteRecovery";
import {
  isRemoteSessionGoneCode,
  isTransientRemoteReconnectError,
  pairedHostMachineId,
  startPairedRemoteWatcher,
} from "./lib/pairedRemoteWatcher";
import { owningBackendSessionId, pairedSessionOwnersVersion, resolvePairedSessionOwners, subscribePairedSessionOwners } from "./lib/pairedSessionOwners";
import { reconnectLocalSession, replaceExitedShellSession, restartPaneSession } from "./lib/shellReplacement";
import { initialGridFields, measureInitialGeometry } from "./lib/initialPtyGeometry";
import { enqueueStrictPersistence } from "./lib/persistenceQueue";
import { canonicalWorktreeKey, PROVIDER_SESSION_PROBE_AGENTS, workspaceReducer, requestLocalRecoveryAdmission, localRecoveryBlockReason, type LocalRecoveryAdmissionResult, type WorkspaceAction } from "./state/workspaceStore";
import {
  createBrowserPaneContent,
  createMailPaneContent,
  createRemoteDesktopPaneContent,
  type NotificationTarget,
  type PaneContent,
  type PersistedWorkspaceSession,
  type SystemPermissionsStatus,
} from "./lib/types";
import { countWorktreePanes, endWorktreePanes } from "./lib/endWorktreePanes";
import { staticTabLabel } from "./lib/tabTitle";
import { adoptUnshownTerminal, askSshMachineAgain, WORKTREE_PANES_UNKNOWN } from "./lib/unusedSession";
import type { TerminalActivity } from "./lib/activity";
import { ensureTerminalEvents } from "./lib/terminalEvents";
import { TERMINAL_PROMPT_JUMP_EVENT, type TerminalPromptJumpEventDetail } from "./lib/terminalPromptJump";
import { getActiveTerminalProfile, profileStartFolder, setActiveTerminalProfile } from "./lib/terminalProfiles";
import { clampTerminalFontSize, loadRemoteTerminalFontSize, saveRemoteTerminalFontSize } from "./lib/remoteTerminalFontSize";
import { applyActiveTerminalProfile, useTerminalSettings } from "./lib/terminalSettings";
import { isAbsoluteTerminalCwd } from "./lib/terminalCwd";
import { resolveWorktreeOwnerId } from "./lib/worktreeOwnership";
import { sharedClosedTabStack } from "./lib/closedTabStack";
import { assessClose, reassessConfirmedClose, runningAgentSessionIds, type CloseTarget } from "./lib/closeGuard";
import { switchDebug } from "./lib/switchDebug";
import { useInactiveProjectWorktrees } from "./state/inactiveProjectWorktrees";
import { useDesktopSidebarPublisher } from "./lib/desktopSidebarSync";
import { useOwnerPaneMarks, useParkedSnapshots } from "./state/useOwnerPaneMarks";
import type { LaneLifecycleState, LanePullRequestView, SidebarLaneLifecycle } from "./lib/sidebarPersistence";
import { worktreeLifecycleIdentity, type LaneOwner } from "./lib/sidebarPersistence";
import {
  loadWorktreeOrderOutbox,
  overlayOutboxOnLaneOrder,
  subscribeWorktreeOrderOutbox,
  worktreeOrderAlertText,
  type WorktreeOrderOutboxMap,
} from "./lib/worktreeOrderOutbox";
import { laneOwnerLookup } from "./lib/accountProjectIdentity";
import {
  isTerminalTab,
  worktreeIdentity,
  type BrowserTab,
  type DirtyState,
  type TerminalSession,
  type WorkspaceTab,
  type Worktree,
} from "./lib/types";
import { registerWindowCloseGuard, startUpdatePolling } from "./lib/updater";
import { maybeShowWindowsStoreMigrationNotice } from "./lib/windowsStoreMigration";
import { collectLeafIds, findLeaf, type PaneDirection, type PaneView } from "./state/paneTree";
import { usePendingWorktree } from "./state/pendingWorktree";
import { openCreatedWorktree, type WorktreeSetupIo } from "./lib/worktreeSetup";
import { findDirectionalLeafId, findPaneResize, type PaneFocusDirection } from "./state/paneGeometry";
import { clearDeletedSessions } from "./state/deletedWorktrees";
import { moveClosedWindowPanes } from "./state/closedWindow";
import { ensureBrowserSessionOnShow, useBrowserSessionHydration } from "./state/browserSessionHydration";
import { markBrowserSessionFailure } from "./state/browserSessionFailures";
import { getWorkspaceRestoreStatus, isWorkspaceUnread, preloadWorkspaceSnapshots, useWorkspaceRestore } from "./state/workspaceRestore";
import { clearHmrWorkspaceState, getHmrWorkspaceState } from "./state/hmrWorkspaceState";
import { clearWorkspaceSnapshot, getWorkspaceSnapshot, listWorkspaceSnapshots, setSavedSessionUnread, subscribeWorkspaceSnapshots } from "./state/workspaceSnapshotCache";
import { createOwnedWorkspaceAccess } from "./state/workspaceOwnerAccess";
import { emptySidebarWorkspaceIds } from "./state/sidebarWorkspaceState";
import { describeLadderRow, listShortcutTargets, type ShortcutTarget } from "./state/shortcutLadder";
import { useWorkspaceRuntime } from "./state/workspaceRuntime";
import { layoutSyncHostTransport, useLayoutSync, usePairedLayoutAdapter } from "./state/useLayoutSync";
import { useUnsavedPanes } from "./state/useUnsavedPanes";
import { publishPersistedLayouts, withPublished } from "./state/layoutSync";
import { listPairedProjectWorktrees, readyPairedHost } from "./state/pairedProjectWorktrees";
import { useMailUnreadCount } from "./mail/unreadStore";
import { useMailShellMonitor } from "./mail/useMailShellMonitor";
import {
  getMailStatus,
  loadMailShellPrefs,
  onMailEvent,
  requestOpenMailEmail,
  type MailOpenTarget,
} from "./mail/shellTransport";
import { MailOtpBanner } from "./components/MailOtpBanner";
import { getCloseBatchTabIds, getTabById, getTabLayoutById, getTabSessionIds, hasNavigableSession, isSessionShown, selectSessionActivity, selectWorktreeActivitySummaries, setLocalRecoveryPersistence, wakeLocalSessionRecovery, useWorkspaceStore, useWorkspaceActivity, LANE_LIFECYCLE_UNDO_MS, laneHolderTooOld, pendingLaneLifecycleState, renderedLaneOwners, type LaneLifecycleAction, type OpenTabOptions, type PendingLaneLifecycle, type WorkspaceActivitySource, type WorkspaceActivityViews, type WorkspaceState } from "./state/workspaceStore";
import { activityStateOfGroup, groupOf, LOCAL_HOST_ID, type AttentionBySessionId } from "./lib/supervisorPanel/sessionAttention";

export { ACTIVE_PROJECT_STORAGE_KEY, PROJECTS_STORAGE_KEY, SIDEBAR_OPEN_STORAGE_KEY };
const DEFAULT_PROJECT: RegisteredProject = { workspaceId: DEFAULT_WORKSPACE_ID, repoRoot: ".", gitRoot: null };
// One shared load: the preload and React.lazy must resolve the same module, not import it twice.
let settingsDialogLoad: Promise<{ default: typeof import("./components/SettingsDialog").SettingsDialog }> | null = null;
const loadSettingsDialog = () =>
  (settingsDialogLoad ??= import("./components/SettingsDialog").then((m) => ({ default: m.SettingsDialog })));
const SettingsDialog = lazy(loadSettingsDialog);
const ShortcutsHelpDialog = lazy(() =>
  import("./components/ShortcutsHelpDialog").then((m) => ({ default: m.ShortcutsHelpDialog })),
);

/** `tauri-plugin-global-shortcut` accelerator text for a recorded summon binding. */
function summonAccelerator(binding: ShortcutBinding | undefined): string | null {
  if (!binding?.key) return null;
  const key = binding.key === " " ? "Space" : binding.key.length === 1 ? binding.key.toUpperCase() : binding.key;
  return [binding.mod ? "CmdOrCtrl" : null, binding.control ? "Ctrl" : null, binding.alt ? "Alt" : null,
    binding.shift ? "Shift" : null, key].filter(Boolean).join("+");
}

function hotkeyStatusLabel(status: HotkeyRegistrationStatus | null | undefined): string | undefined {
  if (!status || typeof status.status !== "string") return undefined;
  switch (status.status) {
    case "registered":
      return `Active system-wide as ${status.accelerator}`;
    case "unbound":
      return undefined;
    case "conflict":
      return `${status.accelerator} is already taken by another application`;
    case "unavailable":
      return `Unavailable: ${status.message}`;
  }
}
const SystemResourcesDialog = lazy(() =>
  import("./components/SystemResourcesDialog").then((m) => ({ default: m.SystemResourcesDialog }))
);
const WelcomeWizard = lazy(() =>
  import("./components/onboarding/WelcomeWizard").then((m) => ({
    default: m.WelcomeWizard,
  }))
);
const WhatsNewDialog = lazy(() =>
  import("./components/onboarding/WhatsNewDialog").then((m) => ({
    default: m.WhatsNewDialog,
  }))
);
const RemoteHostConnection = lazy(() =>
  import("./remote/RemoteApp").then((m) => ({
    default: m.RemoteHostConnection,
  }))
);
const WorktreeDiskDialog = lazy(() =>
  import("./components/WorktreeDiskDialog").then((m) => ({
    default: m.WorktreeDiskDialog,
  }))
);
const AgentHistoryDialog = lazy(() =>
  import("./components/AgentHistoryDialog").then((m) => ({
    default: m.AgentHistoryDialog,
  }))
);
let settingsDialogPreloaded = false;
const preloadSettingsDialog = () => {
  if (settingsDialogPreloaded) return;
  settingsDialogPreloaded = true;
  void loadSettingsDialog();
};

type ProjectBootstrap = {
  projects: RegisteredProject[];
  activeProjectId: string;
};

function loadProjectBootstrap(): ProjectBootstrap {
  return { projects: loadProjects(), activeProjectId: loadActiveProjectId() };
}

/**
 * Whether the signed-in account's cached sidebar document is the project list. A project removed
 * on another machine must then not come back from this window's persisted workspace session.
 */
function accountDocumentIsSource(): boolean {
  const accountId = getStoredAccount()?.accountId;
  return accountId ? accountSidebarCacheIsSource(accountId) : false;
}

function recoverableProjectBootstrap(session: PersistedWorkspaceSession | null): ProjectBootstrap | null {
  return accountDocumentIsSource() ? null : recoverProjectBootstrap(session);
}

export function recoverProjectBootstrap(session: PersistedWorkspaceSession | null): ProjectBootstrap | null {
  if (!session) return null;

  const projects = Object.values(session.workspaces).reduce<RegisteredProject[]>((recovered, workspace) => {
    if (!workspace.workspaceId || !workspace.repoRoot || !hasValidProjectTarget(workspace)) return recovered;
    if (!recovered.some((project) => project.workspaceId === workspace.workspaceId)) {
      const metadata = {
        workspaceId: workspace.workspaceId, repoRoot: workspace.repoRoot,
        gitRoot: workspace.gitRoot,
        gitRemote: workspace.gitRemote, gitCommonDir: workspace.gitCommonDir,
        gitBranch: workspace.gitBranch, gitHead: workspace.gitHead,
        hostLabel: workspace.hostLabel,
      };
      if (workspace.target?.kind === "pairedDaemon") {
        if (typeof workspace.remoteWorkspaceId !== "string") throw new Error("INVALID_PAIRED_PROJECT_METADATA");
        recovered.push({ ...metadata, target: workspace.target, remoteWorkspaceId: workspace.remoteWorkspaceId });
      } else {
        recovered.push({ ...metadata, target: workspace.target });
      }
    }
    return recovered;
  }, []);
  if (projects.length === 0) return null;

  const activeProjectId = projects.some((project) => project.workspaceId === session.activeWorkspaceId)
    ? session.activeWorkspaceId
    : projects[0].workspaceId;
  return { projects, activeProjectId };
}

function mergeRecoveredProjectBootstrap(
  stored: ProjectBootstrap,
  recovered: ProjectBootstrap | null,
  startup: RegisteredProject,
): ProjectBootstrap {
  if (!recovered) return stored;

  const isReducedToStartup =
    stored.projects.length === 1 &&
    stored.projects[0].workspaceId === startup.workspaceId &&
    stored.projects[0].repoRoot === startup.repoRoot &&
    recovered.projects.some((project) => project.workspaceId !== startup.workspaceId);
  const isRepresentedSingleProject =
    stored.projects.length === 1 &&
    recovered.projects.length > 1 &&
    recovered.projects.some((project) => project.workspaceId === stored.projects[0].workspaceId);
  const isUninitialized =
    stored.projects.length === 1 &&
    stored.projects[0].workspaceId === DEFAULT_WORKSPACE_ID &&
    stored.projects[0].repoRoot === ".";
  if (!isUninitialized && !isReducedToStartup && !isRepresentedSingleProject) return stored;

  const projects = stored.projects.filter(
    (project) => project.workspaceId !== DEFAULT_WORKSPACE_ID || (project.repoRoot !== "." && project.repoRoot !== ""),
  );
  for (const recoveredProject of recovered.projects) {
    if (!projects.some((project) => project.workspaceId === recoveredProject.workspaceId)) {
      projects.push(recoveredProject);
    }
  }

  const activeProjectId = projects.some((project) => project.workspaceId === recovered.activeProjectId)
    ? recovered.activeProjectId
    : (projects[0]?.workspaceId ?? stored.activeProjectId);
  return { projects, activeProjectId };
}

function isInitialProjectPlaceholder(project: RegisteredProject, startup: RegisteredProject) {
  return (
    project.target?.kind !== "ssh" &&
    project.workspaceId === DEFAULT_WORKSPACE_ID &&
    (project.repoRoot === "." || project.repoRoot === "" || project.repoRoot === startup.repoRoot)
  );
}

function canonicalizeProjectBootstrap(stored: ProjectBootstrap, startup: RegisteredProject): ProjectBootstrap {
  const replacesPlaceholder = stored.projects.some((project) => isInitialProjectPlaceholder(project, startup));
  if (!replacesPlaceholder) return stored;

  const projects = stored.projects.reduce<RegisteredProject[]>((next, project) => {
    const canonical = isInitialProjectPlaceholder(project, startup) ? startup : project;
    if (!next.some((candidate) => candidate.workspaceId === canonical.workspaceId)) next.push(canonical);
    return next;
  }, []);
  const activeProjectId = stored.activeProjectId === DEFAULT_WORKSPACE_ID ? startup.workspaceId : stored.activeProjectId;
  persistProjects(projects);
  persistActiveProjectId(activeProjectId);
  return { projects, activeProjectId };
}

const SSH_RETRY_REFUSED_COPY = "Ferryx couldn't reconnect this pane. Retry, or open a new shell in it.";

/** When a project that is still connecting says so and offers Retry. The attempt itself goes on. */
const SLOW_CONNECT_NOTICE_MS = 10_000;

/** How long to leave a machine alone after `failures` failed attempts in a row. */
function registrationCooldownMs(failures: number): number {
  return Math.min(30_000 * 2 ** Math.max(0, failures - 2), 120_000);
}

function isDaemonReconnectingCode(code: string | undefined): boolean {
  return code !== undefined && DAEMON_RECONNECTING_CODES.has(code);
}

/** How long to wait before retrying a local background-service registration that is still reconnecting. */
function daemonReconnectDelayMs(failures: number): number {
  return Math.min(RECONNECT_RETRY_MS * 2 ** Math.max(0, failures - 1), 30_000);
}

type RemoteRetryState = {
  workspaceId: string;
  failures: number;
  lastFailedAt: number;
  dismissed: boolean;
  /** `machineSuccessCount` of an open project's SSH machine when its listing failed. */
  successCount?: number;
};

function afterFailedAttempt(previous: RemoteRetryState | null, workspaceId: string): RemoteRetryState {
  const isSameProject = previous?.workspaceId === workspaceId;
  return { workspaceId, failures: isSameProject ? previous.failures + 1 : 1, lastFailedAt: Date.now(), dismissed: false };
}

const healedSshWorkspaceIds = new Set<string>();

function triggerSshRegistrationHeal(projects: RegisteredProject[]): void {
  if (!isTauriRuntime()) return;
  void healMissingSshRegistrations(projects, {
    hasRegistered: (id) => healedSshWorkspaceIds.has(id),
    register: async (req) => {
      const res = await registerRemoteProject(req);
      healedSshWorkspaceIds.add(req.workspaceId);
      return res;
    },
  }).catch((err) => {
    console.warn("SSH workspace registration heal skipped:", err);
  });
}

const healedLocalWorkspaceIds = new Set<string>();

function formatIpcErrorSummary(error: { code: string; message: string }): string {
  const code = error.code.trim();
  const message = error.message.trim();
  if (!code) return message || "UNKNOWN";
  if (code === WORKTREE_PANES_UNKNOWN) return message;
  return message && message !== code ? `${code}: ${message}` : code;
}

// Terminals in a project whose registration failed cannot spawn (WORKSPACE_NOT_FOUND), so
// the failure is shown with its reason and a retry instead of only reaching the console.
export function reportLocalRegistrationFailure(project: RegisteredProject, error: unknown): void {
  if (isDaemonReconnectingCode(toIpcError(error).code)) return;
  const name = project.repoRoot.split(/[\\/]/).filter(Boolean).pop() ?? project.workspaceId;
  const summary = userFacingError(error);
  toast.error(`Couldn't open project "${name}"`, {
    id: `local-registration:${project.workspaceId}`,
    description: `New terminals in this project won't open until it connects. ${summary}`,
    duration: Infinity,
    action: {
      label: "Retry",
      onClick: () => {
        void ensureLocalProjectsRegistered([project]);
      },
    },
  });
}

// Restored workspace tabs spawn as soon as the shell mounts. Boot awaits the active project
// before publishing the bootstrap, then heals the inactive projects in the background.
export async function ensureLocalProjectsRegistered(projects: RegisteredProject[]): Promise<void> {
  if (!isTauriRuntime()) return;
  const pending = projects.filter(
    (project) =>
      project.repoRoot !== "" &&
      project.repoRoot !== "." &&
      project.workspaceId !== DEFAULT_WORKSPACE_ID &&
      !isRemoteWorkspaceId(project.workspaceId) &&
      !isPairedWorkspaceId(project.workspaceId) &&
      !healedLocalWorkspaceIds.has(project.workspaceId),
  );
  await Promise.all(
    pending.map(async (project) => {
      try {
        await registerProject({ workspaceId: project.workspaceId, repoPath: project.repoRoot });
        healedLocalWorkspaceIds.add(project.workspaceId);
      } catch (error) {
        console.warn("Local workspace registration skipped:", project.workspaceId, error);
        reportLocalRegistrationFailure(project, error);
      }
    }),
  );
}

export function createDesktopLocalProjectSync() {
  let pending: RegisteredProject[] | null = null;
  let running: Promise<void> | null = null;
  return (projects: RegisteredProject[]): Promise<void> => {
    pending = projects;
    if (running) return running;
    running = (async () => {
      try {
        while (pending !== null) {
          const snapshot = pending;
          pending = null;
          try { await syncDesktopLocalProjects(snapshot.filter((project) =>
            project.repoRoot !== "" && project.repoRoot !== "." &&
            project.workspaceId !== DEFAULT_WORKSPACE_ID &&
            !isRemoteWorkspaceId(project.workspaceId) && !isPairedWorkspaceId(project.workspaceId) &&
            (!project.target || project.target.kind === "local"),
          ).map(({ workspaceId, repoRoot }) => ({ workspaceId, repoRoot }))); }
          catch (error) { if (pending === null) throw error; }
        }
      } finally {
        running = null;
      }
    })();
    return running;
  };
}

const sendDesktopLocalProjects = createDesktopLocalProjectSync();

function hostIdForProject(project: RegisteredProject | undefined): string {
  // An SSH project's panes are PTYs of this computer's daemon, which reports them under its own
  // host id; keying them by the SSH host would list one session twice in the inbox.
  return project?.target?.kind === "pairedDaemon" ? project.target.hostId : LOCAL_HOST_ID;
}

/**
 * The name a remote project's machine goes by: its SSH host label or the paired host's display name.
 * A paired host with no label is named by its host id, the same fallback the daemon's forward lanes
 * put in a refusal's `details.hostLabel`, so a pane's notice and its refusal banner name one host.
 */
function projectHostLabel(project: RegisteredProject): string | undefined {
  const target = project.target;
  if (target?.kind === "ssh") {
    return typeof getCachedSshHosts === "function"
      ? getCachedSshHosts()?.find((h) => h.id === target.hostId)?.label ?? target.hostId
      : target.hostId;
  }
  if (target?.kind === "pairedDaemon") {
    return remoteHostStore.getState().hosts[target.hostId]?.displayName?.trim() || target.hostId;
  }
  return undefined;
}

// "View another machine" mode keeps chat inside that machine's own view.
const REMOTE_HOST_CHAT_REFUSAL = "Chat opens inside this machine's view; switch to Local to chat with your own panes.";

function raiseThisWindow(): void {
  if (!isTauriRuntime()) return;
  void Promise.resolve()
    .then(() => getCurrentWindow().setFocus())
    .catch(() => undefined);
}

/**
 * A secondary window ("ws-<id>") lists the same projects in its sidebar but never inherits the
 * primary window's tabs: its active project comes from its own session file (window-scoped
 * load) or its own namespaced selection, and with neither it opens on the workspace picker.
 * Local registrations are shared with the primary window, which already performed them.
 */
export function secondaryWindowBootstrap(
  stored: ProjectBootstrap,
  recovered: ProjectBootstrap | null,
): ProjectBootstrap {
  const projects = [...stored.projects];
  for (const project of recovered?.projects ?? []) {
    if (!projects.some((candidate) => candidate.workspaceId === project.workspaceId)) projects.push(project);
  }
  // A brand-new window has no namespaced selection of its own yet, so it opens on the same
  // project the primary window is working in instead of the workspace picker. Once the user
  // picks another project here, the namespaced key wins and the windows diverge on purpose.
  const candidates = [recovered?.activeProjectId, loadWindowActiveProjectId(), loadActiveProjectId()];
  const activeProjectId = candidates.find((id) => id && projects.some((project) => project.workspaceId === id)) ?? "";
  return { projects, activeProjectId };
}

/**
 * The binding a pane must take over from the live proxy under its proxy id, or null when it already
 * matches or no proxy is live. The id hashes the exact host, machine, epoch and session, so the
 * proxy is the same session; only a binding an older build saved can differ, by a random
 * incarnation or by the local daemon's epoch in place of the paired machine's.
 */
async function movedProxyBinding(captured: {
  backendSessionId: string;
  daemonEpoch?: string | null;
  incarnation?: string | null;
}) {
  const details = await tauriApi.describeTerminal(captured.backendSessionId);
  if (details?.sessionId !== captured.backendSessionId || !details.isPairedProxy || !details.incarnation) return null;
  const daemonEpoch = details.targetEpoch ?? captured.daemonEpoch;
  return details.incarnation !== captured.incarnation || daemonEpoch !== captured.daemonEpoch
    ? { daemonEpoch, incarnation: details.incarnation } : null;
}

/** Who controls a pane whose owner refused it, for a window that missed the announcement. */
async function heldPaneFailure(backendSessionId: string) {
  try {
    const { paired } = await getTerminalRemoteStatus(backendSessionId);
    if (paired?.failure?.message === "CONTROL_CONFLICT") return paired.failure;
  } catch (error) {
    console.warn("Could not read who controls a pane:", error);
  }
  return null;
}

/**
 * Platform of the host the active workspace's tabs actually run on, for `TabBar`'s shell presets.
 *
 * A paired host reports its own platform in the capability handshake, and a Tailscale SSH peer
 * reports one when discovery probes it. Everything else (a local project, or an SSH host nobody
 * has probed) is unknown and answers null, which leaves `TabBar` on this desktop's platform.
 */
function useTargetHostPlatform(project: RegisteredProject): string | null {
  const target = project.target;
  const pairedHostId = target?.kind === "pairedDaemon" ? target.hostId : null;
  const sshHostId = target?.kind === "ssh" ? target.hostId : null;
  // The pairing generation pins which host incarnation may answer; a re-pair re-asks.
  const pairedGeneration = useSyncExternalStore(
    remoteHostStore.subscribe,
    () => (pairedHostId ? remoteHostStore.getState().hosts[pairedHostId]?.generation : undefined),
  );
  const tailscaleTargets = useTailscaleTargetsByHost();
  const [pairedPlatform, setPairedPlatform] = useState<string | null>(null);

  useEffect(() => {
    // A different host, or a re-pair (new generation), never inherits the previous answer.
    setPairedPlatform(null);
    if (!pairedHostId || !pairedGeneration) return;
    const adapter = createPairedDaemonProjectAdapter({ hostId: pairedHostId, generation: pairedGeneration });
    let cancelled = false;
    void adapter.capabilities().then(
      (capabilities) => {
        if (!cancelled) setPairedPlatform(capabilities.platform);
      },
      () => {
        // An unreachable host leaves the platform unknown rather than guessing one.
        if (!cancelled) setPairedPlatform(null);
      },
    );
    return () => {
      cancelled = true;
    };
  }, [pairedHostId, pairedGeneration]);

  return useMemo(() => {
    if (pairedHostId) return pairedPlatform;
    if (!sshHostId) return null;
    // Discovery reports "posix" or "windows"; "posix" is passed through as probed rather than
    // narrowed to one OS, because the only reader keys off "windows".
    return tailscaleTargets.get(sshHostId)?.environment?.platform ?? null;
  }, [pairedHostId, pairedPlatform, sshHostId, tailscaleTargets]);
}

/**
 * The server-owned sidebar order and per-row lifecycle state, shaped for `buildSidebarModel`.
 *
 * It is a pure derivation of the store (`laneOrder` / `laneLifecycle` / `lanePinnedTabs`), so the
 * sidebar and the publisher cannot disagree about a row's state, and nothing here re-reads the
 * server: `workspaceStore` owns that read and its 5 s undo window.
 */
function useLaneLifecycleModel(
  order: Readonly<Record<string, readonly string[]>> | undefined,
  lifecycle: Readonly<Record<string, LaneLifecycleState>> | undefined,
  pinnedTabs: Readonly<Record<string, readonly string[]>> | undefined,
  pullRequests: Readonly<Record<string, LanePullRequestView | null>> | undefined,
  pending?: Readonly<Record<string, PendingLaneLifecycle>>,
): {
  laneOrder: Record<string, string[]>;
  laneLifecycles: Record<string, SidebarLaneLifecycle>;
} {
  return useMemo(() => {
    const rows: Record<string, SidebarLaneLifecycle> = {};
    for (const [key, state] of Object.entries(lifecycle ?? {})) {
      const pins = pinnedTabs?.[key];
      rows[key] = { state, ...(pins && pins.length > 0 ? { pinnedTabs: pins } : {}), pullRequest: pullRequests?.[key] ?? null };
    }
    // A change inside its undo window is shown at once; the store itself is untouched until commit.
    for (const [key, entry] of Object.entries(pending ?? {})) {
      const optimistic = pendingLaneLifecycleState(entry);
      if (!optimistic) continue;
      const base = rows[key];
      rows[key] = { ...(base ?? { pullRequest: pullRequests?.[key] ?? null }), state: optimistic };
    }
    const sections: Record<string, string[]> = {};
    for (const [workspaceId, keys] of Object.entries(order ?? {})) {
      if (keys.length > 0) sections[workspaceId] = [...keys];
    }
    return { laneOrder: sections, laneLifecycles: rows };
  }, [order, lifecycle, pinnedTabs, pullRequests, pending]);
}

/**
 * Names the row a lifecycle action applies to and shows the undo affordance.
 *
 * The store holds the 5 s timer and auto-commits on expiry (`beginLaneLifecycle`); nothing here
 * schedules anything. The toast's Undo is the ONLY caller of `cancelLaneLifecycle`, which clears
 * that timer and removes the pending entry, so a cancel inside the window means the transport is
 * never called and no row can have changed.
 */
function useLaneActionHandler(
  projectWorkspaceId: string,
  begin: (request: { worktreeKey: string; workspaceId: string; path: string; action: LaneLifecycleAction; until?: string | null }) => void,
  cancel: (worktreeKey: string) => void,
  laneOwners: Readonly<Record<string, LaneOwner>> | undefined,
): (worktree: Worktree, action: LaneLifecycleAction) => void {
  return useCallback((worktree: Worktree, action: LaneLifecycleAction) => {
    if (!worktree.path) return;
    const identity = worktreeIdentity(worktree);
    // The key the sidebar rendered the row under, so the action lands on the row the owner clicked.
    const { workspaceId, worktreeKey } = worktreeLifecycleIdentity(worktree, projectWorkspaceId, laneOwnerLookup(laneOwners));
    begin({ worktreeKey, workspaceId, path: worktree.path, action });
    // The row's own name, without the sidebar's label helper: App already binds a local
    // `worktreeLabel` (line ~783) and importing that name here would shadow it.
    const name = identity?.slug ?? worktree.branch?.replace(/^refs\/heads\//, "") ?? worktree.path;
    toast(`${LANE_ACTION_LABELS[action]} ${name}`, {
      // Exactly the window the store holds, so the button is gone when the write lands.
      duration: LANE_LIFECYCLE_UNDO_MS,
      action: { label: "Undo", onClick: () => cancel(worktreeKey) },
    });
  }, [begin, cancel, laneOwners, projectWorkspaceId]);
}

const LANE_ACTION_LABELS: Record<LaneLifecycleAction, string> = {
  pin: "Pinned",
  settle: "Settled",
  snooze: "Snoozed",
  archive: "Archived",
  activate: "Reactivated",
};

/** Whether `project` cannot open a selected worktree yet: it is being registered or its saved layout loads. */
function selectionMustWait(
  project: RegisteredProject,
  registeredProjectId: string | null,
  restoreStatus: ReturnType<typeof getWorkspaceRestoreStatus>,
): boolean {
  // The rendered status can be older than a load this commit's restore effect has just started.
  if (getWorkspaceRestoreStatus(project.workspaceId) === "loading") return true;
  const remote = project.target?.kind === "ssh" || project.target?.kind === "pairedDaemon";
  return remote
    && (registeredProjectId !== project.workspaceId || restoreStatus === "idle" || restoreStatus === "loading");
}

export function App() {
  useApplyAppearanceSettings();
  const [isNativeRuntime] = useState(() => isTauriRuntime());
  const initialWebDemoMode = !isNativeRuntime && typeof window !== "undefined" && isDemoModeSearch(window.location.search);
  const [demoMode, setDemoMode] = useState<boolean>(() => initialWebDemoMode);
  const [demoResolved, setDemoResolved] = useState<boolean>(() => !isNativeRuntime);
  const demoFixture = useMemo(() => (demoMode ? createDemoWorkspaceFixture() : null), [demoMode]);
  const [bootstrap, setBootstrap] = useState<ProjectBootstrap | null>(() =>
    isNativeRuntime || initialWebDemoMode ? null : loadProjectBootstrap(),
  );

  useEffect(() => {
    if (!isNativeRuntime) return;
    let cancelled = false;
    void isDemoMode().then((active) => {
      if (cancelled) return;
      setDemoMode(active);
      setDemoResolved(true);
    });
    return () => {
      cancelled = true;
    };
  }, [isNativeRuntime]);

  // Once-per-app startup effects run only in the primary window; a secondary window ("ws-<id>")
  // must not poll for updates or show the Store migration notice a second time.
  const [isPrimary] = useState(() => isPrimaryWindow());

  useEffect(() => {
    if (isNativeRuntime && isPrimary && demoResolved && !demoMode) return startUpdatePolling();
  }, [isNativeRuntime, isPrimary, demoResolved, demoMode]);

  useEffect(() => {
    if (isNativeRuntime && isPrimary && demoResolved && !demoMode) void maybeShowWindowsStoreMigrationNotice();
  }, [isNativeRuntime, isPrimary, demoResolved, demoMode]);

  useEffect(() => {
    if (isNativeRuntime && isPrimary && demoResolved && !demoMode) {
      return startBrowserSyncBridge((error) => console.warn("browser sync bridge", error));
    }
  }, [isNativeRuntime, isPrimary, demoResolved, demoMode]);

  useEffect(() => {
    if (!isNativeRuntime || !demoResolved || demoMode) {
      return;
    }
    let cancelled = false;
    // Register before the first loadSession(): the backend quarantines a corrupt file and emits
    // `session_corrupted` while that command runs, so a listener mounted later (inside
    // WorkspaceApp, which only renders after bootstrap) would miss the one event that says where
    // the person's layout went. Registration is asynchronous, so the load waits for it: starting
    // the load first would race the event it is meant to report.
    const corruption = onSessionCorrupted((backupPath) => {
      setSavedSessionUnread(true);
      toast.error("Session layout could not be read", {
        id: "session-corrupted",
        description: `The unreadable file was kept at ${backupPath}, so a starting-from-empty window can be recovered from it.`,
        duration: 15000,
      });
    });
    const corruptionReady = Promise.resolve(corruption).then(
      (dispose) => dispose,
      (error: unknown) => {
        // A listener that failed to register costs the backup path notice, never the session load.
        console.warn("Session corruption listener unavailable:", error);
        return () => undefined;
      },
    );
    // A failed read is not an empty session: the preload asks again rather than restoring nothing.
    let sessionUnread = false;
    const loadSessionAfterSubscription = async () => {
      // A listener that never settles must not stall startup: loading the session is the priority
      // and the corruption notice is only a notification, so it is given a bounded wait.
      await Promise.race([
        corruptionReady,
        new Promise<void>((resolve) => setTimeout(resolve, 2000)),
      ]);
      return loadSession().catch(() => {
        sessionUnread = true;
        setSavedSessionUnread(true);
        return null;
      });
    };
    const savedSessionPromise = loadSessionAfterSubscription();
    void bootTrace("initial.start");
    void withTimeout(getInitialProject(), STARTUP_TIMEOUT_MS, "cmd_project_initial")
      .then(async (startup) => {
        void bootTrace("initial.ok");
        const storedBootstrap = loadProjectBootstrap();
        // loadSession is window-scoped by the backend: a secondary window reads only its own file.
        const savedSession = await savedSessionPromise;
        const recovered = recoverableProjectBootstrap(savedSession);
        const prepared = isPrimary
          ? canonicalizeProjectBootstrap(
              mergeRecoveredProjectBootstrap(storedBootstrap, recovered, startup),
              startup,
            )
          : secondaryWindowBootstrap(storedBootstrap, recovered);
        if (isPrimary && recovered && prepared !== storedBootstrap) {
          persistProjects(prepared.projects);
          persistActiveProjectId(prepared.activeProjectId);
        }
        triggerSshRegistrationHeal(prepared.projects);
        // The snapshot preload and the active project's registration touch different state, so
        // neither waits for the other; each still swallows only its own failure.
        await Promise.all([
          preloadWorkspaceSnapshots(
            prepared.projects.map((project) => project.workspaceId),
            sessionUnread ? loadSession : savedSession,
          ).catch((error) => {
            console.warn("Workspace session preload skipped:", error);
          }),
          withTimeout(
            ensureLocalProjectsRegistered(prepared.projects.filter((project) => project.workspaceId === prepared.activeProjectId)),
            STARTUP_TIMEOUT_MS,
            "local workspace registration heal",
          ).catch((error) => {
            console.warn("Local workspace registration heal skipped:", error);
          }),
        ]);
        if (!cancelled) {
          setBootstrap(prepared);
          void ensureLocalProjectsRegistered(prepared.projects.filter((project) => project.workspaceId !== prepared.activeProjectId));
        }
      })
      .catch(async (error) => {
        const errorMsg = (error as { message?: string } | null)?.message ?? String(error);
        void bootTrace("initial.error", { message: String(errorMsg).slice(0, 200), details: error });
        if (!cancelled) {
          const storedBootstrap = loadProjectBootstrap();
          const savedSession = await savedSessionPromise;
          const recovered = recoverableProjectBootstrap(savedSession);
          if (!isPrimary) {
            const prepared = secondaryWindowBootstrap(storedBootstrap, recovered);
            await preloadWorkspaceSnapshots(
              prepared.projects.map((project) => project.workspaceId),
              sessionUnread ? loadSession : savedSession,
            ).catch((preloadError) => {
              console.warn("Workspace session preload fallback skipped:", preloadError);
            });
            if (!cancelled) setBootstrap(prepared);
            return;
          }
          // In native runtime, if there are no real stored or recovered projects,
          // do NOT resurrect an unregistrable phantom "default" workspace that causes
          // WORKSPACE_NOT_FOUND on spawn; show the genuine empty state instead.
          const realProjects = storedBootstrap.projects.filter(
            (p) => p.workspaceId !== DEFAULT_WORKSPACE_ID && p.repoRoot !== ".",
          );
          const recoveredProjects = recovered?.projects.filter(
            (p) => p.workspaceId !== DEFAULT_WORKSPACE_ID && p.repoRoot !== ".",
          ) ?? [];
          const initialProject = realProjects[0] ?? recoveredProjects[0];
          const prepared: ProjectBootstrap = initialProject
            ? canonicalizeProjectBootstrap(
                mergeRecoveredProjectBootstrap(
                  { projects: realProjects, activeProjectId: storedBootstrap.activeProjectId },
                  recovered,
                  initialProject,
                ),
                initialProject,
              )
            : { projects: [], activeProjectId: "" };
          triggerSshRegistrationHeal(prepared.projects);
          await Promise.all([
            preloadWorkspaceSnapshots(
              prepared.projects.map((project) => project.workspaceId),
              sessionUnread ? loadSession : savedSession,
            ).catch((preloadError) => {
              console.warn("Workspace session preload fallback skipped:", preloadError);
            }),
            withTimeout(
              ensureLocalProjectsRegistered(prepared.projects.filter((project) => project.workspaceId === prepared.activeProjectId)),
              STARTUP_TIMEOUT_MS,
              "local workspace registration heal",
            ).catch((error) => {
              console.warn("Local workspace registration heal skipped:", error);
            }),
          ]);
          if (!cancelled) {
            setBootstrap(prepared);
            void ensureLocalProjectsRegistered(prepared.projects.filter((project) => project.workspaceId !== prepared.activeProjectId));
          }
        }
      });
    return () => {
      cancelled = true;
      void corruptionReady.then((dispose) => dispose());
    };
  }, [isNativeRuntime, isPrimary, demoResolved, demoMode]);

  if (!demoResolved) return <BootSplash label="Initializing project" />;

  if (demoMode && demoFixture) {
    const handleExitDemo = () => {
      if (isNativeRuntime) {
        void exitApp(0).catch((error: unknown) => console.warn("Could not quit the demo", error));
        return;
      }
      setDemoMode(false);
    };
    return (
      <div className="flex h-screen w-screen flex-col bg-background text-foreground overflow-hidden">
        <DemoModeBanner onExit={handleExitDemo} />
        <div className="flex flex-1 min-h-0">
          <aside className="w-60 shrink-0 border-r border-border bg-card p-3 flex flex-col gap-3">
            <div>
              <div className="text-[11px] font-medium uppercase tracking-wide text-muted-foreground">
                Workspace
              </div>
              <div className="mt-1 text-[13px] font-medium text-foreground">
                {demoFixture.workspace.workspaceId}
              </div>
            </div>
            <div>
              <div className="text-[11px] font-medium uppercase tracking-wide text-muted-foreground">
                Worktrees
              </div>
              <div className="mt-1.5 flex flex-col gap-1.5">
                {demoFixture.worktrees.map((wt) => (
                  <div
                    key={wt.path}
                    className="rounded border border-border bg-background px-2 py-1.5 text-[12px]"
                  >
                    <div className="font-medium text-foreground truncate">
                      {wt.branch?.replace(/^refs\/heads\//, "") ?? wt.path}
                    </div>
                    <div className="text-[11px] text-muted-foreground truncate">{wt.head}</div>
                  </div>
                ))}
              </div>
            </div>
          </aside>
          <main className="flex-1 min-w-0 grid grid-cols-1 lg:grid-cols-2 gap-px bg-border">
            <div className="flex flex-col bg-background min-h-0">
              {demoFixture.panes.map((pane) => (
                <section
                  key={pane.id}
                  className="flex-1 min-h-0 border-b border-border last:border-b-0 flex flex-col"
                >
                  <div className="flex items-center justify-between gap-2 border-b border-border bg-card px-3 py-1.5 text-[12px]">
                    <span className="font-medium truncate">{pane.title}</span>
                    <span
                      className={cn(
                        "text-[11px]",
                        pane.status === "done" ? "text-status-success" : "text-status-warning",
                      )}
                    >
                      {pane.status}
                    </span>
                  </div>
                  <pre className="flex-1 overflow-auto p-3 font-mono text-[12px] leading-relaxed text-foreground">
                    {pane.lines.join("\n")}
                  </pre>
                </section>
              ))}
            </div>
            <section className="flex flex-col bg-background min-h-0">
              <div className="flex items-center justify-between gap-2 border-b border-border bg-card px-3 py-1.5 text-[12px]">
                <span className="font-medium truncate">{demoFixture.previewTab.title}</span>
                <span className="text-[11px] text-muted-foreground truncate">
                  {demoFixture.previewTab.worktreeSlug}
                </span>
              </div>
              <div className="flex-1 p-6 flex flex-col items-start justify-center gap-2">
                <div className="text-[13px] font-medium text-foreground">
                  Isolated Split Preview
                </div>
                <p className="text-[12px] text-muted-foreground max-w-md">
                  Demo mode runs purely in memory without touching real Git worktrees,
                  session_state.json, or any running Ferryx daemon PTYs.
                </p>
                <code className="rounded border border-border bg-card px-2 py-1 text-[11px] text-foreground">
                  {demoFixture.previewTab.url}
                </code>
              </div>
            </section>
          </main>
        </div>
      </div>
    );
  }

  if (!bootstrap) return <BootSplash label="Initializing project" />;

  return (
    <WorkspaceApp
      key={`${bootstrap.activeProjectId}:${bootstrap.projects.map((project) => project.workspaceId).join(",")}`}
      initialProjects={bootstrap.projects}
      initialActiveProjectId={bootstrap.activeProjectId}
    />
  );
}

export function deriveFocusedTerminal(
  workspaceId: string,
  state: WorkspaceState,
  snapshots: ReadonlyArray<readonly [string, WorkspaceState]> = [],
  attentionBySessionId: AttentionBySessionId = {},
): FocusedTerminalPayload | null {
  const attentionInventory = [[workspaceId, state] as const, ...snapshots.filter(([id]) => id !== workspaceId)]
    .flatMap(([id, snapshot]) => {
      const summaries = selectWorktreeActivitySummaries(snapshot, attentionBySessionId);
      return snapshot.worktrees.map((worktree) => {
        const activity = summaries[worktree.path];
        const attention: "waiting" | "done" | "working" | null = activity?.hasWaiting ? "waiting"
          : activity?.hasDone ? "done" : activity?.hasWorking ? "working" : null;
        return { workspaceId: id, worktreeSlug: worktreeIdentity(worktree)?.slug ?? null,
          worktreeLabel: worktree.branch?.replace(/^refs\/heads\//, "") ?? null, state: attention };
      });
    });
  // Every waiting or unseen-done session of every project, so the phone Inbox spans the host.
  const seenAttentionSessionIds = new Set<string>();
  const sessionAttention: Array<{
    backendSessionId: string;
    workspaceId: string;
    worktreeSlug: string | null;
    state: "waiting" | "done";
    agentType?: string;
  }> = [];
  for (const [id, snapshot] of [[workspaceId, state] as const, ...snapshots.filter(([sid]) => sid !== workspaceId)]) {
    const worktreesByPath = new Map(snapshot.worktrees.map((wt) => [wt.path, wt]));
    for (const ownerLayout of [snapshot.layout, ...Object.values(snapshot.worktreeLayouts ?? {})]) {
      for (const tab of ownerLayout.tabs) {
        if (!isTerminalTab(tab)) continue;
        for (const sessionId of getTabSessionIds(snapshot, tab.id)) {
          const activity = selectSessionActivity(snapshot, sessionId, attentionBySessionId);
          const drawn = activity ? activityStateOfGroup(groupOf(activity)) : null;
          const paneSession = snapshot.sessions[sessionId];
          const backendSessionId = publishableBackendSessionId(paneSession?.backendSessionId);
          if (!backendSessionId || !activity || (drawn !== "waiting" && drawn !== "done")) continue;
          if (seenAttentionSessionIds.has(backendSessionId)) continue;
          seenAttentionSessionIds.add(backendSessionId);
          const panePath = paneSession.worktreePath ?? paneSession.cwd;
          const paneWorktree = panePath ? worktreesByPath.get(panePath) : undefined;
          sessionAttention.push({
            backendSessionId,
            workspaceId: id,
            worktreeSlug: (paneWorktree ? worktreeIdentity(paneWorktree) : null)?.slug ?? null,
            state: drawn,
            ...(activity.agentType ? { agentType: activity.agentType } : {}),
          });
        }
      }
    }
  }
  const focusedGroup = state.layout.focusedGroupId
    ? state.layout.tabGroups?.[state.layout.focusedGroupId]
    : undefined;
  const activeTabId =
    focusedGroup?.activeTabId ?? state.layout.activeTabId ?? state.layout.tabs[0]?.id ?? null;

  // The remote lists every terminal pane regardless of desktop focus, so a browser tab or an
  // absent focus only empties the focus fields below - it never hides the inventory.
  const focusedCandidate = activeTabId
    ? state.layout.tabs.find((tab) => tab.id === activeTabId)
    : undefined;
  const focusedTab =
    focusedCandidate && isTerminalTab(focusedCandidate) ? focusedCandidate : null;

  const tabLayout = focusedTab ? state.layout.layoutsByTabId?.[focusedTab.id] : undefined;
  const activeLeafId =
    tabLayout?.activeLeafId ?? (tabLayout?.root ? collectLeafIds(tabLayout.root)[0] : null);
  const localSessionId = focusedTab
    ? (activeLeafId && tabLayout?.sessionIdsByLeafId?.[activeLeafId]) || focusedTab.sessionId
    : null;
  const session = localSessionId ? state.sessions[localSessionId] : undefined;

  const sessionWorktreePath = session?.worktreePath ?? session?.cwd;
  const foundWorktree = sessionWorktreePath
    ? state.worktrees.find((wt) => wt.path === sessionWorktreePath)
    : (state.worktrees.find((wt) => wt.path === state.activeWorktreePath) ?? null);

  const ident = foundWorktree ? worktreeIdentity(foundWorktree) : null;
  const worktreeSlug = ident?.slug ?? null;
  const worktreeLabel = foundWorktree?.branch
    ? foundWorktree.branch.replace(/^refs\/heads\//, "")
    : (focusedTab?.label ?? null);

  const terminalTabs = [state.layout, ...Object.values(state.worktreeLayouts ?? {})].flatMap((ownerLayout) => ownerLayout.tabs.flatMap((tab) => {
    if (!isTerminalTab(tab)) return [];
    const layout = ownerLayout.layoutsByTabId?.[tab.id];
    const leafIds = layout?.root ? collectLeafIds(layout.root) : [];
    const paneSessionIds = leafIds.length > 0
      ? leafIds.map((leafId) => ({ leafId, sessionId: layout?.sessionIdsByLeafId?.[leafId] ?? "" }))
      : [{ leafId: null, sessionId: tab.sessionId }];
    const multiPane = paneSessionIds.length > 1;

    return paneSessionIds.map(({ leafId, sessionId }, index) => {
      const paneSession = sessionId ? state.sessions[sessionId] : undefined;
      const panePath = paneSession?.worktreePath ?? paneSession?.cwd;
      // Each pane carries its own worktree so the remote can select across worktrees instead of
      // guessing from whichever context is currently mirrored.
      const paneWorktree = panePath ? state.worktrees.find((wt) => wt.path === panePath) : undefined;
      const paneSlug = (paneWorktree ? worktreeIdentity(paneWorktree) : null)?.slug ?? null;
      const paneLabel = paneWorktree?.branch
        ? paneWorktree.branch.replace(/^refs\/heads\//, "")
        : null;

      const activity = sessionId ? selectSessionActivity(state, sessionId, attentionBySessionId) : undefined;
      // The phone draws what the desktop draws: the pane's group, as the state that group shows.
      const drawnState = activity ? activityStateOfGroup(groupOf(activity)) : null;
      const baseLabel = remoteTabLabel(staticTabLabel(tab));
      const exited = paneSession ? isExitedContinuationSource(paneSession) : false;
      const providerSession = paneSession && exited ? extractNormalizedProviderSession(paneSession) : null;
      const agentType = activity?.agentType ?? (exited ? paneSession?.agentType ?? undefined : undefined);
      const publishedSessionId = publishedPaneSessionId(paneSession, exited);
      return {
        id: remotePaneId(tab.id, multiPane ? leafId : null),
        label: multiPane ? `${baseLabel} (${index + 1})` : baseLabel,
        ...(drawnState ? { activityState: drawnState } : {}),
        ...(agentType ? { agentType } : {}),
        ...(paneSlug ? { worktreeSlug: paneSlug } : {}),
        ...(paneLabel ? { worktreeLabel: paneLabel } : {}),
        ...(publishedSessionId ? { sessionId: publishedSessionId } : {}),
        ...(exited ? { running: false as const } : {}),
        ...(providerSession ? { providerSession } : {}),
      };
    });
  }));

  if (terminalTabs.length === 0 && !attentionInventory.some((entry) => entry.state !== null)) return null;

  const focusedLayout = focusedTab ? state.layout.layoutsByTabId?.[focusedTab.id] : undefined;
  const focusedLeafIds = focusedLayout?.root ? collectLeafIds(focusedLayout.root) : [];
  const focusedEntryId = focusedTab
    ? remotePaneId(focusedTab.id, focusedLeafIds.length > 1 ? activeLeafId : null)
    : null;

  return {
    workspaceId,
    attentionInventory,
    ...(sessionAttention.length > 0 ? { sessionAttention } : {}),
    worktreeSlug: worktreeSlug ?? null,
    worktreeLabel: worktreeLabel ?? null,
    backendSessionId: publishableBackendSessionId(session?.backendSessionId) ?? null,
    activeTabId: focusedEntryId,
    tabId: focusedEntryId,
    tabs: terminalTabs,
    terminalTabs,
  };
}

/** No daemon judgment yet (or a store double without one): every pane uses groupOf's state mapping. */
// Module-level so the split view's memoized panes see one identity across App renders.
const renderLocalChatPane: RenderChatPane = (args) => (
  <Suspense fallback={null}>
    <LocalChatPane {...args} />
  </Suspense>
);

/*
 * WorkspaceApp subscribes to the workspace's structure only. Everything a title, activity or
 * agent-state report changes is drawn by the small components below, each subscribed to the
 * selection it shows, so a report re-renders the tab strip and badges that display it and never
 * the app shell or the panes beside the reporting one.
 */

function sameShallow<T extends object>(a: T, b: T): boolean {
  if (a === b) return true;
  const left = a as Record<string, unknown>;
  const right = b as Record<string, unknown>;
  const keys = Object.keys(left);
  return keys.length === Object.keys(right).length && keys.every((key) => Object.is(left[key], right[key]));
}

function sameStrings(a: readonly string[], b: readonly string[]): boolean {
  return a.length === b.length && a.every((value, index) => value === b[index]);
}

function sameOptionalItems<T>(a: readonly T[] | undefined, b: readonly T[] | undefined, equal: (left: T, right: T) => boolean): boolean {
  return a === b || (a !== undefined && b !== undefined && a.length === b.length && a.every((value, index) => {
    const other = b[index];
    return other !== undefined && equal(value, other);
  }));
}

function sameTerminalTab(a: NonNullable<FocusedTerminalPayload["tabs"]>[number], b: NonNullable<FocusedTerminalPayload["tabs"]>[number]): boolean {
  return a === b || (
    a.id === b.id && a.label === b.label && a.activityState === b.activityState &&
    a.agentType === b.agentType && a.worktreeSlug === b.worktreeSlug &&
    a.worktreeLabel === b.worktreeLabel && a.sessionId === b.sessionId && a.running === b.running &&
    a.providerSession?.key === b.providerSession?.key && a.providerSession?.id === b.providerSession?.id &&
    a.providerSession?.transcriptPath === b.providerSession?.transcriptPath &&
    a.providerSession?.launcher === b.providerSession?.launcher
  );
}

export function sameFocusedTerminalPayload(a: FocusedTerminalPayload | null, b: FocusedTerminalPayload | null): boolean {
  if (a === b) return true;
  if (a === null || b === null) return false;
  return a.workspaceId === b.workspaceId && a.worktreeSlug === b.worktreeSlug &&
    a.worktreeLabel === b.worktreeLabel && a.backendSessionId === b.backendSessionId &&
    a.activeTabId === b.activeTabId && a.tabId === b.tabId &&
    sameOptionalItems(a.attentionInventory, b.attentionInventory, sameShallow) &&
    sameOptionalItems(a.sessionAttention, b.sessionAttention, sameShallow) &&
    sameOptionalItems(a.tabs, b.tabs, sameTerminalTab) &&
    (a.tabs === a.terminalTabs && b.tabs === b.terminalTabs || sameOptionalItems(a.terminalTabs, b.terminalTabs, sameTerminalTab));
}

/** The live state when it is the rendered workspace's, else the rendered state of a switch in flight. */
function liveStateOf(views: WorkspaceActivityViews, rendered: WorkspaceState): WorkspaceState {
  return views.state.workspaceId === rendered.workspaceId ? views.state : rendered;
}

const focusedTerminalCache = new WeakMap<WorkspaceState, {
  parkedSnapshots: WorkspaceActivityViews["parkedSnapshots"];
  attentionBySessionId: WorkspaceActivityViews["attentionBySessionId"];
  workspaceId: string;
  rendered: WorkspaceState;
  payload: FocusedTerminalPayload | null;
}>();

export function focusedTerminalOf(views: WorkspaceActivityViews, workspaceId: string, rendered: WorkspaceState): FocusedTerminalPayload | null {
  const cached = focusedTerminalCache.get(views.state);
  if (cached && cached.workspaceId === workspaceId && cached.rendered === rendered &&
    cached.parkedSnapshots === views.parkedSnapshots && cached.attentionBySessionId === views.attentionBySessionId) return cached.payload;
  const payload = deriveFocusedTerminal(workspaceId, liveStateOf(views, rendered), views.parkedSnapshots, views.attentionBySessionId);
  focusedTerminalCache.set(views.state, { workspaceId, rendered, parkedSnapshots: views.parkedSnapshots, attentionBySessionId: views.attentionBySessionId, payload });
  return payload;
}

const EMPTY_UNREAD_WORKTREE_PATHS: Readonly<Record<string, boolean>> = {};

const selectSidebarActivity = (views: WorkspaceActivityViews) => ({
  agents: views.agents,
  activityByWorktreePath: views.worktreeActivity,
  activityByWorktreeKey: views.worktreeActivityByKey,
});
const selectSplitViewActivity = (views: WorkspaceActivityViews) => ({
  activityByTabId: views.tabActivity,
  activityBySessionId: views.paneActivityBySessionId,
});
const NO_PANE_ACTIVITY: Record<string, TerminalActivity> = {};
const selectPaneActivity = (views: WorkspaceActivityViews) => views.paneActivityBySessionId ?? NO_PANE_ACTIVITY;

/** Publishes the focused terminal and the host's attention inventory for remote clients. */
function FocusedTerminalPublisher({
  activity,
  workspaceId,
  state,
  isAppStateLeader,
  windowStateVersion,
  reportRuntimeError,
}: {
  activity: WorkspaceActivitySource;
  workspaceId: string;
  state: WorkspaceState;
  isAppStateLeader: () => boolean;
  windowStateVersion: number;
  reportRuntimeError: (error: unknown) => void;
}): null {
  const focusedTerminalPayload = useWorkspaceActivity(activity, (views) => focusedTerminalOf(views, workspaceId, state), sameFocusedTerminalPayload);
  const publishedTerminalPayloadRef = useRef<FocusedTerminalPayload | null>(null);
  const hasPublishedRef = useRef(false);
  const retryDelayRef = useRef(100);
  const [focusedTerminalRetry, setFocusedTerminalRetry] = useState(0);

  useEffect(() => {
    // One active-desktop selection per app: the focused window publishes it, else the primary.
    if (!isAppStateLeader()) {
      hasPublishedRef.current = false;
      return;
    }
    if (hasPublishedRef.current && sameFocusedTerminalPayload(publishedTerminalPayloadRef.current, focusedTerminalPayload)) return;
    publishedTerminalPayloadRef.current = focusedTerminalPayload;
    hasPublishedRef.current = true;
    let retry: ReturnType<typeof setTimeout> | undefined;
    let settled = false;
    void Promise.resolve(publishFocusedTerminal(focusedTerminalPayload)).then(() => {
      if (!settled) retryDelayRef.current = 100;
    }).catch((error: unknown) => {
      // An unpublished selection must not count as published, or the remote view keeps the old
      // one until the focus moves again.
      if (publishedTerminalPayloadRef.current === focusedTerminalPayload) hasPublishedRef.current = false;
      const code = toIpcError(error).code;
      // A daemon handing over to its successor answers busy for a moment; the selection is
      // published again once it settles instead of surfacing an error.
      if (code === "DAEMON_BUSY" || code === "HANDOVER_BUSY") {
        if (!settled) {
          retry = setTimeout(() => setFocusedTerminalRetry((value) => value + 1), retryDelayRef.current);
          retryDelayRef.current = Math.min(retryDelayRef.current * 2, 1000);
        }
        return;
      }
      reportRuntimeError(error);
    });
    return () => {
      settled = true;
      clearTimeout(retry);
    };
  }, [focusedTerminalPayload, focusedTerminalRetry, isAppStateLeader, reportRuntimeError, windowStateVersion]);
  return null;
}

function LiveSshSessionObserver({
  activity,
  state,
  localProjects,
  onLiveKeyChange,
}: {
  activity: WorkspaceActivitySource;
  state: WorkspaceState;
  localProjects: readonly RegisteredProject[];
  onLiveKeyChange: (key: string) => void;
}): null {
  const liveKey = useWorkspaceActivity(
    activity,
    (views) => {
      const live = liveStateOf(views, state);
      return liveSshWorkspaceKey(localProjects, live.workspaceId, live, views.parkedSnapshots);
    },
    Object.is,
  );
  useEffect(() => {
    onLiveKeyChange(liveKey);
  }, [liveKey, onLiveKeyChange]);
  return null;
}

function DesktopSidebarPublisher({
  activity,
  state,
  input,
}: {
  activity: WorkspaceActivitySource;
  state: WorkspaceState;
  input: Omit<Parameters<typeof useDesktopSidebarPublisher>[0],
    "agents" | "unreadWorktreePaths" | "activityByWorktreePath" | "activityByWorktreeKey" | "emptyWorkspaceIds">;
}): null {
  const { activityByWorktreeKey, ...live } = useWorkspaceActivity(activity, selectSidebarActivity, sameShallow);
  const emptyWorkspaceIds = useWorkspaceActivity(
    activity,
    (views) => emptySidebarWorkspaceIds(input.projects, input.activeProjectId, liveStateOf(views, state), views.parkedSnapshots),
    sameStrings,
  );
  const { hosts: sshHosts } = useSshHosts();
  const remoteState = useSyncExternalStore(remoteHostStore.subscribe, remoteHostStore.getState);
  const dedupedProjects = useMemo(
    () => deduplicateSidebarProjects(input.projects, sshHosts, remoteState, input.protectedWorkspaceIds),
    [input.projects, sshHosts, remoteState, input.protectedWorkspaceIds],
  );
  // The account's collapsed groups as the Sidebar shows them, so a remote client follows them.
  const projectGroups = useMemo(() => groupProjects(dedupedProjects), [dedupedProjects]);
  const accountCollapsed = useAccountCollapse(projectGroups).collapsed;
  useDesktopSidebarPublisher({
    ...input, emptyWorkspaceIds, ...live, unreadWorktreePaths: EMPTY_UNREAD_WORKTREE_PATHS,
    ...(activityByWorktreeKey ? { activityByWorktreeKey } : {}),
    ...(accountCollapsed ? { collapsedGroupIds: accountCollapsed } : {}),
  });
  return null;
}

function ActivityTerminalSplitView({
  activity,
  ...props
}: { activity: WorkspaceActivitySource }
  & Omit<ComponentProps<typeof TerminalSplitView>, "unreadTabIds" | "activityByTabId" | "activityBySessionId">) {
  const live = useWorkspaceActivity(activity, selectSplitViewActivity, sameShallow);
  return <TerminalSplitView {...props} {...live} />;
}

function ActivityValueMomentObserver({
  activity,
  ...props
}: { activity: WorkspaceActivitySource } & Omit<ComponentProps<typeof AgentValueMomentObserver>, "activityBySession">) {
  return <AgentValueMomentObserver {...props} activityBySession={useWorkspaceActivity(activity, selectPaneActivity)} />;
}

/**
 * Browser mode's answer to a native shortcut or menu action (by its native action id): a tab
 * action goes to the Maho shell, a worktree-layout action is dropped. Returns true when Browser
 * mode took the action, so the caller must not run its handler on the hidden worktree layout.
 */
function routeActionToBrowserMode(action: string, mode: ActivityMode): boolean {
  const mahoAction = routeNativeBrowserModeShortcut(action, mode);
  if (!mahoAction) return false;
  // A modal over Browser mode owns the chord: the hidden Maho tab must not close or change.
  if (mahoAction !== NATIVE_BROWSER_MODE_SWALLOW && !isBrowserModeBlockedByModal()) {
    window.dispatchEvent(new CustomEvent<BrowserModeShortcutDetail>(BROWSER_MODE_SHORTCUT_EVENT, {
      detail: { action: mahoAction },
    }));
  }
  return true;
}

/** The focused tab group's tabs in strip order; every tab when no group has focus. */
function focusedGroupTabs(layout: WorkspaceState["layout"]): WorkspaceTab[] {
  const group = layout.focusedGroupId ? layout.tabGroups?.[layout.focusedGroupId] : undefined;
  if (!group) return layout.tabs;
  const tabById = new Map(layout.tabs.map((tab) => [tab.id, tab]));
  return group.tabIds.map((tabId) => tabById.get(tabId)).filter((tab): tab is WorkspaceTab => Boolean(tab));
}

/** App-focused Cmd/Ctrl+D in Browser mode bookmarks the Maho tab on screen, the same as the
 * page-focused chord; the Maho pane (minimal chrome) answers the bookmark event itself. */
function bookmarkActiveMahoTab(): void {
  const browserId = selectFocusedBrowserId(browserStore.getState());
  if (!browserId) return;
  window.dispatchEvent(new CustomEvent(BROWSER_SHORTCUT_EVENT, {
    detail: { browserId, action: "bookmark-page" },
  }) satisfies BrowserShortcutDomEvent);
}

function publishableBackendSessionId(id: string | null | undefined): string | undefined {
  if (!id || isStandbyBackendSessionId(id)) return undefined;
  return id;
}

const worktreeSetupIo: WorktreeSetupIo = {
  getWorktreeSettings: (workspaceId) => tauriApi.getWorktreeSettings(workspaceId),
  writeTerminal: (request) => tauriApi.writeTerminal(request),
};

/** Every paired proxy with its connection, so an id the daemon could not resolve is asked again on reconnect. */
function pairedProxyKeyOf(views: WorkspaceActivityViews): string {
  const keys = new Set<string>();
  for (const { sessions } of [views.state, ...views.parkedSnapshots.map(([, snapshot]) => snapshot)]) {
    for (const session of Object.values(sessions)) {
      const backendId = publishableBackendSessionId(session.backendSessionId);
      if (backendId && isPairedProxySessionId(backendId)) keys.add(`${backendId}\t${session.remoteConnectionState ?? ""}`);
    }
  }
  return [...keys].sort().join("\n");
}

/** Live backend id, or the retained real id of an exited agent pane. Never a standby id. */
function publishedPaneSessionId(session: TerminalSession | undefined, exited: boolean): string | undefined {
  if (!session) return undefined;
  const live = publishableBackendSessionId(session.backendSessionId);
  if (live) return live;
  if (!exited || !(session.agentType || session.providerSession || session.agentSessionId)) return undefined;
  return publishableBackendSessionId(session.lastBackendSessionId);
}

/** Remote entries address a pane, not just a tab, so a split tab exposes each PTY separately. */
const REMOTE_PANE_SEPARATOR = "::";

/** How long a host close waits for a create of the same id before it is handled anyway. */
const PENDING_CREATE_CLOSE_WAIT_MS = 10_000;

export function remotePaneId(tabId: string, leafId: string | null): string {
  return leafId ? `${tabId}${REMOTE_PANE_SEPARATOR}${leafId}` : tabId;
}

export function parseRemotePaneId(entryId: string): { tabId: string; leafId: string | null } {
  const index = entryId.indexOf(REMOTE_PANE_SEPARATOR);
  if (index < 0) return { tabId: entryId, leafId: null };
  return {
    tabId: entryId.slice(0, index),
    leafId: entryId.slice(index + REMOTE_PANE_SEPARATOR.length) || null,
  };
}

function remoteTabLabel(label: string): string {
  const trimmed = label.trim();
  return /^(?:~[/\\]|[/\\]|[a-zA-Z]:[/\\]|file:)/.test(trimmed) ? "Terminal" : trimmed || "Terminal";
}

function isTerminalTabInWorktree(
  state: WorkspaceState,
  worktree: Worktree,
  entryId: string | null,
): boolean {
  if (!entryId) return true;
  const { tabId, leafId } = parseRemotePaneId(entryId);
  const tab = state.layout.tabs.find((candidate) => candidate.id === tabId);
  if (!tab || !isTerminalTab(tab)) return false;
  // A leaf-addressed entry names one pane of a split tab, so the worktree check must
  // follow that pane's own PTY instead of the tab's primary session.
  const sessionId = leafId
    ? state.layout.layoutsByTabId?.[tabId]?.sessionIdsByLeafId?.[leafId]
    : tab.sessionId;
  if (!sessionId) return false;
  const session = state.sessions[sessionId];
  return (session?.worktreePath ?? session?.cwd) === worktree.path;
}

function matchWorktreeBySlug(worktrees: Worktree[], slug: string): Worktree | undefined {
  return worktrees.find((wt) => {
    const ident = worktreeIdentity(wt);
    if (ident && (ident.slug === slug || ident.slug.endsWith("/" + slug))) return true;
    const branchName = wt.branch?.replace(/^refs\/heads\//, "");
    if (branchName === slug || branchName?.endsWith("/" + slug)) return true;
    const lastComponent = wt.path.split(/[\\/]/).filter(Boolean).pop();
    if (lastComponent === slug) return true;
    return false;
  });
}

function WorkspaceApp({
  initialProjects,
  initialActiveProjectId,
}: {
  initialProjects: RegisteredProject[];
  initialActiveProjectId: string;
}) {
  const paletteAppearance = useAppearanceSettings();
  const [isNativeRuntime] = useState(() => isTauriRuntime());
  const [isPrimary] = useState(() => isPrimaryWindow());
  const [windowStateVersion, bumpWindowStateVersion] = useState(0);
  useEffect(() => {
    const bump = () => bumpWindowStateVersion((version) => version + 1);
    window.addEventListener("focus", bump);
    window.addEventListener("blur", bump);
    window.addEventListener("ferryx:window-focused", bump);
    return () => {
      window.removeEventListener("focus", bump);
      window.removeEventListener("blur", bump);
      window.removeEventListener("ferryx:window-focused", bump);
    };
  }, []);
  /** The focused Ferryx window, else the primary window: owns app-global remote selection. */
  const isAppStateLeader = useCallback(
    () => Boolean(getNativeWindowFocused() ?? (typeof document !== "undefined" && document.hasFocus())) || isPrimary,
    [isPrimary],
  );
  const activeRemoteHost = useSyncExternalStore(
    remoteHostStore.subscribe,
    () => selectActiveHost(remoteHostStore.getState()),
  );
  const activeRemoteHostRef = useRef(activeRemoteHost);
  activeRemoteHostRef.current = activeRemoteHost;
  const [localProjects, setLocalProjects] = useState<RegisteredProject[]>(initialProjects);
  const localProjectsRef = useRef(localProjects);
  localProjectsRef.current = localProjects;
  const addLocalProject = useCallback((project: RegisteredProject) => {
    setLocalProjects((current) => {
      if (current.some((candidate) => candidate.workspaceId === project.workspaceId)) return current;
      const next = [...current, project];
      persistProjects(next);
      return next;
    });
  }, []);
  // `ferryx.projects` stays this machine's own list; while signed in the account document decides
  // what is listed, so sign-out shows exactly that own list again.
  // A project of this machine removed from the account document ends its sessions here; the
  // daemon catalog row and the worktrees stay (the plan keeps both on remove). A daemon that
  // predates the request keeps them: that is recorded for every window, by account and key, and
  // the primary window shows the existing restart notice once instead of an error.
  const closeAccountProjectSessions = useCallback((entry: SessionsKeptEntry) => {
    void closeProjectSessions({ workspaceId: entry.workspaceId }).then(
      () => {
        clearDeletedSessions(entry.workspaceId);
        markSessionsKeptOnRemove(entry, false);
      },
      (error: unknown) => {
        if (toIpcError(error).code === "DAEMON_UPGRADE_REQUIRED") markSessionsKeptOnRemove(entry, true);
        else reportRuntimeErrorRef.current(error);
      },
    );
  }, []);
  // Every window sees the document change; only the primary one asks the daemon.
  const closeRemovedAccountProjectSessions = useCallback((entry: SessionsKeptEntry) => {
    if (isPrimary) closeAccountProjectSessions(entry);
  }, [closeAccountProjectSessions, isPrimary]);
  const { hosts: sshHosts } = useSshHosts();
  const sshHostsRef = useRef(sshHosts);
  sshHostsRef.current = sshHosts;
  const remoteHostState = useSyncExternalStore(remoteHostStore.subscribe, remoteHostStore.getState);
  const [liveSshKey, setLiveSshKey] = useState<string>(() =>
    liveSshWorkspaceKey(initialProjects, initialActiveProjectId, null, listWorkspaceSnapshots()),
  );
  const liveSshWorkspaceIds = useMemo<ReadonlySet<string>>(
    () => new Set(liveSshKey ? liveSshKey.split("\0") : []),
    [liveSshKey],
  );
  const liveSshWorkspaceIdsRef = useRef(liveSshWorkspaceIds);
  liveSshWorkspaceIdsRef.current = liveSshWorkspaceIds;
  const accountProjects = useAccountProjects(
    localProjects,
    addLocalProject,
    closeRemovedAccountProjectSessions,
    liveSshWorkspaceIds,
  );
  const accountProjectsRef = useRef(accountProjects);
  accountProjectsRef.current = accountProjects;
  const projects = accountProjects.projects ?? localProjects;
  // Readers outside React (paired spawns, notification labels) look projects up by id; published
  // during render so a spawn started by this render's children already sees the same list.
  setEffectiveProjects(projects);
  const publishedProjects = useRef(projects);
  publishedProjects.current = projects;
  useEffect(() => () => releaseEffectiveProjects(publishedProjects.current), []);
  const [activeProjectId, setActiveProjectId] = useState(initialActiveProjectId);
  // Daemon membership names only projects resolved on this machine: never a peer's entry or a
  // placeholder, and nothing at all until the document has been resolved once.
  const membershipProjects = accountProjects.active ? accountProjects.ownProjects : localProjects;

  useEffect(() => {
    // Project membership is app-global daemon state; the primary window owns publishing it.
    if (!isNativeRuntime || !isPrimary || membershipProjects === null) return;
    const sync = () => {
      void sendDesktopLocalProjects(membershipProjects).catch((error) => {
        console.error("Desktop project membership sync failed:", error);
      });
    };
    sync();
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void listen("desktop_local_projects_resync", sync).then((stop) => {
      if (disposed) stop(); else unlisten = stop;
    });
    window.addEventListener("focus", sync);
    return () => {
      disposed = true;
      unlisten?.();
      window.removeEventListener("focus", sync);
    };
  }, [isNativeRuntime, isPrimary, membershipProjects]);

  useEffect(() => {
    startNativeWindowFocusTracking();
  }, []);
  const [registeredProjectId, setRegisteredProjectId] = useState<string | null>(null);
  const [registrationAttempt, setRegistrationAttempt] = useState(0);
  const [registrationError, setRegistrationError] = useState<{
    workspaceId: string;
    code: string;
    message: string;
    details?: Record<string, unknown>;
  } | null>(null);
  const [sshTabOperation, setSshTabOperation] = useState<{
    workspaceId: string;
    error?: string;
    retry: () => void;
  } | null>(null);
  const sshTabOperationRef = useRef<object | null>(null);
  const registeredProjectIdRef = useRef<string | null>(null);
  registeredProjectIdRef.current = registeredProjectId;
  const registrationInFlightRef = useRef(false);
  const registrationRetryStateRef = useRef<RemoteRetryState | null>(null);
  const lastRegistrationWorkspaceRef = useRef<string | null>(null);
  /** The remote project whose last listing failed. */
  const failedListingRef = useRef<string | null>(null);
  const [slowConnect, setSlowConnect] = useState(false);
  /** Worktree listings of paired projects that are taking long; several can overlap. */
  const [slowPairedListings, setSlowPairedListings] = useState<readonly { workspaceId: string }[]>([]);
  const triggerManualRegistrationRetry = useCallback(() => {
    registrationRetryStateRef.current = null;
    setRegistrationError(null);
    setRegistrationAttempt((attempt) => attempt + 1);
  }, []);
  const dismissRegistrationError = useCallback(() => {
    const workspaceId = activeProjectRef.current.workspaceId;
    const previous = registrationRetryStateRef.current;
    registrationRetryStateRef.current = {
      ...(previous?.workspaceId === workspaceId ? previous : afterFailedAttempt(null, workspaceId)),
      dismissed: true,
    };
    setRegistrationError(null);
  }, []);
  const [pendingBackendRecovery, setPendingBackendRecovery] = useState<{ workspaceId: string; sessionIds: string[] } | null>(
    null,
  );
  const [pendingAgentAutoResume, setPendingAgentAutoResume] = useState<{
    workspaceId: string;
    state: WorkspaceState;
    stateBeforeRestore: WorkspaceState;
  } | null>(null);
  const lastRestoredSessionsRef = useRef<Record<string, TerminalSession>>({});
  const { settings: generalSettings } = useGeneralSettings();
  const [cliInstalled, setCliInstalled] = useState<boolean | null>(null);
  const [appVersion, setAppVersion] = useState<string | null>(null);
  const [starNagJustCompletedOnboarding, setStarNagJustCompletedOnboarding] = useState(false);
  const closeFeatureTipRef = useRef<() => void>(() => {});
  const activeProject = useMemo(
    () => projects.find((project) => project.workspaceId === activeProjectId) ??
      projects.find((project) => !isAccountPlaceholderWorkspaceId(project.workspaceId)) ?? projects[0] ?? DEFAULT_PROJECT,
    [activeProjectId, projects],
  );

  const projectsRef = useRef(projects);
  projectsRef.current = projects;
  const activeProjectRef = useRef(activeProject);
  activeProjectRef.current = activeProject;

  const [agentSettings, setAgentSettings] = useState<AgentSettings>(loadAgentSettings);
  const agentSettingsRef = useRef(agentSettings);
  agentSettingsRef.current = agentSettings;
  const [agentDetections, setAgentDetections] = useState<AgentDetection[]>([]);
  const [agentDetectionSettled, setAgentDetectionSettled] = useState(() => !isTauriRuntime());
  const agentDetectionSettledRef = useRef(agentDetectionSettled);
  agentDetectionSettledRef.current = agentDetectionSettled;
  const advancedFeatures = useAdvancedFeatures();
  const advancedFeaturesRef = useRef(advancedFeatures);
  advancedFeaturesRef.current = advancedFeatures;

  useEffect(() => {
    let cancelled = false;
    async function runDetection() {
      if (!isTauriRuntime()) {
        setAgentDetectionSettled(true);
        return;
      }
      try {
        const results = await detectAgents(detectionTargets(agentSettings));
        if (!cancelled) setAgentDetections(results);
      } catch (error) {
        console.warn("Failed to detect agents:", error);
      } finally {
        if (!cancelled) setAgentDetectionSettled(true);
      }
    }
    void runDetection();
    return () => {
      cancelled = true;
    };
  }, [agentSettings]);

  useEffect(() => {
    const handleSettingsChange = () => {
      setAgentSettings(loadAgentSettings());
    };
    window.addEventListener(AGENTS_SETTINGS_CHANGED_EVENT, handleSettingsChange);
    return () => window.removeEventListener(AGENTS_SETTINGS_CHANGED_EVENT, handleSettingsChange);
  }, []);

  const resolvedAgents = useMemo(
    () => mergeDetections(agentSettings, agentDetections),
    [agentSettings, agentDetections],
  );
  const resolvedAgentsRef = useRef(resolvedAgents);
  resolvedAgentsRef.current = resolvedAgents;

  const launchableAgents = useMemo(
    () => getLaunchableAgents(resolvedAgents),
    [resolvedAgents],
  );

  const rawInactiveProjectWorktrees = useInactiveProjectWorktrees(
    projects,
    activeProject.workspaceId,
    [],
    undefined,
    (registered) => {
      setLocalProjects((current) => {
        const index = current.findIndex((project) =>
          project.workspaceId === registered.workspaceId &&
          project.repoRoot === registered.repoRoot &&
          project.target?.kind !== "ssh");
        const previous = current[index];
        // gitRoot follows the folder: a later `git init` or removed `.git` flips it.
        if (!previous || (previous.gitRoot === registered.gitRoot &&
            previous.gitRemote === registered.gitRemote &&
            previous.gitCommonDir === registered.gitCommonDir)) return current;
        const next = [...current];
        next[index] = {
          ...previous,
          gitRoot: registered.gitRoot,
          gitRemote: registered.gitRemote,
          gitCommonDir: registered.gitCommonDir,
        };
        persistProjects(next);
        return next;
      });
    },
  );

  const {
    state,
    recoveredFromHmr,
    activity,
    openTab,
    createBrowserTab,
    openFilePreviewTab,
    adoptBrowserSession,
    adoptBackendSession,
    releaseTabsForMove,
    duplicateBrowserTab,
    navigateBrowserTab,
    reloadBrowserTab,
    ensureTabForWorktree,
    ensureTabForNewWorktree,
    closeTab,
    closeOtherTabs,
    closeTabsToRight,
    closeTabsToLeft,
    splitPane,
    openBrowserPane,
    openRemoteBrowserTab,
    moveTabToGroup,
    moveTabToSplit,
    detachPaneToTab,
    closePane,
    killSession,
    markWorktreeDeleted,
    activateTab,
    reorderTab,
    renameTab,
    setTabPinned,
    focusPane,
    setPaneView,
    setSessionExecutionMode,
    togglePaneExpanded,
    setPaneRatio,
    setTabGroupRatio,
    equalizePaneRun,
    equalizeTabGroupRun,
    swapPanes,
    syncWorktrees,
    restoreWorkspace,
    resetAgentState,
    resetWorktreeAgentState,
    ensureSessionBackends,
    dispatchWorkspaceAction,
    markBackendSessionUnavailable,
    markSessionActivitySeen,
    beginLaneLifecycle,
    cancelLaneLifecycle,
    refreshLaneLifecycles,
    reorderWorktrees,
  } = useWorkspaceStore({
    workspaceId: activeProject.workspaceId,
    registeredProjects: projects,
    inactiveProjectWorktrees: rawInactiveProjectWorktrees,
    subscription: "structure",
  });
  useDesktopQueueMigration(state.sessions);
  const { laneOrder: confirmedLaneOrder, laneLifecycles } = useLaneLifecycleModel(state.laneOrder, state.laneLifecycle, state.lanePinnedTabs, state.lanePullRequests, state.lanePending);
  // Rows are keyed by their owning machine only once the holder answered with key format 2.
  const laneOwners = renderedLaneOwners(state);
  const laneOwnersRef = useRef(laneOwners);
  laneOwnersRef.current = laneOwners;
  const sidebarProjectGroups = useMemo(() => {
    const deduped = deduplicateSidebarProjects(projects, sshHosts, remoteHostState, liveSshWorkspaceIds);
    return groupProjects(deduped);
  }, [liveSshWorkspaceIds, projects, remoteHostState, sshHosts]);
  const [fallbackLocalOrder, setFallbackLocalOrder] = useState<WorktreeOrder>(() => loadWorktreeOrder());
  const [fallbackOutbox, setFallbackOutbox] = useState<WorktreeOrderOutboxMap>(() => loadWorktreeOrderOutbox());
  useEffect(() => {
    const unsubLocal = subscribeSidebarPersistence(() => {
      setFallbackLocalOrder(loadWorktreeOrder());
    });
    const unsubOutbox = subscribeWorktreeOrderOutbox(() => {
      setFallbackOutbox(loadWorktreeOrderOutbox());
    });
    return () => {
      unsubLocal();
      unsubOutbox();
    };
  }, []);
  const effectiveOutbox = state.laneOrderOutbox ?? fallbackOutbox;
  const effectiveLifecycleStates = useMemo(() => {
    if (!laneLifecycles) return state.laneLifecycle;
    const states: Record<string, LaneLifecycleState> = { ...(state.laneLifecycle ?? {}) };
    for (const [key, entry] of Object.entries(laneLifecycles)) {
      states[key] = entry.state;
    }
    return states;
  }, [laneLifecycles, state.laneLifecycle]);
  const laneOrder = useMemo(
    () => overlayOutboxOnLaneOrder(
      confirmedLaneOrder,
      effectiveOutbox,
      sidebarProjectGroups,
      laneOwnerLookup(laneOwners),
      effectiveLifecycleStates,
    ),
    [confirmedLaneOrder, effectiveLifecycleStates, effectiveOutbox, laneOwners, sidebarProjectGroups],
  );
  const laneOrderError = useMemo(() => worktreeOrderAlertText(effectiveOutbox), [effectiveOutbox]);
  const localWorktreeOrder = state.localWorktreeOrder ?? fallbackLocalOrder;
  const localWorktreeOrderRef = useRef(localWorktreeOrder);
  localWorktreeOrderRef.current = localWorktreeOrder;
  const laneOrderRef = useRef(laneOrder);
  laneOrderRef.current = laneOrder;
  const laneLifecyclesRef = useRef(laneLifecycles);
  laneLifecyclesRef.current = laneLifecycles;
  const [sidebarOpenMachines, setSidebarOpenMachines] = useState<ReadonlySet<string>>(() => new Set());
  const sidebarOpenMachinesRef = useRef(sidebarOpenMachines);
  sidebarOpenMachinesRef.current = sidebarOpenMachines;
  const sidebarShortcutViewRef = useRef<SidebarShortcutViewState | null>(null);
  const handleSidebarShortcutViewChange = useCallback((view: SidebarShortcutViewState | null) => {
    sidebarShortcutViewRef.current = view;
  }, []);
  // Shown in the sidebar footer and published with the snapshot: the account store's status, the
  // lane holder's reachability, and whether this machine's daemon or the holder is too old.
  const laneHolderUnreachable = state.laneHolderUnreachable === true;
  const serviceTooOld = accountProjects.serviceTooOld || laneHolderTooOld(state);
  const accountSyncStatus = accountProjects.status;
  const accountSyncReason = accountProjects.reason;
  const sidebarSync = useMemo(
    () => sidebarSyncStatus({ account: { status: accountSyncStatus, reason: accountSyncReason }, laneHolderUnreachable, serviceTooOld }),
    [accountSyncReason, accountSyncStatus, laneHolderUnreachable, serviceTooOld],
  );
  const handleLaneAction = useLaneActionHandler(activeProject.workspaceId, beginLaneLifecycle, cancelLaneLifecycle, laneOwners);
  useBrowserSessionHydration(state, activeProject.workspaceId);

  // WorkspaceApp renders on structural changes only, so the volatile fields of `state` can be
  // stale; handlers read the live state through this ref instead.
  const renderedStateRef = useRef(state);
  renderedStateRef.current = state;
  const stateRef = useMemo(() => ({
    get current(): WorkspaceState {
      const live = activity.getState();
      return live.workspaceId === renderedStateRef.current.workspaceId ? live : renderedStateRef.current;
    },
  }), [activity]);
  useSshProjectPromotion({
    localProjects,
    projects,
    sshHosts,
    remoteState: remoteHostState,
    liveSshWorkspaceIds,
    activeProjectId,
    currentState: () => stateRef.current,
    setLocalProjects,
    setActiveProjectId,
  });

  const reportRuntimeErrorRef = useRef<(err: unknown) => void>(() => {});
  const handleOpenSettingsRef = useRef<(section?: SectionId, remoteContext?: RemoteContext, anchor?: string) => void>(() => {});

  const handleResetTabAgentState = useCallback(
    async (tabId: string) => {
      const current = stateRef.current;
      const tab = current.layout.tabs.find((t) => t.id === tabId);
      if (!tab || tab.kind === "browser") return;
      const sessionIds = getTabSessionIds(current, tab.id);
      const results = await Promise.allSettled([...sessionIds].map(resetAgentState));
      const failures = results.filter((result) => result.status === "rejected");
      if (failures.length > 0) {
        toast.error(`Agent state reset failed for ${failures.length} of ${sessionIds.size} sessions`);
      } else {
        toast.success("Agent state reset");
      }
    },
    [resetAgentState],
  );
  // The split view's panes report a lost backend with exactly these four fields.
  const handleBackendSessionUnavailable = useCallback(
    (sessionId: string, backendSessionId: string, reason: string, bindingKey?: string | null) => {
      markBackendSessionUnavailable(sessionId, backendSessionId, reason, bindingKey);
    },
    [markBackendSessionUnavailable],
  );

  const handleResetWorktreeAgentState = useCallback(
    async (worktree: Worktree) => {
      try {
        await resetWorktreeAgentState(worktree.path);
        toast.success("Agent state reset");
      } catch (err) {
        toastError(err, "Couldn't reset the agent state.");
      }
    },
    [resetWorktreeAgentState],
  );

  // The supervisor snapshot feeds the setup banner and the panes' supervision; start it once.
  useEffect(() => { void startSupervisorFeed(); }, []);

  useEffect(() => {
    switchDebug("workspace.render", {
      activeProjectId: activeProject.workspaceId,
      stateWorkspaceId: state.workspaceId ?? null,
      activeWorktreePath: state.activeWorktreePath,
      worktreeCount: state.worktrees.length,
      tabCount: state.layout.tabs.length,
      tabIds: state.layout.tabs.map((tab) => tab.id),
      sessionCount: Object.keys(state.sessions).length,
      registeredProjectId,
      recoveredFromHmr,
    });
  }, [
    activeProject.workspaceId,
    recoveredFromHmr,
    registeredProjectId,
    state.activeWorktreePath,
    state.layout.tabs,
    state.sessions,
    state.workspaceId,
    state.worktrees.length,
  ]);
  const plainRootWorktree = useMemo(
    () => {
      if (projects.length === 0) return null;
      const target = activeProject.target;
      if (activeProject.gitRoot === null || target?.kind === "ssh" || target?.kind === "pairedDaemon") {
        return projectRootWorktree(activeProject, projectHostLabel(activeProject));
      }
      return null;
    },
    [activeProject],
  );

  const pairedInventory = useSyncExternalStore(remoteHostStore.subscribe, remoteHostStore.getState);
  // Runtime refresh reports errors without rejecting registration; a remote project's failure is
  // retained here so that its Retry and settings actions remain available.
  const keepListingFailure = (workspaceId: string, error: unknown) => {
    if (activeProjectRef.current.workspaceId !== workspaceId) return;
    const { code, message, details } = toIpcError(error);
    suppressedRegistrationRuntimeErrorRef.current = { workspaceId, code, message };
    failedListingRef.current = workspaceId;
    const previous = registrationRetryStateRef.current;
    const dismissed = previous?.workspaceId === workspaceId && previous.dismissed;
    // Opening a project lists it twice for SSH; only the listing of the open project counts.
    if (sshContactKey && registeredProjectIdRef.current === workspaceId) {
      registrationRetryStateRef.current = {
        ...afterFailedAttempt(previous, workspaceId),
        dismissed,
        successCount: machineSuccessCount(sshContactKey),
      };
    } else if (activeProjectRef.current.target?.kind === "pairedDaemon") {
      registrationRetryStateRef.current = {
        ...afterFailedAttempt(previous, workspaceId),
        dismissed,
      };
    }
    if (!dismissed) {
      setRegistrationError((current) =>
        current &&
        current.workspaceId === workspaceId &&
        current.code === code &&
        current.message === message
          ? current
          : { workspaceId, code, message, details },
      );
    }
  };
  /** Whatever asked again, an answer ends the failure. */
  const endListingFailure = (workspaceId: string) => {
    if (failedListingRef.current !== workspaceId) return;
    failedListingRef.current = null;
    registrationRetryStateRef.current = null;
    setRegistrationError((current) => current?.workspaceId === workspaceId ? null : current);
  };
  const sshContactKey = activeProject.target?.kind === "ssh" ? sshMachineKey(activeProject.target.hostId) : null;
  const { runtimeError, refreshWorktrees, reportRuntimeError } = useWorkspaceRuntime({
    workspaceId: activeProject.workspaceId,
    activeWorktreePath: state.activeWorktreePath,
    syncWorktrees,
    ensureTabForWorktree,
    // Plain (non-Git) projects have no git worktrees; their folder root acts
    // as the primary "worktree" so a terminal opens there like anywhere else.
    plainRootWorktree,
    rootOnly: activeProject.target?.kind === "ssh" && activeProject.gitRoot === null,
    registeredWorkspaceId: registeredProjectId,
    ownerReadyKey: activeProject.target?.kind === "pairedDaemon"
      ? readyPairedHost(pairedInventory, activeProject.target.hostId)?.generation ?? null
      : null,
    // `retryRegistration` asks again after a failed listing, and pauses between failures.
    isFocusRefreshHeld: () => failedListingRef.current === activeProject.workspaceId,
    onRefreshSuccess: activeProject.target?.kind === "pairedDaemon"
      ? (workspaceId, { authoritative }) => {
          if (activeProjectRef.current.workspaceId === workspaceId && authoritative) {
            noteMachineAnswered(workspaceId);
            endListingFailure(workspaceId);
          }
        }
      : undefined,
    onRefreshError: activeProject.target?.kind === "pairedDaemon"
      ? (workspaceId, error) => {
          keepListingFailure(workspaceId, error);
        }
      : undefined,
    services: activeProject.target?.kind === "pairedDaemon"
      ? {
          ensureTerminalEvents,
          listWorktrees: async () => {
            const listing = { workspaceId: activeProject.workspaceId };
            // The project can already be open with its saved tabs, so a long wait is explained here.
            const slow = setTimeout(() => setSlowPairedListings((current) => [...current, listing]), SLOW_CONNECT_NOTICE_MS);
            return listPairedProjectWorktrees(activeProject).finally(() => {
              clearTimeout(slow);
              setSlowPairedListings((current) => current.includes(listing) ? current.filter((other) => other !== listing) : current);
            });
          },
          onWorktreeChanged,
          isTauriRuntime,
        }
      : activeProject.target?.kind === "ssh"
      ? {
          ensureTerminalEvents,
          // An answer without worktrees must not become a listing that names only the root.
          listWorktrees: async (workspaceId: string) => {
            const lossCount = sshContactKey ? machineLossCount(sshContactKey) : 0;
            const refusalCount = sshContactKey ? machineRefusalCount(sshContactKey) : 0;
            const listed = await listWorktrees(workspaceId).catch((error: unknown) => {
              if (sshContactKey) noteMachineFailure(sshContactKey, error, lossCount);
              keepListingFailure(workspaceId, error);
              throw error;
            });
            if (sshContactKey) noteMachineAnswered(sshContactKey, lossCount, refusalCount);
            endListingFailure(workspaceId);
            return listed.length > 0 ? sshProjectWorktrees(activeProject, listed) : listed;
          },
          onWorktreeChanged,
          isTauriRuntime,
        }
      : undefined,
  });
  reportRuntimeErrorRef.current = reportRuntimeError;
  const refreshWorktreesRef = useRef(refreshWorktrees);
  refreshWorktreesRef.current = refreshWorktrees;
  const stableReportRuntimeError = useCallback((error: unknown) => {
    reportRuntimeErrorRef.current(error);
  }, []);
  // Without this the host's history recorder never learns history is on: it starts disabled, so
  // no visit is ever written and the library stays empty (audit run 42341850075).
  useBrowserLibrarySync(isNativeRuntime, stableReportRuntimeError);
  // The global browser store's startup migration + live sync, the auto-archive policy and the
  // mini link opener are app-lifetime: they belong to the store, not to the mode on screen.
  useMahoBrowserRuntime(isNativeRuntime);

  useEffect(() => {
    setSshTabOperation(null);
    return () => { sshTabOperationRef.current = null; };
  }, [activeProject.workspaceId]);

  const runTabOperation = useCallback((operation: () => Promise<unknown>) => {
    const project = activeProjectRef.current;
    const isRemoteTarget = project.target?.kind === "ssh" || project.target?.kind === "pairedDaemon";
    if (!isRemoteTarget || stateRef.current.layout.tabs.length > 0) {
      void operation().catch(reportRuntimeError);
      return;
    }
    const request = {};
    sshTabOperationRef.current = request;
    const retry = () => runTabOperation(operation);
    setSshTabOperation({ workspaceId: project.workspaceId, retry });
    const pending = operation();
    // If opening the tab already committed a tab synchronously, the pane owns its connecting and
    // failure UI; clear the empty-workspace overlay so closing that tab never surfaces a stale error.
    if (stateRef.current.layout.tabs.length > 0) {
      if (sshTabOperationRef.current === request) {
        sshTabOperationRef.current = null;
        setSshTabOperation(null);
      }
      void pending.catch(reportRuntimeError);
      return;
    }
    void pending.then(() => {
      if (sshTabOperationRef.current === request) setSshTabOperation(null);
    }).catch((error: unknown) => {
      if (sshTabOperationRef.current !== request || activeProjectRef.current.workspaceId !== project.workspaceId) return;
      if (stateRef.current.layout.tabs.length > 0) {
        sshTabOperationRef.current = null;
        setSshTabOperation(null);
        reportRuntimeError(error);
        return;
      }
      const ipcError = toIpcError(error);
      setSshTabOperation({ workspaceId: project.workspaceId, error: spawnFailureReason(ipcError), retry });
      reportRuntimeError(error);
    });
  }, [reportRuntimeError]);

  useEffect(() => {
    if (state.layout.tabs.length > 0 && sshTabOperationRef.current !== null) {
      sshTabOperationRef.current = null;
      setSshTabOperation(null);
    }
  }, [state.layout.tabs.length]);

  const inactiveProjectWorktrees = useMemo(() => {
    if (!activeProject.workspaceId || state.worktrees.length === 0) return rawInactiveProjectWorktrees;
    if (rawInactiveProjectWorktrees[activeProject.workspaceId] === state.worktrees) return rawInactiveProjectWorktrees;
    return { ...rawInactiveProjectWorktrees, [activeProject.workspaceId]: state.worktrees };
  }, [rawInactiveProjectWorktrees, activeProject.workspaceId, state.worktrees]);
  const inactiveProjectWorktreesRef = useRef(inactiveProjectWorktrees);

  // Dag journals: watch every known project root, worktree and live session root so any omo
  // graph run anywhere lights up the activity badge, regardless of which cwd the app started in.
  const stateProject = projects.find((project) => project.workspaceId === (state.workspaceId ?? activeProject.workspaceId));
  const isRemoteState = !isLocalDagProject(stateProject);
  const activeWorktreePathsKey = isRemoteState ? "" : state.worktrees.map((worktree) => worktree.path).join("\n");
  const projectRootsKey = projects.filter(isLocalDagProject).map((project) => project.repoRoot).join("\n");
  const remoteProjectsKey = useMemo(() => remoteProjectsWatchKey(projects), [projects]);
  const sessionDagRootsKey = useMemo(
    () =>
      isRemoteState ? "" : collectDagWatchRoots({ projectRoots: [], worktreePaths: [], sessions: state.sessions })
        .sort()
        .join("\n"),
    [isRemoteState, state.sessions],
  );
  const discoveredDagRootsRef = useRef<string[]>([]);
  const [discoveredDagRootsKey, setDiscoveredDagRootsKey] = useState("");
  useEffect(() => {
    if (isRemoteState || projectRootsKey === "") return;
    let disposed = false;
    void discoverDagWatchRoots(projectRootsKey.split("\n").filter(Boolean))
      .then((roots) => {
        if (disposed) return;
        discoveredDagRootsRef.current = roots;
        setDiscoveredDagRootsKey(roots.slice().sort().join("\n"));
      })
      .catch(() => undefined);
    return () => {
      disposed = true;
    };
  }, [isRemoteState, projectRootsKey]);
  const dagLocalRoots = useMemo(
    () => [
      ...collectDagWatchRoots({
        projectRoots: projectRootsKey.split("\n"),
        worktreePaths: [
          ...Object.entries(inactiveProjectWorktrees).flatMap(([workspaceId, worktrees]) =>
            projects.some((project) => project.workspaceId === workspaceId && isLocalDagProject(project))
              ? worktrees.map((worktree) => worktree.path) : [],
          ),
          ...activeWorktreePathsKey.split("\n"),
          ...sessionDagRootsKey.split("\n"),
        ],
        sessions: [],
      }),
      ...discoveredDagRootsRef.current,
    ],
    // discoveredDagRootsKey tracks the ref's content; the ref itself holds the exact roots.
    [projects, inactiveProjectWorktrees, projectRootsKey, activeWorktreePathsKey, sessionDagRootsKey, discoveredDagRootsKey],
  );
  const dagRemoteTargets = useMemo(() => dagRemoteWatchTargets(projects), [projects]);
  useDagWatchLifecycle({
    localRoots: dagLocalRoots,
    remoteTargets: dagRemoteTargets,
    watchKey: `${dagLocalRoots.join("\n")}\u0001${remoteProjectsKey}`,
  });
  inactiveProjectWorktreesRef.current = inactiveProjectWorktrees;

  useEffect(() => {
    return initUpdateToasts();
  }, []);

  const suppressedRegistrationRuntimeErrorRef = useRef<{
    workspaceId: string;
    code: string;
    message: string;
  } | null>(null);

  useEffect(() => {
    if (!runtimeError) return;
    // Active-project registration errors render their own persistent toast with Retry/Settings
    // (or the empty-workspace status surface), so suppress the duplicate generic error toast once.
    const suppressed = suppressedRegistrationRuntimeErrorRef.current;
    suppressedRegistrationRuntimeErrorRef.current = null;
    if (
      suppressed &&
      suppressed.workspaceId === activeProjectRef.current.workspaceId &&
      suppressed.code === runtimeError.code &&
      suppressed.message === runtimeError.message
    ) {
      return;
    }
    // The code and the details are for a report: only Copy carries them.
    const summary = formatIpcErrorSummary(runtimeError);
    const details =
      runtimeError.details && Object.keys(runtimeError.details).length > 0
        ? JSON.stringify(runtimeError.details, null, 2)
        : undefined;
    const clipboardText = details ? `${summary}\n${details}` : summary;
    toast.error(spawnFailureReason(runtimeError), {
      duration: Infinity,
      action: {
        label: "Copy",
        onClick: () => {
          void copyTextToClipboard(clipboardText).then((ok) => {
            if (ok) toast.success("Copied error to clipboard");
            else toast.error("Failed to copy error to clipboard");
          });
        },
      },
    });
  }, [runtimeError]);

  // Registration re-runs when the active project object changes identity (a
  // successful registration enriches hostLabel/branch fields via setLocalProjects).
  // Key the effect on stable target identity so equivalent projects do not
  // re-register behind the user's back.
  const pairedMachineFeaturesEnabled = pairedInventory.machineFeaturesEnabled === true;
  const pairedInventoryFailed = pairedInventory.nativeStatus === "unavailable";
  const pairedTerminalsUnavailable = activeProject.target?.kind === "pairedDaemon" && !pairedMachineFeaturesEnabled;
  const activeProjectTargetKey = activeProject.target?.kind === "ssh"
    ? `ssh:${activeProject.target.hostId}`
    : activeProject.target?.kind ?? "none";
  useEffect(() => {
    let cancelled = false;
    if (lastRegistrationWorkspaceRef.current !== activeProject.workspaceId) {
      lastRegistrationWorkspaceRef.current = activeProject.workspaceId;
      registrationRetryStateRef.current = null;
    }
    setRegisteredProjectId(null);
    suppressedRegistrationRuntimeErrorRef.current = null;
    // While the background service is away the notice spins on through each attempt.
    setRegistrationError((current) =>
      current?.workspaceId === activeProject.workspaceId && isDaemonReconnectingCode(current.code) ? current : null);
    const isPlaceholder =
      projects.length === 1 &&
      projects[0].workspaceId === DEFAULT_WORKSPACE_ID &&
      projects[0].target?.kind !== "ssh" &&
      projects[0].repoRoot === ".";
    // With no user projects left there is nothing to register: the fallback
    // DEFAULT_PROJECT (".") must never be silently (re-)registered behind the
    // user's back after they removed every project.
    if (projects.length === 0 || isPlaceholder) {
      switchDebug("project.register.skipped", { reason: "no-projects" });
      return;
    }
    // An account entry this desktop cannot open has no root here to register.
    if (isAccountPlaceholderWorkspaceId(activeProject.workspaceId)) {
      // The entry belongs to another machine, which may turn out to be a paired one.
      requirePairedHosts();
      switchDebug("project.register.skipped", { reason: "account-placeholder" });
      return;
    }
    switchDebug("project.register.start", {
      workspaceId: activeProject.workspaceId,
      repoRoot: activeProject.repoRoot,
      registrationAttempt,
    });
    // Paired references are already registered by their owning daemon. Their
    // paths must never be canonicalized or registered on this desktop.
    if (activeProject.target?.kind === "pairedDaemon") requirePairedHosts();
    if (activeProject.target?.kind === "pairedDaemon" && !pairedMachineFeaturesEnabled) return;
    registrationInFlightRef.current = true;
    const registration = activeProject.target?.kind === "pairedDaemon"
      ? Promise.resolve(activeProject)
      : activeProject.target?.kind === "ssh"
      ? registerRemoteProject({
          workspaceId: activeProject.workspaceId,
          hostId: activeProject.target.hostId,
          repoPath: activeProject.repoRoot,
        }).then(toRegisteredProject)
      : registerProject({ workspaceId: activeProject.workspaceId, repoPath: activeProject.repoRoot });
    void registration
      .then(async (registered) => {
        if (cancelled) {
          switchDebug("project.register.ignored", {
            requestedWorkspaceId: activeProject.workspaceId,
            registeredWorkspaceId: registered.workspaceId,
          });
          return;
        }
        setRegistrationError(null);
        // The backend owns one workspace ID per canonical root and returns the
        // existing project when this root is already registered under another
        // ID, so adopt that ID instead of keeping a stale alias.
        const adopted =
          registered.workspaceId !== activeProject.workspaceId &&
          (activeProject.target?.kind === "ssh" || registered.repoRoot === activeProject.repoRoot);
        switchDebug("project.register.success", {
          requestedWorkspaceId: activeProject.workspaceId,
          registeredWorkspaceId: registered.workspaceId,
          adopted,
        });
        setLocalProjects((current) => {
          // A peer's project listed from the account document is not in this machine's own list.
          if (!adopted && !current.some((candidate) => candidate.workspaceId === registered.workspaceId)) return current;
          if (
            !adopted &&
            current.some(
              (candidate) =>
                candidate.workspaceId === registered.workspaceId &&
                candidate.repoRoot === registered.repoRoot &&
                candidate.gitRoot === registered.gitRoot &&
                candidate.gitRemote === registered.gitRemote &&
                candidate.gitCommonDir === registered.gitCommonDir &&
                candidate.gitBranch === registered.gitBranch &&
                candidate.gitHead === registered.gitHead &&
                candidate.hostLabel === registered.hostLabel &&
                JSON.stringify(candidate.target) === JSON.stringify(registered.target),
            )
          ) {
            return current;
          }
          const replaced = current.map((candidate) =>
            (adopted && candidate.workspaceId === activeProject.workspaceId) ||
            candidate.workspaceId === registered.workspaceId
              ? registered
              : candidate,
          );
          const next = replaced.filter(
            (candidate, index) =>
              replaced.findIndex((other) => other.workspaceId === candidate.workspaceId) === index,
          );
          persistProjects(next);
          return next;
        });
        if (adopted) {
          // The account document names the project by its workspace id, so the adopted id takes
          // the old entry's place there too, unless another machine removed it meanwhile.
          const account = accountProjectsRef.current;
          const previousKey = account.active ? account.keyOf(activeProject) : null;
          const adoptedEntry = previousKey ? account.entryOf(registered) : null;
          if (previousKey && adoptedEntry && adoptedEntry.key !== previousKey) {
            account.apply({ type: "renameProject", from: previousKey, project: adoptedEntry });
          }
          switchDebug("project.register.adopt", {
            fromWorkspaceId: activeProject.workspaceId,
            toWorkspaceId: registered.workspaceId,
          });
          setActiveProjectId(registered.workspaceId);
          persistActiveProjectId(registered.workspaceId);
          return;
        }
        // Canonical-path changes re-render the runtime's root before it syncs.
        if (registered.repoRoot !== activeProject.repoRoot) {
          registrationInFlightRef.current = false;
          return;
        }
        switchDebug("project.register.refresh.start", {
          workspaceId: activeProject.workspaceId,
        });
        await refreshWorktreesRef.current({
          allowCreate: false,
          registrationHandoff: activeProject.target?.kind === "pairedDaemon",
        });
        if (cancelled) {
          switchDebug("project.register.refresh.ignored", {
            workspaceId: activeProject.workspaceId,
          });
          return;
        }
        switchDebug("project.register.ready", {
          workspaceId: activeProject.workspaceId,
        });
        registrationInFlightRef.current = false;
        if (activeProject.target?.kind !== "pairedDaemon") {
          registrationRetryStateRef.current = null;
        }
        setRegisteredProjectId(activeProject.workspaceId);
        // A retry got through.
        if (registrationAttempt > 0 && activeProject.target?.kind === "ssh") void askSshMachineAgain(activeProject.target.hostId);
      })
      .catch((error) => {
        switchDebug("project.register.error", {
          workspaceId: activeProject.workspaceId,
          error: String(error),
          cancelled,
        });
        if (!cancelled) {
          registrationInFlightRef.current = false;
          if (activeProject.target?.kind === "ssh") noteMachineFailure(sshMachineKey(activeProject.target.hostId), error);
          registrationRetryStateRef.current = afterFailedAttempt(registrationRetryStateRef.current, activeProject.workspaceId);
          const ipcError = toIpcError(error);
          suppressedRegistrationRuntimeErrorRef.current = {
            workspaceId: activeProject.workspaceId,
            code: ipcError.code,
            message: ipcError.message,
          };
          setRegistrationError({
            workspaceId: activeProject.workspaceId,
            code: ipcError.code,
            message: ipcError.message,
            details: ipcError.details,
          });
          reportRuntimeErrorRef.current(error);
        }
      });
    return () => {
      cancelled = true;
      registrationInFlightRef.current = false;
      switchDebug("project.register.cancel", {
        workspaceId: activeProject.workspaceId,
      });
    };
  }, [activeProject.repoRoot, activeProject.workspaceId, activeProjectTargetKey, pairedMachineFeaturesEnabled, projects.length, registrationAttempt]);

  // A failed registration leaves the runtime gated, so retry when the window
  // regains focus rather than staying empty until the app restarts, while
  // avoiding cancelling in-flight attempts or hammering repeatedly failing hosts.
  const retryRegistration = useCallback((isMachineBack = false) => {
    if (registrationInFlightRef.current) return;
    const { workspaceId, target } = activeProjectRef.current;
    const retryState = registrationRetryStateRef.current?.workspaceId === workspaceId ? registrationRetryStateRef.current : null;
    const isPaused = retryState !== null && retryState.failures >= 2 &&
      Date.now() - retryState.lastFailedAt < registrationCooldownMs(retryState.failures);
    if (registeredProjectIdRef.current !== null) {
      // The project is open and only its listing failed.
      if (failedListingRef.current !== workspaceId) return;
      if (target?.kind === "pairedDaemon" && retryState?.dismissed && !isMachineBack) return;
      // A machine that has done something else since is worth asking at once.
      const hasSucceededSince = target?.kind === "ssh" &&
        machineSuccessCount(sshMachineKey(target.hostId)) !== retryState?.successCount;
      if (!isPaused || isMachineBack || hasSucceededSince) void refreshWorktreesRef.current({ allowCreate: false });
      return;
    }
    if ((!isMachineBack && isPaused) || retryState?.dismissed) return;
    setRegistrationAttempt((attempt) => attempt + 1);
  }, []);
  useEffect(() => {
    const onFocus = () => retryRegistration();
    window.addEventListener("focus", onFocus);
    return () => window.removeEventListener("focus", onFocus);
  }, [retryRegistration]);

  // Nothing announces that an SSH machine or the local background service is back, so one that did
  // not answer is asked again automatically after a capped backoff.
  useEffect(() => {
    if (registrationError?.workspaceId !== activeProject.workspaceId) return;
    const isSshUnreachable =
      activeProject.target?.kind === "ssh" && isMachineUnreachable(registrationError);
    const isLocalDaemonReconnecting =
      activeProject.target?.kind !== "ssh" &&
      activeProject.target?.kind !== "pairedDaemon" &&
      isDaemonReconnectingCode(registrationError.code);
    if (!isSshUnreachable && !isLocalDaemonReconnecting) return;
    const failures = registrationRetryStateRef.current?.failures ?? 1;
    const delayMs = isLocalDaemonReconnecting
      ? daemonReconnectDelayMs(failures)
      : registrationCooldownMs(failures);
    const timer = setTimeout(() => retryRegistration(isLocalDaemonReconnecting), delayMs);
    return () => clearTimeout(timer);
  }, [activeProject.target?.kind, activeProject.workspaceId, registrationError, retryRegistration]);

  // A pane or another project of the same SSH machine can notice its return first.
  useEffect(() => {
    const stopWatching = watchSshPaneContact(() => projectsRef.current, listWorktrees);
    const stopReturned = onMachineReturned((key) => {
      const { target } = activeProjectRef.current;
      if (target?.kind === "ssh" && sshMachineKey(target.hostId) === key) retryRegistration(true);
    });
    return () => { stopWatching(); stopReturned(); };
  }, [retryRegistration]);

  // A paired machine's return is announced: list its project again if the last listing failed.
  const activePairedHostId = activeProject.target?.kind === "pairedDaemon" ? activeProject.target.hostId : "";
  const pairedReachability = usePairedHostReachability(activePairedHostId).entry?.state;
  const pairedReturnRef = useRef({ hostId: "", online: false, returned: false });
  useEffect(() => {
    if (pairedReturnRef.current.hostId !== activePairedHostId) {
      pairedReturnRef.current = { hostId: activePairedHostId, online: false, returned: false };
    }
    const seen = pairedReturnRef.current;
    if (pairedReachability === "offline") {
      seen.online = false;
      seen.returned = false;
    } else if (pairedReachability === "online" && !seen.online) {
      seen.online = true;
      seen.returned = true;
    }
    const workspaceId = activeProject.workspaceId;
    if (!seen.returned || registrationError?.workspaceId !== workspaceId) return;
    seen.returned = false;
    void refreshWorktreesRef.current({ allowCreate: false }).then(() => {
      // That may have joined a listing sent before the machine was back.
      if (failedListingRef.current !== workspaceId || activeProjectRef.current.workspaceId !== workspaceId) return;
      void refreshWorktreesRef.current({ allowCreate: false });
    });
  }, [activePairedHostId, activeProject.workspaceId, pairedReachability, registrationError]);

  // An unreachable machine can take the whole time limit to fail, so the wait is explained earlier.
  const connectingToMachine = registeredProjectId !== activeProject.workspaceId &&
    (activeProject.target?.kind === "ssh" || (activeProject.target?.kind === "pairedDaemon" && pairedMachineFeaturesEnabled));
  // Before paint, so that a restored pane never looks live while its machine has yet to answer.
  useLayoutEffect(() => {
    if (connectingToMachine && activePairedHostId) noteMachineAsked(activeProject.workspaceId, pairedMachineKey(activePairedHostId));
  }, [activePairedHostId, activeProject.workspaceId, connectingToMachine]);
  useEffect(() => {
    if (!connectingToMachine) return;
    let timer: ReturnType<typeof setTimeout> | undefined;
    // A repeated attempt follows a failure the user already read about.
    if (registrationRetryStateRef.current?.workspaceId === activeProject.workspaceId) setSlowConnect(true);
    else timer = setTimeout(() => setSlowConnect(true), SLOW_CONNECT_NOTICE_MS);
    return () => {
      clearTimeout(timer);
      setSlowConnect(false);
    };
  }, [activeProject.workspaceId, connectingToMachine, registrationAttempt]);

  const restoreWorkspaceAndReconnect = useCallback(
    (restoredState: WorkspaceState) => {
      const stateBeforeRestore = stateRef.current;
      lastRestoredSessionsRef.current = restoredState.sessions;
      restoreWorkspace(restoredState);

      const deadSessions = Object.values(restoredState.sessions).filter(
        (session) =>
          (session.backendSessionId === null || isStandbyBackendSessionId(session.backendSessionId)) &&
          // The owning daemon restores these panes itself.
          !isOwnerManagedPane(session) &&
          ((!isRemoteWorkspaceId(session.workspaceId) && !isPairedWorkspaceId(session.workspaceId)) ||
            // A remote pane whose backend was confirmed gone resumes its agent like a local one.
            session.backendUnavailableReason === REMOTE_SESSION_GONE_REASON),
      );

      const shellRecoverySessionIds: string[] = [];
      let hasResumableAgents = false;
      for (const session of deadSessions) {
        const isAgent = Boolean(session.agentType || session.providerSession || session.agentSessionId);
        // `idle` is what every restored session carries (`deserializeWorkspaceState` writes it
        // unconditionally), so counting it as recovery history made this always true and the
        // eager and activeOnly policies never respawned a shell after a reboot: the panes stayed
        // exited with no process and no sleeping flag for the lazy path to wake.
        const hasRetainedRecoveryProvenance = Boolean(
          session.recoveryKey ||
          session.remoteConnectionState === "reconnecting" ||
          (session.reconnectLifecycle != null && session.reconnectLifecycle !== "idle") ||
          session.recoveryToken != null ||
          session.backendUnavailableReason != null
        );
        if (!isAgent) {
          // Only eagerly spawn fallback shells for null backendSessionIds, not standby sessions
          if (!recoveredFromHmr && session.backendSessionId === null && !hasRetainedRecoveryProvenance &&
              !isRemoteWorkspaceId(session.workspaceId) && !isPairedWorkspaceId(session.workspaceId)) {
            shellRecoverySessionIds.push(session.id);
          }
        } else {
          const affordance = getAgentReconnectAffordance(session, restoredState.sessions);
          if (affordance.canReconnect) {
            hasResumableAgents = true;
          } else if (!recoveredFromHmr && session.backendSessionId === null && !hasRetainedRecoveryProvenance) {
            shellRecoverySessionIds.push(session.id);
          }
        }
      }

      if (shellRecoverySessionIds.length > 0) {
        setPendingBackendRecovery({
          workspaceId: activeProjectRef.current.workspaceId,
          sessionIds: shellRecoverySessionIds,
        });
      }
      if (hasResumableAgents) {
        setPendingAgentAutoResume({
          workspaceId: activeProjectRef.current.workspaceId,
          state: restoredState,
          stateBeforeRestore,
        });
      }
    },
    [recoveredFromHmr, restoreWorkspace],
  );

  // Initial session restore on startup & HMR recovery managed by coordinator.
  const workspaceRestoreStatus = useWorkspaceRestore({
    workspaceId: activeProject.workspaceId,
    recoveredFromHmr,
    restoreWorkspace: restoreWorkspaceAndReconnect,
    reconcileLocalSessions: () => wakeLocalSessionRecovery(activeProject.workspaceId),
    enabled: registeredProjectId === activeProject.workspaceId,
  });

  useEffect(() => {
    if (registeredProjectId !== activeProject.workspaceId || pendingBackendRecovery === null) return;
    setPendingBackendRecovery(null);
    // Recovery targets sessions of the project that was restored; after a
    // switch those IDs belong to another workspace and must not be respawned.
    if (pendingBackendRecovery.workspaceId !== activeProject.workspaceId) return;
    if (pendingBackendRecovery.sessionIds.length === 0) return;
    void ensureSessionBackends?.(pendingBackendRecovery.sessionIds)?.catch(reportRuntimeError);
  }, [activeProject.workspaceId, ensureSessionBackends, pendingBackendRecovery, registeredProjectId, reportRuntimeError]);

  const saveChainRef = useRef<Promise<void>>(Promise.resolve());
  const cachedLoadedSessionRef = useRef<PersistedWorkspaceSession | null>(null);
  // Fingerprint of the last document that reached disk; an identical save is skipped.
  const lastSavedSessionFingerprintRef = useRef<string | null>(null);
  // Inactive workspaces already confirmed to hold a daemon layout at revision > 0.
  const publishedLayoutWorkspaceIdsRef = useRef<Set<string>>(new Set());
  const publishedLayoutDaemonEpochRef = useRef<string | null>(null);
  const persistSessionStrict = useCallback((workspaceId: string, repoRoot: string, currentState: WorkspaceState, current?: () => boolean) => {
    return enqueueStrictPersistence(saveChainRef, async () => {
        if (current && !current()) throw new Error("Recovery admission cancelled");
        let existing = cachedLoadedSessionRef.current;
        if (!existing) {
          // Saving over a file that could not be read would drop every other project's layout.
          existing = await loadSession().catch((error: unknown) => {
            toast.error("The saved layout could not be read, so changes are not being saved yet.", { id: "session-unread" });
            throw error;
          });
        }
        const session = withPublished(serializeWorkspaceState(
          workspaceId,
          repoRoot,
          currentState,
          existing,
          projectsRef.current.find((project) => project.workspaceId === workspaceId),
        ));
        if (current && !current()) throw new Error("Recovery admission cancelled");
        cachedLoadedSessionRef.current = session;
        const fingerprint = persistedSessionFingerprint(session);
        if (fingerprint === lastSavedSessionFingerprintRef.current) return;
        await saveSession(session);
        lastSavedSessionFingerprintRef.current = fingerprint;
        // Layout sync: workspaces this window is not showing still have to reach the daemon, or
        // a paired client could never sync them (it never publishes over revision 0).
        if (isNativeRuntime && isPrimary) {
          // A new local daemon epoch means the daemon may have restarted with fresh revision-0
          // layouts, so re-check inactive workspaces once for the new epoch.
          const activeEpoch = Object.values(currentState.sessions).find(
            (candidate) => candidate.daemonEpoch,
          )?.daemonEpoch ?? null;
          if (activeEpoch && activeEpoch !== publishedLayoutDaemonEpochRef.current) {
            if (publishedLayoutDaemonEpochRef.current !== null) {
              publishedLayoutWorkspaceIdsRef.current.clear();
            }
            publishedLayoutDaemonEpochRef.current = activeEpoch;
          }
          void publishPersistedLayouts(
            Object.values(session.workspaces),
            layoutSyncHostTransport,
            activeProjectRef.current?.workspaceId ?? null,
            { confirmedPublished: publishedLayoutWorkspaceIdsRef.current },
          ).catch((error) => console.error("Layout sync publish failed:", error));
        }
    });
  }, [isNativeRuntime, isPrimary]);
  useEffect(() => {
    setLocalRecoveryPersistence((workspaceId, snapshot, current) => {
      const project = projectsRef.current.find((candidate) => candidate.workspaceId === workspaceId);
      if (!project) return Promise.reject(new Error("Recovery workspace is unavailable"));
      return persistSessionStrict(workspaceId, project.repoRoot, snapshot, current);
    });
  }, [persistSessionStrict]);
  const persistSession = useCallback((workspaceId: string, repoRoot: string, currentState: WorkspaceState) => {
    return persistSessionStrict(workspaceId, repoRoot, currentState).catch((error) => {
      console.error("Failed to save workspace session:", error);
    });
  }, [persistSessionStrict]);

  // Layout sync: after a local layout change the host publishes it (300ms debounce) and every
  // window long-polls for remote changes. A remote document only reshapes this view.
  const pairedLayoutAdapterForSync = usePairedLayoutAdapter(activeProject);
  const targetHostPlatform = useTargetHostPlatform(activeProject);
  useLayoutSync({
    project: activeProject,
    projects,
    state,
    getState: () => stateRef.current,
    dispatch: dispatchWorkspaceAction,
    adapter: pairedLayoutAdapterForSync,
    enabled: isNativeRuntime
      && registeredProjectId === activeProject.workspaceId
      && workspaceRestoreStatus === "restored"
      && (activeProject.target?.kind !== "pairedDaemon" || pairedMachineFeaturesEnabled),
    onError: (error) => console.error("Layout sync failed:", error),
  });
  useUnsavedPanes({
    project: activeProject,
    state,
    getState: () => stateRef.current,
    dispatch: dispatchWorkspaceAction,
    adapter: pairedLayoutAdapterForSync,
    enabled: isNativeRuntime
      && registeredProjectId === activeProject.workspaceId
      && workspaceRestoreStatus === "restored"
      && (activeProject.target?.kind !== "pairedDaemon" || pairedMachineFeaturesEnabled),
  });

  useEffect(() => {
    setLocalSplitPersistence((owner) => {
      const project = projectsRef.current.find((candidate) => candidate.workspaceId === owner.workspaceId);
      const snapshot = getWorkspaceSnapshot(owner.workspaceId);
      if (!project || !snapshot) return Promise.reject(new Error("Split persistence owner is unavailable"));
      return persistSessionStrict(owner.workspaceId, project.repoRoot, {
        ...snapshot, sessions: { ...snapshot.sessions, [owner.id]: owner },
      });
    });
    return () => setLocalSplitPersistence(undefined);
  }, [persistSessionStrict]);

  const inFlightAgentReconnectsRef = useRef(new Map<string, Promise<unknown>>());

  const runCoalescedAgentReconnect = useCallback(
    (workspaceId: string, sessionId: string, run: () => Promise<unknown>): Promise<unknown> => {
      const key = `${workspaceId}\u0000${sessionId}`;
      const existing = inFlightAgentReconnectsRef.current.get(key);
      if (existing) return existing;
      const promise = Promise.resolve()
        .then(run)
        .finally(() => {
          if (inFlightAgentReconnectsRef.current.get(key) === promise) {
            inFlightAgentReconnectsRef.current.delete(key);
          }
        });
      inFlightAgentReconnectsRef.current.set(key, promise);
      return promise;
    },
    [],
  );

  const handleReconnectAgentSession = useCallback(
    (sessionId: string, options?: { silent?: boolean }) => {
      const ownerWorkspaceId = activeProject.workspaceId;
      const ownerRepoRoot = activeProject.repoRoot;
      const owner = createOwnedWorkspaceAccess(ownerWorkspaceId, {
        isMounted: () => (stateRef.current.workspaceId ?? activeProjectRef.current.workspaceId) === ownerWorkspaceId,
        getState: () => stateRef.current,
        dispatch: dispatchWorkspaceAction,
      });
      const currentSession = owner.getState()?.sessions[sessionId];
      if (
        currentSession &&
        currentSession.backendSessionId &&
        !isStandbyBackendSessionId(currentSession.backendSessionId) &&
        currentSession.lifecycle === "running"
      ) {
        return Promise.resolve(undefined);
      }
      return runCoalescedAgentReconnect(ownerWorkspaceId, sessionId, () =>
        reconnectAgentSession(
          sessionId,
          createAppReconnectDependencies({
            getSessions: () => {
              const current = owner.getState()?.sessions ?? {};
              if (current[sessionId]) return current;
              return { ...lastRestoredSessionsRef.current, ...current };
            },
            dispatch: owner.dispatch,
            persist: async (result, localSession) => {
              const current = owner.getState();
              if (!current) throw new Error("Reconnect workspace is unavailable");
              const nextState = workspaceReducer(current, {
                type: "REBIND_SESSION_BACKEND",
                sessionId: localSession.id,
                backendSessionId: result.sessionId,
                cwd: result.session.cwd ?? localSession.cwd,
                daemonEpoch: result.daemonEpoch,
                incarnation: result.session.incarnation ?? null,
                clearAgent: false,
              });
              await persistSessionStrict(ownerWorkspaceId, ownerRepoRoot, nextState);
            },
          }),
        ),
      ).catch((error) => {
        const isRemote = isPairedWorkspaceId(ownerWorkspaceId) || isRemoteWorkspaceId(ownerWorkspaceId);
        // A role conversation only its hub resumes: the pane itself says what to do instead.
        const hubOnly = toIpcError(error).code === LAUNCH_PROFILE_HUB_ONLY;
        if (!options?.silent && !hubOnly && !(isRemote && isTransientRemoteReconnectError(error))) {
          reportRuntimeError(error);
        }
        throw error;
      });
    },
    [activeProject.repoRoot, activeProject.workspaceId, dispatchWorkspaceAction, persistSessionStrict, reportRuntimeError, runCoalescedAgentReconnect],
  );

  // Set below, once the callbacks exist, and read through a ref because a press outlives their renewal.
  const pressAccessRef = useRef<{
    refresh: Parameters<typeof createTakeoverPresses>[0]["refresh"];
    workspaceStateFor: (workspaceId: string) => WorkspaceState | null;
  } | null>(null);
  const takeoverPresses = useMemo(() => createTakeoverPresses({
    getSession: (workspaceId, sessionId) => pressAccessRef.current?.workspaceStateFor(workspaceId)?.sessions[sessionId],
    isShown: (workspaceId, sessionId) => {
      const current = stateRef.current;
      return (current.workspaceId ?? activeProjectRef.current.workspaceId) === workspaceId &&
        activityModeRef.current === "worktrees" && !activeRemoteHostRef.current && isSessionShown(current, sessionId);
    },
    refresh: (sessionId, takeover, onResult) =>
      pressAccessRef.current?.refresh(sessionId, takeover, onResult) ?? (() => {}),
  }), [stateRef]);

  const handleOpenNewShell = useCallback(
    (sessionId: string, options?: { startNew?: boolean }) => {
      takeoverPresses.drop(activeProject.workspaceId, sessionId);
      const session = stateRef.current.sessions[sessionId];
      const isAgent = Boolean(
        session?.agentType ||
        session?.providerSession ||
        stateRef.current.activityBySessionId?.[sessionId]?.isAgent
      );
      if (session?.agentType) {
        dispatchWorkspaceAction({ type: "RESET_AGENT_STATE", sessionId });
      }
      return replaceExitedShellSession(sessionId, {
        getSessions: () => stateRef.current.sessions,
        dispatch: dispatchWorkspaceAction,
        // The person was told that the pane's terminal is stopped and chose a new shell.
        adopt: options?.startNew ? undefined : (pane, claim) => adoptUnshownTerminal(pane, {
          worktreePaths: stateRef.current.worktrees.map((worktree) => worktree.path),
          at: Object.entries(stateRef.current.layout.layoutsByTabId).flatMap(([tabId, tab]) =>
            Object.entries(tab.sessionIdsByLeafId).flatMap(([leafId, id]) => (id === sessionId ? [{ tabId, leafId }] : [])))[0],
          getSessions: () => stateRef.current.sessions,
          claim,
        }),
        // Restart reuses the mounted pane, so its measured viewport sizes the new PTY.
        spawn: async (request, options) => {
          const grid = await measureInitialGeometry({ kind: "session", sessionId }).catch(() => null);
          return spawnTerminalDetailed({ ...request, ...initialGridFields(grid) }, options);
        },
        persist: async (result, localSession) => {
          const current = stateRef.current;
          const nextState = workspaceReducer(current, {
            type: "REBIND_SESSION_BACKEND",
            sessionId: localSession.id,
            backendSessionId: result.sessionId,
            cwd: result.session.cwd ?? localSession.cwd,
            daemonEpoch: result.daemonEpoch,
            incarnation: result.session.incarnation ?? null,
            clearAgent: isAgent,
          });
          await persistSessionStrict(activeProject.workspaceId, activeProject.repoRoot, nextState);
        },
      }, { clearAgent: isAgent, allowSshEscape: true }).then(() => undefined);
    },
    [activeProject.repoRoot, activeProject.workspaceId, dispatchWorkspaceAction, persistSessionStrict, takeoverPresses],
  );

  /**
   * Start the pane's process over, keeping the pane, its tab and its local session id.
   *
   * A plain shell restarts immediately. An agent pane asks first, because restarting it destroys
   * the running conversation: the dialog offers resuming that provider session or a plain shell.
   */
  const runPaneRestart = useCallback(
    (sessionId: string, startup?: SpawnTerminalRequest["startup"], dropAgent?: boolean) => {
      takeoverPresses.drop(activeProject.workspaceId, sessionId);
      const session = stateRef.current.sessions[sessionId];
      // An agent pane keeps its identity only when the restart continues its conversation; a
      // plain-shell restart is destructive and the dialog has already said so.
      const clearAgent = Boolean(session?.agentType && (dropAgent === true || !startup));
      if (clearAgent) dispatchWorkspaceAction({ type: "RESET_AGENT_STATE", sessionId });
      return restartPaneSession(
        sessionId,
        {
          getSessions: () => stateRef.current.sessions,
          dispatch: dispatchWorkspaceAction,
          // The pane stays mounted through a restart, so its measured viewport sizes the new PTY.
          spawn: async (request, options) => {
            const grid = await measureInitialGeometry({ kind: "session", sessionId }).catch(() => null);
            return spawnTerminalDetailed({ ...request, ...initialGridFields(grid) }, options);
          },
          persist: async (result, localSession) => {
            const current = stateRef.current;
            const nextState = workspaceReducer(current, {
              type: "REBIND_SESSION_BACKEND",
              sessionId: localSession.id,
              backendSessionId: result.sessionId,
              cwd: result.session.cwd ?? localSession.cwd,
              daemonEpoch: result.daemonEpoch,
              incarnation: result.session.incarnation ?? null,
              clearAgent,
            });
            await persistSessionStrict(activeProject.workspaceId, activeProject.repoRoot, nextState);
          },
        },
        { clearAgent, startup: startup ?? undefined },
      ).then(() => undefined).catch((error) => {
        // A pane with no process reports the failure as its own state (the reducer ignores a bound one).
        dispatchWorkspaceAction({
          type: "SESSION_BACKEND_UNAVAILABLE",
          sessionId,
          backendSessionId: null,
          spawnFailed: true,
          reason: spawnFailureReason(toIpcError(error)),
        });
        throw error;
      });
    },
    [activeProject.repoRoot, activeProject.workspaceId, dispatchWorkspaceAction, persistSessionStrict, takeoverPresses],
  );

  const restartInFlightRef = useRef<Set<string>>(new Set());

  const handleRestartPane = useCallback(
    async (sessionId: string) => {
      if (restartInFlightRef.current.has(sessionId)) return;
      restartInFlightRef.current.add(sessionId);
      try {
        const initialSession = stateRef.current.sessions[sessionId];
        if (!initialSession) return await runPaneRestart(sessionId);
        let resolvedSession = initialSession;
        const backendSessionId = initialSession.backendSessionId;
        if (backendSessionId && !isStandbyBackendSessionId(backendSessionId)) {
          // Ask the daemon for its live view before deciding whether this pane is running an agent
          // or can be resumed: frontend React state may have missed a push event or still hold an
          // agent label after the agent exited back to a plain shell.
          const described = await tauriApi.describeTerminal(backendSessionId).catch(() => null);
          const latestAfterDescribe = stateRef.current.sessions[sessionId];
          if (!latestAfterDescribe || latestAfterDescribe.backendSessionId !== backendSessionId) return;
          resolvedSession = latestAfterDescribe;
          if (described) {
            if (described.running && described.agentReleased === true) {
              resolvedSession = {
                ...resolvedSession,
                agentType: null,
                agentSessionId: null,
                providerSession: null,
              };
              if (latestAfterDescribe.agentType || latestAfterDescribe.providerSession || latestAfterDescribe.agentSessionId) {
                dispatchWorkspaceAction({
                  type: "APPLY_PROVIDER_SESSION",
                  sessionId,
                  providerSession: null,
                  agentType: null,
                  authoritative: true,
                });
              }
            } else if (described.agentType || described.providerSession) {
              const agentReplaced = Boolean(
                described.agentType
                && resolvedSession.agentType
                && isAgentReplacement(resolvedSession.agentType, described.agentType),
              );
              const nextAgentType = agentReplaced
                ? described.agentType
                : (described.agentType ?? resolvedSession.agentType);
              const nextProviderSession = described.providerSession
                ?? (agentReplaced ? null : resolvedSession.providerSession);
              resolvedSession = {
                ...resolvedSession,
                ...(nextAgentType !== undefined ? { agentType: nextAgentType } : {}),
                ...(nextProviderSession !== undefined ? { providerSession: nextProviderSession } : {}),
                ...(agentReplaced && !described.providerSession ? { agentSessionId: null } : {}),
              };
              dispatchWorkspaceAction({
                type: "APPLY_PROVIDER_SESSION",
                sessionId,
                providerSession: nextProviderSession ?? null,
                ...(nextAgentType !== undefined ? { agentType: nextAgentType } : {}),
                authoritative: true,
              });
            }
          }
          // If the pane is running a resumable agent whose conversation has not been recorded yet,
          // run a live on-demand process discovery before falling back to a destructive-only dialog.
          if (!extractNormalizedProviderSession(resolvedSession) && !(described?.running && described.agentReleased === true)) {
            const candidateAgent = (
              resolvedSession.agentType ?? stateRef.current.activityBySessionId?.[sessionId]?.agentType
            )?.trim();
            const normalizedAgent = candidateAgent?.toLowerCase() ?? "";
            if (
              candidateAgent
              && PROVIDER_SESSION_PROBE_AGENTS.includes(normalizedAgent)
              && !isPairedWorkspaceId(resolvedSession.workspaceId)
            ) {
              const discoveryAgent = normalizedAgent === "cursor-agent" ? "cursor" : normalizedAgent;
              const discoveredId = await tauriApi
                .discoverAgentProviderSession(backendSessionId, discoveryAgent)
                .catch(() => null);
              const latestAfterDiscover = stateRef.current.sessions[sessionId];
              if (!latestAfterDiscover || latestAfterDiscover.backendSessionId !== backendSessionId) return;
              // Re-base onto the latest store snapshot while keeping daemon-resolved agent identity
              // and never inheriting a different agent family's providerSession.
              const latestDiffersFamily = Boolean(
                resolvedSession.agentType
                && latestAfterDiscover.agentType
                && isAgentReplacement(latestAfterDiscover.agentType, resolvedSession.agentType),
              );
              resolvedSession = {
                ...latestAfterDiscover,
                agentType: resolvedSession.agentType ?? latestAfterDiscover.agentType,
                providerSession: resolvedSession.providerSession
                  ?? (latestDiffersFamily ? null : latestAfterDiscover.providerSession),
                ...(resolvedSession.agentSessionId === null || latestDiffersFamily ? { agentSessionId: null } : {}),
              };
              if (discoveredId) {
                const discoveredProvider = { key: "session_id" as const, id: discoveredId };
                resolvedSession = {
                  ...resolvedSession,
                  agentType: resolvedSession.agentType ?? candidateAgent,
                  providerSession: discoveredProvider,
                };
                dispatchWorkspaceAction({
                  type: "APPLY_PROVIDER_SESSION",
                  sessionId,
                  providerSession: discoveredProvider,
                  agentType: resolvedSession.agentType ?? candidateAgent,
                  ...(latestDiffersFamily ? { authoritative: true } : {}),
                });
              }
            }
          }
        }
        // Restart replaces this pane's process, so its own conversation is resumable even while it
        // is live: the exit-state continuation aside only covers opening a *second* pane.
        const inPlace = getInPlaceRestartStartup(resolvedSession);
        // A pane whose backend is already gone (remote or paired included) restarts on the existing
        // continuation path; resuming that same conversation still beats dropping the agent.
        const continuation = !inPlace
          ? getContinuationAffordance(resolvedSession, {
              sessions: Object.values(stateRef.current.sessions),
              activityState: stateRef.current.activityBySessionId?.[sessionId]?.state,
              terminalContinueV1: true,
            })
          : null;
        const resumeMode = continuation?.availableModes.includes("resume")
          ? "resume"
          : continuation?.availableModes[0];
        const resumeStartup = inPlace ?? (resumeMode ? continuation?.startup(resumeMode) ?? null : null);
        if (!resolvedSession.agentType && !resumeStartup) {
          return await runPaneRestart(sessionId, undefined, Boolean(initialSession.agentType));
        }
        setRestartPaneRequest({
          sessionId,
          agentName: agentDisplayNameForType(resolvedSession.agentType ?? undefined) ?? resolvedSession.agentType ?? "Agent",
          canResume: resumeStartup !== null,
          resumeStartup,
        });
      } finally {
        restartInFlightRef.current.delete(sessionId);
      }
    },
    [dispatchWorkspaceAction, runPaneRestart],
  );

  const restartFocusedPane = useCallback((targetTabId?: string) => {
    if (!targetTabId && restartPaneRequestRef.current) {
      setRestartPaneRequest(null);
      return;
    }
    if (!targetTabId && pendingCloseRef.current) return;
    if (!targetTabId && (activityModeRef.current === "mail" || activityModeRef.current === "remoteDesktop")) return;
    const current = stateRef.current;
    const tabId = targetTabId ?? current.layout.activeTabId;
    const candidate = tabId ? current.layout.tabs.find((tab) => tab.id === tabId) : undefined;
    const terminalTab = candidate && isTerminalTab(candidate) ? candidate : null;
    if (!terminalTab) return;
    const ownerLayout = current.layout.layoutsByTabId?.[terminalTab.id];
    const activeLeaf =
      ownerLayout?.activeLeafId ?? (ownerLayout?.root ? collectLeafIds(ownerLayout.root)[0] : null);
    const sessionId =
      (activeLeaf && ownerLayout?.sessionIdsByLeafId?.[activeLeaf]) || terminalTab.sessionId;
    if (sessionId) void handleRestartPane(sessionId);
  }, [handleRestartPane]);

  const handleReconnectLocalSession = useCallback(
    async (sessionId: string) => {
      await reconnectLocalSession(sessionId, {
        getSessions: () => stateRef.current.sessions,
        recover: () => wakeLocalSessionRecovery(activeProjectRef.current.workspaceId, sessionId),
        list: listTerminalSessions,
        dispatch: dispatchWorkspaceAction,
        persist: async (session) => {
          const current = stateRef.current;
          const nextState = workspaceReducer(current, {
            type: "REBIND_SESSION_BACKEND",
            sessionId,
            backendSessionId: session.backendSessionId!,
            cwd: session.cwd,
            daemonEpoch: session.daemonEpoch,
            ...(session.incarnation != null ? { incarnation: session.incarnation } : {}),
          });
          const project = activeProjectRef.current;
          if (project) {
            await persistSessionStrict(project.workspaceId, project.repoRoot, nextState).catch((err) => {
              console.error("Failed to persist reconnected session:", err);
            });
          }
        },
        openNewShell: handleOpenNewShell,
      });
    },
    [dispatchWorkspaceAction, handleOpenNewShell, persistSessionStrict],
  );

  // One coalesced retry per SSH owner tuple, shared by every waiter (the Reconnect button and
  // each pane's identity refresh). Waiters hold it through `acquire()`; the retry is cancelled
  // only when the last holder releases, so a pane effect re-running never cancels a reconnect
  // the user is still waiting on.
  const reconnectingSshRef = useRef<Map<string, {
    promise: Promise<import("./lib/types").TerminalRemoteStatus>;
    voidPromise?: Promise<void>;
    acquire: () => () => void;
  }>>(new Map());
  const getOrCreateSshOwnerRetryOperation = useCallback((sessionId: string, takeover = false): {
    promise: Promise<import("./lib/types").TerminalRemoteStatus>;
    voidPromise?: Promise<void>;
    acquire: () => () => void;
  } | null => {
    const session = stateRef.current.sessions[sessionId] ?? lastRestoredSessionsRef.current[sessionId];
    if (!session?.backendSessionId) return null;
    const project = activeProjectRef.current;
    const captured = {
      workspaceId: project?.workspaceId ?? session.workspaceId,
      backendSessionId: session.backendSessionId,
      daemonEpoch: session.daemonEpoch,
      incarnation: session.incarnation,
      recoveryKey: session.recoveryKey,
      recoveryToken: session.recoveryToken,
    };
    const key = JSON.stringify([captured.workspaceId, sessionId, captured.backendSessionId, captured.daemonEpoch,
      captured.incarnation, captured.recoveryKey, captured.recoveryToken, takeover]);
    const existing = reconnectingSshRef.current.get(key);
    if (existing) return existing;
    let unsubscribe: (() => void) | undefined;
    let connectedStatus: import("./lib/types").TerminalRemoteStatus | undefined;
    let retryAdmitted = false;
    let settled = false;
    let cancelled = false;
    let resolveConnected!: (status: import("./lib/types").TerminalRemoteStatus) => void;
    let rejectConnected!: (error: unknown) => void;
    const connected = new Promise<import("./lib/types").TerminalRemoteStatus>((resolve, reject) => {
      resolveConnected = resolve;
      rejectConnected = reject;
    });
    const cancel = () => {
      cancelled = true;
      if (!settled) {
        settled = true;
        unsubscribe?.();
        rejectConnected({ code: "RECOVERY_CANCELLED", message: "SSH recovery was cancelled" });
      }
    };
    const settleIfConnected = () => {
      if (cancelled || settled || !retryAdmitted || !connectedStatus) return;
      const currentProject = activeProjectRef.current;
      const current = stateRef.current.sessions[sessionId] ?? lastRestoredSessionsRef.current[sessionId];
      if (currentProject?.workspaceId !== captured.workspaceId || !current || current.backendSessionId !== captured.backendSessionId ||
          current.daemonEpoch !== captured.daemonEpoch || current.incarnation !== captured.incarnation ||
          current.recoveryKey !== captured.recoveryKey || current.recoveryToken !== captured.recoveryToken) {
        settled = true;
        unsubscribe?.();
        rejectConnected({ code: "RECOVERY_OWNER_CHANGED", message: "SSH recovery owner changed before reconnect completed" });
        return;
      }
      settled = true;
      unsubscribe?.();
      resolveConnected(connectedStatus);
    };
    const refuse = (code: string, message = recoveryReasonCopy(code) ?? "The machine refused this session.") => {
      if (cancelled || settled) return;
      settled = true;
      unsubscribe?.();
      rejectConnected({ code, message });
    };
    const subscriptionReady = onTerminalRemoteStatus((status) => {
      if (status.sessionId !== captured.backendSessionId) return;
      if (retryAdmitted && status.state === "disconnected" && status.failure?.message === "CONTROL_CONFLICT") {
        refuse("CONTROL_CONFLICT");
        return;
      }
      if (takeover && retryAdmitted && status.state === "expired") {
        refuse("SESSION_EXPIRED");
        return;
      }
      if (status.state !== "connected") return;
      connectedStatus = status;
      settleIfConnected();
    }).then((stop) => {
      unsubscribe = stop;
      if (settled) stop();
    });
    void subscriptionReady.then(async () => {
      if (cancelled || settled) return;
      if (takeover) {
        const outcome = await retryPairedSession({
          backendSessionId: captured.backendSessionId,
          daemonEpoch: captured.daemonEpoch ?? "",
          incarnation: captured.incarnation ?? "",
          takeover,
        });
        if (outcome.affirmativeExit) {
          dispatchWorkspaceAction({ type: "REMOTE_SESSION_EXITED", sessionId, backendSessionId: captured.backendSessionId });
          refuse("SESSION_EXPIRED");
          return;
        }
        if (!outcome.admitted) {
          refuse(outcome.blocked ? localRecoveryBlockReason(outcome.blockedCode) : "OWNER_UNAVAILABLE");
          return;
        }
      } else {
        const res = await retryTerminalRemoteSession(captured.backendSessionId);
        if (cancelled || settled) return;
        // The background service has no session it could reconnect. The pane says so itself, or works
        // by now under another session, and a pane that attaches by itself retries: no app-wide notice.
        if (res.type === "remoteSessionError") {
          if (res.failure.kind === "expired") refuse("SESSION_EXPIRED");
          else refuse("SSH_RETRY_REFUSED", SSH_RETRY_REFUSED_COPY);
          return;
        }
        if (res.type !== "retryRemoteSessionOk") throw { code: "INVALID_RESPONSE", message: SSH_RETRY_REFUSED_COPY };
      }
      if (cancelled || settled) return;
      retryAdmitted = true;
      settleIfConnected();
      if (cancelled || settled || connectedStatus) return;
      // A daemon retry on an already-connected session is a no-op that emits no status event
      // (remote.rs retry returns early), so read the current status once instead of waiting forever.
      // A failed read is not a failed retry: keep waiting for the stream event as before.
      let current: import("./lib/types").RemoteSessionStatusResponse | null = null;
      try {
        current = await getTerminalRemoteStatus(captured.backendSessionId);
      } catch (error) {
        console.warn("SSH status read after retry failed; waiting for status event", error);
      }
      const observed = current?.details ?? current?.paired;
      if (observed?.state === "disconnected" && observed.failure?.message === "CONTROL_CONFLICT") refuse("CONTROL_CONFLICT");
      if (takeover && observed?.state === "expired") {
        const paired = current?.paired;
        if (paired && endedForGood(paired)) {
          dispatchWorkspaceAction({ type: "REMOTE_SESSION_GONE", sessionId, backendSessionId: captured.backendSessionId, endRecorded: true });
        } else if (!paired?.replacement && !observed.failure) {
          dispatchWorkspaceAction({ type: "REMOTE_SESSION_EXITED", sessionId, backendSessionId: captured.backendSessionId });
        } else if (paired && !paired.replacement) {
          dispatchWorkspaceAction({ type: "SESSION_REMOTE_STATUS", status: pairedRecoveryStatus(captured.backendSessionId, paired) });
        }
        refuse("SESSION_EXPIRED");
      }
      if (cancelled || settled || connectedStatus || observed?.state !== "connected") return;
      connectedStatus = {
        sessionId: captured.backendSessionId,
        state: "connected",
        generation: observed.generation,
        failure: observed.failure,
        replayGap: current?.details?.replayGap ?? null,
      };
      settleIfConnected();
    }).catch((error) => {
      if (!cancelled && !settled) {
        settled = true;
        unsubscribe?.();
        rejectConnected(error);
      }
      reportRuntimeError(error);
    });
    const task = connected;
    let holders = 0;
    const acquire = () => {
      holders += 1;
      let released = false;
      return () => {
        if (released) return;
        released = true;
        holders -= 1;
        if (holders === 0) cancel();
      };
    };
    const operation: {
      promise: Promise<import("./lib/types").TerminalRemoteStatus>;
      voidPromise?: Promise<void>;
      acquire: () => () => void;
    } = { promise: task, acquire };
    reconnectingSshRef.current.set(key, operation);
    void task.finally(() => {
      if (reconnectingSshRef.current.get(key) === operation) reconnectingSshRef.current.delete(key);
    }).catch(() => undefined);
    return operation;
  }, [dispatchWorkspaceAction, reportRuntimeError]);

  const handleReconnectSshSession = useCallback(
    (sessionId: string) => {
      const op = getOrCreateSshOwnerRetryOperation(sessionId);
      if (!op) return Promise.reject({ code: "SESSION_NOT_FOUND", message: "Retained SSH backend is unavailable" });
      // The button holds the retry until it settles; it never cancels it.
      const release = op.acquire();
      void op.promise.then(release, release);
      op.voidPromise ??= op.promise.then(() => undefined);
      return op.voidPromise;
    },
    [getOrCreateSshOwnerRetryOperation],
  );

  // Only the mounted project has a live reducer; every other project lives in its snapshot. These
  // route reads and writes to whichever of the two owns the project right now, so recovery can run
  // for a project that is not on screen and keep working if the user switches to it mid-flight.
  const ownedWorkspaceAccess = useCallback((workspaceId: string) => createOwnedWorkspaceAccess(workspaceId, {
    isMounted: () => (stateRef.current.workspaceId ?? activeProjectRef.current.workspaceId) === workspaceId,
    getState: () => stateRef.current,
    dispatch: dispatchWorkspaceAction,
  }), [dispatchWorkspaceAction]);
  const workspaceStateFor = useCallback(
    (workspaceId: string): WorkspaceState | null => ownedWorkspaceAccess(workspaceId).getState(),
    [ownedWorkspaceAccess],
  );
  const dispatchToWorkspace = useCallback(
    (workspaceId: string, action: WorkspaceAction) => ownedWorkspaceAccess(workspaceId).dispatch(action),
    [ownedWorkspaceAccess],
  );

  const refreshSessionIdentity = useCallback(
    (
      sessionId: string,
      onResult: (result: LocalRecoveryAdmissionResult) => void,
      /** A project other than the mounted one; only paired recovery supports it. */
      targetWorkspaceId?: string,
      /** The user pressed "Use here": one attach that displaces the pane's holder. Never without a press. */
      takeover = false,
    ): (() => void) => {
      const project = targetWorkspaceId
        ? projectsRef.current.find((candidate) => candidate.workspaceId === targetWorkspaceId)
        : activeProjectRef.current;
      if (!project) {
        onResult({ kind: "cancelled" }); return () => {};
      }
      const sessionsOf = () => workspaceStateFor(project.workspaceId)?.sessions ?? {};
      const session = sessionsOf()[sessionId] ?? lastRestoredSessionsRef.current[sessionId];

      if (project.target?.kind === "pairedDaemon" || isPairedWorkspaceId(project.workspaceId)) {
        if (!session?.backendSessionId) {
          onResult({ kind: "cancelled" });
          return () => {};
        }
        if (project.target?.kind === "pairedDaemon" && isUnadoptedPane(session)) {
          return retryUnadoptedPane(
            { getState: workspaceStateFor, dispatch: dispatchToWorkspace },
            project.target.hostId, () => projectsRef.current, session, onResult,
          );
        }
        const captured = {
          workspaceId: project.workspaceId,
          backendSessionId: session.backendSessionId,
          daemonEpoch: session.daemonEpoch ?? null,
          incarnation: session.incarnation ?? null,
          recoveryKey: session.recoveryKey,
          recoveryToken: session.recoveryToken,
          remoteGeneration: typeof session.remoteGeneration === "number" ? session.remoteGeneration : null,
        };
        let live = true;
        let settled = false;
        let unlistenFn: (() => void) | undefined;
        let timer: ReturnType<typeof setTimeout> | null = null;

        const stopListening = () => {
          if (unlistenFn) {
            unlistenFn();
            unlistenFn = undefined;
          }
        };

        const cleanup = () => {
          if (timer != null) {
            clearTimeout(timer);
            timer = null;
          }
          stopListening();
        };

        const checkCurrent = () => {
          const current = sessionsOf()[sessionId] ?? lastRestoredSessionsRef.current[sessionId];
          return (
            projectsRef.current.some((candidate) => candidate.workspaceId === captured.workspaceId) &&
            current?.backendSessionId === captured.backendSessionId &&
            (current?.daemonEpoch ?? null) === captured.daemonEpoch &&
            (current?.incarnation ?? null) === captured.incarnation &&
            current?.recoveryKey === captured.recoveryKey &&
            current?.recoveryToken === captured.recoveryToken
          );
        };

        const settle = (result: LocalRecoveryAdmissionResult) => {
          if (!live || settled) return;
          settled = true;
          cleanup();
          onResult(result);
        };

        onResult({ kind: "pending" });
        let retryAdmitted = false;
        let pendingStatus: import("./lib/types").TerminalRemoteStatus | undefined;
        let admissionIdentity: import("./lib/types").PairedSessionActorIdentity | null = null;

        // The owner may have restored this pane under another id, so it decides whether it is lost.
        const settleLoss = (status: import("./lib/types").TerminalRemoteStatus | undefined, settlePane = settleLostPairedPane) => {
          const descriptor = status?.descriptor;
          const target = descriptor && "hostId" in descriptor ? descriptor.target : null;
          const outcome = settlePane(
            { getState: workspaceStateFor, dispatch: dispatchToWorkspace },
            project,
            {
              sessionId,
              backendSessionId: captured.backendSessionId,
              owner: target && "machineId" in target ? target : null,
            },
          );
          if (outcome === "lost") {
            settle({ kind: "exited" });
            return;
          }
          void outcome.then((answer) => settle(
            answer === "lost" ? { kind: "exited" } : answer === "rebound" ? { kind: "rebound" } : { kind: "cancelled" },
          ));
        };

        const handleStatus = (status: import("./lib/types").TerminalRemoteStatus) => {
          if (!live || settled) return;
          if (status.sessionId !== captured.backendSessionId) return;
          if (!checkCurrent()) {
            const latest = sessionsOf()[sessionId];
            if (
              latest &&
              ((isStandbyBackendSessionId(latest.backendSessionId) &&
                latest.backendUnavailableReason === REMOTE_SESSION_GONE_REASON) ||
                (latest.lifecycle === "exited" && latest.backendSessionId === null))
            ) {
              settle({ kind: "exited" });
            }
            return;
          }
          const failureMessage = status.failure?.message ?? null;
          const isGoneStatus = isRemoteSessionGoneCode(failureMessage);
          const isCleanExitStatus = status.state === "expired" && !failureMessage;
          const controllerlessTerminal = status.generation === 0 && (isGoneStatus || isCleanExitStatus);
          if (!Number.isSafeInteger(status.generation) || status.generation < 0 ||
              (!controllerlessTerminal && status.generation < (captured.remoteGeneration ?? 0))) return;
          const descriptor = status.descriptor;
          const pairedDescriptor = descriptor && "hostId" in descriptor ? descriptor : null;
          const target = pairedDescriptor?.target;
          const expectedTarget = project.target;
          if (expectedTarget?.kind !== "pairedDaemon") {
            return;
          }
          if (!pairedDescriptor || !target || !("machineId" in target) ||
              !captured.daemonEpoch || !captured.incarnation ||
              pairedDescriptor.backendSessionId !== captured.backendSessionId ||
              pairedDescriptor.incarnation !== captured.incarnation || pairedDescriptor.daemonEpoch !== captured.daemonEpoch ||
              pairedDescriptor.hostId !== expectedTarget.hostId || target.machineId !== pairedHostMachineId(expectedTarget.hostId) ||
              target.daemonEpoch !== captured.daemonEpoch || !target.sessionId) return;

          if (isGoneStatus) {
            // The owning host says this exact target (descriptor tuple checked above) is gone
            // (expired, not found, or daemon restarted with a new epoch): recover the pane on the
            // same host instead of blocking or retrying the vanished backend forever.
            if (admissionIdentity && (admissionIdentity.backendSessionId !== captured.backendSessionId ||
                admissionIdentity.daemonEpoch !== captured.daemonEpoch || admissionIdentity.incarnation !== captured.incarnation)) return;
            settleLoss(status);
            return;
          }

          if (isCleanExitStatus) {
            if (admissionIdentity && (admissionIdentity.backendSessionId !== captured.backendSessionId ||
                admissionIdentity.daemonEpoch !== captured.daemonEpoch || admissionIdentity.incarnation !== captured.incarnation)) return;
            settleLoss(status, settleExitedPairedPane);
            return;
          }

          if (status.state === "disconnected" && status.failure?.kind === "disconnected") {
            // Exact codes from paired_daemon::Proxy::recovery_failed, not transport error prose.
            const reason = status.failure.message;
            switch (reason) {
              case "CONTROL_CONFLICT": case "STALE_GENERATION":
              case "PAIRED_HOST_STALE_GENERATION": case "PAIRED_HOST_UNAUTHORIZED":
              case "UNAUTHORIZED": case "PERMISSION_DENIED": case "PAIRED_HOST_WRONG_MACHINE":
              case "PAIRED_HOST_MIGRATION_PENDING": case "UNSUPPORTED_PROTOCOL": {
                // Until the retry answers, a conflict is the one the user just pressed "Use here" on.
                if (takeover && !retryAdmitted && reason === "CONTROL_CONFLICT") return;
                if (admissionIdentity && (admissionIdentity.backendSessionId !== captured.backendSessionId ||
                    admissionIdentity.daemonEpoch !== captured.daemonEpoch || admissionIdentity.incarnation !== captured.incarnation ||
                    (admissionIdentity.generation != null && (!Number.isSafeInteger(admissionIdentity.generation) ||
                      admissionIdentity.generation < 0 || status.generation < admissionIdentity.generation)))) return;
                const current = workspaceStateFor(captured.workspaceId);
                const retained = current?.sessions[sessionId];
                if (!current || !retained) return;
                dispatchToWorkspace(captured.workspaceId, { type: "RESTORE_WORKSPACE", state: { ...current, sessions: {
                  ...current.sessions, [sessionId]: { ...retained,
                    recoveryState: { phase: "blocked", reason }, backendUnavailableReason: reason,
                    remoteConnectionState: "disconnected", reconnectLifecycle: "failed",
                    remoteFailure: status.failure,
                  },
                } } });
                settle({ kind: "blocked", reason });
                return;
              }
            }
          }
          if (status.state !== "connected") return;
          if (!retryAdmitted) {
            pendingStatus = status;
            return;
          }
          if (!pairedDescriptor || !target || !("machineId" in target) || !admissionIdentity ||
              admissionIdentity.backendSessionId !== captured.backendSessionId ||
              admissionIdentity.daemonEpoch !== captured.daemonEpoch || admissionIdentity.incarnation !== captured.incarnation ||
              (admissionIdentity.generation != null &&
                (!Number.isSafeInteger(admissionIdentity.generation) || admissionIdentity.generation < 0)) ||
              pairedDescriptor.backendSessionId !== admissionIdentity.backendSessionId ||
              pairedDescriptor.incarnation !== admissionIdentity.incarnation || pairedDescriptor.daemonEpoch !== admissionIdentity.daemonEpoch ||
              status.generation < (admissionIdentity.generation ?? 0) ||
              pairedDescriptor.hostId !== expectedTarget.hostId ||
              target.machineId !== pairedHostMachineId(expectedTarget.hostId) || target.daemonEpoch !== captured.daemonEpoch ||
              !target.sessionId) return;

          const currentGeneration = status.generation;
          if (currentGeneration <= 0 || currentGeneration < (admissionIdentity.generation ?? 0)) return;
          const currentState = workspaceStateFor(captured.workspaceId);
          const current = currentState?.sessions[sessionId] ?? lastRestoredSessionsRef.current[sessionId];
          if (!current) return;
          const readySession = {
            ...current,
            daemonEpoch: captured.daemonEpoch,
            incarnation: captured.incarnation,
            remoteGeneration: currentGeneration,
            remoteConnectionState: "connected" as const,
            remoteFailure: null,
            remoteReplayGap: null,
            recoveryState: null,
            backendUnavailableReason: null,
            lifecycle: "running" as const,
            reconnectLifecycle: "idle" as const,
            reconnectError: null,
          };
          if (currentState?.sessions[sessionId]) {
            dispatchToWorkspace(captured.workspaceId, {
              type: "RESTORE_WORKSPACE",
              state: { ...currentState, sessions: { ...currentState.sessions, [sessionId]: readySession } },
            });
          }
          settle({
            kind: "ready",
            session: readySession,
          });
        };

        const subscriptionReady = onTerminalRemoteStatus((status) => {
          handleStatus(status);
        }).then((unlisten) => {
          unlistenFn = unlisten;
          if (!live || settled) {
            stopListening();
          }
        }).catch(() => {
          if (!live || settled) return;
          settle({ kind: "cancelled" });
        });

        timer = setTimeout(() => {
          if (!settled && live) {
            settle({ kind: "cancelled" });
          }
        }, 15000);

        void subscriptionReady.then(() => {
          if (!live || settled || !checkCurrent()) return;
          return retryPairedSession({
            backendSessionId: captured.backendSessionId,
            daemonEpoch: captured.daemonEpoch ?? "",
            incarnation: captured.incarnation ?? "",
            ...(takeover ? { takeover } : {}),
          });
        }).then((outcome) => {
          if (!outcome || !live || settled || !checkCurrent()) return;
          if (outcome.staleTuple) {
            return movedProxyBinding(captured).then((binding) => {
              if (!live || settled || !checkCurrent()) return;
              if (!binding) {
                settle({ kind: "blocked", reason: "identity_conflict" });
                return;
              }
              dispatchToWorkspace(captured.workspaceId, {
                type: "REBIND_SESSION_BACKEND",
                sessionId,
                backendSessionId: captured.backendSessionId,
                ...binding,
              });
              settle({ kind: "rebound" });
            });
          }
          if (outcome.blocked) {
            // A block carries the owner's own reason (a revoked pairing, a control conflict, a
            // protocol rejection). A reboot/expiry block means the remote PTY is gone, so convert
            // it to REMOTE_SESSION_GONE so the pane resumes/respawns instead of staying blocked.
            const reason = localRecoveryBlockReason(outcome.blockedCode);
            if (isRemoteSessionGoneCode(reason)) {
              settleLoss(pendingStatus);
              return;
            }
            if (reason === "CONTROL_CONFLICT") {
              return heldPaneFailure(captured.backendSessionId).then((failure) => {
                if (!live || settled || !checkCurrent()) return;
                const current = workspaceStateFor(captured.workspaceId);
                const held = current?.sessions[sessionId];
                if (current && held) {
                  dispatchToWorkspace(captured.workspaceId, { type: "RESTORE_WORKSPACE", state: { ...current, sessions: {
                    ...current.sessions, [sessionId]: { ...held,
                      recoveryState: { phase: "blocked", reason }, backendUnavailableReason: reason,
                      remoteConnectionState: "disconnected", reconnectLifecycle: "failed",
                      remoteFailure: failure ?? held.remoteFailure ?? { kind: "disconnected", message: reason },
                    },
                  } } });
                }
                settle({ kind: "blocked", reason });
              });
            }
            settle({ kind: "blocked", reason });
          } else if (outcome.affirmativeExit) {
            // retry_owned matched the exact (backend, epoch, incarnation) tuple before reporting
            // exit: the remote process is gone. Recover the pane on the same host.
            settleLoss(pendingStatus);
          } else if (outcome.admitted) {
            admissionIdentity = outcome.actorIdentity ?? null;
            retryAdmitted = true;
            if (pendingStatus) {
              handleStatus(pendingStatus);
            }
          }
        }).catch(() => {
          if (!live || settled) return;
          settle({ kind: "cancelled" });
        });

        return () => {
          live = false;
          cleanup();
        };
      }

      if (targetWorkspaceId) {
        onResult({ kind: "cancelled" }); return () => {};
      }

      if (project.target?.kind === "ssh" || isRemoteWorkspaceId(project.workspaceId)) {
        if (!session?.backendSessionId) { onResult({ kind: "cancelled" }); return () => {}; }
        const captured = {
          backendSessionId: session.backendSessionId,
          daemonEpoch: session.daemonEpoch,
          incarnation: session.incarnation,
          recoveryKey: session.recoveryKey,
          recoveryToken: session.recoveryToken,
        };
        const takesOver = takeover && isPairedProxySessionId(captured.backendSessionId);
        let release: (() => void) | undefined;
        const startRetry = () => {
          const started = getOrCreateSshOwnerRetryOperation(sessionId, takesOver);
          release = started?.acquire();
          return started;
        };
        // A takeover waits until the pane's binding is known to be current. On a stale one it is not
        // sent: who holds the pane may have changed too, so the refreshed notice asks again.
        let operation = takesOver ? null : startRetry();
        if (!takesOver && !operation) { onResult({ kind: "cancelled" }); return () => {}; }
        let live = true;
        onResult({ kind: "pending" });
        const stopListening = () => {
          live = false;
          release?.();
        };
        const currentOwner = () => {
          const current = stateRef.current.sessions[sessionId] ?? lastRestoredSessionsRef.current[sessionId];
          return current && current.backendSessionId === captured.backendSessionId &&
            current.daemonEpoch === captured.daemonEpoch && current.incarnation === captured.incarnation &&
            current.recoveryKey === captured.recoveryKey && current.recoveryToken === captured.recoveryToken
            ? current : null;
        };
        // An SSH project's pane can still run through a paired proxy. The SSH retry carries no
        // identity, so a stale binding has to be recognized before it, or attach keeps refusing.
        const moved = isPairedProxySessionId(captured.backendSessionId)
          ? movedProxyBinding(captured) : Promise.resolve(null);
        void moved.then(async (binding) => {
          if (!live) return;
          if (takesOver && !binding && currentOwner()) operation = startRetry();
          const status = binding || !operation ? null : await operation.promise;
          if (!live || activeProjectRef.current.workspaceId !== session.workspaceId) return;
          const current = currentOwner();
          if (!current) {
            onResult({ kind: "cancelled" });
            return;
          }
          if (!status) {
            if (!binding) {
              onResult({ kind: "cancelled" });
              return;
            }
            dispatchToWorkspace(session.workspaceId, {
              type: "REBIND_SESSION_BACKEND",
              sessionId,
              backendSessionId: captured.backendSessionId,
              ...binding,
            });
            onResult({ kind: "rebound" });
            return;
          }
          dispatchToWorkspace(session.workspaceId, { type: "SESSION_REMOTE_STATUS", status });
          onResult({
            kind: "ready",
            session: {
              ...current,
              remoteConnectionState: "connected",
              remoteGeneration: status.generation,
              remoteFailure: status.failure,
              recoveryState: null,
              backendUnavailableReason: null,
              lifecycle: "running",
              reconnectLifecycle: "idle",
              reconnectError: null,
            },
          });
        }).catch((error: unknown) => {
          if (!live) return;
          const reason = "CONTROL_CONFLICT";
          onResult(toIpcError(error).code === reason ? { kind: "blocked", reason } : { kind: "cancelled" });
        });
        return stopListening;
      }

      return requestLocalRecoveryAdmission(project.workspaceId, sessionId, true, onResult);
    },
    [getOrCreateSshOwnerRetryOperation, dispatchToWorkspace, workspaceStateFor],
  );

  pressAccessRef.current = {
    refresh: (sessionId, takeover, onResult) => refreshSessionIdentity(sessionId, onResult, undefined, takeover),
    workspaceStateFor,
  };
  useEffect(() => activity.subscribe(takeoverPresses.review), [activity, takeoverPresses]);

  const handleRefreshSessionIdentity = useCallback<typeof refreshSessionIdentity>(
    (sessionId, onResult, targetWorkspaceId, takeover = false) => {
      const workspaceId = targetWorkspaceId ?? activeProjectRef.current.workspaceId;
      const session = takeover ? workspaceStateFor(workspaceId)?.sessions[sessionId] : undefined;
      if (!session || !(isPairedWorkspaceId(workspaceId) || isPairedProxySessionId(session.backendSessionId))) return refreshSessionIdentity(sessionId, onResult, targetWorkspaceId, takeover);
      const press = takeoverPresses.press(session, onResult);
      const stop = refreshSessionIdentity(sessionId, press.onResult, targetWorkspaceId, true);
      return () => {
        stop();
        press.release();
      };
    },
    [refreshSessionIdentity, takeoverPresses, workspaceStateFor],
  );

  // A paired pane recovers through its machine's daemon (retry_owned via the paired identity
  // refresh), never through the SSH helper's retryTerminalRemoteSession.
  const handleReconnectPairedSession = useCallback(
    (sessionId: string): Promise<void> => new Promise<void>((resolve, reject) => {
      let dispose: (() => void) | null = null;
      let settled = false;
      dispose = handleRefreshSessionIdentity(sessionId, (result) => {
        switch (result.kind) {
          case "pending":
            return;
          case "ready":
          case "rebound":
          case "exited":
            settled = true;
            resolve();
            break;
          case "blocked":
            settled = true;
            reject({ code: result.reason, message: result.reason });
            break;
          case "cancelled":
            settled = true;
            reject({ code: "RECOVERY_CANCELLED", message: "Paired session recovery did not complete" });
            break;
          default: {
            const unreachable: never = result;
            return unreachable;
          }
        }
        dispose?.();
      });
      if (settled) dispose();
    }),
    [handleRefreshSessionIdentity],
  );

  const activeAutoResumeCancelRef = useRef<(() => void) | null>(null);

  useEffect(() => {
    return () => {
      activeAutoResumeCancelRef.current?.();
      activeAutoResumeCancelRef.current = null;
    };
  }, [activeProject.workspaceId]);

  useEffect(() => {
    setSessionRebindHandler(async (sessionId, backendSessionId, cwd, daemonEpoch, incarnation) => {
      const current = stateRef.current;
      const nextState = workspaceReducer(current, {
        type: "REBIND_SESSION_BACKEND",
        sessionId,
        backendSessionId,
        cwd,
        daemonEpoch,
        ...(incarnation != null ? { incarnation } : {}),
      });
      dispatchWorkspaceAction({
        type: "REBIND_SESSION_BACKEND",
        sessionId,
        backendSessionId,
        cwd,
        daemonEpoch,
        ...(incarnation != null ? { incarnation } : {}),
      });
      const project = activeProjectRef.current;
      if (project) {
        await persistSessionStrict(project.workspaceId, project.repoRoot, nextState).catch((err) => {
          console.error("Failed to persist rebound session:", err);
        });
      }
    });
    return () => {
      setSessionRebindHandler(null);
    };
  }, [dispatchWorkspaceAction, persistSessionStrict]);

  useEffect(() => {
    if (registeredProjectId !== activeProject.workspaceId || pendingAgentAutoResume === null) return;
    const pending = pendingAgentAutoResume;
    setPendingAgentAutoResume(null);
    if (pending.workspaceId !== activeProject.workspaceId) return;

    activeAutoResumeCancelRef.current?.();
    activeAutoResumeCancelRef.current = scheduleAgentAutoResume({
      workspaceId: activeProject.workspaceId,
      state: pending.state,
      getState: () => {
        if ((stateRef.current.workspaceId ?? activeProjectRef.current.workspaceId) !== activeProject.workspaceId) {
          return null;
        }
        return stateRef.current === pending.stateBeforeRestore ? pending.state : stateRef.current;
      },
      recoveredFromHmr,
      // An agent conversation is always resumed: the restore policy only decides when plain
      // shells start, since a pane left on "Session disconnected" has to be reopened by hand.
      ignorePolicy: true,
      reconnect: async (sessionId) => {
        // The app, not the user, initiated this resume; the working→idle blip it
        // produces when the agent lands back at its prompt is not user attention.
        dispatchWorkspaceAction({ type: "SUPPRESS_NEXT_ATTENTION", sessionId });
        try {
          await handleReconnectAgentSession(sessionId, { silent: true });
        } catch (error) {
          // On a remote workspace (paired or SSH), a transient error during reboot/network outage
          // must NOT overwrite the agent conversation with a plain shell: rethrow so the scheduler
          // retries resuming the actual agent once the remote host returns.
          const isRemoteWorkspace =
            isPairedWorkspaceId(activeProject.workspaceId) || isRemoteWorkspaceId(activeProject.workspaceId);
          if (isRemoteWorkspace && isTransientRemoteReconnectError(error)) {
            throw error;
          }
          // If auto-resume fails permanently in background, fallback to fresh shell in that
          // worktree so user never lands on a dead "Session disconnected / Reconnect" screen.
          await ensureSessionBackends?.([sessionId], { fallbackToShell: true })?.catch((fallbackError) => {
            reportRuntimeError(fallbackError);
          });
        }
      },
    });
  }, [activeProject.workspaceId, dispatchWorkspaceAction, ensureSessionBackends, handleReconnectAgentSession, pendingAgentAutoResume, recoveredFromHmr, registeredProjectId, reportRuntimeError]);

  // Projects that are not on screen keep their state only as a snapshot, so the mounted store's
  // resume above never reaches them. The watcher resumes every project's agents, local, SSH and
  // paired: the unmounted ones at startup, and any remote agent whose host later reports its
  // session gone. A reboot therefore brings every project back without opening each one.
  const agentAutoResumeStartedRef = useRef(false);
  const agentAutoResumeStopRef = useRef<(() => void) | null>(null);
  useEffect(() => () => agentAutoResumeStopRef.current?.(), []);
  useEffect(() => {
    if (agentAutoResumeStartedRef.current || recoveredFromHmr) return;
    if (registeredProjectId !== activeProject.workspaceId || workspaceRestoreStatus !== "restored") return;
    agentAutoResumeStartedRef.current = true;

    const isMounted = (workspaceId: string) =>
      (stateRef.current.workspaceId ?? activeProjectRef.current.workspaceId) === workspaceId;
    const stateOf = workspaceStateFor;
    const dispatchTo = dispatchToWorkspace;

    const hostOnlineListeners = new Set<() => void>();
    const notifyHostOnline = () => {
      for (const listener of hostOnlineListeners) listener();
    };

    const stopParkedRemoteRecovery = startParkedRemoteRecovery({
      projects: projectsRef.current,
      listProjects: () => projectsRef.current,
      isMounted,
      getState: stateOf,
      dispatch: dispatchTo,
      subscribe: subscribeWorkspaceSnapshots,
      startSsh: (workspaceId, sessions) => {
        const recovery = startSshRecovery({
          sessions,
          dispatch: (action) => dispatchTo(workspaceId, action),
          onError: (error) => console.error("Parked SSH session reconciliation failed:", error),
          slowProbeIntervalMs: SSH_PAUSED_PROBE_INTERVAL_MS,
        });
        void recovery.ready.catch((error) => console.error("Parked SSH status subscription failed:", error));
        return recovery.stop;
      },
      // Parked paired retries are consolidated in `startPairedRemoteWatcher` (which subscribes to
      // live status, reachability, focus/online, and the 30s safety tick), avoiding duplicate polls.
      pairedRetryIntervalMs: 0,
      refreshPaired: (workspaceId, sessionId, onReady, onCancelled) =>
        handleRefreshSessionIdentity(sessionId, (result) => {
          if (result.kind === "ready") onReady(result.session);
          else if (result.kind === "cancelled") onCancelled?.();
        }, workspaceId),
    });

    const stopPairedRemoteWatcher = startPairedRemoteWatcher({
      listProjects: () => projectsRef.current,
      getState: stateOf,
      dispatch: dispatchTo,
      subscribeSnapshots: subscribeWorkspaceSnapshots,
      refreshPaired: (workspaceId, sessionId, onResult) =>
        handleRefreshSessionIdentity(sessionId, onResult, workspaceId),
      onHostOnline: notifyHostOnline,
    });

    const stopWatcher = startAgentAutoResumeWatcher({
      listWorkspaceIds: () => projectsRef.current.map((project) => project.workspaceId),
      getState: stateOf,
      mountedWorkspaceId: () => stateRef.current.workspaceId ?? activeProjectRef.current.workspaceId,
      subscribe: subscribeWorkspaceSnapshots,
      subscribeHostOnline: (listener) => {
        hostOnlineListeners.add(listener);
        return () => hostOnlineListeners.delete(listener);
      },
      reconnect: (workspaceId, sessionId) => {
        const project = projectsRef.current.find((candidate) => candidate.workspaceId === workspaceId);
        if (!project) return Promise.resolve();
        const currentSession = stateOf(workspaceId)?.sessions[sessionId];
        if (
          currentSession &&
          currentSession.backendSessionId &&
          !isStandbyBackendSessionId(currentSession.backendSessionId) &&
          currentSession.lifecycle === "running"
        ) {
          return Promise.resolve();
        }
        return runCoalescedAgentReconnect(workspaceId, sessionId, () => {
          dispatchTo(workspaceId, { type: "SUPPRESS_NEXT_ATTENTION", sessionId });
          return reconnectAgentSession(
            sessionId,
            createAppReconnectDependencies({
              getSessions: () => stateOf(workspaceId)?.sessions ?? {},
              dispatch: (action) => dispatchTo(workspaceId, action),
              persist: async (result, localSession) => {
                const current = stateOf(workspaceId);
                if (!current) return;
                const nextState = workspaceReducer(current, {
                  type: "REBIND_SESSION_BACKEND",
                  sessionId: localSession.id,
                  backendSessionId: result.sessionId,
                  cwd: result.session.cwd ?? localSession.cwd,
                  daemonEpoch: result.daemonEpoch,
                  incarnation: result.session.incarnation ?? null,
                  clearAgent: false,
                });
                await persistSessionStrict(workspaceId, project.repoRoot, nextState);
              },
            }),
          ).then(() => setSessionSleeping(sessionId, false));
        });
      },
    });
    agentAutoResumeStopRef.current = () => {
      stopPairedRemoteWatcher();
      stopWatcher();
      stopParkedRemoteRecovery();
      hostOnlineListeners.clear();
    };
    // Started once per app launch, the first moment the mounted project has restored.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [registeredProjectId, activeProject.workspaceId, workspaceRestoreStatus]);

  useEffect(() => {
    const unregister = registerWindowCloseGuard(async () => {
      const snapshot = stateRef.current;
      const target = activeProjectRef.current;
      if (snapshot.workspaceId !== undefined && snapshot.workspaceId !== target.workspaceId) return;
      await persistSession(target.workspaceId, target.repoRoot, snapshot);
    });
    return unregister;
  }, [persistSession]);

  // Saves are scheduled off this key, so it has to carry the agent resume identity too: `/new`
  // rotates providerSession without touching the backend id or the lifecycle, and a rotation that
  // does not schedule a save only reaches disk if some unrelated change saves later.
  const persistedSessionsKey = useMemo(() => sessionPersistenceKey(state.sessions), [state.sessions]);

  // Tracks workspaces that had at least one open tab in this window so closing the last tab
  // still persists the empty layout (preventing closed SSH/local tabs from resurrecting on
  // restart) while un-restored initial empty renders remain blocked from clobbering disk.
  const hadTabsByWorkspaceRef = useRef<Set<string>>(new Set());

  // The panes shown with a session of their own when the layout was last looked at.
  const openedPanesRef = useRef<{ owner: string; ids: ReadonlySet<string> } | null>(null);

  useEffect(() => {
    const hasTabs =
      state.layout.tabs.length > 0 ||
      Object.values(state.worktreeLayouts ?? {}).some((l) => l.tabs.length > 0);
    const owner = state.workspaceId ?? activeProject.workspaceId;
    if (hasTabs) {
      hadTabsByWorkspaceRef.current.add(owner);
    }
    let openedNow = false;
    if (workspaceRestoreStatus === "restored" && owner === activeProject.workspaceId) {
      const ids = new Set(Object.values(state.layout.layoutsByTabId ?? {})
        .flatMap((tab) => Object.values(tab.sessionIdsByLeafId))
        .filter((id) => {
          const backendSessionId = state.sessions[id]?.backendSessionId;
          return Boolean(backendSessionId && !isStandbyBackendSessionId(backendSessionId));
        }));
      const before = openedPanesRef.current;
      openedNow = before?.owner === owner && [...ids].some((id) => !before.ids.has(id));
      openedPanesRef.current = { owner, ids };
    }
    if (state.worktrees.length === 0 || (!hasTabs && !hadTabsByWorkspaceRef.current.has(owner))) return;
    // On the render that switches projects, `state` still holds the outgoing
    // project's data. Saving it under the incoming id would overwrite that
    // project's persisted session, so save it under its own owner instead of
    // discarding the newest state of the project being left.
    if (owner !== activeProject.workspaceId) {
      const outgoing = projectsRef.current.find((project) => project.workspaceId === owner);
      if (outgoing) void persistSession(owner, outgoing.repoRoot, stateRef.current);
      return;
    }
    const save = () => {
      const snapshot = stateRef.current;
      if (snapshot.workspaceId !== undefined && snapshot.workspaceId !== activeProject.workspaceId) return;
      void persistSession(activeProject.workspaceId, activeProject.repoRoot, snapshot);
    };
    // Until it is saved, nothing brings a new pane back if the app ends now.
    if (openedNow) {
      save();
      return;
    }
    const timer = setTimeout(save, 500);
    return () => clearTimeout(timer);
  }, [
    activeProject.repoRoot,
    activeProject.workspaceId,
    persistSession,
    persistedSessionsKey,
    state.layout,
    state.worktreeLayouts,
    state.worktrees,
    state.activeWorktreePath,
    state.workspaceId,
    workspaceRestoreStatus,
  ]);

  const [isAddProjectOpen, setIsAddProjectOpen] = useState(false);
  const [addProjectHostId, setAddProjectHostId] = useState<string | undefined>(undefined);
  const [addProjectTarget, setAddProjectTarget] = useState<MachineProjectTarget | undefined>(undefined);
  const [createTargetProject, setCreateTargetProject] = useState<RegisteredProject | null>(null);
  const [pendingProjectRemove, setPendingProjectRemove] = useState<RegisteredProject | null>(null);
  // Asked each time the remove dialog opens: the daemon may have been replaced since the last ask.
  const [closeSessionsSupported, setCloseSessionsSupported] = useState<boolean | null>(null);
  useEffect(() => {
    setCloseSessionsSupported(null);
    if (!pendingProjectRemove) return;
    let cancelled = false;
    void projectCloseSessionsSupported().then(
      (supported) => { if (!cancelled) setCloseSessionsSupported(supported); },
      () => undefined,
    );
    return () => { cancelled = true; };
  }, [pendingProjectRemove]);
  const [isCreateOpen, setIsCreateOpen] = useState(false);
  const [isCommandPaletteOpen, setIsCommandPaletteOpen] = useState(false);
  const [isSettingsOpen, setIsSettingsOpen] = useState(false);
  const [isShortcutsHelpOpen, setIsShortcutsHelpOpen] = useState(false);
  const [isResourcesOpen, setIsResourcesOpen] = useState(false);
  const [onboardingSteps, setOnboardingSteps] = useState<OnboardingStepId[] | null>(null);
  const [onboardingInitialStepIndex, setOnboardingInitialStepIndex] = useState(0);
  const [onboardingDoneSteps, setOnboardingDoneSteps] = useState<readonly OnboardingStepId[]>([]);
  // Populated once per launch so the sidebar can show setup progress after the first project.
  const [setupProgressCtx, setSetupProgressCtx] = useState<OnboardingContext | null>(null);
  // Mirrors what the wizard persisted, so the sidebar panel re-derives when a step is recorded
  // instead of reading storage from a memo that cannot observe the write.
  const [onboardingRecordedSteps, setOnboardingRecordedSteps] = useState<readonly OnboardingStepId[]>(
    () => loadOnboardingState().completedSteps
  );
  // A dismissed setup panel is permanent until the wizard is rerun (Settings > Permissions).
  const [setupProgressDismissed, setSetupProgressDismissed] = useState(() => {
    try {
      return window.localStorage.getItem(SETUP_PROGRESS_HINT_STORAGE_KEY) === "dismissed";
    } catch {
      return false;
    }
  });
  // A local project added from the wizard's first-project step reopens the wizard on the
  // "try" step, which offers to create a first worktree there with the default agent.
  const [onboardingAddedProject, setOnboardingAddedProject] = useState<RegisteredProject | null>(null);
  const onboardingResumeRef = useRef<{ steps: OnboardingStepId[] } | null>(null);
  // The wizard waiting behind Settings, when its Add Project step was left for SSH settings.
  const settingsOnboardingResumeRef = useRef<{ steps: OnboardingStepId[] } | null>(null);
  const [onboardingPermissions, setOnboardingPermissions] = useState<SystemPermissionsStatus | null>(null);
  const [whatsNew, setWhatsNew] = useState<WhatsNewEntry | null>(null);
  const [settingsInitialSection, setSettingsInitialSection] = useState<SectionId | undefined>(undefined);
  const [settingsInitialAnchor, setSettingsInitialAnchor] = useState<string | undefined>(undefined);
  const [settingsNavNonce, setSettingsNavNonce] = useState(0);
  const [settingsRemoteContext, setSettingsRemoteContext] = useState<RemoteContext | undefined>(undefined);
  const [searchLeafId, setSearchLeafId] = useState<string | null>(null);
  // A pane restart that needs the user to pick between resuming its agent and a plain shell.
  const [restartPaneRequest, setRestartPaneRequest] = useState<{
    sessionId: string;
    agentName: string;
    canResume: boolean;
    resumeStartup: SpawnTerminalRequest["startup"] | null;
  } | null>(null);
  const restartPaneRequestRef = useRef(restartPaneRequest);
  restartPaneRequestRef.current = restartPaneRequest;
  const [isSidebarOpen, setIsSidebarOpen] = useState(loadSidebarOpen);
  // The Activity Bar's mode: the rail is always visible, so this (not the drawer width) decides what
  // the main area shows. Persisted per window under `ferryx.activity.mode`.
  const [activityMode, setActivityMode] = useState<ActivityMode>(loadActivityMode);
  // Read by the long-lived native shortcut subscription, which must not resubscribe per mode.
  const activityModeRef = useRef(activityMode);
  activityModeRef.current = activityMode;
  useEffect(() => takeoverPresses.review(),
    [activeProject.workspaceId, activeRemoteHost, activityMode, state.layout, takeoverPresses]);
  // Any key or pointer press in a pane ends its unanswered "Use here"; the button's own click comes after these.
  const handlePaneTouched = useCallback((event: { readonly target: EventTarget }) => {
    const leaf = event.target instanceof Element ? event.target.closest("[data-tab-id][data-leaf-id]") : null;
    const tabId = leaf?.getAttribute("data-tab-id");
    const leafId = leaf?.getAttribute("data-leaf-id");
    if (!tabId || !leafId) return;
    const sessionId = stateRef.current.layout.layoutsByTabId?.[tabId]?.sessionIdsByLeafId[leafId];
    if (sessionId) takeoverPresses.drop(activeProjectRef.current.workspaceId, sessionId);
  }, [stateRef, takeoverPresses]);
  // Mount Mail mode on first visit (or immediately when restored into it), then keep it mounted
  // hidden across mode switches so drafts, scroll position, and unread badges survive.
  const [mailModeMounted, setMailModeMounted] = useState(() => activityMode === "mail");
  useEffect(() => {
    if (activityMode === "mail") setMailModeMounted(true);
  }, [activityMode]);
  // Each mode's drawer remembers its own width. The Browser and Remote Desktop drawers own their
  // resize handles; these read the same keys so their width survives that work.

  // The Remote Desktop canvas shows one host at a time; the drawer and its tabs both select it.
  const [remoteDesktopHostId, setRemoteDesktopHostId] = useState<string | null>(null);
  const mailUnreadCount = useMailUnreadCount();
  const [mailUnreadBadgeEnabled, setMailUnreadBadgeEnabled] = useState<boolean>(() => {
    try {
      const raw = getMailItem(MAIL_BEHAVIOR_PREFS_CACHE_STORAGE_KEY);
      if (!raw) return true;
      const parsed = JSON.parse(raw) as { unread_badge_enabled?: unknown };
      return parsed?.unread_badge_enabled !== false;
    } catch {
      return true;
    }
  });
  useEffect(() => {
    if (!isNativeRuntime) return;
    let cancelled = false;
    const refreshBadgePref = () => {
      void loadMailShellPrefs().then((prefs) => {
        if (!cancelled) setMailUnreadBadgeEnabled(prefs.unreadBadgeEnabled);
      });
    };
    const unsubscribe = onMailEvent((event) => {
      if (
        event.kind === "behaviorPrefsChanged"
        || event.kind === "accountsChanged"
        || (event.kind === "lifecycle" && event.state === "ready")
      ) {
        refreshBadgePref();
      }
    }, { passive: true });
    void getMailStatus().then((status) => {
      if (!cancelled && (status.configured || status.opened)) {
        refreshBadgePref();
      }
    });
    return () => {
      cancelled = true;
      unsubscribe();
    };
  }, [isNativeRuntime]);
  const remoteDesktopSessionCount = useSyncExternalStore(
    remoteDesktopStore.subscribe,
    () => liveRemoteDesktopSessionCount(remoteDesktopStore.getState()),
    () => 0,
  );
  const selectActivityMode = useCallback((mode: ActivityMode) => {
    setActivityMode(mode);
    saveActivityMode(mode);
    // A mode with a drawer is useless with the drawer collapsed, so selecting it reveals the
    // drawer; `Cmd+B` still collapses it afterwards without touching the rail.
    if (!isSidebarOpen) {
      setIsSidebarOpen(true);
      persistSidebarOpen(true);
    }
  }, [isSidebarOpen]);
  // Mail is its own Activity Mode (peer to Browser and Remote Desktop), so opening it from the
  // command palette switches directly to Mail mode instead of adding a Worktrees tab.
  const handleOpenMail = useCallback(() => {
    selectActivityMode("mail");
  }, [selectActivityMode]);
  const handleOpenMailTarget = useCallback((target: MailOpenTarget) => {
    selectActivityMode("mail");
    requestOpenMailEmail(target);
    raiseThisWindow();
  }, [selectActivityMode]);
  const mailShell = useMailShellMonitor({
    enabled: isNativeRuntime,
    onOpenEmail: handleOpenMailTarget,
  });
  const [revealGroupRequest, setRevealGroupRequest] = useState<{ groupId: string; id: number } | null>(null);
  const revealGroupRequestIdRef = useRef(0);
  const [deleteTarget, setDeleteTarget] = useState<Worktree | null>(null);
  const deleteOwnerId = deleteTarget ? resolveWorktreeOwnerId(deleteTarget, projects, activeProject.workspaceId) : undefined;
  const deleteOwnerProject = projects.find((p) => p.workspaceId === deleteOwnerId);
  const [diskManageProject, setDiskManageProject] = useState<RegisteredProject | null>(null);
  const [historyProject, setHistoryProject] = useState<RegisteredProject | null>(null);
  const [workspaceActionManifestsByProject, setWorkspaceActionManifestsByProject] = useState<
    Record<string, WorkspaceActionsManifest>
  >({});
  const [activeWorktreeActionsManifest, setActiveWorktreeActionsManifest] =
    useState<WorkspaceActionsManifest | null>(null);
  const [pendingWorkspaceAction, setPendingWorkspaceAction] = useState<{
    project: RegisteredProject;
    worktree: Worktree;
    manifest: WorkspaceActionsManifest;
    action: ProjectWorkspaceAction;
  } | null>(null);
  const attention = useAttentionStore();

  useOwnerPaneMarks({
    enabled: isNativeRuntime,
    projects,
    workspaceId: activeProject.workspaceId,
    state,
    parked: useParkedSnapshots(activity, activeProject.workspaceId),
    viewing: activityMode === "worktrees" && !activeRemoteHost,
    markSessionSeen: markSessionActivitySeen,
  });

  const pairedProxyKey = useWorkspaceActivity(activity, pairedProxyKeyOf);
  useEffect(() => {
    if (pairedProxyKey) resolvePairedSessionOwners(pairedProxyKey.split("\n").map((key) => key.split("\t")[0]));
  }, [pairedProxyKey]);
  const pairedOwnersVersion = useSyncExternalStore(subscribePairedSessionOwners, pairedSessionOwnersVersion);

  const activeWindowSessionRef = useMemo(() => {
    if (activityMode !== "worktrees" || activeRemoteHost) return null;
    const focusedGroup = state.layout.focusedGroupId
      ? state.layout.tabGroups?.[state.layout.focusedGroupId]
      : undefined;
    const tabId = focusedGroup?.activeTabId ?? state.layout.activeTabId;
    const tab = state.layout.tabs.find((candidate) => candidate.id === tabId);
    if (!tab || !isTerminalTab(tab)) return null;
    const layout = state.layout.layoutsByTabId?.[tab.id];
    const leafId = layout?.activeLeafId ?? (layout?.root ? collectLeafIds(layout.root)[0] : null);
    const sessionId = (leafId && layout?.sessionIdsByLeafId?.[leafId]) || tab.sessionId;
    const session = sessionId ? state.sessions[sessionId] : undefined;
    // A session that ends in front of the user stays the observed one, so its death raises no alert.
    const backendSessionId = session?.backendSessionId ?? session?.lastBackendSessionId;
    if (!sessionId || !backendSessionId) return null;
    return `${hostIdForProject(activeProject)}:${owningBackendSessionId(sessionId, backendSessionId)}`;
  }, [activeProject, activeRemoteHost, activityMode, pairedOwnersVersion, state.layout, state.sessions]);

  const activeWindowSessionRefLatest = useRef<string | null>(activeWindowSessionRef);
  activeWindowSessionRefLatest.current = activeWindowSessionRef;

  useEffect(() => {
    if (!isNativeRuntime) return;
    const focused = getNativeWindowFocused() ?? (typeof document !== "undefined" && document.hasFocus());
    void observeAttention({
      windowLabel: currentWindowLabel(),
      activityMode,
      activeSessionRef: activeWindowSessionRef,
      interactedAtMs: focused ? Date.now() : null,
    }).catch(() => undefined);
  }, [activityMode, activeWindowSessionRef, isNativeRuntime]);

  useEffect(() => {
    if (!isNativeRuntime) return;
    const onWindowFocused = () => {
      void observeAttention({
        windowLabel: currentWindowLabel(),
        activityMode: activityModeRef.current,
        activeSessionRef: activeWindowSessionRefLatest.current,
        interactedAtMs: Date.now(),
      }).catch(() => undefined);
    };
    window.addEventListener("ferryx:window-focused", onWindowFocused);
    return () => {
      window.removeEventListener("ferryx:window-focused", onWindowFocused);
    };
  }, [isNativeRuntime]);
  const [pendingClose, setPendingClose] = useState<{
    target: CloseTarget;
    label: string;
    /** What the dialog calls this close. A single-leaf pane close removes the whole tab. */
    kind: "pane" | "tab" | "batch";
    tabCount: number;
    liveSessionCount: number;
    runningAgentCount: number;
  } | null>(null);
  const pendingCloseRef = useRef(pendingClose);
  pendingCloseRef.current = pendingClose;
  const [worktreeStatuses, setWorktreeStatuses] = useState<Record<string, DirtyState | undefined>>({});
  // The agent chosen in the Add Worktree dialog for a worktree created in a non-active project
  // starts once the project switch lands the pending worktree.
  const { pendingWorktree, setPendingWorktree, pendingWorktreeAgentRef, setPendingWorktreePath } =
    usePendingWorktree();
  const launchAgentByIdInWorktreeRef = useRef<(worktree: Worktree, agentId: string) => Promise<void>>(
    async () => undefined,
  );
  const pendingWorktreePath = pendingWorktree?.path ?? null;
  const [pendingRemoteSlug, setPendingRemoteSlug] = useState<{
    workspaceId: string;
    createTerminal?: boolean;
    slug?: string | null;
    worktreePath?: string | null;
    tabId?: string | null;
  } | null>(null);
  const [pendingNotificationTarget, setPendingNotificationTarget] = useState<NotificationTarget | null>(null);

  // Only the focused worktree's slug comes from the payload, so an activity report that leaves the
  // selection as it was does not render the app.
  const continuitySelection = useWorkspaceActivity(
    activity,
    (views) => deriveContinuitySelection(state, activeProject, focusedTerminalOf(views, activeProject.workspaceId, state)),
    sameShallow,
  );
  // Read by the focus handler, which must compare against the committed selection without
  // re-creating itself on every selection change.
  const continuitySelectionRef = useRef(continuitySelection);
  continuitySelectionRef.current = continuitySelection;
  const recordContinuityIntent = useDesktopContinuity({
    enabled: isNativeRuntime,
    leader: isAppStateLeader(),
    selection: continuitySelection,
    /* Continuity is an account convenience layered over local work, so its failures are not
       runtime errors: a signed-in machine that is offline, a relay that has not been upgraded,
       and a rejected publication are all expected and must not raise a runtime error per click.
       Losing the CAS race is already a normal outcome inside the publisher. */
    onError: (error: unknown) => console.warn("[continuity] desktop selection publish failed", error),
  });
  /**
   * A selection now waits while a project's saved layout loads, so whatever the user does meanwhile
   * replaces it: landing the older one afterwards would pull them back.
   */
  const dropQueuedSelection = useCallback(() => {
    setPendingWorktreePath(null);
    setPendingRemoteSlug(null);
  }, [setPendingWorktreePath]);
  /** Tab and pane moves as the user makes them. */
  const userMoves = useMemo(() => {
    const chosen = <Args extends unknown[], Result>(move: (...args: Args) => Result) => (...args: Args): Result => {
      dropQueuedSelection();
      return move(...args);
    };
    return {
      reorderTab: chosen(reorderTab),
      moveTabToGroup: chosen(moveTabToGroup),
      moveTabToSplit: chosen(moveTabToSplit),
      detachPaneToTab: chosen(detachPaneToTab),
      swapPanes: chosen(swapPanes),
    };
  }, [detachPaneToTab, dropQueuedSelection, moveTabToGroup, moveTabToSplit, reorderTab, swapPanes]);
  const handleContinuityFocusPane = useCallback((tabId: string, leafId: string) => {
    dropQueuedSelection();
    /* Focusing the pane that is already the committed selection is not a new intent: publishing
       it again would start a GET and a PUT, bump the account revision, and make a phone
       publication in flight lose its CAS for no change at all. */
    if (continuitySelectionRef.current.tabId !== tabId || continuitySelectionRef.current.leafId !== leafId) {
      recordContinuityIntent({ workspaceId: activeProjectRef.current.workspaceId, tabId, leafId });
    }
    focusPane(tabId, leafId);
  }, [dropQueuedSelection, focusPane, recordContinuityIntent]);
  /**
   * Pane zoom: the leaf covers its tab and its siblings stay mounted but hidden, so a browser,
   * remote desktop, mail or terminal pane all reach a full-screen form without unmounting. With
   * no explicit leaf the tab's focused leaf toggles, which is what the shortcut uses.
   */
  const handleTogglePaneExpanded = useCallback(
    (tabId: string, leafId: string) => {
      togglePaneExpanded(tabId, leafId);
    },
    [togglePaneExpanded],
  );

  const toggleSidebar = useCallback(() => {
    setIsSidebarOpen((current) => {
      const next = !current;
      persistSidebarOpen(next);
      return next;
    });
  }, []);

  const activeWorktree = useMemo(
    () => state.worktrees.find((worktree) => worktree.path === state.activeWorktreePath) ?? null,
    [state.activeWorktreePath, state.worktrees],
  );
  const activeWorktreeRef = useRef(activeWorktree);
  activeWorktreeRef.current = activeWorktree;

  const handleSelectProject = useCallback(
    (project: RegisteredProject) => {
      // An account entry this desktop cannot open is listed with its reason, not opened.
      if (isAccountPlaceholderWorkspaceId(project.workspaceId)) return;
      if (project.target?.kind === "pairedDaemon" && remoteHostStore.getState().nativeStatus === "unavailable") {
        void pairedHostInventory.refresh();
      }
      const current = activeProjectRef.current;
      if (project.workspaceId === current.workspaceId) {
        switchDebug("project.select.noop", {
          workspaceId: project.workspaceId,
        });
        return;
      }
      const snapshot = stateRef.current;
      switchDebug("project.select.requested", {
        fromWorkspaceId: current.workspaceId,
        toWorkspaceId: project.workspaceId,
        outgoingStateWorkspaceId: snapshot.workspaceId ?? null,
        outgoingActiveWorktreePath: snapshot.activeWorktreePath,
        outgoingTabCount: snapshot.layout.tabs.length,
        outgoingSessionCount: Object.keys(snapshot.sessions).length,
      });
      setActiveProjectId(project.workspaceId);
      persistActiveProjectId(project.workspaceId);
      setWorktreeStatuses({});
      setDeleteTarget(null);
      setPendingWorktreePath(null);
    },
    [],
  );

  const handleReorderProjects = useCallback((orderedWorkspaceIds: string[]) => {
    const account = accountProjectsRef.current;
    if (account.active) {
      // A group moves as a whole: every member's key, contiguous, where the group was dropped, so
      // a member another machine listed earlier cannot hold the group in its old place.
      const groups = groupProjects(deduplicateSidebarProjects(projectsRef.current, sshHostsRef.current, remoteHostStore.getState(), liveSshWorkspaceIdsRef.current));
      const placed = new Set<string>();
      const members: RegisteredProject[] = [];
      for (const workspaceId of orderedWorkspaceIds) {
        const group = groups.find((candidate) =>
          candidate.memberProjects.some((member) => member.workspaceId === workspaceId));
        if (!group || placed.has(group.groupId)) continue;
        placed.add(group.groupId);
        members.push(...group.memberProjects);
      }
      account.apply({
        type: "reorderProjects",
        keys: members.flatMap((project) => {
          const key = account.keyOf(project);
          return key ? [key] : [];
        }),
      });
      // `ferryx.projects` keeps the signed-out order; only projects that stay local move there.
      const unsynced = members.filter((project) => account.keyOf(project) === null).map((project) => project.workspaceId);
      setLocalProjects((current) => {
        const reordered = unsynced.flatMap((workspaceId) => current.filter((project) => project.workspaceId === workspaceId));
        const moved = new Set(reordered.map((project) => project.workspaceId));
        let index = 0;
        const next = current.map((project) => moved.has(project.workspaceId) ? reordered[index++] : project);
        if (next.every((project, position) => project === current[position])) return current;
        persistProjects(next);
        return next;
      });
      return;
    }
    setLocalProjects((current) => {
      const byId = new Map(current.map((project) => [project.workspaceId, project]));
      const seen = new Set<string>();
      const next: RegisteredProject[] = [];
      for (const workspaceId of orderedWorkspaceIds) {
        const project = byId.get(workspaceId);
        if (!project || seen.has(workspaceId)) continue;
        seen.add(workspaceId);
        next.push(project);
      }
      for (const project of current) {
        if (seen.has(project.workspaceId)) continue;
        seen.add(project.workspaceId);
        next.push(project);
      }
      if (next.every((project, index) => project === current[index])) return current;
      projectsRef.current = next;
      persistProjects(next);
      return next;
    });
  }, []);

  const handleRegisteredProject = useCallback((project: RegisteredProject) => {
    const account = accountProjectsRef.current;
    const synced = account.active && account.add(project);
    // A peer's project lives only in the account document. This machine's own projects and the
    // ones that stay local (or wait for a key) also go to `ferryx.projects`, so sign-out keeps them.
    if (!synced || !project.target || project.target.kind === "local") {
      const current = localProjectsRef.current;
      const next = [...current.filter((candidate) => candidate.workspaceId !== project.workspaceId && !(
        candidate.repoRoot === project.repoRoot &&
        (candidate.target?.kind === "ssh"
          ? project.target?.kind === "ssh" && candidate.target.hostId === project.target.hostId
          : project.target?.kind !== "ssh")
      )), project];
      persistProjects(next);
      setLocalProjects(next);
    }
    setActiveProjectId(project.workspaceId);
    persistActiveProjectId(project.workspaceId);
    setWorktreeStatuses({});
  }, []);

  const externalWorktreePrompt = useExternalWorktreePrompt(activeProject, registeredProjectId, projects);
  const handleImportedExternalWorktrees = useCallback((imported: RegisteredProject[]) => {
    const account = accountProjectsRef.current;
    setLocalProjects((current) => {
      const next = [
        ...current.filter((candidate) => !imported.some((project) => project.workspaceId === candidate.workspaceId)),
        ...imported,
      ];
      if (!account.active) projectsRef.current = next;
      persistProjects(next);
      return next;
    });
    if (account.active) {
      for (const project of imported) account.add(project);
    }
    // An import is meant to make the checkout usable right away, so adopt the first one exactly
    // as Add Project does; otherwise the rows appear but nothing opens.
    const adopted = imported[0];
    if (adopted) {
      setActiveProjectId(adopted.workspaceId);
      persistActiveProjectId(adopted.workspaceId);
      setWorktreeStatuses({});
    }
  }, []);

  const handleConfirmRemoveProject = useCallback(async () => {
    if (!pendingProjectRemove) return;
    const target = pendingProjectRemove;
    setPendingProjectRemove(null);
    const account = accountProjectsRef.current;
    const key = account.active ? account.keyOf(target) : null;
    if (key) {
      account.apply({ type: "removeProject", key });
    } else {
      const next = localProjectsRef.current.filter((candidate) => candidate.workspaceId !== target.workspaceId);
      persistProjects(next);
      setLocalProjects(next);
    }
    const remaining = projectsRef.current.filter((candidate) => candidate.workspaceId !== target.workspaceId);
    if (target.workspaceId === activeProjectId) {
      const nextActiveId = remaining.find((project) => !isAccountPlaceholderWorkspaceId(project.workspaceId))?.workspaceId ?? "";
      setActiveProjectId(nextActiveId);
      persistActiveProjectId(nextActiveId);
      setWorktreeStatuses({});
    }
    clearWorkspaceSnapshot(target.workspaceId);
    clearHmrWorkspaceState(target.workspaceId);
    // Removal from the account document applies to every machine and leaves every daemon catalog
    // row and worktree in place. The machine that owns the project ends its sessions when the key
    // leaves the document (`useAccountProjects`); an SSH project's sessions run on this desktop.
    const name = projectDisplayLabel(target, projectHostLabel(target) ?? null, true);
    if (key) {
      const accountId = getStoredAccount()?.accountId;
      if (target.target?.kind === "ssh" && accountId) closeAccountProjectSessions({ accountId, key, workspaceId: target.workspaceId });
      toast.success(`Removed project ${name}`);
      return;
    }
    try {
      await unregisterProject({ workspaceId: target.workspaceId });
      clearDeletedSessions(target.workspaceId);
      toast.success(`Removed project ${name}`);
    } catch (err) {
      reportRuntimeError(err);
    }
  }, [activeProjectId, closeAccountProjectSessions, pendingProjectRemove, reportRuntimeError]);

  const handleSelectWorktree = useCallback(
    (worktree: Worktree) => {
      if (activeRemoteHostRef.current) return;
      if (projectsRef.current.length === 0) return;
      const ownerId = resolveWorktreeOwnerId(worktree, projectsRef.current);
      const owner = ownerId
        ? projectsRef.current.find((project) => project.workspaceId === ownerId)
        : undefined;
      switchDebug("worktree.select.requested", {
        currentWorkspaceId: activeProjectRef.current.workspaceId,
        ownerWorkspaceId: owner?.workspaceId ?? null,
        worktreePath: worktree.path,
        pendingCrossProject: Boolean(
          owner && owner.workspaceId !== activeProjectRef.current.workspaceId,
        ),
      });
      if (owner && owner.workspaceId !== activeProjectRef.current.workspaceId) {
        handleSelectProject(owner);
        recordContinuityIntent({ workspaceId: owner.workspaceId, worktreePath: worktree.path });
        setPendingWorktree(worktree);
        return;
      }
      recordContinuityIntent({ workspaceId: activeProjectRef.current.workspaceId, worktreePath: worktree.path });
      if (activeProjectRef.current.target?.kind === "pairedDaemon" && remoteHostStore.getState().nativeStatus === "unavailable") {
        void pairedHostInventory.refresh();
        setPendingWorktree(worktree);
        return;
      }
      if (selectionMustWait(
        activeProjectRef.current, registeredProjectIdRef.current, getWorkspaceRestoreStatus(activeProjectRef.current.workspaceId),
      )) {
        setPendingRemoteSlug(null);
        setPendingWorktree(worktree);
        // Opening a row asks for it now, whatever a failed attempt left to wait out.
        const { target } = activeProjectRef.current;
        if ((target?.kind === "ssh" || target?.kind === "pairedDaemon") && registeredProjectIdRef.current === null &&
            !registrationInFlightRef.current) triggerManualRegistrationRetry();
        return;
      }
      if (failedListingRef.current === activeProjectRef.current.workspaceId) void refreshWorktreesRef.current({ allowCreate: false });
      runTabOperation(() => ensureTabForWorktree(worktree));
    },
    [ensureTabForWorktree, handleSelectProject, runTabOperation, recordContinuityIntent, triggerManualRegistrationRetry],
  );

  useEffect(() => {
    if (!pendingWorktree) return;
    if (activeRemoteHostRef.current) return;
    // `ensureTabForWorktree` opens nothing while the saved layout is loading. Read the status now:
    // this commit's restore effect may have started that load after the render.
    if (selectionMustWait(activeProject, registeredProjectId, workspaceRestoreStatus)) return;
    const target =
      state.worktrees.find((worktree) => worktree.path === pendingWorktree.path) ??
      inactiveProjectWorktrees[activeProject.workspaceId]?.find((worktree) => worktree.path === pendingWorktree.path) ??
      pendingWorktree;

    switchDebug("worktree.select.pending.resolved", {
      workspaceId: activeProject.workspaceId,
      worktreePath: target.path,
      tabCount: state.layout.tabs.length,
    });
    setPendingWorktree(null);
    const pendingAgent = pendingWorktreeAgentRef.current;
    pendingWorktreeAgentRef.current = null;
    const created = pendingAgent?.path === target.path ? pendingAgent : null;
    runTabOperation(async () => {
      if (!created) {
        await ensureTabForWorktree(target);
        return;
      }
      const agentId = created.agentId;
      await openCreatedWorktree({
        owner: created.owner,
        worktree: target,
        ensureTab: ensureTabForWorktree,
        ensureNewTab: ensureTabForNewWorktree,
        launchAgent: agentId ? () => launchAgentByIdInWorktreeRef.current(target, agentId) : undefined,
      }, worktreeSetupIo);
    });
  }, [
    activeProject.workspaceId,
    activeProject.target,
    ensureTabForWorktree,
    ensureTabForNewWorktree,
    inactiveProjectWorktrees,
    pendingWorktree,
    registeredProjectId,
    workspaceRestoreStatus,
    runTabOperation,
    reportRuntimeError,
    state.layout.tabs.length,
    state.worktrees,
  ]);

  const handleSelectTerminalTab = useCallback(
    (tabId: string) => {
      if (activeRemoteHostRef.current) return;
      const currentState = stateRef.current;
      const tab = currentState.layout.tabs.find((candidate) => candidate.id === tabId);
      if (!tab) return;
      dropQueuedSelection();
      recordContinuityIntent({ workspaceId: activeProjectRef.current.workspaceId, tabId });
      if (!isTerminalTab(tab)) {
        activateTab(tabId);
        return;
      }
      const session = currentState.sessions[tab.sessionId];
      const sessionWorktreePath = session?.worktreePath ?? session?.cwd;
      const worktree = sessionWorktreePath
        ? currentState.worktrees.find((candidate) => candidate.path === sessionWorktreePath)
        : undefined;
      if (!worktree || worktree.path === currentState.activeWorktreePath) {
        activateTab(tabId);
        return;
      }
      void ensureTabForWorktree(worktree)
        .then(() => activateTab(tabId))
        .catch(reportRuntimeError);
    },
    [activateTab, dropQueuedSelection, ensureTabForWorktree, reportRuntimeError, recordContinuityIntent],
  );

  useEffect(() => {
    let live = true;
    let unlisten: (() => void) | undefined;
    void listenForNativeQaTabActivation(activateTab).then(stop => {
      if (live) unlisten = stop; else stop();
    });
    return () => {
      live = false;
      unlisten?.();
    };
  }, [activateTab]);

  const activateRemoteEntry = useCallback(
    (entryId: string) => {
      const { tabId, leafId } = parseRemotePaneId(entryId);
      activateTab(tabId);
      if (leafId) focusPane(tabId, leafId);
    },
    [activateTab, focusPane],
  );

  useEffect(() => {
    if (!pendingRemoteSlug) return;
    // The slug was queued for one project; after a switch elsewhere it must not
    // open a same-named worktree in whichever project is now active.
    if (pendingRemoteSlug.workspaceId !== activeProject.workspaceId) {
      setPendingRemoteSlug(null);
      return;
    }
    if (state.workspaceId && state.workspaceId !== pendingRemoteSlug.workspaceId) return;
    if (selectionMustWait(activeProject, registeredProjectId, workspaceRestoreStatus)) return;
    const target = pendingRemoteSlug.slug
      ? matchWorktreeBySlug(state.worktrees, pendingRemoteSlug.slug)
      : pendingRemoteSlug.worktreePath
        ? state.worktrees.find((wt) => canonicalWorktreeKey(wt.path) === canonicalWorktreeKey(pendingRemoteSlug.worktreePath!))
        : (state.worktrees.find((wt) => canonicalWorktreeKey(wt.path) === canonicalWorktreeKey(activeProject.repoRoot)) ??
           state.worktrees.find((wt) => worktreeIdentity(wt) === null) ??
           state.worktrees[0]);
    if (!target) return;
    const requestedEntryId = pendingRemoteSlug.tabId ?? null;
    setPendingRemoteSlug(null);
    if (pendingRemoteSlug.createTerminal) {
      runTabOperation(() => openTab(target));
      return;
    }
    if (!isTerminalTabInWorktree(state, target, requestedEntryId)) return;
    runTabOperation(() => Promise.resolve(ensureTabForWorktree(target))
      .then(() => {
        if (requestedEntryId) {
          activateRemoteEntry(requestedEntryId);
        }
      }));
  }, [activeProject.repoRoot, activeProject.target, activeProject.workspaceId, activateRemoteEntry, ensureTabForWorktree, openTab, pendingRemoteSlug, registeredProjectId, runTabOperation, state.worktrees, state.workspaceId, workspaceRestoreStatus]);

  const handleRemoteSelectionRequested = useCallback(
    (payload: RemoteSelectionRequestedPayload) => {
      if (!payload || !payload.workspaceId) return;
      // Every window receives the request; only the window holding the remote selection acts.
      if (!isAppStateLeader()) return;
      const targetProject = projectsRef.current.find((p) => p.workspaceId === payload.workspaceId);
      const isCurrentProject = activeProjectRef.current.workspaceId === payload.workspaceId;
      const requestedEntryId = payload.tabId ?? payload.activeTabId ?? null;
      if (payload.createTerminal && (requestedEntryId || payload.sessionId)) return;

      if (payload.sessionId && !requestedEntryId) {
        if (!targetProject) return;
        const snapshot = isCurrentProject ? stateRef.current
          : getHmrWorkspaceState(payload.workspaceId) ?? getWorkspaceSnapshot(payload.workspaceId);
        const session = snapshot && Object.values(snapshot.sessions)
          // An ended pane kept for Retry has no backend id left, only the one it last had.
          .find((candidate) => (candidate.backendSessionId ?? candidate.lastBackendSessionId) === payload.sessionId);
        if (!snapshot || !session || !hasNavigableSession(snapshot, session.id)) return;
        if (isCurrentProject) {
          dispatchWorkspaceAction({ type: "FOCUS_EXISTING_SESSION", sessionId: session.id });
        } else {
          handleSelectProject(targetProject);
          setPendingNotificationTarget({ workspaceId: payload.workspaceId, sessionId: session.id });
        }
        return;
      }

      if (isCurrentProject) {
        if (!requestedEntryId) {
          setPendingRemoteSlug({
            workspaceId: payload.workspaceId,
            slug: payload.worktreeSlug ?? null,
            worktreePath: payload.worktreePath ?? null,
            createTerminal: payload.createTerminal,
          });
          return;
        }
        const targetWorktree = payload.worktreeSlug
          ? matchWorktreeBySlug(stateRef.current.worktrees, payload.worktreeSlug)
          : payload.worktreePath
            ? stateRef.current.worktrees.find((wt) => canonicalWorktreeKey(wt.path) === canonicalWorktreeKey(payload.worktreePath!))
            : (stateRef.current.worktrees.find((wt) => canonicalWorktreeKey(wt.path) === canonicalWorktreeKey(activeProjectRef.current.repoRoot)) ??
               stateRef.current.worktrees.find((wt) => worktreeIdentity(wt) === null) ??
               stateRef.current.worktrees[0]);

        if (targetWorktree) {
          if (!isTerminalTabInWorktree(stateRef.current, targetWorktree, requestedEntryId)) return;
          if (targetWorktree.path === stateRef.current.activeWorktreePath) {
            if (requestedEntryId) {
              activateRemoteEntry(requestedEntryId);
            }
          } else {
            void Promise.resolve(ensureTabForWorktree(targetWorktree))
              .then(() => {
                if (requestedEntryId) {
                  activateRemoteEntry(requestedEntryId);
                }
              })
              .catch(reportRuntimeError);
          }
        }
      } else if (targetProject) {
        handleSelectProject(targetProject);
        setPendingRemoteSlug({
          workspaceId: targetProject.workspaceId,
          slug: payload.worktreeSlug ?? null,
          worktreePath: payload.worktreePath ?? null,
          tabId: requestedEntryId,
          createTerminal: payload.createTerminal,
        });
      }
    },
    [activateRemoteEntry, dispatchWorkspaceAction, ensureTabForWorktree, handleSelectProject, isAppStateLeader, reportRuntimeError],
  );

  useEffect(() => {
    let unlisten: (() => void) | null = null;
    let cancelled = false;
    void onRemoteSelectionRequested(handleRemoteSelectionRequested).then((dispose: () => void) => {
      if (cancelled) dispose();
      else unlisten = dispose;
    });
    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, [handleRemoteSelectionRequested]);

  // A click that names a session with no pane here is not a dead end: the tab can be closed while
  // its PTY keeps running in the daemon. The queue lives further down (next to the adoption drain),
  // so it is reached through a ref; the drain reports it when the daemon no longer runs it.
  const requeueUnnavigableSessionRef = useRef<(target: NotificationTarget) => void>(() => {});

  const handleNotificationTarget = useCallback(
    (target: NotificationTarget) => {
      if (!target) return;
      if (target.mail?.emailId) {
        handleOpenMailTarget(target.mail);
        return;
      }
      if (!target.workspaceId || !target.sessionId) return;
      const project = projectsRef.current.find((candidate) => candidate.workspaceId === target.workspaceId);
      // An unregistered/removed project is stale: never navigate or fall back to another pane.
      if (!project) return;
      dropQueuedSelection();
      if (activeProjectRef.current.workspaceId === target.workspaceId) {
        // No pane here shows the session. If the daemon still runs it, the tab was closed while
        // the PTY kept running: re-attach it through the adoption queue instead of doing nothing.
        // Only a session the daemon no longer has is reported as gone.
        if (!hasNavigableSession(stateRef.current, target.sessionId)) {
          requeueUnnavigableSessionRef.current(target);
          return;
        }
        dispatchWorkspaceAction({ type: "FOCUS_EXISTING_SESSION", sessionId: target.sessionId });
        return;
      }
      // Cross-project: inspect the target workspace's cached state BEFORE switching. A stale or
      // closed session must not yank the user into another project. Match how the workspace will
      // mount (HMR first, then the persisted snapshot).
      const cached = getHmrWorkspaceState(target.workspaceId) ?? getWorkspaceSnapshot(target.workspaceId);
      if (!cached || !hasNavigableSession(cached, target.sessionId)) {
        requeueUnnavigableSessionRef.current(target);
        return;
      }
      handleSelectProject(project);
      setPendingNotificationTarget(target);
    },
    [dispatchWorkspaceAction, dropQueuedSelection, handleOpenMailTarget, handleSelectProject],
  );

  // The supervisor's pane open in its own view over the supervisor screen (`SupervisorTerminalView`).
  const [viewedSupervisorPane, setViewedSupervisorPane] = useState<string | null>(null);
  // Set while the view is on screen; shortcuts and menu items ask `supervisorViewTakes` with it.
  const closeSupervisorViewRef = useRef<(() => void) | null>(null);
  const closeSupervisorView = useMemo(
    () => (activityMode === "supervisor" && viewedSupervisorPane ? () => setViewedSupervisorPane(null) : null),
    [activityMode, viewedSupervisorPane],
  );
  closeSupervisorViewRef.current = closeSupervisorView;
  // A Supervisor panel row names a session by `<hostId>:<backendSessionId>`; focus the pane that
  // runs it through the same path a notification uses (no unmount, no new surface). A session of
  // this computer that no pane shows yet (an agent or the supervisor started it) is attached as an
  // active tab through the window-adoption queue: nothing is spawned or closed.
  const handleFocusSupervisorSession = useCallback((sessionRef: string, cwd: string | null = null) => {
    dropQueuedSelection();
    const target = findSessionByBackendId(sessionRef, [
      [activeProjectRef.current.workspaceId, stateRef.current],
      ...listWorkspaceSnapshots(),
    ]);
    // A pane a person may see opens as a tab of an open project of this computer.
    const openInTab = (backendSessionId: string) => {
      const adopt = (workspaceId?: string) => {
        setPendingAdoptions((queue) => [
          ...queue,
          {
            backendSessionIds: [backendSessionId],
            activate: true,
            ...(workspaceId ? { workspaceId } : {}),
            attemptGenerations: {},
            attempts: 0,
            origin: "supervisor",
          },
        ]);
        selectActivityMode("worktrees");
        // The adoption runs asynchronously over the daemon, so without this the click looks
        // like a no-op until the tab appears (or until the miss toast fires).
        toast.info("Opening this session…");
      };
      // A tab needs a worktree of an open project of this computer (an SSH or paired project's
      // tab runs on that host): otherwise a project of this computer is opened for it, or the
      // session's folder is added as one.
      const openable = projectsRef.current.filter((project) => !isAccountPlaceholderWorkspaceId(project.workspaceId));
      const shown = activeProjectRef.current;
      const place = placePane({
        projects: openable,
        active: openable.some((project) => project.workspaceId === shown.workspaceId) ? shown : null,
        cwd,
      });
      if (place.kind === "none") {
        toast.info("Open a project on this computer to show this session");
        return;
      }
      if (place.kind === "register") {
        void registerProject({ workspaceId: deriveWorkspaceId(place.repoPath, projectsRef.current), repoPath: place.repoPath })
          .then((project) => {
            handleRegisteredProject(project);
            adopt(project.workspaceId);
          })
          .catch((error: unknown) =>
            toastError(error, "Couldn't open this session's folder as a project."),
          );
        return;
      }
      if (place.kind === "switch") {
        adopt(place.workspaceId);
        return;
      }
      // A tab needs a worktree of the open project; without one the adoption would wait forever.
      if (stateRef.current.worktrees.length === 0) {
        toast.info("Open a project to show this session");
        return;
      }
      adopt();
    };
    if (!target) {
      const backendSessionId = localBackendSessionId(sessionRef);
      if (backendSessionId) {
        // A pane of the supervisor's work is in no listing a person reads and never becomes a
        // tab: it opens in the supervisor screen's own terminal view instead. On a transient IPC
        // error, stay in the supervisor terminal view rather than adopting a hidden pane as a tab.
        void listTerminalSessions()
          .then((live) => live.some((summary) => summary.sessionId === backendSessionId))
          .catch(() => false)
          .then((listed) => {
            if (listed) {
              openInTab(backendSessionId);
              return;
            }
            selectActivityMode("supervisor");
            setViewedSupervisorPane(backendSessionId);
          });
        return;
      }
      toast.info("That session is not open on this computer");
      return;
    }
    // A row can name a pane this window cannot focus (its tab closed while the agent kept
    // running). Say so instead of returning silently through the notification path.
    if (target.workspaceId === activeProjectRef.current.workspaceId) {
      if (!hasNavigableSession(stateRef.current, target.sessionId)) {
        toast.info("That session's tab is closed. Open it again to see it here.");
        return;
      }
    } else {
      const cached = getHmrWorkspaceState(target.workspaceId) ?? getWorkspaceSnapshot(target.workspaceId);
      if (!cached || !hasNavigableSession(cached, target.sessionId)) {
        toast.info("That session's tab is closed. Open it again to see it here.");
        return;
      }
    }
    selectActivityMode("worktrees");
    handleNotificationTarget(target);
    flashPane(target.sessionId);
  }, [dropQueuedSelection, handleNotificationTarget, handleRegisteredProject, selectActivityMode]);

  // A pane the supervisor opened on this computer for the owner (a continued History chat).
  useEffect(
    () => onOpenPaneRequest(({ sessionId, cwd }) => handleFocusSupervisorSession(`local:${sessionId}`, cwd ?? null)),
    [handleFocusSupervisorSession],
  );

  const handleAcknowledgeInboxItem = useCallback((item: AttentionItem) => {
    void dispatchAttentionAction({ type: "acknowledge", key: item.key }).catch((error) =>
      reportRuntimeErrorRef.current(error),
    );
  }, []);

  const handleAcknowledgeAllInbox = useCallback(() => {
    void dispatchAttentionAction({ type: "acknowledgeAll" }).catch((error) =>
      reportRuntimeErrorRef.current(error),
    );
  }, []);

  const handleFocusInboxItem = useCallback((item: AttentionItem) => {
    handleAcknowledgeInboxItem(item);
    if (item.key.type === "mail") {
      handleOpenMailTarget({ accountId: item.key.accountId, emailId: item.key.emailId });
      return;
    }
    if (item.key.type === "browserApproval" || item.key.type === "browserPage") {
      selectActivityMode("browser");
      return;
    }
    if (item.key.type === "supervisorChat" || item.key.type === "supervisorGoal") {
      selectActivityMode("supervisor");
      return;
    }
    if (item.key.type === "system") {
      if (item.key.kind === "mcp") {
        handleOpenSettingsRef.current("mcp");
      } else if (item.key.kind === "vaultApproval") {
        handleOpenSettingsRef.current("vault");
      } else if (item.key.kind === "remoteMicrophone") {
        handleOpenSettingsRef.current("remote");
      } else {
        handleOpenSettingsRef.current("notifications");
      }
      return;
    }
    if (item.key.type === "session") {
      const sessionRef = `${item.key.hostId}:${item.key.backendSessionId}`;
      const target = findSessionByBackendId(sessionRef, [
        [activeProjectRef.current.workspaceId, stateRef.current],
        ...listWorkspaceSnapshots(),
      ]);
      if (target) {
        const cached = target.workspaceId === activeProjectRef.current.workspaceId
          ? stateRef.current
          : getHmrWorkspaceState(target.workspaceId) ?? getWorkspaceSnapshot(target.workspaceId);
        if (cached && hasNavigableSession(cached, target.sessionId)) {
          selectActivityMode("worktrees");
          handleNotificationTarget(target);
          flashPane(target.sessionId);
          return;
        }
      }
      const workspaceHint = item.target?.type === "session" ? item.target.workspaceHint : null;
      if (workspaceHint) {
        const hintedProject = projectsRef.current.find((candidate) => candidate.workspaceId === workspaceHint);
        if (hintedProject && hintedProject.workspaceId !== activeProjectRef.current.workspaceId) {
          selectActivityMode("worktrees");
          handleSelectProject(hintedProject);
          return;
        }
      }
      if (item.workspaceLabel) {
        const project = projectsRef.current.find((candidate) =>
          candidate.workspaceId === item.workspaceLabel
          || candidate.repoRoot.split(/[\\/]/).filter(Boolean).pop() === item.workspaceLabel);
        if (project && project.workspaceId !== activeProjectRef.current.workspaceId) {
          selectActivityMode("worktrees");
          handleSelectProject(project);
          return;
        }
      }
      handleFocusSupervisorSession(sessionRef);
      return;
    }
  }, [
    handleAcknowledgeInboxItem,
    handleFocusSupervisorSession,
    handleNotificationTarget,
    handleOpenMailTarget,
    handleSelectProject,
    selectActivityMode,
  ]);

  useEffect(() => {
    if (!pendingNotificationTarget) return;
    if (pendingNotificationTarget.workspaceId !== activeProject.workspaceId) {
      setPendingNotificationTarget(null);
      return;
    }
    // Apply only after the desired workspace state is mounted; applying against the outgoing
    // state would focus the wrong pane.
    if (state.workspaceId !== pendingNotificationTarget.workspaceId) return;
    // Now mounted: navigate if still navigable, otherwise drop the pending target so a session
    // that closed during the switch neither lingers nor triggers a fallback selection.
    const sessionId = pendingNotificationTarget.sessionId;
    setPendingNotificationTarget(null);
    if (hasNavigableSession(state, sessionId)) {
      dispatchWorkspaceAction({ type: "FOCUS_EXISTING_SESSION", sessionId });
    }
  }, [
    activeProject.workspaceId,
    dispatchWorkspaceAction,
    pendingNotificationTarget,
    state.sessions,
    state.workspaceId,
  ]);

  const handleNotificationTargetRef = useRef(handleNotificationTarget);
  handleNotificationTargetRef.current = handleNotificationTarget;
  const handleFocusSupervisorSessionRef = useRef(handleFocusSupervisorSession);
  handleFocusSupervisorSessionRef.current = handleFocusSupervisorSession;
  useAttentionNavigation(
    {
      onSelectActivityMode: selectActivityMode,
      onNavigateSupervisorChat: (target) => {
        setSupervisorChatLink(target.threadId);
        selectActivityMode("supervisor");
      },
      onNavigateSession: (target) => {
        const sessionRef = `${target.hostId}:${target.backendSessionId}`;
        const found = findSessionByBackendId(sessionRef, [
          [activeProjectRef.current.workspaceId, stateRef.current],
          ...listWorkspaceSnapshots(),
        ]);
        if (found) {
          handleNotificationTargetRef.current(found);
          flashPane(found.sessionId);
          return;
        }
        if (target.workspaceHint) {
          const project = projectsRef.current.find((candidate) => candidate.workspaceId === target.workspaceHint);
          if (project && project.workspaceId !== activeProjectRef.current.workspaceId) {
            handleSelectProject(project);
            return;
          }
        }
        handleFocusSupervisorSessionRef.current(sessionRef);
      },
      onNavigateMail: handleOpenMailTarget,
      onError: (error) => reportRuntimeErrorRef.current(error),
    },
    isNativeRuntime,
  );

  const refuseTerminalOpen = useCallback((reason: string, message: string) => {
    switchDebug("terminal.open.refused", { workspaceId: activeProjectRef.current.workspaceId, reason });
    toast.warning(message);
  }, []);

  // `profileId` switches the terminal profile first (`null` is Default); without it the tab opens
  // with the profile already in use.
  // `startIn` opens it somewhere other than the worktree root or the profile's start folder.
  const handleAddTerminalTab = useCallback((shell?: string, targetWorktree?: Worktree, profileId?: string | null, startIn?: OpenTabOptions) => {
    // Mail and Remote Desktop modes hide the worktree layout, so a terminal-tab shortcut must not
    // mutate it invisibly unless a caller explicitly targeted a worktree (e.g. Command Palette).
    if (!targetWorktree && (activityModeRef.current === "mail" || activityModeRef.current === "remoteDesktop")) return;
    // Every refusal below used to return silently, so a click on "New Terminal" could do nothing
    // with no trace. Say why, and record it so a release log shows which guard fired.
    if (activeRemoteHostRef.current) {
      refuseTerminalOpen("remote-host-active", "Terminal was not opened because a remote host is active.");
      return;
    }
    if (activeProjectRef.current.target?.kind === "pairedDaemon" && remoteHostStore.getState().machineFeaturesEnabled !== true) {
      refuseTerminalOpen("paired-features-disabled", "Terminal was not opened: paired machine features are not enabled.");
      return;
    }
    if (
      (activeProjectRef.current.target?.kind === "ssh" || activeProjectRef.current.target?.kind === "pairedDaemon") &&
      registeredProjectIdRef.current !== activeProjectRef.current.workspaceId
    ) {
      refuseTerminalOpen("project-not-registered", "Terminal was not opened: this project is still connecting.");
      return;
    }
    const activeWt = targetWorktree ?? activeWorktreeRef.current ?? stateRef.current.worktrees[0];
    if (!activeWt) {
      refuseTerminalOpen("no-active-worktree", "Terminal was not opened: no worktree is selected.");
      return;
    }
    if (targetWorktree) {
      recordContinuityIntent({ workspaceId: activeProjectRef.current.workspaceId, worktreePath: targetWorktree.path });
    }
    const startedWorkspaceId = activeProjectRef.current.workspaceId;
    dropQueuedSelection();
    runTabOperation(async () => {
      if (profileId !== undefined) {
        setActiveTerminalProfile(profileId);
        // The native side gives a new terminal its shell and environment, so it needs the profile first.
        if (!(await applyActiveTerminalProfile())) {
          refuseTerminalOpen("profile-not-applied", "Terminal was not opened: its profile could not be applied. Try again.");
          return null;
        }
      }
      // Another computer's worktree has its own folders; a profile's start folder is for this one's.
      const folder = isRemoteProject(activeProjectRef.current) ? null : getActiveTerminalProfile()?.cwd;
      const options = startIn ?? (folder ? { cwd: profileStartFolder(activeWt.path, folder) } : undefined);
      const tabId = options
        ? await openTab(activeWt, undefined, undefined, shell, undefined, options)
        : await openTab(activeWt, undefined, undefined, shell);
      // openTab discards the new terminal when the workspace changed while it was spawning;
      // closing the pending tab intentionally also returns null and needs no warning.
      if (tabId === null && activeProjectRef.current.workspaceId !== startedWorkspaceId) {
        toast.warning("Terminal was not opened because the workspace changed while it was starting. Try again.");
      }
      return tabId;
    });
  }, [dropQueuedSelection, openTab, recordContinuityIntent, refuseTerminalOpen, runTabOperation]);
  const handleAddTabFromMenu = useCallback(
    (shell?: string, profileId?: string | null) => handleAddTerminalTab(shell, undefined, profileId),
    [handleAddTerminalTab],
  );

  // Starts an agent in a new tab of the given worktree of the active project, which need not be
  // the active worktree (a freshly created one is not selected yet).
  const launchAgentInWorktree = useCallback(
    async (
      targetWorktree: Worktree,
      agent: { name: string; command: string; args: string },
      options: { view?: PaneView; accountId?: string | null } = {},
    ) => {
      const accountId = options.accountId ?? null;
      if (activeRemoteHostRef.current) {
        refuseTerminalOpen("remote-host-active", "Terminal was not opened because a remote host is active.");
        return;
      }
      if (activeProjectRef.current.target?.kind === "pairedDaemon" && remoteHostStore.getState().machineFeaturesEnabled !== true) {
        refuseTerminalOpen("paired-features-disabled", "Terminal was not opened: paired machine features are not enabled.");
        return;
      }
      if (
        (activeProjectRef.current.target?.kind === "ssh" || activeProjectRef.current.target?.kind === "pairedDaemon") &&
        registeredProjectIdRef.current !== activeProjectRef.current.workspaceId
      ) {
        refuseTerminalOpen("project-not-registered", "Terminal was not opened: this project is still connecting.");
        return;
      }
      // Account homes live on this computer, so a picked account applies only to local projects.
      if (
        accountId &&
        (activeProjectRef.current.target?.kind === "ssh" || activeProjectRef.current.target?.kind === "pairedDaemon")
      ) {
        refuseTerminalOpen("account-remote-project", "Terminal was not opened: an account can be picked only for agents on this computer.");
        return;
      }
      try {
        const fullCommand = `${agent.command} ${agent.args}`.trim();
        // argv[0] is the configured command verbatim (it may be a path with spaces or
        // backslashes); only the argument string is split.
        const command = agent.command.trim();
        const args = splitAgentArgs(agent.args);
        const label = agent.name.charAt(0).toUpperCase() + agent.name.slice(1);
        const startedWorkspaceId = activeProjectRef.current.workspaceId;
        const tabId = await openTab(
          targetWorktree,
          label,
          undefined,
          undefined,
          options.view,
          {
            ...(command
              ? { startup: { kind: "agentLaunch", command, args, ...(accountId ? { accountId } : {}) } }
              : {}),
            ...(options.view === "chat" ? { agentType: agent.name } : {}),
            ...(command && !accountId ? { fallbackCommand: fullCommand } : {}),
          },
        );
        if (tabId === null) {
          if (activeProjectRef.current.workspaceId !== startedWorkspaceId) {
            toast.warning("Terminal was not opened because the workspace changed while it was starting. Try again.");
          }
          return;
        }
        if (options.view === "chat") {
          saveLastChatAgentId(agent.name);
        }
      } catch (error) {
        reportRuntimeError(error);
      }
    },
    [openTab, refuseTerminalOpen, reportRuntimeError],
  );

  const handleLaunchAgent = useCallback(
    async (agent: { name: string; command: string; args: string }, accountId?: string | null) => {
      dropQueuedSelection();
      const targetWorktree = activeWorktreeRef.current ?? stateRef.current.worktrees[0];
      if (!targetWorktree) {
        refuseTerminalOpen("no-active-worktree", "Terminal was not opened: no worktree is selected.");
        return;
      }
      await launchAgentInWorktree(targetWorktree, agent, { accountId });
    },
    [dropQueuedSelection, launchAgentInWorktree, refuseTerminalOpen],
  );

  // Read-only discovery of `.ferryx/actions.json` manifests for local projects (never auto-runs).
  useEffect(() => {
    if (!isNativeRuntime) return;
    let cancelled = false;
    const localProjects = projects.filter(
      (project) =>
        !isRemoteProject(project) &&
        !isAccountPlaceholderWorkspaceId(project.workspaceId) &&
        project.workspaceId.length > 0,
    );
    void Promise.all(
      localProjects.map(async (project) => {
        try {
          const manifest = await listWorkspaceActions(project.workspaceId);
          return [project.workspaceId, manifest] as const;
        } catch {
          return null;
        }
      }),
    ).then((entries) => {
      if (cancelled) return;
      const next: Record<string, WorkspaceActionsManifest> = {};
      for (const entry of entries) {
        if (entry) next[entry[0]] = entry[1];
      }
      setWorkspaceActionManifestsByProject(next);
    });
    return () => {
      cancelled = true;
    };
  }, [isNativeRuntime, projects]);

  useEffect(() => {
    if (!isNativeRuntime || isRemoteProject(activeProject) || isAccountPlaceholderWorkspaceId(activeProject.workspaceId)) {
      setActiveWorktreeActionsManifest(null);
      return;
    }
    let cancelled = false;
    const wtPath = activeWorktree?.path ?? null;
    void listWorkspaceActions(activeProject.workspaceId, wtPath)
      .then((manifest) => {
        if (!cancelled) setActiveWorktreeActionsManifest(manifest);
      })
      .catch(() => {
        if (!cancelled) setActiveWorktreeActionsManifest(null);
      });
    return () => {
      cancelled = true;
    };
  }, [activeProject, activeWorktree?.path, isNativeRuntime]);

  const workspaceActionsByProject = useMemo(() => {
    const map: Record<string, readonly ProjectWorkspaceAction[]> = {};
    for (const [workspaceId, manifest] of Object.entries(workspaceActionManifestsByProject)) {
      if (manifest.actions.length > 0) map[workspaceId] = manifest.actions;
    }
    if (activeWorktreeActionsManifest && activeWorktreeActionsManifest.actions.length > 0) {
      map[activeProject.workspaceId] = activeWorktreeActionsManifest.actions;
    }
    return map;
  }, [activeProject.workspaceId, activeWorktreeActionsManifest, workspaceActionManifestsByProject]);

  const activeWorkspaceActionsManifest =
    activeWorktreeActionsManifest ?? workspaceActionManifestsByProject[activeProject.workspaceId] ?? null;
  const activeWorkspaceActions = activeWorkspaceActionsManifest?.actions ?? [];

  const executeWorkspaceAction = useCallback(
    async (
      project: RegisteredProject,
      worktree: Worktree,
      manifest: WorkspaceActionsManifest,
      action: ProjectWorkspaceAction,
    ) => {
      if (activeRemoteHostRef.current) {
        refuseTerminalOpen("remote-host-active", "Terminal was not opened because a remote host is active.");
        return;
      }
      if (isRemoteProject(project)) {
        toast.warning("Workspace actions are only supported for local workspaces.");
        return;
      }
      if (activeProjectRef.current.workspaceId !== project.workspaceId) {
        toast.warning("Switched away from the target project before the action ran. Try again.");
        return;
      }
      let resolvedCwd: string;
      try {
        resolvedCwd = resolveWorkspaceActionCwd(manifest.rootPath || worktree.path, action.cwdRelative);
      } catch (error) {
        toastError(error, "Refused workspace action: invalid working directory.");
        return;
      }
      if (activityModeRef.current !== "worktrees") {
        selectActivityMode("worktrees");
      }
      dropQueuedSelection();
      try {
        await openTab(worktree, action.label, undefined, undefined, "terminal", {
          cwd: resolvedCwd,
          startup: workspaceActionStartup(action),
        });
      } catch (error) {
        reportRuntimeError(error);
      }
    },
    [dropQueuedSelection, openTab, refuseTerminalOpen, reportRuntimeError, selectActivityMode],
  );

  const handleRequestWorkspaceAction = useCallback(
    (project: RegisteredProject, action: ProjectWorkspaceAction) => {
      if (isRemoteProject(project)) return;
      const isActive = project.workspaceId === activeProjectRef.current.workspaceId;
      const manifest =
        (isActive ? activeWorktreeActionsManifest : null) ??
        workspaceActionManifestsByProject[project.workspaceId] ??
        { version: 1, actions: [action], rootPath: project.repoRoot, sourcePath: null, digest: null };
      const targetWorktree = isActive
        ? activeWorktreeRef.current ?? stateRef.current.worktrees[0] ?? projectRootWorktree(project)
        : projectRootWorktree(project);

      if (!isActive) {
        handleSelectProject(project);
        // Always confirm when switching projects so the target workspace mounts before launch.
        setPendingWorkspaceAction({ project, worktree: targetWorktree, manifest, action });
        return;
      }
      if (requiresWorkspaceActionConfirmation(action, manifest)) {
        setPendingWorkspaceAction({ project, worktree: targetWorktree, manifest, action });
        return;
      }
      void executeWorkspaceAction(project, targetWorktree, manifest, action);
    },
    [activeWorktreeActionsManifest, executeWorkspaceAction, handleSelectProject, workspaceActionManifestsByProject],
  );

  const handleRequestActiveWorkspaceAction = useCallback(
    (action: ProjectWorkspaceAction) => {
      handleRequestWorkspaceAction(activeProjectRef.current, action);
    },
    [handleRequestWorkspaceAction],
  );

  // New chats may start in any project's view; whether a pane shows chat is decided per pane:
  // every local pane, and in an SSH or paired project only a pane this daemon proxies to its owner.
  // "View another machine" mode has its own chat, so neither applies there.
  const chatLaunchAvailable = !activeRemoteHost;
  const chatLaunchAvailableRef = useRef(chatLaunchAvailable);
  chatLaunchAvailableRef.current = chatLaunchAvailable;
  const activeProjectHostLabel = projectHostLabel(activeProject);
  const paneChatAvailable = useCallback((tabId: string, leafId: string) => {
    if (activeRemoteHostRef.current) return false;
    const live = stateRef.current;
    const sessionId = live.layout.layoutsByTabId?.[tabId]?.sessionIdsByLeafId?.[leafId];
    const session = sessionId ? live.sessions[sessionId] : undefined;
    // The same merged activity the pane header shows its chat button from: a paired pane's agent can
    // be known from its owner before this desktop's own detection names it.
    const paneActivity = sessionId ? activity.getViews().paneActivityBySessionId?.[sessionId] : undefined;
    if (!isChatSupportedAgent(session?.agentType ?? paneActivity?.agentType)) return false;
    return isChatCapablePane(activeProjectRef.current, session?.backendSessionId);
  }, [activity]);

  const handleNewChat = useCallback(
    async (agent: { name: string; command: string; args: string }) => {
      if (!chatLaunchAvailableRef.current) {
        refuseTerminalOpen("chat-unavailable", REMOTE_HOST_CHAT_REFUSAL);
        return;
      }
      const targetWorktree = activeWorktreeRef.current ?? stateRef.current.worktrees[0];
      if (!targetWorktree) {
        refuseTerminalOpen("no-active-worktree", "Terminal was not opened: no worktree is selected.");
        return;
      }
      dropQueuedSelection();
      await launchAgentInWorktree(targetWorktree, agent, { view: "chat" });
    },
    [dropQueuedSelection, launchAgentInWorktree, refuseTerminalOpen],
  );

  const handleNewChatShortcut = useCallback(() => {
    if (activityModeRef.current === "mail" || activityModeRef.current === "remoteDesktop") return;
    if (!chatLaunchAvailableRef.current) {
      refuseTerminalOpen("chat-unavailable", REMOTE_HOST_CHAT_REFUSAL);
      return;
    }
    const agent = pickChatAgent(
      chatSupportedAgents(getLaunchableAgents(resolvedAgentsRef.current)),
      loadLastChatAgentId(),
      agentSettingsRef.current.defaultAgentId,
    );
    if (!agent) {
      toast.warning("No chat-capable agent is enabled. Enable one in Agent settings.");
      return;
    }
    void handleNewChat(agent);
  }, [handleNewChat, refuseTerminalOpen]);

  // Resolves a dialog's agent choice against the agents launchable right now.
  const launchAgentByIdInWorktree = useCallback(
    async (targetWorktree: Worktree, agentId: string) => {
      const agent = getLaunchableAgents(resolvedAgentsRef.current).find((candidate) => candidate.name === agentId);
      if (!agent) {
        toast.warning(`${agentId} is not available, so the new worktree opened with a shell only.`);
        return;
      }
      await launchAgentInWorktree(targetWorktree, agent);
    },
    [launchAgentInWorktree],
  );
  launchAgentByIdInWorktreeRef.current = launchAgentByIdInWorktree;

  // Opens a just-created worktree in its tab and starts the chosen agent there; shared by
  // the Add Worktree dialog and the onboarding first-worktree step.
  // Reopening setup with projects already present tries the active project, when it is local.
  const onboardingTryProject =
    onboardingAddedProject ??
    (activeProject !== DEFAULT_PROJECT && (activeProject.target?.kind ?? "local") === "local" ? activeProject : null);
  // Local projects supervisor setup maps (onboarding step and setup banner).
  const setupProjects = useMemo(() => setupProjectsFrom(projects), [projects]);

  // Creating a worktree is a request to look at it: the sidebar opens (when the setting is on) and
  // the owning project's group expands, so the new row is visible instead of hidden behind a
  // collapsed group the user closed long ago. A worktree created while the sidebar is closed used
  // to appear nowhere at all.
  const handleRevealGroupHandled = useCallback(() => setRevealGroupRequest(null), []);

  const revealWorktreeProject = useCallback((owner: RegisteredProject) => {
    if (!loadRevealOnWorktreeCreate()) return;
    const group = groupProjects(deduplicateSidebarProjects(projectsRef.current, sshHostsRef.current, remoteHostStore.getState(), liveSshWorkspaceIdsRef.current)).find((candidate) =>
      candidate.memberProjects.some((member) => member.workspaceId === owner.workspaceId),
    );
    setIsSidebarOpen((current) => {
      if (current) return current;
      persistSidebarOpen(true);
      return true;
    });
    revealGroupRequestIdRef.current += 1;
    setRevealGroupRequest({ groupId: group?.groupId ?? owner.workspaceId, id: revealGroupRequestIdRef.current });
  }, []);

  const handleWorktreeCreated = useCallback(
    async (owner: RegisteredProject, worktree: Worktree, launch?: WorktreeAgentLaunch) => {
      if (activeRemoteHostRef.current) return;
      revealWorktreeProject(owner);
      if (owner.workspaceId !== activeProjectRef.current.workspaceId) {
        // The project switch clears any pending worktree and its agent, so record them after it.
        handleSelectProject(owner);
        pendingWorktreeAgentRef.current = { path: worktree.path, agentId: launch?.agentId ?? null, owner };
        setPendingWorktree(worktree);
        return;
      }
      await refreshWorktrees();
      await openCreatedWorktree({
        owner,
        worktree,
        ensureTab: (target) => ensureTabForWorktree(target).catch(reportRuntimeError),
        ensureNewTab: (target, setup) => ensureTabForNewWorktree(target, setup).catch((error: unknown) => {
          reportRuntimeError(error);
          return { tabId: null, createdBackendSessionId: null, typeSetupCommand: false };
        }),
        launchAgent: launch ? () => launchAgentByIdInWorktree(worktree, launch.agentId) : undefined,
      }, worktreeSetupIo);
    },
    [ensureTabForNewWorktree, ensureTabForWorktree, handleSelectProject, launchAgentByIdInWorktree, refreshWorktrees, reportRuntimeError, revealWorktreeProject],
  );

  useEffect(() => {
    let unlisten: (() => void) | null = null;
    let cancelled = false;
    void onNewTerminalTabMenu(() => {
      if (supervisorViewTakes("tab.newTerminal", closeSupervisorViewRef.current)) return;
      if (!activeRemoteHostRef.current && forwardCapturedRemoteDesktopShortcut("cmdT")) return;
      // Browser mode shows no worktree layout, so the macOS monitor's Cmd+T (and the menu item)
      // opens a Maho tab instead of an invisible terminal tab.
      if (!activeRemoteHostRef.current && routeActionToBrowserMode("tab-new-browser", activityModeRef.current)) return;
      // Delegate even while a remote host is active: handleAddTerminalTab() refuses with a visible
      // reason, where returning here left the native "New Tab" menu item doing nothing at all.
      handleAddTerminalTab();
    }).then((dispose) => {
      if (cancelled) dispose();
      else unlisten = dispose;
    });
    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, [handleAddTerminalTab]);

  // Shared with Browser mode and persisted (never private tabs), so a closed tab or split pane
  // can be reopened from either surface and after a restart.
  const closedTabStackRef = useRef(sharedClosedTabStack());
  const closingTargetsRef = useRef(new Set<string>());

  const rememberClosedBrowser = useCallback(
    (browser: { url?: string; profileId?: string; worktreePath?: string }) => {
      if (!browser.url) return;
      closedTabStackRef.current.push({
        kind: "browser",
        url: browser.url,
        profileId: browser.profileId,
        worktreePath: browser.worktreePath,
      });
    },
    [],
  );

  const rememberClosedTab = useCallback(
    (tabId: string) => {
      const tab = getTabById(stateRef.current, tabId);
      if (tab?.kind === "browser") {
        rememberClosedBrowser(tab);
      } else if (tab?.kind === "file") {
        closedTabStackRef.current.push({
          kind: "file",
          source: {
            leafId: tab.previewId,
            sessionId: tab.previewId,
            backendSessionId: tab.backendSessionId,
            workspaceId: tab.workspaceId,
          },
          request: {
            path: tab.path,
            backendSessionId: tab.backendSessionId,
            line: tab.line,
            col: tab.col,
          },
        });
      }
    },
    [rememberClosedBrowser],
  );

  const performClose = useCallback(
    (target: CloseTarget) => {
      const key = target.kind === "pane"
        ? `pane:${target.tabId}:${target.leafId}`
        : target.kind === "batch"
          ? `batch:${target.mode}:${target.tabId}`
          : `tab:${target.tabId}`;
      if (closingTargetsRef.current.has(key)) return;
      closingTargetsRef.current.add(key);
      const settle = () => closingTargetsRef.current.delete(key);

      if (target.kind === "batch") {
        // Each tab in the batch is reopenable on its own, in the order it was closed.
        for (const tabId of getCloseBatchTabIds(stateRef.current, target.tabId, target.mode)) {
          rememberClosedTab(tabId);
        }
        const batch = target.mode === "others"
          ? closeOtherTabs(target.tabId)
          : target.mode === "right"
            ? closeTabsToRight(target.tabId)
            : closeTabsToLeft(target.tabId);
        void batch.catch(reportRuntimeError).finally(settle);
        return;
      }

      // A pane close stays a pane close: the store's `closePane` delegates to `closeTab`
      // itself when the leaf is the tab's only pane, so promoting here would change which
      // store command runs for every split-less tab.
      if (target.kind === "pane") {
        const tabLayout = getTabLayoutById(stateRef.current, target.tabId);
        const content = tabLayout?.contentsByLeafId?.[target.leafId];
        if (content?.kind === "browser") {
          rememberClosedBrowser(content.browser ?? content);
        } else if (!content && (!tabLayout || tabLayout.root.type === "leaf")) {
          // A split-less tab may carry no per-leaf content: closing its only pane closes the tab.
          rememberClosedTab(target.tabId);
        }
        void closePane(target.tabId, target.leafId).catch(reportRuntimeError).finally(settle);
        return;
      }

      rememberClosedTab(target.tabId);
      void closeTab(target.tabId).catch(reportRuntimeError).finally(settle);
    },
    [closeOtherTabs, closePane, closeTab, closeTabsToLeft, closeTabsToRight, rememberClosedBrowser, rememberClosedTab, reportRuntimeError],
  );

  const requestClose = useCallback(
    (target: CloseTarget) => {
      if (activeRemoteHostRef.current) return;
      const currentState = stateRef.current;
      const runningSessionIds = runningAgentSessionIds(currentState);
      const labelForTab = (tabId: string) => {
        const tab = getTabById(stateRef.current, tabId);
        if (!tab) return "";
        return isTerminalTab(tab) ? staticTabLabel(tab) : tab.label;
      };
      const assessment = assessClose(
        { state: currentState, confirmSinglePane: generalSettings.confirmCloseTab, runningSessionIds, labelForTab },
        target,
      );
      if (assessment.decision === "refuse") return;
      if (assessment.decision === "close") {
        performClose(assessment.target);
        return;
      }
      setPendingClose({
        target: assessment.target,
        label: assessment.label,
        // A pane that is the tab's only leaf closes the tab, so it is presented as a tab close.
        kind: assessment.target.kind === "pane"
          && getTabLayoutById(stateRef.current, assessment.target.tabId)?.root.type === "leaf"
          ? "tab"
          : assessment.target.kind,
        tabCount: assessment.tabCount,
        liveSessionCount: assessment.liveSessions.length,
        runningAgentCount: assessment.runningAgentCount,
      });
    },
    [generalSettings.confirmCloseTab, performClose],
  );

  const handleCloseTab = useCallback(
    (tabId: string) => {
      requestClose({ kind: "tab", tabId });
    },
    [requestClose],
  );

  const handleClosePane = useCallback(
    (tabId: string, leafId: string) => {
      requestClose({ kind: "pane", tabId, leafId });
    },
    [requestClose],
  );

  const handleReopenClosedBrowserTab = useCallback(() => {
    dropQueuedSelection();
    if (activeRemoteHostRef.current) return;
    // Browser mode reopens into the Maho Space on screen, never into the hidden worktree layout.
    // A file preview on top of the stack has no Browser-mode surface and stays for Worktrees.
    if (activityModeRef.current === "browser") {
      void reopenClosedTabInBrowserMode().catch(reportRuntimeError);
      return;
    }
    const entry = closedTabStackRef.current.pop();
    if (!entry) return;
    if (entry.kind === "file") {
      openFilePreviewTab(entry.source, entry.request);
      return;
    }
    void createBrowserTab(entry.url, undefined, {
      profileId: entry.profileId,
      worktreePath: entry.worktreePath,
    }).catch(reportRuntimeError);
  }, [dropQueuedSelection, createBrowserTab, openFilePreviewTab, reportRuntimeError]);

  const handleBrowserPrint = useCallback(
    (browserId: string) => {
      void printBrowser(browserId).catch(reportRuntimeError);
    },
    [reportRuntimeError],
  );

  const handleBrowserZoom = useCallback(
    async (browserId: string, direction: "in" | "out" | "reset") => {
      try {
        // The host owns the zoom ladder and the per-site record: stepping here instead would walk
        // 10% increments past 110% and never remember the site's zoom (audit run 42341850075).
        await stepBrowserZoom(browserId, direction);
      } catch (err) {
        reportRuntimeError(err);
      }
    },
    [reportRuntimeError],
  );

  const handleCloseActiveSurface = useCallback(() => {
    if (pendingCloseRef.current || restartPaneRequestRef.current) return;
    if (activeRemoteHostRef.current || activityModeRef.current === "mail" || activityModeRef.current === "remoteDesktop") return;
    const currentState = stateRef.current;
    const activeTabId = currentState.layout.activeTabId;
    if (!activeTabId) return;

    // Any tab kind can host a split: a browser tab with a terminal pane, a file tab with a
    // browser pane. Closing the surface means closing the focused pane when there is one, and
    // the whole tab only when the pane tree is a single leaf — except for a browser tab, whose
    // webview is owned by the tab and always closes whole.
    const activeTab = currentState.layout.tabs.find((tab) => tab.id === activeTabId);
    if (!activeTab) return;
    const activeLayout = currentState.layout.layoutsByTabId?.[activeTabId];
    if (activeTab.kind !== "browser" && activeLayout) {
      const activeLeafId = activeLayout.activeLeafId ?? collectLeafIds(activeLayout.root)[0];
      if (activeLeafId) {
        handleClosePane(activeTabId, activeLeafId);
        return;
      }
    }

    handleCloseTab(activeTabId);
  }, [handleClosePane, handleCloseTab]);

  const handleConfirmTabClose = useCallback(() => {
    if (!pendingClose) return;
    const confirmed = pendingClose;
    setPendingClose(null);
    // Re-assess against live state: a session may have exited, or the target may already be
    // gone, while the dialog was open. Executing a stale target would close something the
    // user never saw.
    const runningSessionIds = new Set<string>();
    for (const [sessionId, activity] of Object.entries(stateRef.current.activityBySessionId ?? {})) {
      if (activity?.state === "working" || activity?.state === "waiting") runningSessionIds.add(sessionId);
    }
    const stillValid = reassessConfirmedClose(
      { state: stateRef.current, confirmSinglePane: true, runningSessionIds, labelForTab: () => confirmed.label },
      confirmed.target,
    );
    if (!stillValid) return;
    performClose(confirmed.target);
  }, [pendingClose, performClose]);

  const handleCancelTabClose = useCallback(() => setPendingClose(null), []);

  const handleCloseOtherTabs = useCallback(
    (tabId: string) => {
      requestClose({ kind: "batch", mode: "others", tabId });
    },
    [requestClose],
  );

  const handleCloseTabsToRight = useCallback(
    (tabId: string) => {
      requestClose({ kind: "batch", mode: "right", tabId });
    },
    [requestClose],
  );

  const handleCloseTabsToLeft = useCallback(
    (tabId: string) => {
      requestClose({ kind: "batch", mode: "left", tabId });
    },
    [requestClose],
  );

  const handleCycleTab = useCallback(
    (offset: number) => {
      if (activeRemoteHostRef.current || activityModeRef.current === "mail" || activityModeRef.current === "remoteDesktop") return;
      const { layout } = stateRef.current;
      const tabs = focusedGroupTabs(layout);
      if (tabs.length < 2) return;
      const currentIndex = Math.max(0, tabs.findIndex((tab) => tab.id === layout.activeTabId));
      const nextIndex = (currentIndex + offset + tabs.length) % tabs.length;
      handleSelectTerminalTab(tabs[nextIndex].id);
    },
    [handleSelectTerminalTab],
  );

  /** Moves the active tab one place along its strip; at either end it stays. */
  const handleMoveActiveTab = useCallback(
    (offset: number) => {
      if (activeRemoteHostRef.current || activityModeRef.current === "mail" || activityModeRef.current === "remoteDesktop") return;
      const { layout } = stateRef.current;
      const tabs = focusedGroupTabs(layout);
      const currentIndex = tabs.findIndex((tab) => tab.id === layout.activeTabId);
      if (currentIndex < 0 || !tabs[currentIndex + offset]) return;
      userMoves.reorderTab(tabs[currentIndex].id, currentIndex + offset);
    },
    [userMoves],
  );

  const handleSplitActive = useCallback(
    (direction: PaneDirection) => {
      if (activityModeRef.current === "mail" || activityModeRef.current === "remoteDesktop") return;
      if (activeRemoteHostRef.current) {
        switchDebug("split.active.refused.remote-host", { reason: `direction=${direction}` });
        return;
      }
      if (activeProjectRef.current.target?.kind === "pairedDaemon" && remoteHostStore.getState().machineFeaturesEnabled !== true) {
        switchDebug("split.active.refused.paired-feature-gated", { reason: `direction=${direction}` });
        return;
      }
      const currentState = stateRef.current;
      const activeTab = currentState.layout.tabs.find((tab) => tab.id === currentState.layout.activeTabId) ?? currentState.layout.tabs[0];
      if (!activeTab) {
        switchDebug("split.active.refused.no-terminal-tab", { reason: "no-active-tab" });
        return;
      }
      const activeLayout = currentState.layout.layoutsByTabId?.[activeTab.id];
      if (!activeLayout) {
        switchDebug("split.active.fallback.leaf-default.layout-missing", { reason: `tabId=${activeTab.id}` });
      } else if (!activeLayout.activeLeafId) {
        switchDebug("split.active.fallback.leaf-default.active-leaf-missing", { reason: `tabId=${activeTab.id}` });
      }
      // Splitting is a pane action, so it targets the focused leaf whatever the tab kind is. The
      // store still refuses a source leaf that hosts no terminal session (a browser pane), which
      // is where that decision belongs.
      const targetLeafId = activeLayout?.activeLeafId ??
        (activeLayout?.root ? collectLeafIds(activeLayout.root)[0] : "leaf-default");
      switchDebug("split.active.requested", {
        reason: `direction=${direction} targetLeafId=${targetLeafId}`,
      });
      dropQueuedSelection();
      void splitPane(activeTab.id, targetLeafId, direction).catch(reportRuntimeError);
    },
    [dropQueuedSelection, reportRuntimeError, splitPane],
  );

  /**
   * Pane zoom shortcut: toggles the focused leaf of the active tab. Siblings stay mounted, so the
   * zoom works identically for a terminal, browser, remote desktop or mail pane.
   */
  const handleToggleExpandedActive = useCallback(() => {
    if (activeRemoteHostRef.current || activityModeRef.current === "mail" || activityModeRef.current === "remoteDesktop") return;
    const currentState = stateRef.current;
    const activeTab = currentState.layout.tabs.find((tab) => tab.id === currentState.layout.activeTabId) ?? currentState.layout.tabs[0];
    if (!activeTab) return;
    const activeLayout = currentState.layout.layoutsByTabId?.[activeTab.id];
    if (!activeLayout || activeLayout.root.type === "leaf") return;
    const activeLeafId = activeLayout.activeLeafId ?? collectLeafIds(activeLayout.root)[0];
    if (!activeLeafId) return;
    togglePaneExpanded(activeTab.id, activeLeafId);
  }, [togglePaneExpanded]);

  const handleUnsplitActive = useCallback(() => {
    if (activeRemoteHostRef.current || activityModeRef.current === "mail" || activityModeRef.current === "remoteDesktop") return;
    const currentState = stateRef.current;
    const activeTab = currentState.layout.tabs.find((tab) => tab.id === currentState.layout.activeTabId) ?? currentState.layout.tabs[0];
    if (!activeTab || activeTab.kind === "browser") return;
    const activeLayout = currentState.layout.layoutsByTabId?.[activeTab.id];
    if (!activeLayout || activeLayout.root.type === "leaf") return;
    const activeLeafId = activeLayout.activeLeafId ?? collectLeafIds(activeLayout.root)[0];
    requestClose({ kind: "pane", tabId: activeTab.id, leafId: activeLeafId });
  }, [requestClose]);

  const handleCyclePaneFocus = useCallback(
    (offset: number) => {
      if (activeRemoteHostRef.current || activityModeRef.current === "mail" || activityModeRef.current === "remoteDesktop") return;
      const currentState = stateRef.current;
      const activeTab = currentState.layout.tabs.find((tab) => tab.id === currentState.layout.activeTabId) ?? currentState.layout.tabs[0];
      if (!activeTab || activeTab.kind === "browser") return;
      const activeLayout = currentState.layout.layoutsByTabId?.[activeTab.id];
      if (!activeLayout) return;
      const leafIds = collectLeafIds(activeLayout.root);
      if (leafIds.length < 2) return;
      const activeLeafId = activeLayout.activeLeafId ?? leafIds[0];
      const currentIndex = Math.max(0, leafIds.indexOf(activeLeafId));
      const nextIndex = (currentIndex + offset + leafIds.length) % leafIds.length;
      handleContinuityFocusPane(activeTab.id, leafIds[nextIndex]);
    },
    [handleContinuityFocusPane],
  );

  const handleDirectionalPaneFocus = useCallback(
    (direction: PaneFocusDirection) => {
      if (activeRemoteHostRef.current || activityModeRef.current === "mail" || activityModeRef.current === "remoteDesktop") return;
      const currentState = stateRef.current;
      const activeTab = currentState.layout.tabs.find((tab) => tab.id === currentState.layout.activeTabId) ?? currentState.layout.tabs[0];
      if (!activeTab || activeTab.kind === "browser") return;
      const activeLayout = currentState.layout.layoutsByTabId?.[activeTab.id];
      if (!activeLayout || activeLayout.root.type === "leaf") return;
      const activeLeafId = activeLayout.activeLeafId ?? collectLeafIds(activeLayout.root)[0];
      const targetLeafId = findDirectionalLeafId(activeLayout.root, activeLeafId, direction);
      if (targetLeafId) handleContinuityFocusPane(activeTab.id, targetLeafId);
    },
    [handleContinuityFocusPane],
  );

  const handleResizeActivePane = useCallback(
    (direction: PaneFocusDirection) => {
      if (activeRemoteHostRef.current || activityModeRef.current === "mail" || activityModeRef.current === "remoteDesktop") return;
      const { layout } = stateRef.current;
      const activeTab = layout.tabs.find((tab) => tab.id === layout.activeTabId) ?? layout.tabs[0];
      const activeLayout = activeTab ? layout.layoutsByTabId?.[activeTab.id] : undefined;
      // A maximized pane hides its siblings, so no divider is on screen to move.
      if (!activeTab || !activeLayout || activeLayout.expandedLeafId) return;
      const activeLeafId = activeLayout.activeLeafId ?? collectLeafIds(activeLayout.root)[0];
      const resize = findPaneResize(activeLayout.root, activeLeafId, direction);
      if (resize) setPaneRatio(activeTab.id, resize.path, resize.ratio);
    },
    [setPaneRatio],
  );

  const handleOpenTerminalSearch = useCallback(() => {
    if (activeRemoteHostRef.current || activityModeRef.current === "mail" || activityModeRef.current === "remoteDesktop") return;
    const currentState = stateRef.current;
    const activeTab = currentState.layout.tabs.find((tab) => tab.id === currentState.layout.activeTabId) ?? currentState.layout.tabs[0];
    if (!activeTab || activeTab.kind === "browser") return;
    const activeLayout = currentState.layout.layoutsByTabId?.[activeTab.id];
    const leafId = activeLayout?.activeLeafId ?? (activeLayout?.root ? collectLeafIds(activeLayout.root)[0] : "leaf-default");
    setSearchLeafId(leafId);
  }, []);

  const focusedTerminalSessionId = useCallback((): string | null => {
    if (activeRemoteHostRef.current || activityModeRef.current === "mail" || activityModeRef.current === "remoteDesktop") return null;
    const currentState = stateRef.current;
    const activeTab = currentState.layout.tabs.find((tab) => tab.id === currentState.layout.activeTabId) ?? currentState.layout.tabs[0];
    if (!activeTab || !isTerminalTab(activeTab)) return null;
    const activeLayout = currentState.layout.layoutsByTabId?.[activeTab.id];
    const leafId = activeLayout?.activeLeafId ?? (activeLayout?.root ? collectLeafIds(activeLayout.root)[0] : null);
    return (leafId && activeLayout?.sessionIdsByLeafId?.[leafId]) || activeTab.sessionId || null;
  }, []);

  /** The focused terminal's directory: its live one, or the last known one once its shell has ended. */
  const focusedDirectory = useCallback((): OpenTabOptions | undefined => {
    const sessionId = focusedTerminalSessionId();
    const session = sessionId ? stateRef.current.sessions[sessionId] : undefined;
    if (!session) return undefined;
    return {
      cwd: isAbsoluteTerminalCwd(session.cwd) ? session.cwd : null,
      inheritFromSessionId: publishableBackendSessionId(session.backendSessionId) ?? null,
    };
  }, [focusedTerminalSessionId]);

  const handleAddTerminalTabAtCwd = useCallback(
    () => handleAddTerminalTab(undefined, undefined, undefined, focusedDirectory()),
    [focusedDirectory, handleAddTerminalTab],
  );

  // Desktop only: the mobile app has no native surface to select on or scroll.
  const handleToggleTerminalCopyMode = useCallback(() => {
    const sessionId = focusedTerminalSessionId();
    if (!sessionId) return;
    window.dispatchEvent(new CustomEvent<TerminalCopyModeEventDetail>(TERMINAL_COPY_MODE_EVENT, { detail: { sessionId } }));
  }, [focusedTerminalSessionId]);

  const handleJumpToPrompt = useCallback((delta: number) => {
    const sessionId = focusedTerminalSessionId();
    if (!sessionId) return;
    window.dispatchEvent(new CustomEvent<TerminalPromptJumpEventDetail>(TERMINAL_PROMPT_JUMP_EVENT, { detail: { sessionId, delta } }));
  }, [focusedTerminalSessionId]);

  const [voiceDictationEnabled, setVoiceDictationEnabled] = useState(false);
  const [voiceDictationUsed, setVoiceDictationUsed] = useState(false);
  const terminalDictation = useTerminalDictation({
    onInsert: (sessionId, text) => {
      window.dispatchEvent(
        new CustomEvent<TerminalDictationPasteDetail>(TERMINAL_DICTATION_PASTE_EVENT, {
          detail: { sessionId, text },
        }),
      );
    },
  });
  const terminalDictationRef = useRef(terminalDictation);
  terminalDictationRef.current = terminalDictation;

  const handleToggleVoiceDictation = useCallback(() => {
    if (terminalDictationRef.current.phase === "recording" && terminalDictationRef.current.targetSessionId) {
      terminalDictationRef.current.toggle({ sessionId: terminalDictationRef.current.targetSessionId });
      return;
    }
    if (
      activeRemoteHostRef.current ||
      activityModeRef.current !== "worktrees" ||
      isBrowserModeBlockedByModal()
    ) {
      return;
    }
    const live = stateRef.current;
    const focusedGroup = live.layout.focusedGroupId
      ? live.layout.tabGroups?.[live.layout.focusedGroupId]
      : undefined;
    const tabId = focusedGroup?.activeTabId ?? live.layout.activeTabId ?? live.layout.tabs[0]?.id;
    const activeTab = tabId ? live.layout.tabs.find((tab) => tab.id === tabId) : undefined;
    if (!activeTab || !isTerminalTab(activeTab)) return;
    const tabLayout = live.layout.layoutsByTabId?.[activeTab.id];
    const leafId = tabLayout?.activeLeafId ?? (tabLayout?.root ? collectLeafIds(tabLayout.root)[0] : null);
    const leafContent = leafId ? tabLayout?.contentsByLeafId?.[leafId] : undefined;
    if (leafContent && leafContent.kind !== "terminal") return;
    const sessionId = (leafId && tabLayout?.sessionIdsByLeafId?.[leafId]) || activeTab.sessionId;
    const session = sessionId ? live.sessions[sessionId] : undefined;
    if (!session) return;
    const view = leafId && tabLayout ? (findLeaf(tabLayout.root, leafId)?.view ?? "terminal") : "terminal";
    setVoiceDictationUsed(true);
    if (view === "chat") {
      window.dispatchEvent(
        new CustomEvent<ToggleChatDictationDetail>(TOGGLE_CHAT_DICTATION_EVENT, {
          detail: { sessionId: session.id },
        }),
      );
      return;
    }
    if (!session.backendSessionId) return;
    const currentProject = activeProjectRef.current;
    const currentWorktree = activeWorktreeRef.current;
    const vocabulary = [
      projectDisplayLabel(currentProject, projectHostLabel(currentProject) ?? null, true),
      currentWorktree?.identity?.slug ?? session.worktree?.slug,
      currentWorktree?.branch?.replace(/^refs\/heads\//, ""),
      activeTab.label,
    ].filter((value): value is string => Boolean(value && value.trim()));
    terminalDictationRef.current.toggle({
      sessionId: session.backendSessionId,
      vocabulary,
    });
  }, []);

  const resolveShortcutTargets = useCallback((): ShortcutTarget[] => {
    const current = stateRef.current;
    const currentProjects = projectsRef.current;
    const currentActiveProjectId = activeProjectRef.current.workspaceId;
    const hosts = sshHostsRef.current;
    const remoteState = remoteHostStore.getState();
    const protectedIds = liveSshWorkspaceIdsRef.current;
    const view = sidebarShortcutViewRef.current;
    let collapsedGroupIds: ReadonlySet<string>;
    let showWorktrees: boolean;
    if (view) {
      collapsedGroupIds = view.collapsedGroupIds;
      showWorktrees = view.showWorktrees;
    } else {
      const deduped = deduplicateSidebarProjects(currentProjects, hosts, remoteState, protectedIds);
      const groups = groupProjects(deduped);
      const liveAccount = liveAccountCollapse();
      collapsedGroupIds = liveAccount
        ? effectiveCollapsedGroupIds(groups, liveAccount.account, loadCollapseOverrides(liveAccount.view.accountId))
        : (loadCollapsedProjects() ?? seedCollapsedProjects(new Set(), deduped, currentActiveProjectId));
      showWorktrees = getAccountSidebarView()?.sync.getSnapshot().document?.showWorktrees ?? loadSidebarShowWorktrees();
    }
    const activeLaneOrder = view?.laneOrder ?? laneOrderRef.current;
    return listShortcutTargets({
      projects: currentProjects,
      activeProjectId: currentActiveProjectId,
      activeWorktrees: current.worktrees,
      activeWorktreePath: current.activeWorktreePath,
      inactiveProjectWorktrees: inactiveProjectWorktreesRef.current,
      worktreeOrder: view?.worktreeOrder ?? localWorktreeOrderRef.current,
      collapsedGroupIds,
      showWorktrees,
      openMachines: view?.openMachines ?? sidebarOpenMachinesRef.current,
      filterQuery: view?.filterQuery ?? "",
      hosts,
      remoteState,
      protectedWorkspaceIds: protectedIds,
      ...(activeLaneOrder ? { laneOrder: activeLaneOrder } : {}),
      ...(laneLifecyclesRef.current ? { laneLifecycles: laneLifecyclesRef.current } : {}),
      ...(laneOwnersRef.current ? { laneOwners: laneOwnersRef.current } : {}),
    });
  }, [stateRef]);

  const handleSelectWorktreeByIndex = useCallback(
    (index: number) => {
      if (activeRemoteHostRef.current) {
        switchDebug("worktree.shortcut.ignored", { reason: "remote-host", index });
        return;
      }
      const ladder = resolveShortcutTargets();
      const entry = ladder[index];
      switchDebug("worktree.shortcut.select", {
        index,
        ladderLength: ladder.length,
        target: describeLadderRow(entry?.worktree),
      });
      if (!entry) return;
      // The worktree opens in Worktrees mode; selected from another Activity Mode it would stay hidden.
      if (activityModeRef.current !== "worktrees") selectActivityMode("worktrees");
      const target =
        !entry.worktree.workspaceId
        && entry.workspaceId !== activeProjectRef.current.workspaceId
        && resolveWorktreeOwnerId(entry.worktree, projectsRef.current) !== entry.workspaceId
          ? { ...entry.worktree, workspaceId: entry.workspaceId }
          : entry.worktree;
      handleSelectWorktree(target);
    },
    [handleSelectWorktree, resolveShortcutTargets, selectActivityMode],
  );

  const { settings: terminalSettings, updateSettings: updateTerminalSettings } = useTerminalSettings();
  const terminalSettingsRef = useRef(terminalSettings);
  terminalSettingsRef.current = terminalSettings;

  // A remote host's terminals keep their own text size, so zooming there leaves the local one alone.
  const stepTerminalFontSize = useCallback((delta: 1 | -1) => {
    const { fontSize } = terminalSettingsRef.current;
    if (activeRemoteHostRef.current) {
      saveRemoteTerminalFontSize((loadRemoteTerminalFontSize() ?? fontSize) + delta);
      return;
    }
    updateTerminalSettings({ fontSize: clampTerminalFontSize(fontSize + delta) });
  }, [updateTerminalSettings]);
  const handleZoomIn = useCallback(() => stepTerminalFontSize(1), [stepTerminalFontSize]);
  const handleZoomOut = useCallback(() => stepTerminalFontSize(-1), [stepTerminalFontSize]);

  const handleZoomReset = useCallback(() => {
    if (activeRemoteHostRef.current) {
      saveRemoteTerminalFontSize(null);
      return;
    }
    updateTerminalSettings({ fontSize: null });
  }, [updateTerminalSettings]);

  const handleSelectTerminalTabByIndex = useCallback(
    (index: number) => {
      if (activeRemoteHostRef.current || activityModeRef.current === "mail" || activityModeRef.current === "remoteDesktop") return;
      const currentState = stateRef.current;
      const focusedGroup = currentState.layout.focusedGroupId
        ? currentState.layout.tabGroups?.[currentState.layout.focusedGroupId]
        : undefined;
      const tabId = focusedGroup?.tabIds[index] ?? currentState.layout.tabs[index]?.id;
      if (tabId) handleSelectTerminalTab(tabId);
    },
    [handleSelectTerminalTab],
  );

  const handleOpenAddProject = useCallback(() => {
    if (activeRemoteHostRef.current) return;
    setAddProjectHostId(undefined);
    setAddProjectTarget(undefined);
    setIsAddProjectOpen(true);
  }, []);
  const handleOpenSshProject = useCallback((hostId: string) => {
    if (activeRemoteHostRef.current) return;
    setIsSettingsOpen(false);
    setSettingsInitialSection(undefined);
    setAddProjectHostId(hostId);
    setAddProjectTarget(undefined);
    setIsAddProjectOpen(true);
  }, []);
  // Settings > Remote hands one machine to Remote Desktop mode: connect it in the keep-alive store
  // and switch the shell there instead of opening a worktree tab that would unmount on switch.
  const handleOpenRemoteDesktop = useCallback((hostId: string, label: string, shareGrantId?: string) => {
    dropQueuedSelection();
    if (activeRemoteHostRef.current) return;
    settingsOnboardingResumeRef.current = null;
    setIsSettingsOpen(false);
    setSettingsInitialSection(undefined);
    setSettingsRemoteContext(undefined);
    setRemoteDesktopHostId(hostId);
    selectActivityMode("remoteDesktop");
    void remoteDesktopStore.connect(hostId, label, shareGrantId);
  }, [dropQueuedSelection, selectActivityMode]);
  // Settings > Remote hands one machine to Add Project; the dialog routes pairedDaemon to its form.
  const handleOpenMachineProject = useCallback((target: MachineProjectTarget) => {
    if (activeRemoteHostRef.current) return;
    setIsSettingsOpen(false);
    setSettingsInitialSection(undefined);
    setSettingsRemoteContext(undefined);
    setAddProjectHostId(undefined);
    setAddProjectTarget(target);
    setIsAddProjectOpen(true);
  }, []);
  const resumeOnboardingAtProject = useCallback((resume: { steps: OnboardingStepId[] }) => {
    setOnboardingInitialStepIndex(Math.max(0, resume.steps.indexOf("project")));
    setOnboardingSteps(resume.steps);
  }, []);
  const handleCloseAddProject = useCallback(() => {
    const resume = onboardingResumeRef.current;
    onboardingResumeRef.current = null;
    setIsAddProjectOpen(false);
    setAddProjectTarget(undefined);
    if (resume) resumeOnboardingAtProject(resume);
  }, [resumeOnboardingAtProject]);
  // The wizard covers Settings, so it comes back only once Settings closes. When Settings handed a
  // machine back to Add Project, that dialog resumes the wizard instead.
  useEffect(() => {
    const resume = settingsOnboardingResumeRef.current;
    if (isSettingsOpen || !resume) return;
    settingsOnboardingResumeRef.current = null;
    if (isAddProjectOpen) onboardingResumeRef.current = resume;
    else resumeOnboardingAtProject(resume);
  }, [isAddProjectOpen, isSettingsOpen, resumeOnboardingAtProject]);
  const handleOpenCreateWorktree = useCallback((project?: RegisteredProject) => {
    if (activeRemoteHostRef.current) return;
    const target = project ?? activeProjectRef.current;
    setCreateTargetProject(target);
    setIsCreateOpen(true);
  }, []);
  const handleCloseCreateWorktree = useCallback(() => {
    setIsCreateOpen(false);
    setCreateTargetProject(null);
  }, []);
  const lastPaletteToggleAtRef = useRef(-Infinity);
  const handleOpenCommandPalette = useCallback(() => {
    // Its commands act on the active pane, which is behind the supervisor view while that is up.
    if (supervisorViewTakes("commandPalette.open", closeSupervisorViewRef.current)) return;
    if (activeRemoteHostRef.current) return;
    const now = performance.now();
    if (now - lastPaletteToggleAtRef.current < 80) return;
    lastPaletteToggleAtRef.current = now;
    setIsCommandPaletteOpen((current) => !current);
  }, []);
  const handleCloseCommandPalette = useCallback(() => setIsCommandPaletteOpen(false), []);
  // Flush the in-memory layout before cloning it: the normal save is debounced, so opening a
  // window immediately after editing tabs must not clone a stale file. Restored panes re-attach
  // to the same daemon PTYs with a newer attach generation. Closing a window never kills those
  // PTYs; ownership follows the latest attach and any remaining sessions use the orphan handoff.
  const handleNewWindow = useCallback(() => {
    void (async () => {
      const snapshot = stateRef.current;
      const active = activeProjectRef.current;
      const owner = snapshot.workspaceId ?? active.workspaceId;
      const project = projectsRef.current.find((candidate) => candidate.workspaceId === owner) ?? active;
      await persistSessionStrict(owner, project.repoRoot, snapshot);
      await openNewWindow(currentWindowLabel());
    })().catch(reportRuntimeErrorRef.current);
  }, [persistSessionStrict]);

  useEffect(() => {
    let active = true;
    let unlisten: () => void = () => undefined;
    void onNewWindowMenu(() => {
      if (!activeRemoteHostRef.current && forwardCapturedRemoteDesktopShortcut("cmdN")) return;
      handleNewWindow();
    }).then((dispose) => {
      if (!active) dispose();
      else unlisten = dispose;
    });
    return () => {
      active = false;
      unlisten();
    };
  }, [handleNewWindow]);

  const adoptBackendSessionRef = useRef(adoptBackendSession);
  adoptBackendSessionRef.current = adoptBackendSession;

  useEffect(() => {
    if (activeRemoteHost) {
      setIsCommandPaletteOpen(false);
    }
  }, [activeRemoteHost]);

  // Sessions another window moved here (`window_sessions_adopt`). The listener is registered
  // first and the boot-time queue drained once afterwards, so a request that arrived before this
  // window booted is applied exactly once. Each request waits for its workspace to be mounted,
  // then re-attaches by backendSessionId as a tab; nothing is spawned or closed.
  // `origin: "supervisor"` marks a Supervisor panel row's request: nothing was moved between windows.
  const [pendingAdoptions, setPendingAdoptions] = useState<
    Array<WindowSessionsAdoptPayload & { attempts: number; origin?: "supervisor" | "reopen" | "closed" }>
  >([]);
  const adoptionBusyRef = useRef(false);
  const [adoptionTick, bumpAdoptionTick] = useState(0);
  requeueUnnavigableSessionRef.current = (target: NotificationTarget) => {
    const project = projectsRef.current.find((candidate) => candidate.workspaceId === target.workspaceId);
    if (!project) return;
    if (project.target?.kind === "ssh" || project.target?.kind === "pairedDaemon") {
      toast.info("Open a project on this computer to show this session");
      return;
    }
    const known =
      target.workspaceId === activeProjectRef.current.workspaceId
        ? stateRef.current
        : getHmrWorkspaceState(target.workspaceId) ?? getWorkspaceSnapshot(target.workspaceId);
    if (!known || known.worktrees.length === 0) {
      toast.info("Open a project to show this session");
      return;
    }
    // A notification names a session by its frontend id, while the daemon lists sessions by their
    // backend id. Queueing the frontend id made every requeue miss the inventory and report a
    // still-running session as exited, so resolve it through the session this workspace recorded.
    // An id the workspace no longer knows is passed through unchanged: it may already be a backend
    // id (a notification persisted by an older build), and the inventory is the only judge then.
    const recorded = known.sessions[target.sessionId];
    const backendSessionId = recorded ? recorded.backendSessionId : target.sessionId;
    if (!backendSessionId) {
      toast.info("That session has already exited.");
      return;
    }
    setPendingAdoptions((queue) => [
      ...queue,
      {
        backendSessionIds: [backendSessionId],
        activate: true,
        workspaceId: target.workspaceId,
        attemptGenerations: {},
        attempts: 0,
        origin: "reopen",
      },
    ]);
    // The adoption runs asynchronously over the daemon; without this the click looks like a no-op.
    toast.info("Opening this session…");
  };
  useEffect(() => {
    if (!isNativeRuntime) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    const enqueue = (payload: WindowSessionsAdoptPayload) => {
      if (!disposed) setPendingAdoptions((queue) => [...queue, { ...payload, attempts: 0 }]);
    };
    void onWindowSessionsAdopt(enqueue)
      .then(async (stop) => {
        if (disposed) {
          stop();
          return;
        }
        unlisten = stop;
        for (const payload of await takePendingWindowAdoptions()) enqueue(payload);
      })
      .catch((error: unknown) => reportRuntimeErrorRef.current(error));
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [isNativeRuntime]);
  useEffect(() => {
    const head = pendingAdoptions[0];
    if (!head || adoptionBusyRef.current) return;
    if (head.workspaceId && head.workspaceId !== activeProject.workspaceId) {
      const project = projectsRef.current.find((candidate) => candidate.workspaceId === head.workspaceId);
      if (project) {
        handleSelectProject(project);
        return;
      }
      // The source project is unknown here: adopt into the project this window shows.
      setPendingAdoptions((queue) => [{ ...queue[0]!, workspaceId: undefined }, ...queue.slice(1)]);
      return;
    }
    if (
      state.workspaceId !== activeProject.workspaceId ||
      workspaceRestoreStatus === "idle" ||
      workspaceRestoreStatus === "loading"
    ) return;
    // A tab needs a worktree: a project just opened or added lists its worktrees (a plain
    // folder's is its root) after its layout is restored. Planning before then would report a
    // running session as gone and leave it without a tab.
    if (!adoptionCanPlan(state.worktrees.length, runtimeError !== null)) return;
    adoptionBusyRef.current = true;
    setPendingAdoptions((queue) => queue.slice(1));
    void (async () => {
      const live = await listTerminalSessions();
      const plan = planOrphanAdoption(head.backendSessionIds, stateRef.current, live, head.attemptGenerations);
      switchDebug("window.adopt.plan", {
        adopt: plan.adopt.map((entry) => entry.backend.sessionId),
        alreadyAttached: plan.alreadyAttached,
        missing: plan.missing,
      });
      const retry: string[] = [];
      let activateNext = head.activate;
      for (const entry of plan.adopt) {
        const tabId = await adoptBackendSessionRef.current(entry.worktree, entry.backend, undefined, { activate: activateNext });
        if (tabId === null) retry.push(entry.backend.sessionId);
        else activateNext = false;
      }
      if (plan.missing.length > 0 && head.origin !== "closed") {
        toast.warning(
          head.origin === "supervisor"
            ? "That session is no longer running."
            : head.origin === "reopen"
              ? "That session has already exited."
              : "A terminal moved to this window is no longer running.",
        );
      }
      // The workspace changed while adopting: the backend already made this window the owner, so
      // try again once it settles rather than leave the session without a tab.
      if (retry.length > 0 && head.attempts < 3) {
        setPendingAdoptions((queue) => [
          ...queue,
          { ...head, backendSessionIds: retry, workspaceId: activeProjectRef.current.workspaceId, attempts: head.attempts + 1 },
        ]);
      } else if (retry.length > 0) {
        toast.warning("A terminal moved to this window could not be opened.");
      }
    })()
      .catch((error: unknown) => reportRuntimeErrorRef.current(error))
      .finally(() => {
        adoptionBusyRef.current = false;
        bumpAdoptionTick((tick) => tick + 1);
      });
  }, [pendingAdoptions, adoptionTick, activeProject.workspaceId, state.workspaceId, state.worktrees.length, runtimeError, workspaceRestoreStatus, handleSelectProject]);

  // A closed secondary window's session file is the queue of the panes it left: it stays until a
  // window has moved them, saved them and discarded it, so neither a second close nor a quit loses
  // them. The primary window looks at start, and every close tells one window to look again
  // (`window_sessions_orphaned`). The event's ids cover what no file holds: the primary window's
  // sessions and a pane opened just before the close.
  const startupSettled = useStartupSettled().settled;
  const [takeoverRequest, setTakeoverRequest] = useState(() => (isPrimary ? 1 : 0));
  const [takeoverDone, setTakeoverDone] = useState(0);
  const takenRequestRef = useRef(0);
  const takingOverRef = useRef(false);
  const takeoverWaitingRef = useRef(false);
  /** Projects of a waiting file (`label/workspaceId`) whose panes were added here already. */
  const takenProjectsRef = useRef(new Set<string>());
  /** The open project whose own tabs a waiting file needs restored first. */
  const waitsForRestoreRef = useRef<string | null>(null);
  const orphanedSessionIdsRef = useRef<string[]>([]);
  const retryTakeover = useCallback(() => {
    if (takeoverWaitingRef.current) setTakeoverRequest((request) => request + 1);
  }, []);
  useEffect(() => {
    if (!isNativeRuntime) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void onWindowSessionsOrphaned(({ sessionIds }) => {
      if (disposed) return;
      orphanedSessionIdsRef.current.push(...sessionIds);
      setTakeoverRequest((request) => request + 1);
    }).then((stop) => {
      if (disposed) return stop();
      unlisten = stop;
      // A window closed before this one listened may have left it a file; the primary looks anyway.
      setTakeoverRequest((request) => Math.max(request, 1));
    });
    // An owner that could not answer may answer by now.
    window.addEventListener("focus", retryTakeover);
    window.addEventListener("ferryx:window-focused", retryTakeover);
    const unsubscribe = remoteHostStore.subscribe(retryTakeover);
    return () => {
      disposed = true;
      unlisten?.();
      unsubscribe();
      window.removeEventListener("focus", retryTakeover);
      window.removeEventListener("ferryx:window-focused", retryTakeover);
    };
  }, [isNativeRuntime, retryTakeover]);
  useEffect(retryTakeover, [accountProjects.ownProjects, accountProjects.projects, retryTakeover]);
  useEffect(() => {
    const awaited = waitsForRestoreRef.current;
    if (!awaited || (awaited === activeProject.workspaceId && isWorkspaceUnread(awaited))) return;
    waitsForRestoreRef.current = null;
    retryTakeover();
    // `takeoverDone`: the restore may have finished before the takeover said that it waits.
  }, [activeProject.workspaceId, retryTakeover, takeoverDone, workspaceRestoreStatus]);
  useEffect(() => {
    if (!isNativeRuntime || takingOverRef.current || takenRequestRef.current === takeoverRequest) return;
    // The open project restores first. One that cannot open now (its machine is offline, or its
    // registration failed) stays idle, and must not hold back the panes of the other projects.
    if (projects.length > 0 && (workspaceRestoreStatus === "loading" || (workspaceRestoreStatus === "idle" && !startupSettled))) return;
    takingOverRef.current = true;
    takenRequestRef.current = takeoverRequest;
    takeoverWaitingRef.current = false;
    const orphaned = orphanedSessionIdsRef.current.splice(0);
    const named = new Set<string>();
    const wait = (label: string | null, error?: unknown) => {
      takeoverWaitingRef.current = true;
      console.warn("window-takeover-waiting", label, error ?? "");
    };
    const takeOver = async ({ label, closedNow, askOwners, keptAt }: ClosedWindowSession) => {
      const saved = await loadClosedWindowSession(label);
      // An unreadable file was moved aside, so it is not claimed again.
      if (!saved) {
        return void toast.warning("The terminals of a closed window could not be read.",
          keptAt ? { description: `The unreadable file was kept at ${keptAt}.`, duration: 15000 } : undefined);
      }
      const account = accountProjectsRef.current;
      if (accountDocumentIsSource() && account.ownProjects === null) return wait(label);
      // The stored list, not this window's copy: another window may have removed a project.
      const registered = account.active && account.projects ? account.projects : loadProjects();
      const duplicateOf = pairedDuplicateMatcher(registered, sshHostsRef.current, remoteHostStore.getState());
      /** Moves and saves one project's panes; false while its part of the file must wait. */
      const takeProject = async (workspaceId: string): Promise<boolean> => {
        const key = `${label}/${workspaceId}`;
        const moved = await moveClosedWindowPanes(
          saved,
          workspaceId,
          async () => cachedLoadedSessionRef.current ?? await loadSession(),
          dispatchToWorkspace,
          {
            projects: registered, openWorkspaceId: () => activeProjectRef.current.workspaceId, duplicateOf,
            listTerminalSessions: askOwners ? listTerminalInventory : undefined,
            // Also at a later start: the file then holds only projects that were not settled. A file
            // without the mark is an older version's, which left them behind for good.
            keepAsleep: (closedNow || saved.closedByUser === true) && !takenProjectsRef.current.has(key),
          },
        );
        if (moved.unknown) {
          if (moved.unread) waitsForRestoreRef.current = workspaceId;
          wait(label);
          return false;
        }
        takenProjectsRef.current.add(key);
        moved.named.forEach((sessionId) => named.add(sessionId));
        if (moved.changed) {
          const owner = registered.find((candidate) => candidate.workspaceId === workspaceId) ?? moved.folded!;
          if (!projectsRef.current.some((candidate) => candidate.workspaceId === workspaceId)) {
            // Added in another window; the save below reads the list before the next render.
            projectsRef.current = [...projectsRef.current, owner];
            addLocalProject(owner);
          }
          await persistSessionStrict(workspaceId, owner.repoRoot, getWorkspaceSnapshot(workspaceId)!);
        }
        return true;
      };
      const workspaceIds = Object.keys(saved.workspaces);
      // Side by side: an owner that does not answer holds back only its own project.
      const taken = await Promise.all(workspaceIds.map((workspaceId) => takeProject(workspaceId).catch((error: unknown) => {
        wait(label, error);
        if (closedNow) reportRuntimeErrorRef.current(error);
        return false;
      })));
      const waiting = workspaceIds.filter((_, index) => !taken[index]);
      // Only after the saves: a quit before this line leaves a project in the file whose owner is asked again.
      if (waiting.length === 0) await discardWindowSession(label);
      else if (waiting.length < workspaceIds.length) await discardWindowSession(label, waiting);
    };
    void (async () => {
      for (const closed of await claimClosedWindowSessions()) {
        await takeOver(closed).catch((error: unknown) => {
          wait(closed.label, error);
          if (closed.closedNow) reportRuntimeErrorRef.current(error);
        });
      }
    })()
      .catch((error: unknown) => wait(null, error))
      .finally(() => {
        // Also after a file that could not be read: what runs is still shown.
        const left = orphaned.filter((sessionId) => !named.has(sessionId));
        if (left.length > 0) {
          setPendingAdoptions((queue) => [...queue, { backendSessionIds: left, activate: false, attemptGenerations: {}, attempts: 0, origin: "closed" }]);
        }
        takingOverRef.current = false;
        setTakeoverDone((done) => done + 1);
      });
  }, [addLocalProject, dispatchToWorkspace, isNativeRuntime, persistSessionStrict, projects.length, startupSettled, takeoverDone, takeoverRequest, workspaceRestoreStatus]);

  // "Move to Window": the backend flips ownership and tells the target to adopt; only after it
  // answers does this window drop the tab. The daemon session is never closed here.
  const handleMoveTabToWindow = useCallback((tabId: string, targetLabel: string | null) => {
    dropQueuedSelection();
    const plan = planTabMove(stateRef.current, tabId);
    if (!plan.ok) {
      toast.warning(plan.reason);
      return;
    }
    void moveSessionsToWindow({
      targetLabel,
      backendSessionIds: plan.backendSessionIds,
      workspaceId: stateRef.current.workspaceId ?? activeProjectRef.current.workspaceId,
    })
      .then((outcome) => {
        releaseTabsForMove([tabId]);
        if (!movedEverySession(outcome, plan.backendSessionIds)) {
          toast.warning("Some terminals in this tab belong to another window and stayed there.");
        }
      })
      .catch((error: unknown) => reportRuntimeErrorRef.current(error));
  }, [dropQueuedSelection, releaseTabsForMove]);
  const handleListOtherWindows = useCallback(
    async () => (await listAppWindows()).filter((label) => label !== currentWindowLabel()),
    [],
  );
  const handleOpenSettings = useCallback((section?: SectionId, remoteContext?: RemoteContext, anchor?: string) => {
    preloadSettingsDialog();
    const validSection =
      typeof section === "string" &&
      (section === "ssh" || SETTINGS_NAV_SECTIONS.some((entry) => entry.id === section))
        ? (section as SectionId)
        : undefined;
    setSettingsInitialSection(validSection);
    setSettingsInitialAnchor(anchor);
    setSettingsNavNonce((n) => n + 1);
    setSettingsRemoteContext(validSection === "remote" ? remoteContext : undefined);
    setIsSettingsOpen(true);
  }, []);
  const handleOpenResources = useCallback(() => setIsResourcesOpen(true), []);
  const handleOpenOnboarding = useCallback(() => {
    window.dispatchEvent(new CustomEvent(OPEN_ONBOARDING_EVENT));
  }, []);
  const paletteAppearanceProp = useMemo(
    () => ({
      settings: paletteAppearance.settings,
      updateSettings: paletteAppearance.updateSettings,
      onOpen: () => handleOpenSettings("appearance"),
    }),
    [handleOpenSettings, paletteAppearance.settings, paletteAppearance.updateSettings],
  );
  handleOpenSettingsRef.current = handleOpenSettings;
  const handleOpenSshSettings = useCallback(() => {
    settingsOnboardingResumeRef.current = onboardingResumeRef.current;
    onboardingResumeRef.current = null;
    handleOpenSettings("ssh");
  }, [handleOpenSettings]);
  const handleCloseSettings = useCallback(() => {
    setIsSettingsOpen(false);
    setSettingsInitialSection(undefined);
    setSettingsRemoteContext(undefined);
  }, []);

  useEffect(() => {
    if (!isNativeRuntime || !isPrimary || activeRemoteHostRef.current || !agentDetectionSettled) return;
    let cancelled = false;
    const timer = setTimeout(async () => {
      if (activeRemoteHostRef.current) return;
      const [permissions, cli, enrollment, devices, setup] = await Promise.all([
        getSystemPermissionsStatus().catch(() => null),
        getCliLauncherStatus().catch(() => null),
        getAccountEnrollmentStatus().catch(() => null),
        listRemoteDevices().catch(() => null),
        getSetupStatus(),
      ]);
      if (cancelled) return;
      if (permissions) {
        setOnboardingPermissions(permissions);
      }
      const ctx: OnboardingContext = {
        permissions,
        agents: agentDetectionSettledRef.current ? resolvedAgentsRef.current : null,
        cli,
        projectCount: projectsRef.current.length,
        accountLinked: enrollment?.enrolled === true,
        pairedDeviceCount: devices ? devices.filter((device) => !device.revoked).length : null,
        supervisorReady: setup.kind === "ok" ? setupFinished(setup.status) : null,
        advancedFeatures: advancedFeaturesRef.current,
      };
      const state = loadOnboardingState();
      if (shouldAutoOpenOnboarding(state, ctx)) {
        const wizard = wizardSteps(ctx);
        setOnboardingDoneSteps(satisfiedOnboardingSteps(state, ctx));
        setOnboardingInitialStepIndex(initialWizardStepIndex(wizard, state, ctx));
        setOnboardingSteps(wizard);
      }
    }, 1200);
    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  }, [agentDetectionSettled, isNativeRuntime, isPrimary]);

  useEffect(() => {
    let cancelled = false;
    const handleOpenOnboarding = async (event: Event) => {
      const detail = event instanceof CustomEvent ? (event.detail as { startAtPending?: boolean } | null) : null;
      settingsOnboardingResumeRef.current = null;
      handleCloseSettings();
      const [permissions, cli, enrollment, devices, setup] = await Promise.all([
        getSystemPermissionsStatus().catch(() => null),
        getCliLauncherStatus().catch(() => null),
        getAccountEnrollmentStatus().catch(() => null),
        listRemoteDevices().catch(() => null),
        getSetupStatus(),
      ]);
      if (cancelled) return;
      if (permissions) {
        setOnboardingPermissions(permissions);
      }
      const ctx: OnboardingContext = {
        permissions,
        agents: agentDetectionSettledRef.current ? resolvedAgentsRef.current : null,
        cli,
        projectCount: projectsRef.current.length,
        accountLinked: enrollment?.enrolled === true,
        pairedDeviceCount: devices ? devices.filter((device) => !device.revoked).length : null,
        supervisorReady: setup.kind === "ok" ? setupFinished(setup.status) : null,
        advancedFeatures: advancedFeaturesRef.current,
      };
      const state = loadOnboardingState();
      const wizard = wizardSteps(ctx);
      setOnboardingDoneSteps(satisfiedOnboardingSteps(state, ctx));
      setOnboardingRecordedSteps(state.completedSteps);
      // Re-read the dismissal so "Show Welcome Setup" (which clears the key) brings the sidebar
      // panel back on the same event that reopens the wizard.
      try {
        setSetupProgressDismissed(window.localStorage.getItem(SETUP_PROGRESS_HINT_STORAGE_KEY) === "dismissed");
      } catch {
        // Storage unavailable: keep whatever state this launch already resolved.
      }
      setOnboardingInitialStepIndex(
        detail?.startAtPending ? initialWizardStepIndex(wizard, state, ctx) : 0,
      );
      setOnboardingSteps(wizard);
    };
    window.addEventListener(OPEN_ONBOARDING_EVENT, handleOpenOnboarding);
    return () => {
      cancelled = true;
      window.removeEventListener(OPEN_ONBOARDING_EVENT, handleOpenOnboarding);
    };
  }, [handleCloseSettings]);

  useEffect(() => {
    if (!isNativeRuntime || !isPrimary) return;
    return startWhatsNewRecorder();
  }, [isNativeRuntime, isPrimary]);

  useEffect(() => {
    if (!isNativeRuntime || !isPrimary) return;
    let cancelled = false;
    void getCurrentVersion().then((version) => {
      if (cancelled || !version) return;
      setAppVersion(version);
      const entry = resolveWhatsNew(version);
      if (!cancelled && entry) {
        setWhatsNew(entry);
      }
    });
    return () => {
      cancelled = true;
    };
  }, [isNativeRuntime, isPrimary]);

  // The feature-tip scheduler needs a definite answer on the CLI launcher before it may open.
  useEffect(() => {
    if (!isNativeRuntime) {
      setCliInstalled(false);
      return;
    }
    let cancelled = false;
    void getCliLauncherStatus()
      .then((status) => {
        if (!cancelled) setCliInstalled(status.isInstalled);
      })
      .catch(() => {
        if (!cancelled) setCliInstalled(false);
      });
    return () => {
      cancelled = true;
    };
  }, [isNativeRuntime]);

  const handleToggleSettings = useCallback(() => {
    preloadSettingsDialog();
    setIsSettingsOpen((current) => !current);
  }, []);
  // The Supervisor panel is the attention surface now; the old Inbox shortcut reveals the sidebar.
  const handleRevealSupervisor = useCallback(() => {
    selectActivityMode("supervisor");
  }, [selectActivityMode]);
  const handleCloseSearch = useCallback(() => setSearchLeafId(null), []);
  const handleEndWorktreePanes = useCallback((worktree: Worktree, lockHolder?: string | null) => {
    const states = [stateRef.current, ...listWorkspaceSnapshots().map(([, state]) => state)];
    return endWorktreePanes(states, worktree, killSession, lockHolder);
  }, [killSession]);
  const deleteTargetPanes = useWorkspaceActivity(activity, (views) => deleteTarget
    ? countWorktreePanes([views.state, ...views.parkedSnapshots.map(([, snapshot]) => snapshot)], deleteTarget)
    : { terminals: 0, agents: 0, elsewhere: 0 }, sameShallow);
  const handleCloseDeleteTarget = useCallback(() => setDeleteTarget(null), []);
  const handleDeleteWorktree = useCallback((worktree: Worktree) => {
    const isRemote = Boolean(worktree.workspaceId?.startsWith("ssh:"));
    const isPrimary = worktreeIdentity(worktree) === null;
    if (isRemote && isPrimary) {
      const project = projectsRef.current.find((p) => p.workspaceId === worktree.workspaceId);
      if (project) {
        setPendingProjectRemove(project);
        return;
      }
    }
    // Opening the confirmation must not detach anything: cancelling has to leave every split
    // exactly as it was. The detach runs in the dialog's onDeleted, after deletion is confirmed.
    setDeleteTarget(worktree);
  }, []);
  const [isRemoteBrowserPickerOpen, setIsRemoteBrowserPickerOpen] = useState(false);
  const handlePickRemoteBrowserTab = useCallback(() => setIsRemoteBrowserPickerOpen(true), []);
  const handleAddBrowserTab = useCallback(
    (url?: string, profileId?: string) => {
      const targetUrl = url ?? newBrowserTabUrl();
      dropQueuedSelection();
      const task = profileId
        ? createBrowserTab(targetUrl, undefined, { profileId })
        : createBrowserTab(targetUrl);
      void task.catch(reportRuntimeError);
    },
    [createBrowserTab, dropQueuedSelection, reportRuntimeError],
  );

  /**
   * Split browser `×`: Detach by default. Two steps, and no backend close:
   *  1. drop the split reference (the live tab stays in the global store), then
   *  2. remove the leaf from the layout so the pane actually disappears.
   * Step 2 dispatches the reducer action directly instead of calling `closePane`, because
   * `closePane` tears the native webview down once the last layout reference is gone - exactly
   * what detaching must not do.
   */
  const handleDetachBrowserPane = useCallback(
    (browserId: string, tabId: string, leafId: string) => {
      dropQueuedSelection();
      detachBrowserFromWorktreeSplit(browserId, browserStore);
      const ownerTab = stateRef.current.layout.tabs.find((tab) => tab.id === tabId);
      if (ownerTab && isTerminalTab(ownerTab)) {
        // The browser pane lives inside a terminal-kind tab: drop just that leaf.
        dispatchWorkspaceAction({ type: "CLOSE_PANE", tabId, leafId });
      } else {
        // A standalone browser tab cannot lose one leaf (the reducer refuses), so the tab itself
        // goes; the session survives in browserStore for Browser mode.
        dispatchWorkspaceAction({ type: "CLOSE_TAB", tabId });
      }
      toast.success("Browser tab detached", { description: "It stays open in Browser mode." });
    },
    [dropQueuedSelection, dispatchWorkspaceAction],
  );

  /** Context menu "Open in Browser fullscreen": the same browserId, no reload. */
  const handleOpenBrowserFullscreen = useCallback(
    (browserId: string) => {
      landOnMahoTab(browserStore, browserId);
      selectActivityMode("browser");
    },
    [selectActivityMode],
  );

  /** Context menu "Close browser session": the only split path that destroys the session. */
  const handleCloseBrowserSession = useCallback(
    (browserId: string) => {
      void closeMahoTab(browserStore, browserId, (id) =>
        dispatchWorkspaceAction({ type: "BROWSER_SESSION_GONE", browserId: id }),
      )?.catch(reportRuntimeError);
    },
    [dispatchWorkspaceAction, reportRuntimeError],
  );


  const handleDuplicateBrowserTab = useCallback(
    (tabId: string, profileId?: string) => {
      dropQueuedSelection();
      void duplicateBrowserTab(tabId, profileId).catch(reportRuntimeError);
    },
    [dropQueuedSelection, duplicateBrowserTab, reportRuntimeError],
  );
  /** A terminal tab duplicates as a new shell in its focused pane's directory, under the same user-set name. */
  const handleDuplicateActiveTab = useCallback(() => {
    if (activeRemoteHostRef.current || activityModeRef.current === "mail" || activityModeRef.current === "remoteDesktop") return;
    const { layout } = stateRef.current;
    const activeTab = layout.tabs.find((tab) => tab.id === layout.activeTabId);
    if (!activeTab) return;
    if (activeTab.kind === "browser") {
      handleDuplicateBrowserTab(activeTab.id);
    } else if (isTerminalTab(activeTab)) {
      handleAddTerminalTab(undefined, undefined, undefined, { ...focusedDirectory(), customLabel: activeTab.customLabel });
    } else {
      toast.warning("Only terminal and browser tabs can be duplicated.");
    }
  }, [focusedDirectory, handleAddTerminalTab, handleDuplicateBrowserTab]);
  const handleNavigateBrowserTab = useCallback(
    (tabId: string, url: string, browserId?: string) => {
      void navigateBrowserTab(tabId, url, browserId).catch(reportRuntimeError);
    },
    [navigateBrowserTab, reportRuntimeError],
  );

  const handleReloadBrowserTab = useCallback(
    (tabId: string, browserId?: string, options?: BrowserReloadOptions) => {
      // The pane that asked shows its own reload failure, so the rejection goes back to it.
      return reloadBrowserTab(tabId, browserId, options);
    },
    [reloadBrowserTab],
  );

  const handleSplitPane = useCallback(
    (tabId: string, leafId: string, direction: PaneDirection, options?: { position?: "first" | "second"; startup?: SpawnTerminalRequest["startup"]; view?: PaneView; agentType?: string; content?: PaneContent }) => {
      if (activeRemoteHostRef.current) {
        refuseTerminalOpen("remote-host-active", "Pane was not split because a remote host is active.");
        return;
      }
      if (activeProjectRef.current.target?.kind === "pairedDaemon" && remoteHostStore.getState().machineFeaturesEnabled !== true) {
        refuseTerminalOpen("paired-features-disabled", "Pane was not split: paired machine features are not enabled.");
        return;
      }
      if (
        (activeProjectRef.current.target?.kind === "ssh" || activeProjectRef.current.target?.kind === "pairedDaemon") &&
        registeredProjectIdRef.current !== activeProjectRef.current.workspaceId
      ) {
        refuseTerminalOpen("project-not-registered", "Pane was not split: this project is still connecting.");
        return;
      }
      dropQueuedSelection();
      const pending = splitPane(tabId, leafId, direction, options);
      if (options?.startup?.kind === "agentContinue" || options?.view === "chat") return pending;
      void pending.catch(reportRuntimeError);
    },
    [dropQueuedSelection, refuseTerminalOpen, reportRuntimeError, splitPane],
  );

  /** Adds a remote desktop surface beside an existing pane instead of opening its own tab. */
  const handleSplitRemoteDesktop = useCallback(
    (tabId: string, leafId: string, direction: PaneDirection, hostId: string): Promise<string | null> => {
      dropQueuedSelection();
      if (!hostId) return Promise.resolve(null);
      return splitPane(tabId, leafId, direction, { content: createRemoteDesktopPaneContent(hostId) })
        .catch((error: unknown) => {
          reportRuntimeError(error);
          return null;
        });
    },
    [dropQueuedSelection, reportRuntimeError, splitPane],
  );

  /** Pane toolbar: put a browser beside this pane. Reuses the worktree the tab belongs to. */
  const handleSplitWithBrowser = useCallback(
    (tabId: string, leafId: string, direction: PaneDirection) => {
      dropQueuedSelection();
      void openBrowserPane(tabId, leafId, direction, { url: newBrowserTabUrl() }).catch(reportRuntimeError);
    },
    [dropQueuedSelection, openBrowserPane, reportRuntimeError],
  );

  /**
   * Pane toolbar: put a remote desktop surface beside this pane. There is no host picker in a
   * terminal pane, so it uses the host Remote Desktop mode last selected and otherwise the first
   * paired host; with none paired it refuses with the same toast a blocked terminal split uses.
   */
  const handleSplitWithRemoteDesktop = useCallback(
    (tabId: string, leafId: string, direction: PaneDirection) => {
      dropQueuedSelection();
      const hostId =
        remoteDesktopHostId ?? selectHostList(remoteHostStore.getState())[0]?.hostId ?? null;
      if (!hostId) {
        refuseTerminalOpen("remote-desktop-unpaired", "No paired machine is available for a remote desktop pane.");
        return;
      }
      void handleSplitRemoteDesktop(tabId, leafId, direction, hostId);
    },
    [dropQueuedSelection, handleSplitRemoteDesktop, refuseTerminalOpen, remoteDesktopHostId],
  );

  /**
   * Pane toolbar: put the mail client beside this pane. Unlike a browser or a remote desktop, mail
   * needs no session or host, so the split cannot be refused and has no failure path.
   */
  const handleSplitWithMail = useCallback(
    (tabId: string, leafId: string, direction: PaneDirection) => {
      dropQueuedSelection();
      void splitPane(tabId, leafId, direction, { content: createMailPaneContent() }).catch(reportRuntimeError);
    },
    [dropQueuedSelection, reportRuntimeError, splitPane],
  );

  /**
   * The command palette has no pane to point at, so it resolves the same target a keyboard split
   * does: the focused leaf of the active terminal tab, falling back to the most recent terminal tab
   * because Browser and Remote Desktop mode can own the active tab with no terminal in it.
   */
  const paletteSplitTarget = useCallback((): { tabId: string; leafId: string } | null => {
    const tabs = stateRef.current.layout.tabs;
    const activeTab =
      tabs.find((tab) => tab.id === stateRef.current.layout.activeTabId && isTerminalTab(tab))
      ?? [...tabs].reverse().find(isTerminalTab)
      ?? null;
    if (!activeTab) return null;
    const tabLayout = stateRef.current.layout.layoutsByTabId?.[activeTab.id];
    const leafId = tabLayout?.activeLeafId ?? (tabLayout?.root ? collectLeafIds(tabLayout.root)[0] : null);
    return leafId ? { tabId: activeTab.id, leafId } : null;
  }, []);

  const handlePaletteSplitWithBrowser = useCallback(() => {
    const target = paletteSplitTarget();
    if (!target) {
      refuseTerminalOpen("no-terminal-tab", "Browser pane was not opened: there is no terminal pane to split.");
      return;
    }
    handleSplitWithBrowser(target.tabId, target.leafId, "horizontal");
  }, [handleSplitWithBrowser, paletteSplitTarget, refuseTerminalOpen]);

  const handlePaletteSplitWithRemoteDesktop = useCallback(() => {
    const target = paletteSplitTarget();
    if (!target) {
      refuseTerminalOpen("no-terminal-tab", "Remote desktop pane was not opened: there is no terminal pane to split.");
      return;
    }
    handleSplitWithRemoteDesktop(target.tabId, target.leafId, "horizontal");
  }, [handleSplitWithRemoteDesktop, paletteSplitTarget, refuseTerminalOpen]);

  const handlePaletteSplitWithMail = useCallback(() => {
    const target = paletteSplitTarget();
    if (!target) {
      refuseTerminalOpen("no-terminal-tab", "Mail pane was not opened: there is no terminal pane to split.");
      return;
    }
    handleSplitWithMail(target.tabId, target.leafId, "horizontal");
  }, [handleSplitWithMail, paletteSplitTarget, refuseTerminalOpen]);

  /** Moving an existing tab beside the focused pane; refused when the split would be redundant. */
  const planPaletteTabSplit = useCallback((tabId: string) => {
    const target = paletteSplitTarget();
    const root = target ? stateRef.current.layout.layoutsByTabId?.[target.tabId]?.root : undefined;
    return target && root ? planPaletteOpenInSplit(root, tabId, target.tabId, target.leafId) : null;
  }, [paletteSplitTarget, stateRef]);

  const handlePaletteOpenInSplit = useCallback((tabId: string) => {
    const plan = planPaletteTabSplit(tabId);
    if (!plan || !executePaletteOpenInSplit(plan, userMoves.moveTabToSplit)) {
      refuseTerminalOpen("no-terminal-tab", "Tab was not opened in a split: there is no other pane to put it beside.");
    }
  }, [planPaletteTabSplit, refuseTerminalOpen, userMoves]);

  const canPaletteOpenInSplit = useCallback(
    (tabId: string) => planPaletteTabSplit(tabId)?.ok === true,
    [planPaletteTabSplit],
  );

  /**
   * Remote Desktop surfaces that name a machine (the activity sidebar row, a canvas host tab):
   * put that machine in a pane beside the focused terminal. The target leaf is resolved the same
   * way `handleSplitActive` resolves it, so both entry points split where the caret is.
   */
  const handleOpenRemoteDesktopBeside = useCallback(
    (hostId: string) => {
      dropQueuedSelection();
      if (!hostId) return;
      if (activeRemoteHostRef.current) {
        refuseTerminalOpen("remote-host-active", "Remote desktop pane was not opened while a remote host is active.");
        return;
      }
      if (activeProjectRef.current.target?.kind === "pairedDaemon" && remoteHostStore.getState().machineFeaturesEnabled !== true) {
        refuseTerminalOpen("paired-features-disabled", "Remote desktop pane was not opened: paired machine features are not enabled.");
        return;
      }
      const currentState = stateRef.current;
      const activeTab =
        currentState.layout.tabs.find((tab) => tab.id === currentState.layout.activeTabId) ?? currentState.layout.tabs[0];
      if (!activeTab) {
        refuseTerminalOpen("no-terminal-tab", "Remote desktop pane was not opened: there is no tab to split.");
        return;
      }
      const activeLayout = currentState.layout.layoutsByTabId?.[activeTab.id];
      const targetLeafId =
        activeLayout?.activeLeafId ?? (activeLayout?.root ? collectLeafIds(activeLayout.root)[0] : "leaf-default");
      void handleSplitRemoteDesktop(activeTab.id, targetLeafId, "horizontal", hostId).then((leafId) => {
        if (!leafId) return;
        // Every caller here is a Remote Desktop surface, which draws over the hidden worktree
        // surface: reveal the panes or the new one lands where the user cannot see it.
        selectActivityMode("worktrees");
        handleContinuityFocusPane(activeTab.id, leafId);
      });
    },
    [dropQueuedSelection, handleContinuityFocusPane, handleSplitRemoteDesktop, refuseTerminalOpen, selectActivityMode],
  );

  /**
   * Maho's "open beside terminal": attaches the tab the user clicked to a pane of the focused
   * terminal tab. It deliberately does not go through `openBrowserPane`: that mints a new browser
   * session, which would throw away the cookies, scroll offset and history the click came from.
   */
  const openBrowserBesideLeaf = useCallback(
    async (browserId: string): Promise<{ tabId: string; leafId: string } | null> => {
      if (!browserId) return null;
      if (activeRemoteHostRef.current) {
        refuseTerminalOpen("remote-host-active", "Browser pane was not opened while a remote host is active.");
        return null;
      }
      if (activeProjectRef.current.target?.kind === "pairedDaemon" && remoteHostStore.getState().machineFeaturesEnabled !== true) {
        refuseTerminalOpen("paired-features-disabled", "Browser pane was not opened: paired machine features are not enabled.");
        return null;
      }
      const currentState = stateRef.current;
      // Browser mode owns the screen when Maho is visible, so the active layout tab can be a
      // standalone browser tab with no terminal in it. Fall back to the most recent terminal tab
      // instead of refusing: the click came from a browser surface and it wants panes.
      const tabs = currentState.layout.tabs;
      const activeTab =
        tabs.find((tab) => tab.id === currentState.layout.activeTabId && isTerminalTab(tab))
        ?? [...tabs].reverse().find(isTerminalTab)
        ?? null;
      const activeLayout = activeTab ? currentState.layout.layoutsByTabId?.[activeTab.id] : undefined;
      const targetLeafId =
        activeLayout?.activeLeafId ?? (activeLayout?.root ? collectLeafIds(activeLayout.root)[0] : null);
      if (!activeTab || !targetLeafId) {
        refuseTerminalOpen("no-terminal-tab", "Browser pane was not opened: there is no terminal pane to split.");
        return null;
      }
      const tab = browserStore.getState().tabs[browserId];
      if (!tab) {
        refuseTerminalOpen("browser-missing", "Browser pane was not opened: that browser tab is gone.");
        return null;
      }
      const targetTabId = activeTab.id;
      const worktreeTag = tab.worktreeTag;
      // A suspended tab has no backend session: it is restored on the SAME browserId through the
      // shared on-show path, so the pane shows the clicked tab and no other caller creates it twice.
      return ensureBrowserSessionOnShow(browserId)
        .then(() => splitPane(targetTabId, targetLeafId, "horizontal", {
          content: createBrowserPaneContent({
            browserId: tab.browserId,
            url: tab.url,
            title: tab.title ?? null,
            loading: tab.loading,
            canGoBack: tab.canGoBack,
            canGoForward: tab.canGoForward,
            ...(tab.profileId ? { profileId: tab.profileId } : {}),
            ...(worktreeTag ? { worktreePath: worktreeTag.worktreePath } : {}),
            ...(worktreeTag?.label ? { worktreeLabel: worktreeTag.label } : {}),
          }),
        }))
        .then((leafId) => {
          if (!leafId) return null;
          // Only a worktree-owned tab is a split attachment: a tab that lives purely in Browser
          // mode has no worktree whose deletion would detach it, so it must not claim one.
          if (worktreeTag) {
            browserStore.attachSplit(browserId, { workspaceId: worktreeTag.workspaceId, tabId: targetTabId, leafId });
          }
          browserStore.touch(browserId);
          selectActivityMode("worktrees");
          handleContinuityFocusPane(targetTabId, leafId);
          return { tabId: targetTabId, leafId };
        })
        .catch((error: unknown) => {
          reportRuntimeError(error);
          return null;
        });
    },
    [handleContinuityFocusPane, refuseTerminalOpen, reportRuntimeError, selectActivityMode, splitPane],
  );
  const handleOpenBrowserBeside = useCallback(
    (browserId: string) => {
      dropQueuedSelection();
      void openBrowserBesideLeaf(browserId);
    },
    [dropQueuedSelection, openBrowserBesideLeaf],
  );

  // "Attach agent to this tab": the agent runs in the tab's worktree (or the active one) and
  // its pane opens beside the pane that shows the browser, which is opened beside the focused
  // terminal first when no pane shows it yet.
  useEffect(() => {
    return registerBrowserAgentAttachHost({
      resolveTarget: (tab) => {
        if (tab.worktreeTag) return { workspaceId: tab.worktreeTag.workspaceId, cwd: tab.worktreeTag.worktreePath };
        const current = stateRef.current;
        const workspaceId = current.workspaceId ?? activeProjectRef.current.workspaceId;
        const cwd = current.activeWorktreePath ?? current.worktrees[0]?.path ?? null;
        return workspaceId && cwd ? { workspaceId, cwd } : null;
      },
      place: async ({ backendSessionId, agent, browserId, workspaceId, cwd }) => {
        const described = await tauriApi.describeTerminal(backendSessionId).catch(() => null);
        const target = findBrowserLeaf(stateRef.current.layout, browserId) ?? (await openBrowserBesideLeaf(browserId));
        if (!target) return false;
        const action = planAttachedAgentSplit(
          stateRef.current,
          target,
          {
            backendSessionId,
            agent,
            cwd,
            workspaceId,
            incarnation: described?.incarnation ?? null,
            targetEpoch: described?.targetEpoch ?? null,
            worktree: described?.worktree ?? null,
          },
          { frontendSessionId: `session:${safeRandomUUID()}`, newLeafId: `pane:${safeRandomUUID()}` },
        );
        if (!action) return false;
        dispatchWorkspaceAction(action);
        return true;
      },
    });
  }, [openBrowserBesideLeaf]);

  const handleSplitChat = useCallback(
    (tabId: string, direction: PaneDirection, agent: { name: string; command: string; args: string }): Promise<string | null> => {
      dropQueuedSelection();
      if (!chatLaunchAvailableRef.current) return Promise.resolve(null);
      const command = agent.command.trim();
      if (!command) return Promise.resolve(null);
      const tabLayout = stateRef.current.layout.layoutsByTabId?.[tabId];
      if (!tabLayout) return Promise.resolve(null);
      const leafId = tabLayout.activeLeafId ?? collectLeafIds(tabLayout.root)[0];
      if (!leafId) return Promise.resolve(null);
      saveLastChatAgentId(agent.name);
      const pending = handleSplitPane(tabId, leafId, direction, {
        startup: { kind: "agentLaunch", command, args: splitAgentArgs(agent.args) },
        view: "chat",
        agentType: agent.name,
      });
      if (!pending) return Promise.resolve(null);
      return pending.catch((error: unknown) => {
        if (toIpcError(error).code === "UNSUPPORTED") {
          toast.warning("This remote host does not support launching a chat split pane.");
          return null;
        }
        reportRuntimeError(error);
        return null;
      });
    },
    [dropQueuedSelection, handleSplitPane, reportRuntimeError],
  );

  const handleAskBrowserAgent = useCallback(
    async (tabId: string, browserTab?: BrowserTab) => {
      const agent = pickChatAgent(
        chatSupportedAgents(getLaunchableAgents(resolvedAgentsRef.current)),
        loadLastChatAgentId(),
        agentSettingsRef.current.defaultAgentId,
      );
      if (!agent) {
        toast.warning("No chat-capable agent is enabled. Enable one in Agent settings.");
        return;
      }

      const browserTarget = browserTab
        ? findBrowserLeaf(stateRef.current.layout, browserTab.browserId)
        : null;
      const effectiveTabId = browserTarget?.tabId ?? tabId;
      let newLeafId: string | null = null;

      if (browserTarget && chatLaunchAvailableRef.current && agent.command.trim()) {
        saveLastChatAgentId(agent.name);
        const pending = handleSplitPane(effectiveTabId, browserTarget.leafId, "horizontal", {
          startup: { kind: "agentLaunch", command: agent.command.trim(), args: splitAgentArgs(agent.args) },
          view: "chat",
          agentType: agent.name,
        });
        if (pending) {
          newLeafId = await pending.catch((error: unknown) => {
            if (toIpcError(error).code === "UNSUPPORTED") {
              toast.warning("This remote host does not support launching a chat split pane.");
              return null;
            }
            reportRuntimeError(error);
            return null;
          });
        }
      } else {
        newLeafId = await handleSplitChat(effectiveTabId, "horizontal", agent);
      }

      if (!newLeafId && browserTab) {
        // Standalone or browser-focused tabs have no source terminal session to clone in
        // `splitPane`; spawn the chat agent in the active worktree and place it beside the
        // browser leaf (matching `registerBrowserAgentAttachHost`).
        const current = stateRef.current;
        const target = findBrowserLeaf(current.layout, browserTab.browserId);
        const workspaceId = current.workspaceId ?? activeProjectRef.current.workspaceId;
        const cwd = current.activeWorktreePath ?? current.worktrees[0]?.path ?? null;
        if (target && workspaceId && cwd && agent.command.trim()) {
          try {
            saveLastChatAgentId(agent.name);
            const spawned = await tauriApi.spawnTerminalDetailed({
              workspaceId,
              worktree: null,
              cwd,
              cols: 120,
              rows: 36,
              startup: {
                kind: "agentLaunch",
                command: agent.command.trim(),
                args: splitAgentArgs(agent.args),
              },
            });
            const described = await tauriApi.describeTerminal(spawned.sessionId).catch(() => null);
            const candidateLeafId = `pane:${safeRandomUUID()}`;
            const action = planAttachedAgentSplit(
              stateRef.current,
              target,
              {
                backendSessionId: spawned.sessionId,
                agent: agent.name,
                cwd: spawned.session?.cwd ?? cwd,
                workspaceId,
                incarnation: described?.incarnation ?? null,
                targetEpoch: described?.targetEpoch ?? spawned.daemonEpoch ?? null,
                worktree: described?.worktree ?? null,
              },
              { frontendSessionId: `session:${safeRandomUUID()}`, newLeafId: candidateLeafId },
            );
            if (action) {
              dispatchWorkspaceAction({ ...action, view: "chat" });
              newLeafId = candidateLeafId;
            }
          } catch (error: unknown) {
            reportRuntimeError(error);
            return;
          }
        }
      }

      if (!browserTab || !newLeafId) return;
      try {
        const isPrivate = isPrivateBrowserProfileId(browserTab.profileId);
        const pageTab: AttachTabInfo = {
          browserId: browserTab.browserId,
          url: browserTab.url,
          title: browserTab.title ?? browserTab.label ?? "",
          private: isPrivate,
        };
        if (!isPrivate && isTauriRuntime()) {
          void attachBrowserAgentController(browserTab.browserId, "Worktree chat").catch(() => undefined);
        }
        const contexts = await collectPageContexts(
          pageTab,
          [],
          { includePrivateActive: isPrivate },
          getBrowserPageContext,
        );
        const snippet = buildPageAgentInstruction(pageTab, "", contexts).trim();
        const tabLayout = stateRef.current.layout.layoutsByTabId?.[effectiveTabId];
        const sessionId = tabLayout?.sessionIdsByLeafId?.[newLeafId];
        const session = sessionId ? stateRef.current.sessions[sessionId] : null;
        if (session && snippet) {
          const identity = await desktopChatIdentity();
          const target = desktopChatTargetFor(session, identity);
          if (target) {
            referenceDrafts.set(target, (prev) =>
              prev.trim() ? `${prev.trimEnd()}\n\n${snippet}\n` : `${snippet}\n`,
            );
          }
        }
      } catch {
        // Best-effort; the split chat pane is already open.
      }
    },
    [handleSplitChat, handleSplitPane, reportRuntimeError],
  );

  const handleSetPaneView = useCallback(
    (tabId: string, leafId: string, view: PaneView) => {
      // Leaving chat is always allowed; entering it needs a pane that serves chat.
      if (view === "chat" && !paneChatAvailable(tabId, leafId)) return;
      setPaneView(tabId, leafId, view);
    },
    [paneChatAvailable, setPaneView],
  );

  const handleToggleActivePaneChatView = useCallback(() => {
    if (activeRemoteHostRef.current || activityModeRef.current === "mail" || activityModeRef.current === "remoteDesktop") return;
    const live = stateRef.current;
    const focusedGroup = live.layout.focusedGroupId
      ? live.layout.tabGroups?.[live.layout.focusedGroupId]
      : undefined;
    const tabId = focusedGroup?.activeTabId ?? live.layout.activeTabId ?? live.layout.tabs[0]?.id;
    if (!tabId) return;
    const tabLayout = live.layout.layoutsByTabId?.[tabId];
    if (!tabLayout) return;
    const leafId = tabLayout.activeLeafId ?? collectLeafIds(tabLayout.root)[0];
    if (!leafId) return;
    const currentView = findLeaf(tabLayout.root, leafId)?.view ?? "terminal";
    if (currentView === "chat") {
      handleSetPaneView(tabId, leafId, "terminal");
      return;
    }
    if (!paneChatAvailable(tabId, leafId)) return;
    handleSetPaneView(tabId, leafId, "chat");
  }, [handleSetPaneView, paneChatAvailable]);

  const handleOpenChatFile = useCallback(
    (session: TerminalSession, leafId: string, path: string, line?: number) => {
      dropQueuedSelection();
      const backendSessionId = session.backendSessionId ?? "";
      const workspaceId = session.workspaceId || activeProjectRef.current.workspaceId || null;
      const isRemoteTarget = isRemoteWorkspaceId(workspaceId) || isPairedWorkspaceId(workspaceId);
      const source = {
        leafId,
        sessionId: session.id,
        backendSessionId,
        workspaceId,
      };
      const request = {
        path,
        backendSessionId,
        line: line ?? null,
        col: null,
        ...(isRemoteTarget && workspaceId
          ? {
              remote: {
                workspaceId,
                path,
                cwd: session.cwd || null,
                sessionId: backendSessionId || null,
              },
            }
          : {}),
      };
      openFilePreviewTab(source, previewRequestForSource(source, request));
    },
    [dropQueuedSelection, openFilePreviewTab],
  );

  const handleOpenChatExternal = useCallback(
    (session: TerminalSession, url: string, meta?: LinkClickMeta) => {
      const origin = resolveWorkspaceLinkOrigin(
        session.workspaceId || activeProjectRef.current.workspaceId || null,
        session.backendSessionId,
      );
      void routeContextualLink(url, {
        source: "chat",
        origin,
        shiftKey: meta?.shiftKey,
        modifierKey: meta?.modifierKey,
      }).catch((error) => {
        toastError(error, "Could not open link.");
      });
    },
    [],
  );

  useEffect(() => {
    let unlisten: (() => void) | null = null;
    let cancelled = false;
    void onCloseTabMenu(() => {
      if (supervisorViewTakes("tab.close", closeSupervisorViewRef.current)) return;
      if (activeRemoteHostRef.current) return;
      if (forwardCapturedRemoteDesktopShortcut("cmdW")) return;
      // The macOS monitor sends an app-focused Cmd+W here: in Browser mode it closes the Maho
      // tab on screen, never a pane of the hidden worktree layout.
      if (routeActionToBrowserMode("tab-close", activityModeRef.current)) return;
      handleCloseActiveSurface();
    }).then((dispose) => {
      if (cancelled) dispose();
      else unlisten = dispose;
    });
    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, [handleCloseActiveSurface]);

  // A page asked for a new window or an external scheme (mailto:, tel:, ...) without a proven
  // user gesture, so the host denied it and asks here instead (the offer listener below). One
  // prompt per tab, keyed by the tab's id with the URL it offers; the open listener reads it too.
  const pendingBrowserOffersRef = useRef(new Map<string, { url: string; toastId: string }>());
  const browserOfferSeqRef = useRef(0);
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void onBrowserOpenRequested((payload) => {
      // The host sends this only to the window that owns the opener tab (emit_to_opener_window),
      // so this window alone creates the tab or declines it.
      if (activeRemoteHostRef.current) {
        // Nothing is created while a remote host owns the window, so the host drops the link
        // and claim it made for a native new-window tab.
        if (payload.newBrowserId) {
          void declineNativePopup(payload.browserId, payload.newBrowserId).catch(reportRuntimeError);
        }
        return;
      }
      // A broker popup for the URL this tab's prompt offers settles that prompt: the host took
      // the offer, so one click does not leave a new tab and an "Open in new tab?" prompt.
      const pendingOffers = pendingBrowserOffersRef.current;
      const settledOffer = pendingOffers.get(payload.browserId);
      if (settledOffer?.url === payload.targetUrl) {
        pendingOffers.delete(payload.browserId);
        toast.dismiss(settledOffer.toastId);
      }
      const newBrowserId = payload.newBrowserId ?? undefined;
      dropQueuedSelection();
      void createBrowserTab(payload.targetUrl, undefined, {
        profileId: payload.profileId,
        worktreePath: payload.worktreePath ?? undefined,
        // A native new-window tab: the host chose this id (and linked it for a scripted open).
        browserId: newBrowserId,
        opener: popupOpenerLink(payload),
      }).catch((error: unknown) => {
        reportRuntimeError(error);
        // No tab was created, so the host drops the link and claim it made for this id.
        if (newBrowserId) {
          void declineNativePopup(payload.browserId, newBrowserId).catch(reportRuntimeError);
        }
      });
    }).then((cleanup) => {
      if (disposed) cleanup();
      else unlisten = cleanup;
    }).catch(reportRuntimeError);
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [createBrowserTab, dropQueuedSelection, reportRuntimeError]);

  // The offer prompts. Further offers from a tab are dropped while its prompt is up, so a page
  // cannot swap the URL under the user's cursor or stack prompts.
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    const pending = pendingBrowserOffersRef.current;
    void onBrowserNewWindowOffer((offer) => {
      // No prompt shows while a remote host owns the window, so the host's slot is freed at once.
      if (activeRemoteHostRef.current) {
        void dismissNewWindowOffer(offer.browserId, offer.url).catch(reportRuntimeError);
        return;
      }
      if (pending.has(offer.browserId)) return;
      // Each prompt has its own id, so taking one down never removes a newer prompt for the tab.
      browserOfferSeqRef.current += 1;
      const toastId = `browser-offer:${offer.browserId}:${browserOfferSeqRef.current}`;
      pending.set(offer.browserId, { url: offer.url, toastId });
      // Only this prompt's own entry: a late dismiss of a settled prompt must not free a newer one.
      // Returns whether it removed that entry.
      const settle = () => {
        if (pending.get(offer.browserId)?.toastId !== toastId) return false;
        pending.delete(offer.browserId);
        return true;
      };
      // The host holds one pending offer per tab; a prompt that goes away unanswered frees it.
      // A prompt already settled (by an answer or the page's own popup) frees nothing, so its
      // late onDismiss cannot release the slot a newer prompt for the same URL holds.
      const dismiss = () => {
        if (settle()) void dismissNewWindowOffer(offer.browserId, offer.url).catch(reportRuntimeError);
      };
      const external = offer.schemeKind === "external";
      const open = () => {
        settle();
        if (external) {
          void openExternalScheme(offer.browserId, offer.url).catch(reportRuntimeError);
          return;
        }
        // Only an external confirm takes the host's offer; a web accept frees it here.
        void dismissNewWindowOffer(offer.browserId, offer.url).catch(reportRuntimeError);
        const tabs = [
          ...stateRef.current.layout.tabs,
          ...Object.values(stateRef.current.worktreeLayouts ?? {}).flatMap((layout) => layout.tabs),
        ];
        const tabId = browserTabIdForBrowserId(tabs, offer.browserId);
        const opener = tabId ? getTabById(stateRef.current, tabId) : undefined;
        const source = opener?.kind === "browser" ? opener : undefined;
        dropQueuedSelection();
        void createBrowserTab(offer.url, undefined, {
          profileId: source?.profileId,
          worktreePath: source?.worktreePath,
        }).catch(reportRuntimeError);
      };
      toast(external ? "Open this link in another app?" : "Open in new tab?", {
        id: toastId,
        description: offer.url,
        action: { label: "Open", onClick: open },
        onDismiss: dismiss,
        onAutoClose: dismiss,
      });
    }).then((cleanup) => {
      if (disposed) cleanup();
      else unlisten = cleanup;
    }).catch(reportRuntimeError);
    return () => {
      disposed = true;
      unlisten?.();
      // The prompts outlive this listener (a main-webview reload or an effect re-run), so free
      // the host's slots now and take down the prompts that could no longer be confirmed.
      for (const [browserId, { url, toastId }] of pending) {
        toast.dismiss(toastId);
        void dismissNewWindowOffer(browserId, url).catch(reportRuntimeError);
      }
      pending.clear();
    };
  }, [createBrowserTab, dropQueuedSelection, reportRuntimeError]);

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    // The host ended a session the person did not close: a popup's page called window.close(),
    // the CLI or an agent closed the tab, or the Chromium engine reported it closed. The session
    // must leave everywhere it is shown, while what the person curated (pinned and favorite rows)
    // is only unloaded and no terminal pane sharing a tab with it is touched.
    const handleClose = (payload: BrowserCloseRequestedPayload) => {
      const { browserId } = payload;
      // A close for a session that was since re-created under this id must not end the new one.
      if (isSupersededBrowserClose(payload)) return;
      if (payload.reason === "createFailed" || payload.reason === "engineExited") {
        // The tab never came up or lost its engine: its row and every pane showing it keep their
        // place with the error and a retry, and only the dead host session ends so a retry
        // creates it again.
        markBrowserSessionFailure(
          browserStore,
          browserId,
          payload.reason === "createFailed" ? "BROWSER_CREATE_FAILED" : "BROWSER_HOST_UNAVAILABLE",
        );
        void closeBrowser(browserId, payload.sessionSequence).catch(reportRuntimeError);
        return;
      }
      // browserStore and the workspace store are both this machine's, whatever the window shows:
      // a paired host on screen keeps its own layout in RemoteHostConnection, so the local layout
      // still has to drop the session or it comes back to a dead tab.
      releaseHostClosedBrowserSession(browserId, browserStore);
      browserTabNavigation.forget(browserId);
      dispatchWorkspaceAction({ type: "BROWSER_SESSION_GONE", browserId });
      // Always end the session: the close is idempotent once the host already did, and for a
      // WebKit popup's window.close() it is what tears the webview down and flips the opener's
      // popup.closed, wherever (or whether) a layout shows it. The close names the session the
      // event was for, so a close handled after the wait below timed out cannot end a session the
      // same id was created again as.
      void closeBrowser(browserId, payload.sessionSequence).catch(reportRuntimeError);
    };
    void onBrowserPopupCloseRequested((payload) => {
      // A create for this id still on its way may be the session that replaces the closed one;
      // its answer decides whether this close is stale. The wait is bounded, because a create
      // that never answers must not hold the close forever, and the close still runs after this
      // listener is disposed: it only updates module stores and IPC, and no successor listener
      // would receive the event again.
      const pending = pendingBrowserCreate(payload.browserId);
      if (!pending) {
        handleClose(payload);
        return;
      }
      void withTimeout(pending, PENDING_CREATE_CLOSE_WAIT_MS, "browser create before close")
        .catch(() => undefined)
        .then(() => handleClose(payload));
    }).then((cleanup) => {
      if (disposed) cleanup();
      else unlisten = cleanup;
    }).catch(reportRuntimeError);
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [dispatchWorkspaceAction, reportRuntimeError]);

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void onBrowserLinkClicked((payload) => {
      if (activeRemoteHostRef.current) return;
      const settings = loadBrowserSettings();
      const target = payload.modifier ? settings.modifierClickTarget : settings.linkClickTarget;
      if (target === "external") {
        void openExternalUrl(payload.targetUrl).catch(reportRuntimeError);
        return;
      }
      // `_blank`, Cmd/Ctrl-click and middle-click ask for a new browsing context; a plain click
      // stays in the tab it came from.
      if (payload.modifier || payload.blank || payload.background) {
        // A background tab leaves the view where it is, so the queued worktree still applies.
        if (!payload.background) dropQueuedSelection();
        void createBrowserTab(payload.targetUrl, undefined, {
          profileId: payload.profileId,
          worktreePath: payload.worktreePath ?? undefined,
          background: payload.background === true,
        }).catch(reportRuntimeError);
        return;
      }
      void navigateBrowser(payload.browserId, payload.targetUrl).catch(reportRuntimeError);
    }).then((cleanup) => {
      if (disposed) cleanup();
      else unlisten = cleanup;
    }).catch(reportRuntimeError);
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [createBrowserTab, dropQueuedSelection, reportRuntimeError]);

  // An http(s) link handed to Ferryx by the OS (Ferryx set as the default browser, so `open -a`
  // and a link click in another app arrive as an Apple Event) is queued by the backend and
  // announced with an empty event. Nothing opened it before: the queue could be drained but never
  // was, so the link was delivered and silently lost. Every window runs this, which is safe
  // because the take is atomic on the backend: the first window to drain gets the URL and the
  // others get nothing, so the focused window opens it once and no duplicate tab can appear.
  const inboundOpenRef = useRef<(url: string) => void>((url) => {
    void createBrowserTab(url).catch(reportRuntimeError);
  });
  inboundOpenRef.current = (url) => {
    dropQueuedSelection();
    void createBrowserTab(url).catch(reportRuntimeError);
  };
  // A `mailto:` link shows Mail mode first and queues its draft once that has rendered, so a mail
  // split pane that was visible until now cannot take the draft with it into the hidden layout.
  const [pendingMailtos, setPendingMailtos] = useState<readonly string[]>([]);
  const inboundMailtoRef = useRef<(url: string) => void>(() => {});
  inboundMailtoRef.current = (url) => {
    if (!parseMailtoUrl(url)) return;
    setPendingMailtos((queued) => [...queued, url]);
    selectActivityMode("mail");
  };
  useEffect(() => {
    if (pendingMailtos.length === 0 || activityMode !== "mail") return;
    for (const url of pendingMailtos) openMailtoCompose(url);
    setPendingMailtos([]);
  }, [pendingMailtos, activityMode]);
  const inboundDeliveryRef = useRef<ReturnType<typeof startInboundUrlDelivery> | null>(null);
  useEffect(() => {
    if (!isNativeRuntime) return;
    const delivery = startInboundUrlDelivery({
      canOpenWeb: () => !activeRemoteHostRef.current,
      open: (url) => inboundOpenRef.current(url),
      openMailto: (url) => inboundMailtoRef.current(url),
    });
    inboundDeliveryRef.current = delivery;
    return () => {
      delivery.dispose();
      inboundDeliveryRef.current = null;
    };
  }, [isNativeRuntime]);

  useEffect(() => {
    if (!activeRemoteHost) inboundDeliveryRef.current?.trigger();
  }, [activeRemoteHost]);

  useEffect(() => {
    const onOpenFilePreview = (event: Event) => {
      const detail = (event as CustomEvent<{
        source: Parameters<typeof openFilePreviewTab>[0];
        request: Parameters<typeof openFilePreviewTab>[1];
      }>).detail;
      if (!detail?.source || !detail.request) return;
      dropQueuedSelection();
      // A remote link was just re-fetched into the same cache path: re-read it.
      openFilePreviewTab(detail.source, previewRequestForSource(detail.source, detail.request));
    };
    window.addEventListener("ferryx:open-file-preview", onOpenFilePreview);
    return () => window.removeEventListener("ferryx:open-file-preview", onOpenFilePreview);
  }, [dropQueuedSelection, openFilePreviewTab]);

  useEffect(() => {
    const onOpenSettings = (event: Event) => {
      const detail = (event as CustomEvent<OpenSettingsDetail>).detail;
      handleOpenSettingsRef.current(detail?.section, undefined, detail?.anchor);
    };
    window.addEventListener(OPEN_SETTINGS_EVENT, onOpenSettings);
    return () => window.removeEventListener(OPEN_SETTINGS_EVENT, onOpenSettings);
  }, []);

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void listen<unknown>(CLI_OPEN_FILE_EVENT, (event) => {
      const parsed = parseCliOpenFilePayload(event.payload);
      if (!parsed) return;

      const currentState = stateRef.current;
      const activeWorkspaceId =
        currentState.workspaceId ?? activeProjectRef.current?.workspaceId ?? null;
      const focusedGroup = currentState.layout.focusedGroupId
        ? currentState.layout.tabGroups?.[currentState.layout.focusedGroupId]
        : undefined;
      const activeTabId =
        focusedGroup?.activeTabId ?? currentState.layout.activeTabId ?? currentState.layout.tabs[0]?.id ?? null;
      const focusedCandidate = activeTabId
        ? currentState.layout.tabs.find((tab) => tab.id === activeTabId)
        : undefined;
      const focusedTab =
        focusedCandidate && isTerminalTab(focusedCandidate) ? focusedCandidate : null;
      const tabLayout = focusedTab ? currentState.layout.layoutsByTabId?.[focusedTab.id] : undefined;
      const activeLeafId =
        tabLayout?.activeLeafId ?? (tabLayout?.root ? collectLeafIds(tabLayout.root)[0] : null);
      const localSessionId = focusedTab
        ? (activeLeafId && tabLayout?.sessionIdsByLeafId?.[activeLeafId]) || focusedTab.sessionId
        : null;
      const session = localSessionId ? currentState.sessions[localSessionId] : undefined;

      // `ferryx open` names an absolute LOCAL file the backend already validated, so it
      // carries no backend session: the empty id takes the backend's no-session path
      // instead of a fake id whose failed lookup would be indistinguishable from a
      // dead remote shell. The focused pane is kept only for focus restoration.
      const source: Parameters<typeof openFilePreviewTab>[0] =
        focusedTab && activeLeafId && localSessionId
          ? {
              leafId: activeLeafId,
              sessionId: localSessionId,
              backendSessionId: "",
              workspaceId: session?.workspaceId ?? activeWorkspaceId,
            }
          : {
              leafId: "cli",
              sessionId: "cli",
              backendSessionId: "",
              workspaceId: activeWorkspaceId ?? null,
            };

      const request: Parameters<typeof openFilePreviewTab>[1] = {
        path: parsed.path,
        backendSessionId: source.backendSessionId,
        line: parsed.line ?? null,
        col: parsed.col ?? null,
      };

      openFilePreviewTab(source, request);
      // Routed to the focused window (emit_to); only that window opens the file.
    }, { target: currentWindowLabel() }).then((cleanup) => {
      if (disposed) cleanup();
      else unlisten = cleanup;
    }).catch(reportRuntimeError);
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [openFilePreviewTab, reportRuntimeError]);

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void listen<unknown>(CLI_OPEN_RD_SHARE_EVENT, (event) => {
      const share = parseCliOpenRdSharePayload(event.payload);
      if (share) handleOpenRemoteDesktop(share.hostId, share.label, share.grantId);
    }, { target: currentWindowLabel() }).then((cleanup) => {
      if (disposed) cleanup();
      else unlisten = cleanup;
    }).catch(reportRuntimeError);
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [handleOpenRemoteDesktop, reportRuntimeError]);

  // Named browser profiles on macOS follow the Chromium engine, which the status read installs
  // from a release bundle; Settings and the sign-in bar announce later installs and removals.
  useEffect(() => {
    const sync = () => void syncChromiumEngineAvailability();
    sync();
    window.addEventListener(BROWSER_ENGINE_CHANGED_EVENT, sync);
    return () => window.removeEventListener(BROWSER_ENGINE_CHANGED_EVENT, sync);
  }, []);

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void onBrowserSessionCreated((payload) => {
      if (activeRemoteHostRef.current) {
        toast.warning("Browser tab was not shown because a remote host is active.");
        void reportBrowserAdoption(payload.browser.browserId, false, "remote-host-active").catch(reportRuntimeError);
        return;
      }
      // The store already holds a live tab for this session (a split pane or a Maho tab), so the
      // session is on screen even when no worktree layout tab needs to be created for it.
      // A background popup (CEF `new_background_tab`) joins the strip without taking focus.
      const adoptedTabId = payload.background
        ? adoptBrowserSession(payload.browser, payload.workspaceId ?? undefined, { activate: false })
        : adoptBrowserSession(payload.browser, payload.workspaceId ?? undefined);
      if (!adoptedTabId) {
        toast.warning("Browser tab was not shown: session could not be adopted.");
        void reportBrowserAdoption(payload.browser.browserId, false, "adopt-failed").catch(reportRuntimeError);
        return;
      }
      // Also adopt into the global store: Browser mode shows the same session in every Activity
      // mode, with no layout tab and no reload. Store-only work, so the CLI ack stays inside 3s.
      adoptCliBrowserSession(payload.browser, payload.workspaceId ?? undefined, null, browserStore);
      // Make the adopted session the active tab of its Space, so switching to Browser mode lands
      // on the page the CLI/agent just opened. A background popup leaves focus where it is.
      if (!payload.background) focusAdoptedBrowser(payload.browser.browserId, browserStore);
      void reportBrowserAdoption(payload.browser.browserId, true).catch(reportRuntimeError);
    }).then((cleanup) => {
      if (disposed) cleanup();
      else unlisten = cleanup;
    }).catch(reportRuntimeError);
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [adoptBrowserSession, reportRuntimeError]);

  // `ferryx browser tab switch` names a browser session; only this window knows which layout tab
  // owns it, and the CLI's tab index is a different index space from the layout tab order.
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void onBrowserTabSwitch((payload) => {
      const { browserId } = payload;
      const resolved = resolveBrowserTabSwitch(
        browserId,
        browserStore,
        stateRef.current.layout,
        activityModeRef.current === "browser",
      );
      if (resolved.target === "split") {
        // Only a worktree layout shows this browser (Browser mode has no row for it), and that
        // layout is hidden outside Worktrees mode; selected from there it would stay hidden.
        if (activityModeRef.current !== "worktrees") selectActivityMode("worktrees");
        handleSelectTerminalTab(resolved.tabId);
        if (resolved.leafId) handleContinuityFocusPane(resolved.tabId, resolved.leafId);
        return;
      }
      if (resolved.target === "browser-mode") {
        // The same activation a click on its Browser-mode row runs, so an errored row is brought
        // back before the canvas is asked to show it.
        selectActivityMode("browser");
        void activateMahoTab(browserStore, resolved.browserId).catch((error: unknown) =>
          toastError(error, "Couldn't restore the tab."),
        );
        return;
      }
      toast.warning(`Browser tab for ${browserId} is not open in this window.`);
    }).then((cleanup) => {
      if (disposed) cleanup();
      else unlisten = cleanup;
    }).catch(reportRuntimeError);
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [handleContinuityFocusPane, handleSelectTerminalTab, reportRuntimeError, selectActivityMode]);

  // Terminal links and markdown editors route through routeHttpLink, which needs a live
  // opener to reach the built-in browser; without this registration every link silently
  // falls back to the system browser.
  const [remoteBrowserSharingActive, setRemoteBrowserSharingActive] = useState(false);

  useEffect(() => {
    let unlisten: (() => void) | undefined;
    if (isTauriRuntime()) {
      import("@tauri-apps/api/event").then(({ listen }) => {
        listen<{ isSharing?: boolean; active?: boolean }>("browser-remote-sharing", (ev) => {
          setRemoteBrowserSharingActive(Boolean(ev.payload?.isSharing ?? ev.payload?.active ?? true));
        }).then((u) => {
          unlisten = u;
        }).catch(() => {});
      }).catch(() => {});
    }

    const handleWindowSharing = (e: Event) => {
      const detail = (e as CustomEvent<{ isSharing?: boolean; active?: boolean }>).detail;
      if (typeof detail === "boolean") {
        setRemoteBrowserSharingActive(detail);
      } else if (detail && typeof detail === "object") {
        setRemoteBrowserSharingActive(Boolean(detail.isSharing ?? detail.active ?? true));
      }
    };
    window.addEventListener("remote-browser-sharing", handleWindowSharing);
    return () => {
      unlisten?.();
      window.removeEventListener("remote-browser-sharing", handleWindowSharing);
    };
  }, []);

  const handleReclaimRemoteBrowser = useCallback(async () => {
    await browserRemoteReclaim();
    setRemoteBrowserSharingActive(false);
  }, []);

  useEffect(() => {
    return registerBuiltInBrowserLinkOpener((url) => {
      if (activeRemoteHostRef.current) {
        void openExternalUrl(url).catch(reportRuntimeError);
        return;
      }
      dropQueuedSelection();
      if (activityModeRef.current === "browser") {
        void createMahoBrowserTab(url).catch(reportRuntimeError);
        return;
      }
      if (activityModeRef.current === "worktrees" && activeWorktreeRef.current) {
        void createBrowserTab(url).catch(reportRuntimeError);
        return;
      }
      selectActivityMode("browser");
      void createMahoBrowserTab(url).catch(reportRuntimeError);
    });
  }, [createBrowserTab, dropQueuedSelection, reportRuntimeError, selectActivityMode]);

  const openRemoteBrowserTabAndFocus = useCallback(
    (hostId: string, browserId: string, label: string) => {
      if (projectsRef.current.length === 0 || !activeWorktreeRef.current || activeRemoteHostRef.current) {
        toast.info("Open a workspace first to view remote browser tabs.");
        return;
      }
      if (activityModeRef.current !== "worktrees") {
        selectActivityMode("worktrees");
      }
      openRemoteBrowserTab(hostId, browserId, label);
    },
    [openRemoteBrowserTab, selectActivityMode],
  );

  useEffect(() => {
    return registerRemoteLocalhostLinkOpener((request) =>
      routeRemoteLocalhostLink(request, {
        openRemoteBrowserTab: openRemoteBrowserTabAndFocus,
      }),
    );
  }, [openRemoteBrowserTabAndFocus]);

  useEffect(() => {
    return registerSplitBrowserForwardOpener(({ url, tabId, leafId }) => {
      if (activeRemoteHostRef.current) return;
      dropQueuedSelection();
      if (tabId && leafId) {
        void openBrowserPane(tabId, leafId, "horizontal", { url }).catch(reportRuntimeError);
        return;
      }
      void createBrowserTab(url).catch(reportRuntimeError);
    });
  }, [createBrowserTab, dropQueuedSelection, openBrowserPane, reportRuntimeError]);

  useEffect(() => {
    return registerWorktreePathOpener((path) => {
      if (activeRemoteHostRef.current) return false;
      const norm = (p: string) => {
        const cleaned = p.replace(/[\\/]+$/, "").replace(/\\/g, "/");
        return /^[A-Za-z]:/.test(cleaned) ? cleaned.toLowerCase() : cleaned;
      };
      const target = norm(path);
      const all = [
        ...stateRef.current.worktrees,
        ...Object.values(inactiveProjectWorktreesRef.current ?? {}).flat(),
      ];
      const match = all.find((w) => norm(w.path) === target);
      if (!match) return false;
      handleSelectWorktree(match);
      return true;
    });
  }, [handleSelectWorktree]);

  useEffect(() => {
    let unlisten: (() => void) | null = null;
    let cancelled = false;
    // Cmd+1..9 never reaches the webview because the macOS Window menu claims it,
    // so the native key monitor forwards the digit as an event instead.
    void onSelectWorktreeMenu((digit) => {
      if (supervisorViewTakes("workspace.select1", closeSupervisorViewRef.current)) return;
      if (activeRemoteHostRef.current || isRemoteDesktopCapturingKeys()) return;
      handleSelectWorktreeByIndex(digit - 1);
    }).then((dispose) => {
      if (cancelled) dispose();
      else unlisten = dispose;
    });
    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, [handleSelectWorktreeByIndex]);

  useEffect(() => {
    let unlistenSelectTab: (() => void) | null = null;
    let unlistenNextTab: (() => void) | null = null;
    let unlistenPrevTab: (() => void) | null = null;
    let unlistenCycleNextTab: (() => void) | null = null;
    let unlistenCyclePrevTab: (() => void) | null = null;
    let unlistenSplitRight: (() => void) | null = null;
    let unlistenSplitDown: (() => void) | null = null;
    let unlistenCmdPalette: (() => void) | null = null;
    let unlistenSidebar: (() => void) | null = null;
    let unlistenSettings: (() => void) | null = null;
    let unlistenActivityMode: (() => void) | null = null;
    let cancelled = false;

    void onSelectTabMenu((digit) => {
      if (supervisorViewTakes("tab.select1", closeSupervisorViewRef.current)) return;
      if (activeRemoteHostRef.current || isRemoteDesktopCapturingKeys()) return;
      // In Browser mode Cmd+N activates Maho tab N, never a tab of the hidden worktree layout.
      if (routeActionToBrowserMode(`tab-select-${digit}`, activityModeRef.current)) return;
      handleSelectTerminalTabByIndex(digit - 1);
    }).then((dispose) => {
      if (cancelled) dispose();
      else unlistenSelectTab = dispose;
    });

    // Ctrl+Tab reaches these from the macOS monitor; Browser mode walks the Maho switcher
    // instead of the hidden worktree tabs.
    void onNextTabMenu(() => {
      if (supervisorViewTakes("tab.next", closeSupervisorViewRef.current)) return;
      if (activeRemoteHostRef.current || isRemoteDesktopCapturingKeys()) return;
      if (routeActionToBrowserMode("tab-next", activityModeRef.current)) return;
      handleCycleTab(1);
    }).then((dispose) => {
      if (cancelled) dispose();
      else unlistenNextTab = dispose;
    });

    void onPrevTabMenu(() => {
      if (supervisorViewTakes("tab.previous", closeSupervisorViewRef.current)) return;
      if (activeRemoteHostRef.current || isRemoteDesktopCapturingKeys()) return;
      if (routeActionToBrowserMode("tab-previous", activityModeRef.current)) return;
      handleCycleTab(-1);
    }).then((dispose) => {
      if (cancelled) dispose();
      else unlistenPrevTab = dispose;
    });

    // Cmd+Shift+] / [ reach these from the macOS monitor; Browser mode steps straight to the
    // adjacent Maho tab, with no switcher.
    void onCycleNextTabMenu(() => {
      if (supervisorViewTakes("tab.next", closeSupervisorViewRef.current)) return;
      if (activeRemoteHostRef.current || isRemoteDesktopCapturingKeys()) return;
      if (routeActionToBrowserMode("tab-cycle-next", activityModeRef.current)) return;
      handleCycleTab(1);
    }).then((dispose) => {
      if (cancelled) dispose();
      else unlistenCycleNextTab = dispose;
    });

    void onCyclePrevTabMenu(() => {
      if (supervisorViewTakes("tab.previous", closeSupervisorViewRef.current)) return;
      if (activeRemoteHostRef.current || isRemoteDesktopCapturingKeys()) return;
      if (routeActionToBrowserMode("tab-cycle-previous", activityModeRef.current)) return;
      handleCycleTab(-1);
    }).then((dispose) => {
      if (cancelled) dispose();
      else unlistenCyclePrevTab = dispose;
    });

    void onSplitRightMenu(() => {
      if (supervisorViewTakes("terminal.splitRight", closeSupervisorViewRef.current)) return;
      if (activeRemoteHostRef.current || isRemoteDesktopCapturingKeys()) return;
      // Before the bookmark route: in Browser mode a worktree browser tab is hidden, so Cmd+D
      // neither splits nor bookmarks it; it bookmarks the Maho tab on screen.
      if (activityModeRef.current === "browser") {
        bookmarkActiveMahoTab();
        return;
      }
      if (routeSplitEventToBrowserRef.current("right")) return;
      handleSplitActive("horizontal");
    }).then((dispose) => {
      if (cancelled) dispose();
      else unlistenSplitRight = dispose;
    });

    void onSplitDownMenu(() => {
      if (supervisorViewTakes("terminal.splitDown", closeSupervisorViewRef.current)) return;
      if (activeRemoteHostRef.current || isRemoteDesktopCapturingKeys()) return;
      if (isBrowserModeLayoutAction("split-down", activityModeRef.current)) return;
      if (routeSplitEventToBrowserRef.current("down")) return;
      handleSplitActive("vertical");
    }).then((dispose) => {
      if (cancelled) dispose();
      else unlistenSplitDown = dispose;
    });

    void onCommandPaletteMenu(() => {
      if (activeRemoteHostRef.current || isRemoteDesktopCapturingKeys()) return;
      handleOpenCommandPalette();
    }).then((dispose) => {
      if (cancelled) dispose();
      else unlistenCmdPalette = dispose;
    });

    void onToggleSidebarMenu(() => {
      if (isRemoteDesktopCapturingKeys()) return;
      toggleSidebar();
    }).then((dispose) => {
      if (cancelled) dispose();
      else unlistenSidebar = dispose;
    });

    void onOpenSettingsMenu(() => {
      if (isRemoteDesktopCapturingKeys()) return;
      setIsSettingsOpen(true);
    }).then((dispose) => {
      if (cancelled) dispose();
      else unlistenSettings = dispose;
    });

    void onSelectActivityModeMenu((digit) => {
      if (activeRemoteHostRef.current || isRemoteDesktopCapturingKeys()) return;
      const targetMode = ACTIVITY_BAR_MODES[digit - 1];
      if (targetMode) selectActivityMode(targetMode);
    }).then((dispose) => {
      if (cancelled) dispose();
      else unlistenActivityMode = dispose;
    });

    return () => {
      cancelled = true;
      unlistenSelectTab?.();
      unlistenNextTab?.();
      unlistenPrevTab?.();
      unlistenCycleNextTab?.();
      unlistenCyclePrevTab?.();
      unlistenSplitRight?.();
      unlistenSplitDown?.();
      unlistenCmdPalette?.();
      unlistenSidebar?.();
      unlistenSettings?.();
      unlistenActivityMode?.();
    };
  }, [
    handleSelectTerminalTabByIndex,
    handleCycleTab,
    handleSplitActive,
    handleOpenCommandPalette,
    toggleSidebar,
    setIsSettingsOpen,
    selectActivityMode,
  ]);

  const hasActiveWorkspaceBrowser = state.layout.tabs.some((tab) => tab.kind === "browser")
    || Object.values(state.layout.layoutsByTabId ?? {}).some((layout) =>
      Object.values(layout?.contentsByLeafId ?? {}).some((content) => content?.kind === "browser"));
  const activeShortcutTab = state.layout.tabs.find((tab) => tab.id === state.layout.activeTabId) ?? null;
  const shortcutLayout = activeShortcutTab ? state.layout.layoutsByTabId?.[activeShortcutTab.id] : undefined;
  const shortcutLeafId = shortcutLayout?.activeLeafId ?? (shortcutLayout ? collectLeafIds(shortcutLayout.root)[0] : undefined);
  const shortcutContent = shortcutLeafId ? shortcutLayout?.contentsByLeafId?.[shortcutLeafId] : undefined;
  // Match PaneRenderer: explicit leaf content wins; absent content inherits the tab kind.
  const layoutBrowserId = shortcutContent
    ? shortcutContent.kind === "browser" ? shortcutContent.browser?.browserId ?? shortcutContent.browserId : undefined
    : activeShortcutTab?.kind === "browser" ? activeShortcutTab.browserId : undefined;
  // The Maho tab on screen in Browser mode (focused pane when split). Also the agent chip's notion of the visible tab.
  const visibleBrowserId = useBrowserStore((snapshot) => selectFocusedBrowserId(snapshot), browserStore);
  // Browser mode hides the worktree layout behind the Maho tab, so app-focused browser chords
  // (history, pick, suggestions, reader, reload, zoom, ...) act on that tab, the same as the
  // page-focused ones; elsewhere they act on the layout's focused browser pane.
  const shortcutBrowserId = activityMode === "browser" ? visibleBrowserId ?? undefined : layoutBrowserId;
  const browserShortcutsActive = Boolean(shortcutBrowserId);
  const dispatchBrowserShortcut = (action: BrowserShortcutAction) => {
    if (!shortcutBrowserId) return;
    window.dispatchEvent(new CustomEvent(BROWSER_SHORTCUT_EVENT, {
      detail: { browserId: shortcutBrowserId, action },
    }) satisfies BrowserShortcutDomEvent);
  };
  /**
   * The macOS monitor claims Cmd+D and emits menu_split_right, so a browser tab never sees the
   * bookmark chord itself. Browser actions deliberately pre-empt app chords (shortcuts.ts),
   * so on a browser tab that event means bookmark-page. Cmd+Shift+D has no browser binding, so
   * the down direction still falls through to the split handler, which refuses browser tabs.
   * Returns true when the browser took the event.
   */
  const routeSplitEventToBrowser = (direction: "right" | "down"): boolean => {
    if (direction === "down" || !browserShortcutsActive) return false;
    dispatchBrowserShortcut("bookmark-page");
    return true;
  };
  const routeSplitEventToBrowserRef = useRef(routeSplitEventToBrowser);
  routeSplitEventToBrowserRef.current = routeSplitEventToBrowser;

  // Child browser webviews own OS focus, so the main window never sees these
  // The embedded browser webview owns native keyboard focus while active, which
  // stops the main application webview from receiving DOM keydown events. The
  // guest bridge forwards app and tab shortcuts as shortcut events; route them
  // here (page actions like find/reload/focus-address are consumed by
  // BrowserPane/BrowserToolbar listeners on the same event).
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void onBrowserShortcutRequested((payload) => {
      if (activeRemoteHostRef.current) return;
      const action = payload.action;
      if (activityModeRef.current === "browser" && payload.browserId) {
        const current = browserStore.getState();
        if (current.tabs[payload.browserId] && current.miniBrowserId !== payload.browserId) {
          browserStore.focusSplitPane(payload.browserId);
        }
      }
      // In Browser mode the tab chords belong to the Maho tabs on screen, never to the hidden
      // worktree layout (a page-focused Cmd+W must not close a terminal pane), and layout-only
      // chords (split, new terminal, Cmd+1..9) are dropped instead of changing the hidden layout.
      const mahoAction = routeNativeBrowserModeShortcut(action, activityModeRef.current);
      if (mahoAction === NATIVE_BROWSER_MODE_SWALLOW) return;
      if (mahoAction) {
        if (isBrowserModeBlockedByModal()) return;
        window.dispatchEvent(new CustomEvent<BrowserModeShortcutDetail>(BROWSER_MODE_SHORTCUT_EVENT, {
          detail: { action: mahoAction, ...(payload.browserId ? { browserId: payload.browserId } : {}) },
        }));
        return;
      }
      if (action === "tab-next" || action === "tab-cycle-next") {
        handleCycleTab(1);
        return;
      }
      if (action === "tab-previous" || action === "tab-cycle-previous") {
        handleCycleTab(-1);
        return;
      }
      if (action === "tab-new-terminal") {
        handleAddTerminalTab();
        return;
      }
      if ((action as string) === "tab-new-browser") {
        dropQueuedSelection();
        void createBrowserTab(newBrowserTabUrl()).catch(reportRuntimeError);
        return;
      }
      if ((action as string) === "tab-reopen-closed") {
        handleReopenClosedBrowserTab();
        return;
      }
      if ((action as string) === "zoom-in") {
        const targetId = payload.browserId || shortcutBrowserId;
        if (targetId) void handleBrowserZoom(targetId, "in");
        return;
      }
      if ((action as string) === "zoom-out") {
        const targetId = payload.browserId || shortcutBrowserId;
        if (targetId) void handleBrowserZoom(targetId, "out");
        return;
      }
      if ((action as string) === "zoom-reset") {
        const targetId = payload.browserId || shortcutBrowserId;
        if (targetId) void handleBrowserZoom(targetId, "reset");
        return;
      }
      // The page owns OS focus, so Ctrl/Cmd+P reaches the app only as this native chord.
      if ((action as string) === "print") {
        const targetId = payload.browserId || shortcutBrowserId;
        if (targetId) handleBrowserPrint(targetId);
        return;
      }
      if (action === "tab-close") {
        handleCloseActiveSurface();
        return;
      }
      if (action === "command-palette") {
        // Opens only: the open palette takes focus from the page, so a repeat that still arrives
        // here is a held key, not a request to close.
        setIsCommandPaletteOpen(true);
        return;
      }
      if (action === "sidebar-toggle") {
        toggleSidebar();
        return;
      }
      if (action === "settings-toggle") {
        setIsSettingsOpen(true);
        return;
      }
      if (action === "split-right") {
        handleSplitActive("horizontal");
        return;
      }
      if (action === "split-down") {
        handleSplitActive("vertical");
        return;
      }
      const selectIndex = browserTabSelectIndex(action);
      if (selectIndex !== null) {
        handleSelectTerminalTabByIndex(selectIndex);
        return;
      }
      const wsIndex = browserWorkspaceSelectIndex(action);
      if (wsIndex !== null) {
        handleSelectWorktreeByIndex(wsIndex);
        return;
      }
      const modeIndex = browserActivityModeIndex(action);
      if (modeIndex !== null) {
        const targetMode = ACTIVITY_BAR_MODES[modeIndex];
        if (targetMode) selectActivityMode(targetMode);
        return;
      }
    }).then((cleanup) => {
      if (disposed) cleanup();
      else unlisten = cleanup;
    }).catch(reportRuntimeError);
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [
    handleCycleTab,
    handleSelectTerminalTabByIndex,
    handleAddTerminalTab,
    handleCloseActiveSurface,
    toggleSidebar,
    handleSplitActive,
    handleSelectWorktreeByIndex,
    selectActivityMode,
    handleReopenClosedBrowserTab,
    handleBrowserZoom,
    handleBrowserPrint,
    createBrowserTab,
    dropQueuedSelection,
    shortcutBrowserId,
    reportRuntimeError,
  ]);

  /**
   * Browser mode owns the tab chords a browser user expects. Registered before `useShortcuts`
   * (capture phase, earlier listener) so it wins the keystroke, and it prevents the default so the
   * app dispatcher skips the same chord. Worktrees mode is untouched: the router returns null and
   * Ctrl+Tab stays `tab.next`, Cmd+Shift+I stays Supervisor.
   *
   * The router only decides *which* chord fired; the surfaces that act on it (the Maho drawer's
   * Command Bar, the Ctrl+Tab card switcher, closing the Space's active tab) live in
   * `MahoBrowserShell`, so the action travels as the shell's DOM event rather than being
   * re-implemented here. One handler means the key path and any other emitter cannot drift.
   */
  useEffect(() => {
    if (activeRemoteHost) return;
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.defaultPrevented) return;
      const action = routeBrowserModeShortcut(event, activityMode);
      if (!action) return;
      if (event.target instanceof Element && event.target.closest("[data-shortcut-recorder]")) return;
      // Settings or another modal over Browser mode: the switcher must not open behind it.
      if (isBrowserModeBlockedByModal()) return;
      event.preventDefault();
      window.dispatchEvent(new CustomEvent<BrowserModeShortcutDetail>(BROWSER_MODE_SHORTCUT_EVENT, {
        detail: { action },
      }));
    };
    window.addEventListener("keydown", handleKeyDown, true);
    return () => window.removeEventListener("keydown", handleKeyDown, true);
  }, [
    activeRemoteHost,
    activityMode,
  ]);
  const layoutShortcutHandlers = useMemo(
    () => {
      // App-focused chords that change the worktree layout (or bookmark its browser tab) do
      // nothing in Browser mode, where that layout is hidden, and tab chords go to Maho; the same
      // table as the page-focused native path. Read at keypress, so the memo need not track the mode.
      const inLayoutMode = (action: string, run: () => void) => () => {
        if (routeActionToBrowserMode(action, activityModeRef.current)) return;
        run();
      };
      // Mod+D in Browser mode bookmarks the Maho tab on screen (as the page-focused chord does),
      // whichever of the two Mod+D bindings matched first.
      const bookmarkInBrowserMode = (run: () => void) => () => {
        if (activityModeRef.current === "browser") {
          bookmarkActiveMahoTab();
          return;
        }
        run();
      };
      if (activeRemoteHost) {
        return {
          // Keep the binding live so the refusal is visible: without a handler the shortcut is
          // dropped before dispatch and Mod+T appears to do nothing at all.
          "tab.newTerminal": handleAddTerminalTab,
          "sidebar.left.toggle": toggleSidebar,
          "settings.toggle": handleToggleSettings,
          "notifications.toggle": handleRevealSupervisor,
          "zoom.in": handleZoomIn,
          "zoom.out": handleZoomOut,
          "zoom.reset": handleZoomReset,
        };
      }
      return {
        // Browser mode answers these chords (or the user's rebinding) on the Maho tabs, the same
        // as the page-focused native path and the menu: new tab, close tab, command bar.
        "tab.newTerminal": inLayoutMode("tab-new-browser", handleAddTerminalTab),
        "tab.newTerminalAtCwd": inLayoutMode("tab-new-terminal", handleAddTerminalTabAtCwd),
        "tab.duplicate": inLayoutMode("tab-duplicate", handleDuplicateActiveTab),
        "tab.newChat": chatLaunchAvailable ? handleNewChatShortcut : undefined,
        "tab.newBrowser": () => {
          if (activityModeRef.current === "mail" || activityModeRef.current === "remoteDesktop") return;
          dropQueuedSelection();
          void createBrowserTab(newBrowserTabUrl()).catch(reportRuntimeError);
        },
        "tab.reopenClosed": () => {
          if (activityModeRef.current === "mail" || activityModeRef.current === "remoteDesktop") return;
          handleReopenClosedBrowserTab();
        },
        "tab.close": inLayoutMode("tab-close", handleCloseActiveSurface),
        "browser.focusAddress": browserShortcutsActive || activityMode === "browser"
          ? inLayoutMode("focus-address", () => dispatchBrowserShortcut("focus-address"))
          : undefined,
        "browser.reload": browserShortcutsActive ? () => dispatchBrowserShortcut("reload") : undefined,
        "browser.hardReload": browserShortcutsActive ? () => dispatchBrowserShortcut("reload-hard") : undefined,
        "browser.back": browserShortcutsActive ? () => dispatchBrowserShortcut("back") : undefined,
        "browser.forward": browserShortcutsActive ? () => dispatchBrowserShortcut("forward") : undefined,
        "browser.find": browserShortcutsActive ? () => dispatchBrowserShortcut("find") : undefined,
        "browser.bookmarkPage": browserShortcutsActive ? () => dispatchBrowserShortcut("bookmark-page") : undefined,
        "browser.showHistory": browserShortcutsActive ? () => dispatchBrowserShortcut("show-history") : undefined,
        "browser.pickElement": browserShortcutsActive ? () => dispatchBrowserShortcut("pick-element") : undefined,
        "browser.searchSuggestions": browserShortcutsActive ? () => dispatchBrowserShortcut("search-suggestions") : undefined,
        "browser.print": browserShortcutsActive && shortcutBrowserId ? () => handleBrowserPrint(shortcutBrowserId) : undefined,
        "browser.readerMode": browserShortcutsActive ? () => dispatchBrowserShortcut("reader-toggle") : undefined,
        "browser.zoomIn": browserShortcutsActive && shortcutBrowserId ? () => void handleBrowserZoom(shortcutBrowserId, "in") : undefined,
        "browser.zoomOut": browserShortcutsActive && shortcutBrowserId ? () => void handleBrowserZoom(shortcutBrowserId, "out") : undefined,
        "browser.zoomReset": browserShortcutsActive && shortcutBrowserId ? () => void handleBrowserZoom(shortcutBrowserId, "reset") : undefined,
        // Bare Ctrl+Tab and Ctrl+PageUp/PageDown never reach here in Browser mode (the router above
        // opens the switcher for them), so whatever chord matched is a direct step: Mod+Shift+] / [,
        // the terminal-first Alt+PageUp/PageDown, or a user rebinding.
        "tab.next": inLayoutMode("tab-cycle-next", () => handleCycleTab(1)),
        "tab.previous": inLayoutMode("tab-cycle-previous", () => handleCycleTab(-1)),
        "tab.moveLeft": inLayoutMode("tab-move", () => handleMoveActiveTab(-1)),
        "tab.moveRight": inLayoutMode("tab-move", () => handleMoveActiveTab(1)),
        "tab.select1": inLayoutMode("tab-select-1", () => handleSelectTerminalTabByIndex(0)),
        "tab.select2": inLayoutMode("tab-select-2", () => handleSelectTerminalTabByIndex(1)),
        "tab.select3": inLayoutMode("tab-select-3", () => handleSelectTerminalTabByIndex(2)),
        "tab.select4": inLayoutMode("tab-select-4", () => handleSelectTerminalTabByIndex(3)),
        "tab.select5": inLayoutMode("tab-select-5", () => handleSelectTerminalTabByIndex(4)),
        "tab.select6": inLayoutMode("tab-select-6", () => handleSelectTerminalTabByIndex(5)),
        "tab.select7": inLayoutMode("tab-select-7", () => handleSelectTerminalTabByIndex(6)),
        "tab.select8": inLayoutMode("tab-select-8", () => handleSelectTerminalTabByIndex(7)),
        "tab.select9": inLayoutMode("tab-select-9", () => handleSelectTerminalTabByIndex(8)),
        "workspace.select1": () => handleSelectWorktreeByIndex(0),
        "workspace.select2": () => handleSelectWorktreeByIndex(1),
        "workspace.select3": () => handleSelectWorktreeByIndex(2),
        "workspace.select4": () => handleSelectWorktreeByIndex(3),
        "workspace.select5": () => handleSelectWorktreeByIndex(4),
        "workspace.select6": () => handleSelectWorktreeByIndex(5),
        "workspace.select7": () => handleSelectWorktreeByIndex(6),
        "workspace.select8": () => handleSelectWorktreeByIndex(7),
        "workspace.select9": () => handleSelectWorktreeByIndex(8),
        "terminal.splitRight": bookmarkInBrowserMode(() => handleSplitActive("horizontal")),
        "terminal.splitDown": inLayoutMode("split-down", () => handleSplitActive("vertical")),
        "terminal.unsplit": handleUnsplitActive,
        "terminal.togglePaneExpanded": handleToggleExpandedActive,
        "terminal.focusNext": browserShortcutsActive ? undefined : () => handleCyclePaneFocus(1),
        "terminal.focusPrevious": browserShortcutsActive ? undefined : () => handleCyclePaneFocus(-1),
        "terminal.focusLeft": browserShortcutsActive ? undefined : () => handleDirectionalPaneFocus("left"),
        "terminal.focusRight": browserShortcutsActive ? undefined : () => handleDirectionalPaneFocus("right"),
        "terminal.focusUp": browserShortcutsActive ? undefined : () => handleDirectionalPaneFocus("up"),
        "terminal.focusDown": browserShortcutsActive ? undefined : () => handleDirectionalPaneFocus("down"),
        "terminal.resizeLeft": inLayoutMode("pane-resize", () => handleResizeActivePane("left")),
        "terminal.resizeRight": inLayoutMode("pane-resize", () => handleResizeActivePane("right")),
        "terminal.resizeUp": inLayoutMode("pane-resize", () => handleResizeActivePane("up")),
        "terminal.resizeDown": inLayoutMode("pane-resize", () => handleResizeActivePane("down")),
        "terminal.search": browserShortcutsActive ? undefined : handleOpenTerminalSearch,
        "terminal.copyMode": browserShortcutsActive ? undefined : handleToggleTerminalCopyMode,
        "terminal.previousPrompt": browserShortcutsActive ? undefined : () => handleJumpToPrompt(-1),
        "terminal.nextPrompt": browserShortcutsActive ? undefined : () => handleJumpToPrompt(1),
        "terminal.restart": browserShortcutsActive ? undefined : restartFocusedPane,
        "pane.toggleChatView": browserShortcutsActive ? undefined : handleToggleActivePaneChatView,
        "voice.dictate":
          browserShortcutsActive || activityMode !== "worktrees" || Boolean(activeRemoteHost)
            ? undefined
            : handleToggleVoiceDictation,
        "sidebar.left.toggle": toggleSidebar,
        "project.add": handleOpenAddProject,
        "commandPalette.open": handleOpenCommandPalette,
        "window.new": isNativeRuntime ? handleNewWindow : undefined,
        "settings.toggle": handleToggleSettings,
        "appearance.cycleTheme": () => cycleAppearanceTheme(paletteAppearance.settings, paletteAppearance.updateSettings),
        "appearance.openSettings": () => openAppearanceSurface(() => handleOpenSettings("appearance")),
        "notifications.toggle": handleRevealSupervisor,
        "zoom.in": browserShortcutsActive && shortcutBrowserId ? () => void handleBrowserZoom(shortcutBrowserId, "in") : handleZoomIn,
        "zoom.out": browserShortcutsActive && shortcutBrowserId ? () => void handleBrowserZoom(shortcutBrowserId, "out") : handleZoomOut,
        "zoom.reset": browserShortcutsActive && shortcutBrowserId ? () => void handleBrowserZoom(shortcutBrowserId, "reset") : handleZoomReset,
        "activity.mode1": () => selectActivityMode("supervisor"),
        "activity.mode2": () => selectActivityMode("worktrees"),
        "activity.mode3": () => selectActivityMode("browser"),
        "activity.mode4": () => selectActivityMode("remoteDesktop"),
        "activity.mode5": () => selectActivityMode("mail"),
        "help.showShortcuts": () => setIsShortcutsHelpOpen(true),
      };
    },
    [
      activeRemoteHost,
      createBrowserTab,
      dropQueuedSelection,
      handleAddTerminalTab,
      handleAddTerminalTabAtCwd,
      handleDuplicateActiveTab,
      chatLaunchAvailable,
      handleNewChatShortcut,
      handleCloseActiveSurface,
      handleCyclePaneFocus,
      handleDirectionalPaneFocus,
      handleResizeActivePane,
      browserShortcutsActive,
      shortcutBrowserId,
      handleCycleTab,
      handleMoveActiveTab,
      handleOpenAddProject,
      handleOpenCommandPalette,
      handleNewWindow,
      isNativeRuntime,
      handleOpenTerminalSearch,
      handleToggleTerminalCopyMode,
      handleJumpToPrompt,
      handleRestartPane,
      restartFocusedPane,
      handleToggleActivePaneChatView,
      handleToggleVoiceDictation,
      handleSelectTerminalTabByIndex,
      handleSelectWorktreeByIndex,
      handleSplitActive,
      handleRevealSupervisor,
      handleToggleSettings,
      handleOpenSettings,
      paletteAppearance.settings,
      paletteAppearance.updateSettings,
      handleUnsplitActive,
      handleZoomIn,
      handleZoomOut,
      handleZoomReset,
      handleReopenClosedBrowserTab,
      handleBrowserZoom,
      reportRuntimeError,
      toggleSidebar,
      selectActivityMode,
      // Only for whether Mod+L has a handler at all; the routing itself reads the ref.
      activityMode,
    ],
  );
  const shortcutHandlers = useMemo(
    () => supervisorViewHandlers(layoutShortcutHandlers, closeSupervisorView),
    [layoutShortcutHandlers, closeSupervisorView],
  );
  const { overrides: shortcutOverrides } = useShortcutOverrides();
  const { preset: shortcutPreset } = useShortcutPreset();
  const worktreeLayoutHidden = activityMode === "mail" || activityMode === "remoteDesktop";
  const shortcutContext = useMemo<ShortcutCommandContext>(() => ({
    isMac: isMacShortcutPlatform(),
    isDesktop: isNativeRuntime,
    // Browser mode closes its own tab on screen and runs browser chords on it, so there the
    // hidden worktree layout must not decide whether those commands are available. Mail and
    // Remote Desktop hide the worktree layout too, so its tab/pane commands stay disabled there.
    // The supervisor view closes with "close tab", with or without a tab behind it.
    hasActiveTab: closeSupervisorView ? true : activityMode === "browser"
      ? Boolean(visibleBrowserId)
      : !worktreeLayoutHidden && Boolean(state.layout.activeTabId),
    hasBrowserTarget: activityMode === "browser" || (!worktreeLayoutHidden && browserShortcutsActive),
    // In Browser mode tab.next/previous step the Maho tabs (a single tab is a no-op there), so the
    // worktree layout's tab count must not disable them.
    hasMultipleTabs: activityMode === "browser" || (!worktreeLayoutHidden && state.layout.tabs.length > 1),
    hasActiveWorktree: !worktreeLayoutHidden && Boolean(activeWorktree),
    canSplitActiveLeaf: !worktreeLayoutHidden && Boolean(activeWorktree) && state.layout.tabs.length > 0,
    hasRemoteConnection: Boolean(activeRemoteHost),
  }), [activeRemoteHost, activeWorktree, activityMode, browserShortcutsActive, closeSupervisorView, isNativeRuntime, state.layout.activeTabId, state.layout.tabs.length, visibleBrowserId, worktreeLayoutHidden]);
  useShortcuts(shortcutHandlers, {
    overrides: shortcutOverrides,
    preset: shortcutPreset,
    browserMode: activityMode === "browser",
    context: shortcutContext,
  });

  // The menu bar is app-wide, so only the primary window pushes it; Rust skips identical pushes.
  useEffect(() => {
    if (!isNativeRuntime || !isPrimary) return;
    pushNativeMenuTable(buildNativeMenuTable(resolvedShortcuts(shortcutOverrides, shortcutPreset), shortcutContext))
      .catch((error: unknown) => console.warn("Native menu table push failed", error));
  }, [isNativeRuntime, isPrimary, shortcutContext, shortcutOverrides, shortcutPreset]);

  // Startup settles on meaningful content only, never on the boot splash: a restored workspace,
  // the empty-project welcome view, or the actionable "Workspace unavailable" panel.
  useEffect(() => {
    if (activeRemoteHost) return;
    if (projects.length === 0) markStartupSettled("empty-project");
    else if (activeWorktree && workspaceRestoreStatus !== "idle" && workspaceRestoreStatus !== "loading") {
      markStartupSettled("first-meaningful-paint");
    } else if (!activeWorktree && (runtimeError || (pairedTerminalsUnavailable && pairedInventoryFailed))) markStartupSettled("boot-error");
  }, [activeRemoteHost, activeWorktree, pairedInventoryFailed, pairedTerminalsUnavailable, projects.length, runtimeError, workspaceRestoreStatus]);

  const summonBinding = useMemo(
    () => summonAccelerator(resolvedShortcuts(shortcutOverrides, shortcutPreset).find((s) => s.id === "global.summonFerryx")?.binding),
    [shortcutOverrides, shortcutPreset],
  );
  const [globalHotkeyStatus, setGlobalHotkeyStatus] = useState<string | undefined>(undefined);
  useEffect(() => {
    if (!isNativeRuntime || !isPrimary || !startupSettled) return;
    let cancelled = false;
    tauriApi.setGlobalHotkey(summonBinding).then(
      (status) => { if (!cancelled) setGlobalHotkeyStatus(hotkeyStatusLabel(status)); },
      (error: unknown) => {
        if (!cancelled) {
          setGlobalHotkeyStatus(
            userFacingError(error, {
              lead: "Couldn't register the global shortcut.",
            }),
          );
        }
      },
    );
    return () => { cancelled = true; };
  }, [isNativeRuntime, isPrimary, startupSettled, summonBinding]);

  const broadcastSelection = usePaneBroadcastSelection();
  const broadcastSessionCount = useMemo(() => {
    const sessions = new Set<string>();
    for (const layout of Object.values(state.layout.layoutsByTabId ?? {})) {
      for (const leafId of broadcastSelection) {
        const sessionId = layout?.sessionIdsByLeafId?.[leafId];
        if (sessionId) sessions.add(state.sessions[sessionId]?.backendSessionId || sessionId);
      }
    }
    return sessions.size;
  }, [broadcastSelection, state.layout.layoutsByTabId, state.sessions]);
  const [broadcastReceipt, setBroadcastReceipt] = useState<BroadcastReceipt | null>(null);
  const [broadcastSending, setBroadcastSending] = useState(false);
  const lastBroadcastPayloadRef = useRef<BroadcastPayload | null>(null);
  // A leaf reaches its daemon session through the one terminal input queue; mirrors of one
  // session are deduplicated by `broadcastInputToLeaves`.
  const resolveBroadcastTarget = useCallback((leafId: string): ResolvedBroadcastTarget | null => {
    const live = stateRef.current;
    for (const layout of Object.values(live.layout.layoutsByTabId ?? {})) {
      const sessionId = layout?.sessionIdsByLeafId?.[leafId];
      const session = sessionId ? live.sessions[sessionId] : undefined;
      if (!session?.backendSessionId) continue;
      return {
        leafId,
        backendSessionId: session.backendSessionId,
        isAgentControlled: false,
        draftHeld: false,
        generation: isRemoteWorkspaceId(session.workspaceId) ? session.remoteGeneration ?? null : null,
      };
    }
    return null;
  }, [stateRef]);
  const sendBroadcast = useCallback(async (selectedLeafIds: Iterable<string>, payload: BroadcastPayload) => {
    lastBroadcastPayloadRef.current = payload;
    setBroadcastSending(true);
    try {
      setBroadcastReceipt(await broadcastInputToLeaves({ selectedLeafIds, resolveTarget: resolveBroadcastTarget, payload }));
    } finally {
      setBroadcastSending(false);
    }
  }, [resolveBroadcastTarget]);
  const handleRetryFailedBroadcast = useCallback((leafIds: readonly string[]) => {
    const payload = lastBroadcastPayloadRef.current;
    if (payload) void sendBroadcast(leafIds, payload);
  }, [sendBroadcast]);
  const exitBroadcast = useCallback(() => {
    setBroadcastReceipt(null);
    paneBroadcastStore.clear();
  }, []);

  const setupProgressItems = useMemo(() => {
    if (!setupProgressCtx) return [];
    return buildSetupProgress(
      {
        ...setupProgressCtx,
        agents: resolvedAgents,
        projectCount: projects.length,
        advancedFeatures,
      },
      onboardingRecordedSteps
    );
  }, [advancedFeatures, onboardingRecordedSteps, projects.length, resolvedAgents, setupProgressCtx]);

  const dismissSetupProgress = useCallback(() => {
    setSetupProgressDismissed(true);
    try {
      window.localStorage.setItem(SETUP_PROGRESS_HINT_STORAGE_KEY, "dismissed");
    } catch {
      // A read-only storage area only costs the dismissal, never the panel itself.
    }
  }, []);

  useEffect(() => {
    if (!isNativeRuntime || !isPrimary || activeRemoteHost) return;
    let cancelled = false;
    const refresh = () => {
      void Promise.all([
        getCliLauncherStatus().catch(() => null),
        getAccountEnrollmentStatus().catch(() => null),
        listRemoteDevices().catch(() => null),
        getSetupStatus(),
      ]).then(([cli, enrollment, devices, setup]) => {
        if (cancelled) return;
        setSetupProgressCtx({
          permissions: null,
          agents: resolvedAgentsRef.current,
          cli,
          projectCount: projectsRef.current.length,
          accountLinked: enrollment?.enrolled === true,
          pairedDeviceCount: devices ? devices.filter((device) => !device.revoked).length : null,
          supervisorReady: setup.kind === "ok" ? setupFinished(setup.status) : null,
          advancedFeatures: advancedFeaturesRef.current,
        });
      });
      if (projectsRef.current.length === 0) {
        void getSystemPermissionsStatus()
          .then((permissions) => {
            if (!cancelled && permissions) setOnboardingPermissions(permissions);
          })
          .catch(() => undefined);
      }
    };
    refresh();
    // Refreshing on focus catches goals satisfied in another window (CLI install, pairing, sign-in)
    // without polling; the wizard's own open event covers the in-app path.
    const events = ["focus", OPEN_ONBOARDING_EVENT] as const;
    for (const name of events) window.addEventListener(name, refresh);
    return () => {
      cancelled = true;
      for (const name of events) window.removeEventListener(name, refresh);
    };
  }, [activeRemoteHost, advancedFeatures, isNativeRuntime, isPrimary, projects.length, resolvedAgents]);

  const sshHostId = activeProject.target?.kind === "ssh" ? activeProject.target.hostId : null;
  const openRemoteMachineSettings = () => handleOpenSettings("remote", {
    page: "machines",
    filter: activeProject.target?.kind === "pairedDaemon" ? "paired" : "ssh",
    machine: sshHostId ? { kind: "ssh", hostId: sshHostId } : undefined,
  });
  const openRemoteMachineSettingsRef = useRef(openRemoteMachineSettings);
  openRemoteMachineSettingsRef.current = openRemoteMachineSettings;
  const triggerManualRegistrationRetryRef = useRef(triggerManualRegistrationRetry);
  triggerManualRegistrationRetryRef.current = triggerManualRegistrationRetry;
  const dismissRegistrationErrorRef = useRef(dismissRegistrationError);
  dismissRegistrationErrorRef.current = dismissRegistrationError;
  const closeAccountProjectSessionsRef = useRef(closeAccountProjectSessions);
  closeAccountProjectSessionsRef.current = closeAccountProjectSessions;
  const activeMachineLabel = activeProjectHostLabel ?? "The machine";
  const activeRegistrationReconnecting =
    registrationError?.workspaceId === activeProject.workspaceId &&
    (isDaemonReconnectingCode(registrationError.code) ||
      isMachineUnreachable(registrationError) ||
      isSupervisorConnectionFailure(registrationError));
  const activeRegistrationError = registrationError?.workspaceId === activeProject.workspaceId
    ? projectConnectFailureCopy(registrationError, activeMachineLabel)
    : undefined;
  const slowConnectNotice = (slowConnect && connectingToMachine) ||
    slowPairedListings.some((listing) => listing.workspaceId === activeProject.workspaceId)
    ? `${activeMachineLabel} isn't answering yet. Ferryx is still trying.`
    : undefined;
  const permissionsSummary = useMemo(() => {
    if (!onboardingPermissions) return null;
    const keys = visiblePermissionKeys(onboardingPermissions);
    if (keys.length === 0) return null;
    const granted = keys.filter((k) => onboardingPermissions[k]?.granted).length;
    return { granted, total: keys.length };
  }, [onboardingPermissions]);
  const activeSshTabOperation = sshTabOperation?.workspaceId === activeProject.workspaceId ? sshTabOperation : null;
  const sshInitializing = registeredProjectId !== activeProject.workspaceId ||
    workspaceRestoreStatus === "idle" || workspaceRestoreStatus === "loading" ||
    pendingWorktreePath !== null || pendingRemoteSlug?.workspaceId === activeProject.workspaceId ||
    activeSshTabOperation !== null;
  const showSshStatus = activeProject.target?.kind === "ssh" &&
    (state.workspaceId !== activeProject.workspaceId || state.layout.tabs.length === 0) &&
    (sshInitializing || activeRegistrationError);
  const showPairedStatus = activeProject.target?.kind === "pairedDaemon" &&
    pairedMachineFeaturesEnabled &&
    (state.workspaceId !== activeProject.workspaceId || state.layout.tabs.length === 0) &&
    (sshInitializing || Boolean(activeRegistrationError));

  // Surface workspace-level errors via the unified Sonner toast stack instead of top banners.
  // Only warn when the background service answered and paired projects are turned off — never for
  // mere loss of contact while nativeStatus is "unavailable" or still loading.
  const showPairedTerminalsUnavailableToast =
    !activeRemoteHost && pairedTerminalsUnavailable && pairedInventory.nativeStatus === "ready";
  useEffect(() => {
    const toastId = "paired-terminals-unavailable";
    if (!showPairedTerminalsUnavailableToast) {
      toast.dismiss(toastId);
      return;
    }
    toast.warning("Terminals on paired computers are turned off.", {
      id: toastId,
      description: "Turn on paired projects in Settings to use them. Your saved tabs and panes are kept.",
      duration: Infinity,
    });
    return () => {
      toast.dismiss(toastId);
    };
  }, [showPairedTerminalsUnavailableToast]);

  const showLocalRegistrationToast =
    !activeRemoteHost &&
    activeProject.target?.kind !== "ssh" &&
    activeProject.target?.kind !== "pairedDaemon" &&
    registrationError?.workspaceId === activeProject.workspaceId;
  const isLocalServiceReconnecting = showLocalRegistrationToast && isDaemonReconnectingCode(registrationError?.code);
  useEffect(() => {
    if (!isLocalServiceReconnecting) return;
    const toastId = "daemon-reconnecting";
    toast.custom(
      () => (
        <DaemonConnectionBanner
          variant="toast"
          error={{ code: "HOST_UNAVAILABLE", message: "" }}
          onRetry={() => triggerManualRegistrationRetryRef.current()}
        />
      ),
      { id: toastId, duration: Infinity },
    );
    return () => {
      toast.dismiss(toastId);
    };
  }, [isLocalServiceReconnecting]);
  useEffect(() => {
    const toastId = "daemon-connection-error";
    if (!showLocalRegistrationToast || isLocalServiceReconnecting || !registrationError) {
      toast.dismiss(toastId);
      return;
    }
    const capturedWorkspaceId = registrationError.workspaceId;
    const errorPayload = {
      code: registrationError.code,
      message: registrationError.message,
      details: registrationError.details,
    };
    let programmaticDismiss = false;
    toast.custom(
      (id) => (
        <DaemonConnectionBanner
          variant="toast"
          error={errorPayload}
          onRetry={() => {
            programmaticDismiss = true;
            toast.dismiss(id);
            triggerManualRegistrationRetryRef.current();
          }}
          onDismiss={() => {
            programmaticDismiss = true;
            toast.dismiss(id);
            if (activeProjectRef.current.workspaceId === capturedWorkspaceId) {
              setRegistrationError((current) =>
                current?.workspaceId === capturedWorkspaceId ? null : current,
              );
            }
          }}
        />
      ),
      {
        id: toastId,
        duration: Infinity,
        onDismiss: () => {
          if (!programmaticDismiss && activeProjectRef.current.workspaceId === capturedWorkspaceId) {
            setRegistrationError((current) =>
              current?.workspaceId === capturedWorkspaceId ? null : current,
            );
          }
        },
      },
    );
    return () => {
      programmaticDismiss = true;
      toast.dismiss(toastId);
    };
  }, [showLocalRegistrationToast, isLocalServiceReconnecting, registrationError]);

  const showDaemonUpgradeToast = !activeRemoteHost && isPrimary && accountProjects.sessionsKept.length > 0;
  useEffect(() => {
    const toastId = "daemon-upgrade-required";
    if (!showDaemonUpgradeToast) {
      toast.dismiss(toastId);
      return;
    }
    toast.custom(
      (id) => (
        <DaemonConnectionBanner
          variant="toast"
          error={{ code: "DAEMON_UPGRADE_REQUIRED", message: "The background service cannot end a removed project's sessions yet." }}
          onRetry={() => {
            for (const entry of accountProjectsRef.current.sessionsKept) {
              closeAccountProjectSessionsRef.current(entry);
            }
          }}
          onDismiss={() => toast.dismiss(id)}
        />
      ),
      { id: toastId, duration: Infinity },
    );
    return () => {
      toast.dismiss(toastId);
    };
  }, [showDaemonUpgradeToast]);

  const showRemoteRegistrationToast =
    !activeRemoteHost &&
    registrationError?.workspaceId === activeProject.workspaceId &&
    ((activeProject.target?.kind === "ssh" && !showSshStatus) || activeProject.target?.kind === "pairedDaemon");
  const remoteRegistrationTargetKind = activeProject.target?.kind;
  // Saved tabs hide the workspace status, so the wait is explained beside them.
  const slowConnectToast = !activeRemoteHost && !showSshStatus && !showPairedStatus &&
    !(registrationRetryStateRef.current?.workspaceId === activeProject.workspaceId && registrationRetryStateRef.current.dismissed)
    ? slowConnectNotice
    : undefined;
  useEffect(() => {
    const toastId = "remote-registration-error";
    const failure = showRemoteRegistrationToast ? registrationError : null;
    const summary = failure ? projectConnectFailureCopy(failure, activeMachineLabel) : slowConnectToast;
    if (!summary) {
      toast.dismiss(toastId);
      return;
    }
    const capturedWorkspaceId = activeProjectRef.current.workspaceId;
    const title = !failure ? `Connecting to ${activeMachineLabel}`
      : remoteRegistrationTargetKind === "ssh" ? "SSH connection failed" : "Paired machine unavailable";
    let programmaticDismiss = false;
    toast.custom(
      (id) => (
        <div
          role={failure ? "alert" : "status"}
          data-testid="remote-registration-error"
          data-native-terminal-yield="off"
          className="flex w-[min(26rem,calc(100vw-2rem))] flex-col gap-2 rounded-xl border border-border bg-popover p-3 text-popover-foreground shadow-2xl"
        >
          <div className="min-w-0">
            <div className="text-[13px] font-medium text-foreground">{title}</div>
            <div className="mt-0.5 select-text break-words text-[12px] text-muted-foreground">{summary}</div>
          </div>
          <div className="flex flex-wrap items-center justify-end gap-1.5">
            <Button
              type="button"
              variant="secondary"
              size="sm"
              className="h-7 shrink-0 text-[11px]"
              onClick={() => {
                programmaticDismiss = true;
                toast.dismiss(id);
                triggerManualRegistrationRetryRef.current();
              }}
            >
              Retry
            </Button>
            <Button
              type="button"
              variant="outline"
              size="sm"
              className="h-7 shrink-0 text-[11px]"
              onClick={() => openRemoteMachineSettingsRef.current()}
            >
              Open Remote Settings
            </Button>
            <Button
              type="button"
              variant="ghost"
              size="sm"
              className="h-7 shrink-0 text-[11px]"
              onClick={() => {
                programmaticDismiss = true;
                toast.dismiss(id);
                if (failure) dismissRegistrationErrorRef.current();
              }}
            >
              Dismiss
            </Button>
          </div>
        </div>
      ),
      {
        id: toastId,
        duration: Infinity,
        onDismiss: () => {
          if (failure && !programmaticDismiss && activeProjectRef.current.workspaceId === capturedWorkspaceId) {
            dismissRegistrationErrorRef.current();
          }
        },
      },
    );
    return () => {
      programmaticDismiss = true;
      toast.dismiss(toastId);
    };
  }, [showRemoteRegistrationToast, registrationError, remoteRegistrationTargetKind, activeMachineLabel, slowConnectToast]);

  // The worktree/terminal workspace stays mounted in every mode: unmounting it would tear down
  // PTY attachments and native surfaces, which is exactly the reload this Activity Bar exists to
  // avoid. Browser and Remote Desktop only hide it and draw their own canvas beside it.
  const worktreeDrawerMode = activityMode === "worktrees" ? activityMode : null;
  const activeManagedWorktreeIdentity = activeWorktree && !isRemoteProject(activeProject)
    ? worktreeIdentity(activeWorktree)
    : null;
  const workspaceContextChip = activeWorktree ? (
    <div className="flex min-w-0 max-w-full items-center gap-1">
      <WorkspaceContextChip project={activeProject} worktree={activeWorktree} />
      {activeManagedWorktreeIdentity ? (
        <WorktreeCheckpointsButton
          workspaceId={activeProject.workspaceId}
          worktree={activeManagedWorktreeIdentity}
          worktreeLabel={activeWorktree.branch?.replace(/^refs\/heads\//, "") ?? activeManagedWorktreeIdentity.slug}
        />
      ) : null}
    </div>
  ) : null;
  const chatWorkspaceLabel = useMemo(
    () => projectDisplayLabel(activeProject, activeProjectHostLabel ?? null, true),
    [activeProject, activeProjectHostLabel],
  );
  const chatBranchName = activeWorktree?.branch?.replace(/^refs\/heads\//, "") ?? null;
  const chatPrBadge = useMemo(() => {
    if (!activeWorktree || !laneLifecycles) return null;
    const { worktreeKey } = worktreeLifecycleIdentity(activeWorktree, activeProject.workspaceId, laneOwnerLookup(laneOwners));
    const pr = laneLifecycles[worktreeKey]?.pullRequest ?? null;
    if (!pr) return null;
    return {
      number: pr.prNumber,
      label: `#${pr.prNumber}`,
      url: pr.url,
      state: pr.state,
    };
  }, [activeProject.workspaceId, activeWorktree, laneLifecycles, laneOwners]);
  const workspaceSurfaceVisible = worktreeDrawerMode !== null;
  // Browser mode's whole surface lives in one hook: the Maho drawer, the canvas, the Command Bar
  // and the Ctrl+Tab switcher. Splitting it this way keeps the always-mounted worktree surface
  // exactly where it was while still giving every Browser surface one owner of its state.
  // Background-tab attribution: the chip must say the agent is working elsewhere instead of
  // claiming the tab in front of the user, so the hook needs to know which tab that is.
  const browserActivity = useBrowserAgentActivity({ visibleBrowserId });
  const localWorkspaceKeys = useMemo(() => {
    const keys: Record<string, string> = {};
    for (const project of projects) {
      if (!project.workspaceId || isAccountPlaceholderWorkspaceId(project.workspaceId)) continue;
      const baseName = project.repoRoot?.split(/[\\/]/).filter(Boolean).pop();
      keys[project.workspaceId] = baseName || project.workspaceId;
    }
    return keys;
  }, [projects]);
  const mahoBrowser = useMahoBrowserShell({
    active: activityMode === "browser",
    drawerOpen: isSidebarOpen,
    activity: browserActivity,
    localWorkspaceKeys,
    onRevealBrowser: handleOpenBrowserFullscreen,
    // The rail's beside button: put the clicked tab in a pane next to the focused terminal,
    // which is the one thing Browser mode could not do before (it only had fullscreen).
    onOpenBesideTerminal: handleOpenBrowserBeside,
    // A tab closed in Browser mode ends its session, so no worktree layout may keep (and persist)
    // a pane for it.
    onSessionClosed: (browserId) => dispatchWorkspaceAction({ type: "BROWSER_SESSION_GONE", browserId }),
    onToggleSidebar: toggleSidebar,
    // The chip's Details reveals the Agent Tasks section, which lives in the drawer. Opening it
    // also persists the drawer, the way selecting a mode with a drawer does.
    onOpenDrawer: isSidebarOpen ? undefined : () => {
      setIsSidebarOpen(true);
      persistSidebarOpen(true);
    },
  });
  const isMacPlatform = isMacShortcutPlatform();
  useEffect(() => {
    if (!isNativeRuntime || !isPrimary) return;
    let alive = true;
    const port = desktopVoicePort();
    const probe = () => {
      void port
        .status()
        .then((status) => {
          if (alive) setVoiceDictationEnabled(status.available);
        })
        .catch(() => undefined);
    };
    probe();
    window.addEventListener(VOICE_SETTINGS_CHANGED_EVENT, probe);
    return () => {
      alive = false;
      window.removeEventListener(VOICE_SETTINGS_CHANGED_EVENT, probe);
    };
  }, [isNativeRuntime, isPrimary]);

  const focusedLiveVoiceSession = useMemo<{ readonly sessionRef: string; readonly title?: string | null } | null>(() => {
    if (activeRemoteHost) return null;
    const focusedGroup = state.layout.focusedGroupId
      ? state.layout.tabGroups?.[state.layout.focusedGroupId]
      : undefined;
    const tabId = focusedGroup?.activeTabId ?? state.layout.activeTabId ?? state.layout.tabs[0]?.id;
    const tab = tabId ? state.layout.tabs.find((candidate) => candidate.id === tabId) : undefined;
    if (!tab || !isTerminalTab(tab)) return null;
    const tabLayout = state.layout.layoutsByTabId?.[tab.id];
    const leafId = tabLayout?.activeLeafId ?? (tabLayout?.root ? collectLeafIds(tabLayout.root)[0] : null);
    const leafContent = leafId ? tabLayout?.contentsByLeafId?.[leafId] : undefined;
    if (leafContent && leafContent.kind !== "terminal") return null;
    const sessionId = (leafId && tabLayout?.sessionIdsByLeafId?.[leafId]) || tab.sessionId;
    const session = sessionId ? state.sessions[sessionId] : undefined;
    if (!session?.backendSessionId || session.lifecycle === "exited") return null;
    const hostId = hostIdForProject(activeProject);
    const backendId = owningBackendSessionId(session.id, session.backendSessionId);
    return {
      sessionRef: `${hostId}:${backendId}`,
      title: tab.label || null,
    };
  }, [activeProject, activeRemoteHost, pairedOwnersVersion, state.layout, state.sessions]);

  const terminalDictationFence = useMemo(() => {
    if (activityMode !== "worktrees" || activeRemoteHost) return null;
    const focusedGroup = state.layout.focusedGroupId
      ? state.layout.tabGroups?.[state.layout.focusedGroupId]
      : undefined;
    const tabId = focusedGroup?.activeTabId ?? state.layout.activeTabId ?? state.layout.tabs[0]?.id;
    const tab = tabId ? state.layout.tabs.find((candidate) => candidate.id === tabId) : undefined;
    if (!tab || !isTerminalTab(tab)) return null;
    const tabLayout = state.layout.layoutsByTabId?.[tab.id];
    const leafId = tabLayout?.activeLeafId ?? (tabLayout?.root ? collectLeafIds(tabLayout.root)[0] : null);
    const sessionId = (leafId && tabLayout?.sessionIdsByLeafId?.[leafId]) || tab.sessionId;
    const backendId = sessionId ? state.sessions[sessionId]?.backendSessionId : null;
    return `${activeProject.workspaceId}:${tab.id}:${leafId ?? ""}:${backendId ?? ""}`;
  }, [activeProject.workspaceId, activeRemoteHost, activityMode, state.layout, state.sessions]);

  const prevDictationFenceRef = useRef<string | null>(terminalDictationFence);
  useEffect(() => {
    if (prevDictationFenceRef.current !== terminalDictationFence) {
      prevDictationFenceRef.current = terminalDictationFence;
      if (terminalDictationRef.current.phase !== "idle") {
        terminalDictationRef.current.cancel();
      }
    }
  }, [terminalDictationFence]);

  // ---- Feature tips & star prompt (Orca parity) -------------------------------------------
  // Ferryx has no per-feature "already used this" flags yet, so only the CLI launcher and voice are known.
  const completedFeatureTipState = useMemo<CompletedFeatureTipState>(
    () => ({
      cliInstalled: cliInstalled === true,
      voiceDictationEnabled,
      sessionSearchTipCompleted: false,
      chatUiLaunchTipCompleted: false,
      supervisorTipCompleted: false,
      featureInteractions: voiceDictationUsed ? ["voice-dictation"] : undefined,
    }),
    [cliInstalled, voiceDictationEnabled, voiceDictationUsed],
  );
  const activeModalIsNone = !isAddProjectOpen && !isCommandPaletteOpen && !isSettingsOpen
    && !isResourcesOpen && !isCreateOpen && !historyProject && !deleteTarget && !diskManageProject
    && !pendingProjectRemove && !restartPaneRequest && !whatsNew
    && (!onboardingSteps || onboardingSteps.length === 0);
  const tipShortcut = useMemo(() => shortcutLabel("commandPalette.open"), []);
  const handleFeatureTipAction = useCallback((action: FeatureTipAction) => {
    closeFeatureTipRef.current();
    if (action === "use-chat-ui") {
      const tab = state.layout.tabs.find((candidate) => candidate.id === state.layout.activeTabId)
        ?? state.layout.tabs[0];
      const layout = tab ? state.layout.layoutsByTabId?.[tab.id] : undefined;
      const leafId = layout?.activeLeafId ?? (layout ? collectLeafIds(layout.root)[0] : null);
      if (tab && leafId && paneChatAvailable(tab.id, leafId)) {
        handleSetPaneView(tab.id, leafId, "chat");
        return;
      }
      if (tab && leafId && !activeRemoteHost && isRemoteProject(activeProject)) {
        // The pane's own notice, from the same classification (`chatBindingOf`).
        const sessionId = layout?.sessionIdsByLeafId?.[leafId];
        const binding = chatBindingOf(true, sessionId ? state.sessions[sessionId] : undefined);
        if (binding !== "capable") {
          toast.info(chatBindingNotice(binding, activeProjectHostLabel ?? "the remote machine"));
          return;
        }
      }
      toast.info("Chat view is unavailable for this pane. Open a project first.");
      return;
    }
    if (action === "enable-session-search") {
      const project = activeProject;
      setHistoryProject(project);
      return;
    }
    if (action === "setup-cli") {
      void installCliLauncher()
        .then((status) => {
          setCliInstalled(status.isInstalled);
          toast.success("The ferryx command is ready in your terminal.");
        })
        .catch((error: unknown) =>
          toastError(error, "Couldn't install the ferryx command."),
        );
      return;
    }
    if (action === "learn-cmd-j-palette") {
      setIsCommandPaletteOpen(true);
      return;
    }
    if (action === "create-supervisor") {
      toast.info("Open the Supervisor panel from the sidebar to add a teammate agent.");
      return;
    }
    if (action === "enable-voice") {
      handleOpenSettings("voice");
      return;
    }
  }, [
    activeProject,
    activeProjectHostLabel,
    activeRemoteHost,
    handleOpenSettings,
    handleSetPaneView,
    paneChatAvailable,
    state.layout,
    state.sessions,
  ]);
  const tipStarNag = useTipAndStarNag({
    enabled: isNativeRuntime && isPrimary,
    featureTipsEnabled: generalSettings.featureTipsEnabled,
    starNagEnabled: generalSettings.starNagEnabled,
    onboardingPending: Boolean(onboardingSteps && onboardingSteps.length > 0),
    persistedUIReady: workspaceRestoreStatus === "restored",
    activeModalIsNone,
    cliInstalled,
    completedTips: completedFeatureTipState,
    appVersion,
    onboardingJustCompleted: starNagJustCompletedOnboarding,
    onTipAction: handleFeatureTipAction,
  });
  closeFeatureTipRef.current = tipStarNag.closeTip;

  // The onboarding-completed star prompt is a toast (Orca's `surface: 'toast'`), not the card.
  const starToastPending = tipStarNag.starToastPending;
  const starToastStar = tipStarNag.starToastStar;
  const starToastOpenWeb = tipStarNag.starToastOpenWeb;
  const starToastDefer = tipStarNag.starToastDefer;
  useEffect(() => {
    if (!starToastPending || activeRemoteHost) return;
    const clear = showStarNagToast({
      mode: tipStarNag.starToastMode,
      onStar: starToastStar,
      onOpenWeb: starToastOpenWeb,
      onDismissed: (resolved) => {
        if (!resolved) starToastDefer();
      },
    });
    return clear;
  }, [
    activeRemoteHost,
    starToastDefer,
    starToastOpenWeb,
    starToastPending,
    starToastStar,
    tipStarNag.starToastMode,
  ]);
  return (
    <div className="flex h-screen w-screen select-none overflow-hidden bg-background font-sans text-foreground">
      <Toaster />
      <StopSupervisorDialog />
      {isNativeRuntime ? <BrowserAgentApprovalCard /> : null}
      {isNativeRuntime ? <VaultApprovalCard /> : null}
      <ShortcutHints
        preset={shortcutPreset}
        enabledActions={resolvedShortcuts(shortcutOverrides, shortcutPreset).filter((shortcut) => (shortcutHandlers as Partial<Record<ShortcutActionId, (() => void) | undefined>>)[shortcut.id]).map((shortcut) => shortcut.id)}
        getContext={() => {
          const current = stateRef.current;
          const group = current.layout.focusedGroupId ? current.layout.tabGroups?.[current.layout.focusedGroupId] : undefined;
          const activeTab = current.layout.tabs.find((tab) => tab.id === current.layout.activeTabId);
          const paneLayout = activeTab ? current.layout.layoutsByTabId?.[activeTab.id] : undefined;
          return {
            tabIds: Array.from({ length: 9 }, (_, index) => group?.tabIds[index] ?? current.layout.tabs[index]?.id ?? ""),
            closeTabId: activeTab && !activeTab.pinned && (!paneLayout || paneLayout.root.type === "leaf") ? activeTab.id : null,
            worktrees: resolveShortcutTargets().map((entry) => entry.worktree),
          };
        }}
      />
      <TerminalLinkActions />
      <TerminalFileLinkActions />
      <FocusedTerminalPublisher
        activity={activity}
        workspaceId={activeProject.workspaceId}
        state={state}
        isAppStateLeader={isAppStateLeader}
        windowStateVersion={windowStateVersion}
        reportRuntimeError={reportRuntimeError}
      />
      <LiveSshSessionObserver
        activity={activity}
        state={state}
        localProjects={localProjects}
        onLiveKeyChange={setLiveSshKey}
      />
      <DesktopSidebarPublisher
        activity={activity}
        state={state}
        input={{
          // One desktop sidebar model per app (consumed by remote clients): the primary publishes it.
          enabled: isNativeRuntime && isPrimary,
          projects,
          activeProjectId: activeProject.workspaceId,
          worktrees: state.worktrees,
          inactiveProjectWorktrees,
          protectedWorkspaceIds: liveSshWorkspaceIds,
          ...(laneOrder ? { laneOrder } : {}),
          ...(laneLifecycles ? { laneLifecycles } : {}),
          ...(laneOwners ? { laneOwners } : {}),
          localWorktreeOrder,
          ...(sidebarSync ? { syncStatus: sidebarSync } : {}),
        }}
      />
      <DesktopActivityBar
        mode={activityMode}
        onModeChange={selectActivityMode}
        supervisorBadgeTestId="collapsed-attention-badge"
        supervisorBadge={attention.counts.supervisorNeedsYou > 0 ? attention.counts.supervisorNeedsYou : null}
        worktreesBadge={attention.counts.worktreesBadge > 0 ? attention.counts.worktreesBadge : null}
        remoteDesktopBadge={remoteDesktopSessionCount > 0 ? remoteDesktopSessionCount : null}
        browserBadge={browserActivity.badgeCount > 0 ? browserActivity.badgeCount : null}
        sidebarOpen={isSidebarOpen}
        onToggleSidebar={toggleSidebar}
        onOpenResources={() => setIsResourcesOpen(true)}
        mailBadge={
          mailUnreadBadgeEnabled && Math.max(attention.counts.mailBadge, mailUnreadCount) > 0
            ? Math.max(attention.counts.mailBadge, mailUnreadCount)
            : null
        }
        onOpenSettings={handleOpenSettings}
        isMac={isMacPlatform}
      />
      {activityMode === "supervisor" ? (
        <SupervisorBotHost
          layout="workspace"
          visible={true}
          onFocusSession={handleFocusSupervisorSession}
          workspaceId={activeProject.workspaceId}
          registeredWorkspaceId={registeredProjectId}
          activeSession={focusedLiveVoiceSession}
          trafficLightClearancePx={isMacPlatform ? MAC_TRAFFIC_LIGHT_OVERHANG : 0}
        />
      ) : null}
      {activityMode === "supervisor" && viewedSupervisorPane ? (
        <SupervisorTerminalView backendSessionId={viewedSupervisorPane} onClose={() => setViewedSupervisorPane(null)} />
      ) : null}
      {isSidebarOpen && worktreeDrawerMode ? (
        <ActivitySidebar
          activity={activity}
          state={state}
          open={true}
          widthMode={worktreeDrawerMode}
          view={worktreeDrawerMode}
          hideViewTabs
          hideRailControls
          // The 48px rail clears the first 48px horizontally; the drawer clears the remaining
          // macOS traffic-light overhang so its titlebar buttons sit right of the green button.
          isMac={false}
          trafficLightClearancePx={isMacPlatform ? MAC_TRAFFIC_LIGHT_OVERHANG : 0}
          projects={projects}
          activeProjectId={activeProject.workspaceId}
          registeredProjectId={registeredProjectId}
          protectedWorkspaceIds={liveSshWorkspaceIds}
          worktrees={state.worktrees}
          inactiveProjectWorktrees={inactiveProjectWorktrees}
          activePath={activeWorktree?.path || ""}
          statuses={worktreeStatuses}
          {...(laneOrder ? { laneOrder } : {})}
          {...(laneLifecycles ? { laneLifecycles } : {})}
          {...(laneOwners ? { laneOwners } : {})}
          localWorktreeOrder={localWorktreeOrder}
          laneOrderError={laneOrderError}
          {...(sidebarSync ? { syncStatus: sidebarSync } : {})}
          onLaneAction={handleLaneAction}
          onRefreshLaneOrder={refreshLaneLifecycles}
          onReorderWorktrees={reorderWorktrees}
          onReorderProjects={handleReorderProjects}
          onAddProject={handleOpenAddProject}
          onRemoveProject={setPendingProjectRemove}
          onSelectWorktree={handleSelectWorktree}
          onCreateWorktree={handleOpenCreateWorktree}
          onDeleteWorktree={handleDeleteWorktree}
          onResetAgentState={handleResetWorktreeAgentState}
          onManageDisk={setDiskManageProject}
          onOpenHistory={setHistoryProject}
          workspaceActionsByProject={workspaceActionsByProject}
          onRunWorkspaceAction={handleRequestWorkspaceAction}
          onOpenSettings={handleOpenSettings}
          contextChip={workspaceContextChip}
          onFocusSupervisorSession={handleFocusSupervisorSession}
          inboxCount={attention.counts.inboxStage + attention.counts.inboxCenter}
          inboxItems={attention.items}
          onFocusInboxItem={handleFocusInboxItem}
          onAcknowledgeInboxItem={handleAcknowledgeInboxItem}
          onAcknowledgeAllInbox={handleAcknowledgeAllInbox}
          revealGroupRequest={revealGroupRequest}
          onRevealGroupHandled={handleRevealGroupHandled}
          openMachines={sidebarOpenMachines}
          onOpenMachinesChange={setSidebarOpenMachines}
          onShortcutViewChange={handleSidebarShortcutViewChange}
          footerSlot={
            !activeRemoteHost && projects.length > 0 && setupProgressCtx && !setupProgressDismissed ? (
              <SetupProgressPanel
                items={setupProgressItems}
                onDismiss={dismissSetupProgress}
                onOpenSetup={() => {
                  window.dispatchEvent(
                    new CustomEvent(OPEN_ONBOARDING_EVENT, { detail: { startAtPending: true } }),
                  );
                }}
              />
            ) : null
          }
        />
      ) : null}
      {mahoBrowser.drawer}
      {isSidebarOpen && activityMode === "remoteDesktop" ? (
        <RemoteDesktopActivitySidebar
          activeHostId={remoteDesktopHostId}
          onSelectHost={setRemoteDesktopHostId}
          onOpenBesideTerminal={handleOpenRemoteDesktopBeside}
          trafficLightClearancePx={isMacPlatform ? MAC_TRAFFIC_LIGHT_OVERHANG : 0}
        />
      ) : null}

      <main
        data-testid="workspace-surface"
        data-slot="sidebar-inset"
        hidden={!workspaceSurfaceVisible}
        style={
          isMacPlatform && !isSidebarOpen
            ? ({ "--workspace-traffic-light-clearance": `${MAC_TRAFFIC_LIGHT_OVERHANG}px` } as CSSProperties)
            : undefined
        }
        onPointerDownCapture={handlePaneTouched}
        onKeyDownCapture={(event) => {
          if (!["Shift", "Control", "Alt", "Meta"].includes(event.key)) handlePaneTouched(event);
        }}
        className={cn(
          "relative h-full min-w-0 flex-1 flex-col overflow-hidden bg-background",
          workspaceSurfaceVisible ? "flex" : "hidden",
        )}
      >
        {/* Browser and Remote Desktop hide this surface: its terminals then behave as inactive
            tabs (attached, no surface, no focus grabs) instead of focusing a hidden input. */}
        <NativeTerminalVisibilityProvider visible={workspaceSurfaceVisible}>
        <InsecureTransportBanner />
        <RemoteBrowserSharingIndicator
          isSharing={remoteBrowserSharingActive}
          onReclaim={handleReclaimRemoteBrowser}
        />
        {!activeRemoteHost ? (
          <DaemonSupervisionBanner
            refreshKey={`${registrationError?.code ?? ""}:${registrationAttempt}`}
          />
        ) : null}
        {!activeRemoteHost ? (
          <BroadcastBanner
            selectedLeafIds={broadcastSelection}
            targetSessionCount={broadcastSessionCount}
            receipt={broadcastReceipt}
            onRetryFailed={handleRetryFailedBroadcast}
            retrying={broadcastSending}
            onSend={(text) => void sendBroadcast(broadcastSelection, { text: `${text}\r` })}
            sending={broadcastSending}
            onExit={exitBroadcast}
          />
        ) : null}
        {!activeRemoteHost ? (
          <TerminalDictationBadge
            phase={terminalDictation.phase}
            error={terminalDictation.error}
            onStop={() => {
              if (terminalDictation.targetSessionId) {
                terminalDictation.toggle({ sessionId: terminalDictation.targetSessionId });
              }
            }}
            onCancel={terminalDictation.cancel}
            onDismissError={terminalDictation.dismissError}
            onOpenVoiceSettings={() => handleOpenSettings("voice")}
          />
        ) : null}
        {!activeRemoteHost ? (
          <DesktopSupervisorSetupBanner
            projects={setupProjects}
            className={cn("mx-3 mt-2", isMacPlatform && !isSidebarOpen && "ml-9")}
          />
        ) : null}
        {activeRemoteHost ? (
          <div className="flex-1 flex flex-col min-h-0 bg-background overflow-hidden">
            <Suspense fallback={null}>
              <RemoteHostConnection
                key={activeRemoteHost.hostId}
                hostId={activeRemoteHost.hostId}
                relayUrl={activeRemoteHost.relayOrigin || activeRemoteHost.address}
                readUrlHints={false}
              />
            </Suspense>
          </div>
        ) : projects.length === 0 ? (
          <GettingStartedChecklist
            onAddProject={handleOpenAddProject}
            onOpenWelcome={() => {
              window.dispatchEvent(new CustomEvent(OPEN_ONBOARDING_EVENT));
            }}
            onOpenPermissions={() => handleOpenSettings("permissions")}
            permissionsSummary={permissionsSummary}
          />
        ) : showSshStatus && activeProject.target?.kind === "ssh" ? (
          <SshWorkspaceStatus
            hostLabel={getCachedSshHosts()?.find((host) => host.id === sshHostId)?.label ?? activeProject.target.hostId}
            message={!activeSshTabOperation?.error && activeRegistrationReconnecting
              ? reconnectingText()
              : registeredProjectId !== activeProject.workspaceId ? "Connecting via SSH..."
              : workspaceRestoreStatus === "idle" || workspaceRestoreStatus === "loading" ? "Restoring workspace..."
              : "Opening terminal..."}
            error={activeSshTabOperation?.error ?? (activeRegistrationReconnecting ? undefined : activeRegistrationError)}
            slowNotice={!activeSshTabOperation?.error && activeRegistrationReconnecting ? undefined : slowConnectNotice}
            onRetry={() => {
              if (activeSshTabOperation?.error) activeSshTabOperation.retry();
              else triggerManualRegistrationRetry();
            }}
            onOpenSettings={openRemoteMachineSettings}
          />
        ) : showPairedStatus && activeProject.target?.kind === "pairedDaemon" ? (
          <SshWorkspaceStatus
            testId="paired-workspace-status"
            hostLabel={activeProjectHostLabel ?? activeProject.target.hostId}
            message={!activeSshTabOperation?.error && activeRegistrationReconnecting
              ? reconnectingText()
              : registeredProjectId !== activeProject.workspaceId
              ? `Connecting to ${activeProjectHostLabel ?? activeProject.target.hostId}...`
              : workspaceRestoreStatus === "idle" || workspaceRestoreStatus === "loading" ? "Restoring workspace..."
              : "Opening terminal..."}
            error={activeSshTabOperation ? activeSshTabOperation.error : (activeRegistrationReconnecting ? undefined : activeRegistrationError)}
            slowNotice={!activeSshTabOperation?.error && activeRegistrationReconnecting ? undefined : slowConnectNotice}
            errorTitle={`Couldn't connect to ${activeProjectHostLabel ?? activeProject.target.hostId}`}
            settingsLabel="Open Remote Settings"
            onRetry={() => {
              if (activeSshTabOperation?.error) activeSshTabOperation.retry();
              else triggerManualRegistrationRetry();
            }}
            onOpenSettings={openRemoteMachineSettings}
          />
        ) : activeWorktree && state.layout.tabs.length === 0 ? (
          <EmptyWorkspaceView
            onNewTerminal={() => handleAddTerminalTab()}
            onNewBrowserTab={handleAddBrowserTab}
            onOpenCommandPalette={handleOpenCommandPalette}
          />
        ) : activeWorktree ? (
          <ActivityTerminalSplitView
            activity={activity}
            layout={state.layout}
            workspaceId={activeProject.workspaceId}
            fileTabWorktreePath={activeWorktree.path}
            targetHostPlatform={targetHostPlatform}
            sessions={state.sessions}
            onActivateTab={handleSelectTerminalTab}
            onCloseTab={handleCloseTab}
            onCloseOtherTabs={handleCloseOtherTabs}
            onCloseTabsToRight={handleCloseTabsToRight}
            onCloseTabsToLeft={handleCloseTabsToLeft}
            onReorderTab={userMoves.reorderTab}
            onMoveTabToGroup={userMoves.moveTabToGroup}
            onMoveTabToSplit={userMoves.moveTabToSplit}
            onDetachPaneToTab={userMoves.detachPaneToTab}
            onRenameTab={renameTab}
            onToggleTabPin={setTabPinned}
            onResetAgentState={handleResetTabAgentState}
            onMoveTabToWindow={isNativeRuntime ? handleMoveTabToWindow : undefined}
            listOtherWindows={isNativeRuntime ? handleListOtherWindows : undefined}
            onAddTab={handleAddTabFromMenu}
            onAddBrowserTab={handleAddBrowserTab}
            onAddRemoteBrowserTab={isNativeRuntime ? handlePickRemoteBrowserTab : undefined}
            onOpenSettings={handleOpenSettings}
            onOpenCommandPalette={handleOpenCommandPalette}
            agents={launchableAgents}
            onLaunchAgent={handleLaunchAgent}
            accountLaunchAvailable={!isRemoteProject(activeProject)}
            onNewChat={chatLaunchAvailable ? handleNewChat : undefined}
            onSplitChat={chatLaunchAvailable ? handleSplitChat : undefined}
            onAskBrowserAgent={chatLaunchAvailable ? handleAskBrowserAgent : undefined}
            onSetPaneView={handleSetPaneView}
            onSetSessionExecutionMode={setSessionExecutionMode}
            chatViewAvailable={chatLaunchAvailable}
            chatRemoteProject={isRemoteProject(activeProject)}
            remoteHostLabel={activeProjectHostLabel}
            chatWorkspaceLabel={chatWorkspaceLabel}
            chatBranchName={chatBranchName}
            chatPrBadge={chatPrBadge}
            onOpenChatFile={handleOpenChatFile}
            onOpenChatExternal={handleOpenChatExternal}
            renderChatPane={renderLocalChatPane}
            defaultAgentId={agentSettings.defaultAgentId}
            onNavigateBrowserTab={handleNavigateBrowserTab}
            onReloadBrowserTab={handleReloadBrowserTab}
            onDuplicateBrowserTab={handleDuplicateBrowserTab}
            onSplitPane={handleSplitPane}
            onSplitWithBrowser={handleSplitWithBrowser}
            onSplitWithRemoteDesktop={handleSplitWithRemoteDesktop}
            onSplitWithMail={handleSplitWithMail}
            onClosePane={handleClosePane}
            onDetachBrowserPane={handleDetachBrowserPane}
            onOpenBrowserFullscreen={handleOpenBrowserFullscreen}
            onCloseBrowserSession={handleCloseBrowserSession}
            onSetRatio={setPaneRatio}
            onSetGroupRatio={setTabGroupRatio}
            onEqualizePaneRun={equalizePaneRun}
            onTogglePaneExpanded={handleTogglePaneExpanded}
            onEqualizeGroupRun={equalizeTabGroupRun}
            onSwapPanes={userMoves.swapPanes}
            onFocusPane={handleContinuityFocusPane}
            searchLeafId={searchLeafId}
            onCloseSearch={handleCloseSearch}
            onReconnectAgentSession={handleReconnectAgentSession}
            onReconnectSshSession={handleReconnectSshSession}
            onReconnectPairedSession={handleReconnectPairedSession}
            onReconnectLocalSession={handleReconnectLocalSession}
            onRefreshSessionIdentity={handleRefreshSessionIdentity}
            onOpenNewShell={handleOpenNewShell}
            onRestartPane={handleRestartPane}
            onBackendSessionUnavailable={handleBackendSessionUnavailable}
            leadingSpacer={isMacPlatform && !isSidebarOpen ? MAC_TRAFFIC_LIGHT_OVERHANG : 0}
            tabStripLeading={isSidebarOpen ? null : workspaceContextChip}
          />
        ) : (
          <div className="flex h-full flex-1 items-center justify-center bg-background text-xs text-muted-foreground">
            {runtimeError ? `Workspace unavailable (${runtimeError.code})` : "No workspace available"}
          </div>
        )}
        </NativeTerminalVisibilityProvider>
      </main>
      {/* The Transient Mini Pane's slot outside Browser mode: Shift+click on a terminal link peeks
          beside the terminal, in the same right split a worktree browser pane uses. Browser mode
          renders the mini inside its own canvas overlay instead, so one `browserId` is only ever
          on one surface. */}
      <MahoBrowserMiniPane
        visible={workspaceSurfaceVisible}
        onOpenInSpace={() => selectActivityMode("browser")}
      />

      {mahoBrowser.canvas}
      {/* Mounted in every mode: switching to a worktree or the browser only hides the canvas, so a
          live remote desktop session never disconnects (GAP-7). */}
      <GlobalRemoteDesktopCanvas
        active={activityMode === "remoteDesktop"}
        activeHostId={remoteDesktopHostId}
        onSelectHost={setRemoteDesktopHostId}
        onOpenBesideTerminal={handleOpenRemoteDesktopBeside}
        trafficLightClearancePx={isMacPlatform && !isSidebarOpen ? MAC_TRAFFIC_LIGHT_OVERHANG : 0}
      />
      {/* Mounted once Mail mode is visited and kept alive while hidden so drafts, scroll position,
          and unread counts survive switches to other Activity Modes. */}
      {mailModeMounted || activityMode === "mail" ? (
        <section
          data-testid="activity-canvas-mail"
          data-active={activityMode === "mail" ? "true" : "false"}
          aria-label="Mail"
          hidden={activityMode !== "mail"}
          className={cn(
            "h-full min-w-0 flex-1 overflow-hidden bg-background",
            activityMode === "mail" ? "flex" : "hidden",
          )}
        >
          <MailPane
            visible={activityMode === "mail"}
            trafficLightClearancePx={isMacPlatform ? MAC_TRAFFIC_LIGHT_OVERHANG : 0}
          />
        </section>
      ) : null}

      {isCommandPaletteOpen && !activeRemoteHost ? (() => {
        const focusedTab =
          state.layout.tabs.find((candidate) => candidate.id === state.layout.activeTabId) ?? state.layout.tabs[0];
        const focusedLayout = focusedTab ? state.layout.layoutsByTabId?.[focusedTab.id] : undefined;
        const focusedLeafId =
          focusedLayout?.activeLeafId ?? (focusedLayout?.root ? collectLeafIds(focusedLayout.root)[0] : undefined);
        const canActivePaneChat = Boolean(
          focusedTab && focusedLeafId && paneChatAvailable(focusedTab.id, focusedLeafId),
        );
        return (
          <DesktopCommandPalette
            open={true}
            activityMode={activityMode}
            projects={projects}
            activeProject={activeProject}
            state={state}
            inactiveProjectWorktrees={inactiveProjectWorktrees}
            activity={activity}
            inboxItems={attention.items}
            agents={launchableAgents}
            defaultAgentId={agentSettings.defaultAgentId}
            chatLaunchAvailable={chatLaunchAvailable}
            appearance={paletteAppearanceProp}
            shortcutHandlers={shortcutHandlers}
            shortcutContext={shortcutContext}
            onSelectProject={handleSelectProject}
            onSelectWorktree={handleSelectWorktree}
            onSelectTab={handleSelectTerminalTab}
            onSelectActivityMode={selectActivityMode}
            onFocusInboxItem={handleFocusInboxItem}
            onAcknowledgeInboxItem={handleAcknowledgeInboxItem}
            onAcknowledgeAllInbox={handleAcknowledgeAllInbox}
            onCreateWorktree={handleOpenCreateWorktree}
            onDeleteWorktree={handleDeleteWorktree}
            onResetWorktreeAgentState={handleResetWorktreeAgentState}
            onManageDisk={setDiskManageProject}
            onOpenHistory={setHistoryProject}
            onRemoveProject={setPendingProjectRemove}
            workspaceActions={activeWorkspaceActions}
            onRunWorkspaceAction={handleRequestActiveWorkspaceAction}
            onAddTerminalTab={handleAddTerminalTab}
            onLaunchAgent={handleLaunchAgent}
            onNewChat={chatLaunchAvailable ? handleNewChat : undefined}
            onToggleTabPin={setTabPinned}
            onRenameTab={renameTab}
            onCloseTab={handleCloseTab}
            onCloseOtherTabs={handleCloseOtherTabs}
            onCloseTabsToRight={handleCloseTabsToRight}
            onResetTabAgentState={handleResetTabAgentState}
            onRestartPane={restartFocusedPane}
            onDetachPaneToTab={userMoves.detachPaneToTab}
            onSetPaneView={handleSetPaneView}
            canActivePaneChat={canActivePaneChat}
            onOpenTabInSplit={handlePaletteOpenInSplit}
            canOpenTabInSplit={canPaletteOpenInSplit}
            onOpenBrowserFullscreen={handleOpenBrowserFullscreen}
            onOpenBrowserBeside={handleOpenBrowserBeside}
            onCloseBrowserSession={handleCloseBrowserSession}
            remoteDesktopHostId={remoteDesktopHostId}
            onOpenRemoteDesktop={handleOpenRemoteDesktop}
            onOpenRemoteDesktopBeside={handleOpenRemoteDesktopBeside}
            onOpenMail={handleOpenMail}
            onSplitWithBrowser={handlePaletteSplitWithBrowser}
            onSplitWithRemoteDesktop={handlePaletteSplitWithRemoteDesktop}
            onSplitWithMail={handlePaletteSplitWithMail}
            onNewWindow={isNativeRuntime ? handleNewWindow : undefined}
            onOpenSettings={handleOpenSettings}
            onOpenResources={handleOpenResources}
            onOpenOnboarding={handleOpenOnboarding}
            onClose={handleCloseCommandPalette}
          />
        );
      })() : null}
      {isSettingsOpen ? (
        // The fallback has no data-testid: a placeholder sharing the dialog's test id is matched by
        // a query and then detached when the lazy module swaps in, one microtask later.
        <Suspense
          fallback={
            <div role="dialog" aria-label="Settings" className="fixed inset-0 z-50 flex overflow-hidden bg-background">
              <div className="w-[280px] shrink-0 border-r border-border" />
              <div className="min-w-0 flex-1" />
            </div>
          }
        >
          <SettingsDialog open initialSection={settingsInitialSection} initialAnchor={settingsInitialAnchor} navigationNonce={settingsNavNonce} onClose={handleCloseSettings}
            hasActiveWorkspaceBrowser={hasActiveWorkspaceBrowser}
            onOpenSshProject={handleOpenSshProject} onOpenMachineProject={handleOpenMachineProject}
            onOpenRemoteDesktop={handleOpenRemoteDesktop}
            remoteContext={settingsRemoteContext} globalHotkeyStatus={globalHotkeyStatus} />
        </Suspense>
      ) : null}
      {isShortcutsHelpOpen ? (
        <Suspense fallback={null}>
          <ShortcutsHelpDialog
            isMac={isMacShortcutPlatform()}
            isWeb={!isNativeRuntime}
            overrides={shortcutOverrides}
            preset={shortcutPreset}
            onClose={() => setIsShortcutsHelpOpen(false)}
            onOpenShortcutSettings={() => {
              setIsShortcutsHelpOpen(false);
              handleOpenSettings("shortcuts");
            }}
          />
        </Suspense>
      ) : null}
      {isResourcesOpen ? (
        <Suspense fallback={null}>
          <SystemResourcesDialog onClose={() => setIsResourcesOpen(false)} killSession={killSession} />
        </Suspense>
      ) : null}
      {isRemoteBrowserPickerOpen ? (
        <RemoteBrowserPickerDialog onOpen={openRemoteBrowserTabAndFocus} onClose={() => setIsRemoteBrowserPickerOpen(false)} />
      ) : null}
      <RemoteDesktopConsentDialog />
      <MailOtpBanner
        otp={mailShell.activeOtp}
        onDismiss={mailShell.dismissOtp}
        onOpenEmail={mailShell.openOtpEmail}
      />
      {!activeRemoteHost && onboardingSteps && onboardingSteps.length > 0 ? (
        <Suspense fallback={null}>
          <WelcomeWizard
            steps={onboardingSteps}
            initialStepIndex={onboardingInitialStepIndex}
            doneSteps={onboardingDoneSteps}
            agents={resolvedAgents}
            isMac={isMacShortcutPlatform()}
            advancedFeatures={advancedFeatures}
            onCliInstalled={(status) => {
              setCliInstalled(status.isInstalled);
              setSetupProgressCtx((prev) => (prev ? { ...prev, cli: status } : prev));
            }}
            onStepCompleted={(step) => {
              setOnboardingRecordedSteps(markOnboardingStepsCompleted([step]).completedSteps);
            }}
            onFinish={() => {
              setStarNagJustCompletedOnboarding(true);
              setOnboardingAddedProject(null);
              setOnboardingSteps(null);
            }}
            onSkip={() => {
              dismissOnboarding();
              setOnboardingAddedProject(null);
              setOnboardingSteps(null);
            }}
            onRemindLater={() => {
              setOnboardingAddedProject(null);
              setOnboardingSteps(null);
            }}
            tryProject={onboardingTryProject}
            supervisorProjects={setupProjects}
            defaultAgentId={agentSettings.defaultAgentId}
            onTryWorktreeCreated={(worktree, launch) =>
              onboardingTryProject ? handleWorktreeCreated(onboardingTryProject, worktree, launch) : undefined}
            onAddProject={() => {
              onboardingResumeRef.current = { steps: onboardingSteps };
              setOnboardingSteps(null);
              handleOpenAddProject();
            }}
          />
        </Suspense>
      ) : null}
      {restartPaneRequest ? (
        <RestartPaneDialog
          agentName={restartPaneRequest.agentName}
          canResume={restartPaneRequest.canResume}
          onCancel={() => setRestartPaneRequest(null)}
          onResume={() => {
            const target = restartPaneRequest;
            setRestartPaneRequest(null);
            void runPaneRestart(target.sessionId, target.resumeStartup ?? undefined).catch(reportRuntimeError);
          }}
          onFreshShell={() => {
            const target = restartPaneRequest;
            setRestartPaneRequest(null);
            void runPaneRestart(target.sessionId, undefined, true).catch(reportRuntimeError);
          }}
        />
      ) : null}
      {!activeRemoteHost && whatsNew && (!onboardingSteps || onboardingSteps.length === 0) ? (
        <Suspense fallback={null}>
          <WhatsNewDialog
            version={whatsNew.version}
            notes={whatsNew.notes}
            onClose={() => {
              markWhatsNewSeen(whatsNew.version);
              setWhatsNew(null);
            }}
          />
        </Suspense>
      ) : null}
      {tipStarNag.tip && !activeRemoteHost ? (
        <FeatureTipDialog
          tip={tipStarNag.tip}
          shortcut={tipShortcut}
          onClose={tipStarNag.closeTip}
          onAction={tipStarNag.runTipAction}
        />
      ) : null}
      {tipStarNag.starCardVisible && !activeRemoteHost ? (
        <div className="pointer-events-none fixed bottom-6 right-6 z-40 flex justify-end">
          <div className="pointer-events-auto">
            <StarNagCard
              initialMode={tipStarNag.starCardMode}
              busy={tipStarNag.starCardBusy}
              onStar={tipStarNag.starCardStar}
              onLater={tipStarNag.starCardLater}
              onDismiss={tipStarNag.starCardDismiss}
            />
          </div>
        </div>
      ) : null}
      <ActivityValueMomentObserver
        activity={activity}
        enabled={tipStarNag.valueMomentEnabled}
        onValueMoment={tipStarNag.onValueMoment}
      />
      {externalWorktreePrompt.prompt && !activeRemoteHost ? (
        <ExternalWorktreeImportDialog
          key={externalWorktreePrompt.prompt.workspaceId}
          workspaceId={externalWorktreePrompt.prompt.workspaceId}
          worktrees={externalWorktreePrompt.prompt.worktrees}
          projects={projects}
          onImported={handleImportedExternalWorktrees}
          onLater={externalWorktreePrompt.later}
          onClose={externalWorktreePrompt.close}
        />
      ) : null}
      {isAddProjectOpen ? (
        <AddProjectDialog
          projects={projects}
          initialHostId={addProjectHostId}
          initialTarget={addProjectTarget}
          onClose={handleCloseAddProject}
          onRegistered={(project) => {
            handleRegisteredProject(project);
            const resume = onboardingResumeRef.current;
            onboardingResumeRef.current = null;
            if (!resume) return;
            setOnboardingRecordedSteps(markOnboardingStepsCompleted(["project"]).completedSteps);
            setOnboardingDoneSteps((done) => (done.includes("project") ? done : [...done, "project"]));
            const isRemoteTarget = project.target?.kind === "ssh" || project.target?.kind === "pairedDaemon";
            if (!isRemoteTarget) {
              setOnboardingAddedProject(project);
            }
            const projectIdx = resume.steps.indexOf("project");
            const nextStepIndex = isRemoteTarget
              ? (() => {
                  const candidate = resume.steps.findIndex(
                    (step, idx) => idx > projectIdx && step !== "try",
                  );
                  return candidate >= 0 ? candidate : Math.min(resume.steps.length - 1, Math.max(0, projectIdx + 1));
                })()
              : Math.min(resume.steps.length - 1, Math.max(0, projectIdx + 1));
            setOnboardingInitialStepIndex(nextStepIndex);
            setOnboardingSteps(resume.steps);
          }}
          onOpenSettings={handleOpenSshSettings}
        />
      ) : null}
      {isCreateOpen ? (
        <AddWorktreeDialog
          project={createTargetProject ?? activeProject}
          onClose={handleCloseCreateWorktree}
          agents={launchableAgents}
          defaultAgentId={agentSettings.defaultAgentId}
          onCreated={(worktree, launch) => handleWorktreeCreated(createTargetProject ?? activeProject, worktree, launch)}
        />
      ) : null}
      {deleteTarget ? (
        <WorktreeDeleteDialog
          workspaceId={deleteOwnerId ?? activeProject.workspaceId}
          project={deleteOwnerProject}
          worktree={deleteTarget}
          endPanes={handleEndWorktreePanes}
          openPanes={deleteTargetPanes}
          onClose={handleCloseDeleteTarget}
          onDeleted={() => {
            // The deletion is confirmed and done: only now drop this worktree's split references.
            // The browser tabs themselves stay in the global store, so Browser mode keeps them.
            const deletedWorkspaceId = deleteTarget ? worktreeIdentity(deleteTarget)?.wsId ?? deleteTarget.workspaceId : undefined;
            if (deletedWorkspaceId) handleWorktreeDeletedForBrowsers(deletedWorkspaceId, browserStore);
            markWorktreeDeleted(deleteTarget.path, deleteOwnerId ?? activeProject.workspaceId);
            setWorktreeStatuses((current) => {
              const next = { ...current };
              delete next[deleteTarget.path];
              return next;
            });
            if (activeWorktree && isSameWorktreePath(activeWorktree.path, deleteTarget.path)) {
              const remaining = state.worktrees.filter((w) => !isSameWorktreePath(w.path, deleteTarget.path));
              const ownerId = deleteOwnerId;
              const ownerProject = deleteOwnerProject;
              const fallback =
                (ownerProject ? remaining.find((w) => w.path === ownerProject.repoRoot) : undefined) ??
                (ownerProject
                  ? remaining.find((w) => resolveWorktreeOwnerId(w, projects, activeProject.workspaceId) === ownerId)
                  : undefined) ??
                remaining[0];
              if (fallback) {
                handleSelectWorktree(fallback);
              }
            }
            void refreshWorktrees();
          }}
        />
      ) : null}
      {pendingProjectRemove ? (
        <RemoveProjectDialog
          project={pendingProjectRemove}
          allMachines={accountProjects.active && accountProjects.keyOf(pendingProjectRemove) !== null}
          sessionsKept={accountProjects.active && accountProjects.keyOf(pendingProjectRemove) !== null &&
            (!pendingProjectRemove.target || pendingProjectRemove.target.kind === "local" || pendingProjectRemove.target.kind === "ssh") &&
            closeSessionsSupported === false}
          onClose={() => setPendingProjectRemove(null)}
          onConfirm={handleConfirmRemoveProject}
        />
      ) : null}
      {pendingClose ? (
        <ConfirmCloseTabDialog
          tabLabel={pendingClose.label}
          kind={pendingClose.kind}
          tabCount={pendingClose.tabCount}
          liveSessionCount={pendingClose.liveSessionCount}
          activeAgentCount={pendingClose.runningAgentCount}
          onCancel={handleCancelTabClose}
          onConfirm={handleConfirmTabClose}
        />
      ) : null}
      {pendingWorkspaceAction ? (
        <WorkspaceActionConfirmDialog
          action={pendingWorkspaceAction.action}
          manifest={pendingWorkspaceAction.manifest}
          projectLabel={projectDisplayLabel(pendingWorkspaceAction.project, null, false)}
          repoTrusted={isWorkspaceActionRepoTrusted(
            pendingWorkspaceAction.manifest.rootPath,
            pendingWorkspaceAction.manifest.digest,
          )}
          onCancel={() => setPendingWorkspaceAction(null)}
          onConfirm={({ trustManifest }) => {
            const target = pendingWorkspaceAction;
            setPendingWorkspaceAction(null);
            if (trustManifest && target.manifest.digest) {
              trustWorkspaceActionRepo(target.manifest.rootPath, target.manifest.digest);
            }
            void executeWorkspaceAction(target.project, target.worktree, target.manifest, target.action);
          }}
        />
      ) : null}
      {diskManageProject ? (
        <Suspense fallback={null}>
          <WorktreeDiskDialog
            workspaceId={diskManageProject.workspaceId}
            projectName={diskManageProject.workspaceId}
            repoRoot={diskManageProject.repoRoot}
            onClose={() => setDiskManageProject(null)}
            onWorktreeDeleted={(path) => markWorktreeDeleted(path, diskManageProject.workspaceId)}
          />
        </Suspense>
      ) : null}
      {historyProject ? (
        <Suspense fallback={null}>
          <AgentHistoryDialog
          workspaceId={historyProject.workspaceId}
          projectName={historyProject.workspaceId}
          cwd={historyProject.repoRoot || null}
          onClose={() => setHistoryProject(null)}
          onResume={async (entry: AgentHistoryEntry) => {
            dropQueuedSelection();
            const project = historyProject;
            let attempt: ConversationAttempt | null = null;
            try {
              const targetWorktree =
                (project.workspaceId === activeProjectRef.current.workspaceId ? activeWorktreeRef.current : null) ??
                stateRef.current.worktrees.find((wt) => resolveWorktreeOwnerId(wt, projectsRef.current, project.workspaceId) === project.workspaceId) ??
                stateRef.current.worktrees[0];
              const resumeStartup = {
                kind: "agentResume" as const,
                agentType: entry.provider,
                // AgentProviderSession rejects an explicit null transcriptPath, so drop it
                // rather than widening the wire type for one optional field.
                providerSession: {
                  key: entry.providerSession.key,
                  id: entry.providerSession.id,
                  ...(typeof entry.providerSession.transcriptPath === "string"
                    ? { transcriptPath: entry.providerSession.transcriptPath }
                    : {}),
                },
              };
              const label = agentHistoryProviderLabel(entry.provider);
              if (targetWorktree && project.workspaceId === activeProjectRef.current.workspaceId) {
                setHistoryProject(null);
                const tabId = await openTab(targetWorktree, label, undefined, undefined, undefined, {
                  cwd: entry.cwd || targetWorktree.path || project.repoRoot,
                  startup: resumeStartup,
                });
                if (tabId === null) {
                  toast.warning("The agent could not be resumed into a tab. Its session is closed unless something else uses it.");
                }
                return;
              }
              await ensureTerminalEvents().catch(() => undefined);
              const grid = await measureInitialGeometry({
                kind: "newTab",
                groupId: stateRef.current.layout.focusedGroupId ?? null,
              }).catch(() => null);
              attempt = beginConversationAttempt(resumeStartup);
              if (attempt.closing) await attempt.closing;
              const spawned = await spawnTerminalDetailed({
                workspaceId: project.workspaceId,
                worktree: targetWorktree ? worktreeIdentity(targetWorktree) : null,
                cwd: entry.cwd || targetWorktree?.path || project.repoRoot,
                ...initialGridFields(grid),
                startup: resumeStartup,
              });
              const tabId = targetWorktree
                ? await openTab(targetWorktree, label, {
                    sessionId: spawned.sessionId,
                    daemonEpoch: spawned.daemonEpoch ?? null,
                    incarnation: spawned.session?.incarnation ?? null,
                  })
                : null;
              // openTab does not own a pre-spawned backend, so a discarded tab would orphan the
              // PTY; a missing worktree would leave the resumed agent running with nothing on screen.
              if (tabId === null) {
                await attempt.giveUp(spawned.sessionId, {
                  place: {
                    workspaceId: project.workspaceId,
                    worktree: targetWorktree ? worktreeIdentity(targetWorktree) : null,
                    worktreePath: targetWorktree?.path,
                  },
                  getSessions: () => stateRef.current.sessions,
                  close: closeTerminal,
                });
                toast.warning("The agent could not be resumed into a tab. Its session is closed unless something else uses it.");
                return;
              }
              setHistoryProject(null);
            } catch (error) {
              reportRuntimeError(error);
            } finally {
              void attempt?.finish();
            }
          }}
          />
        </Suspense>
      ) : null}
      {/* Browser mode's overlay surfaces (Command Bar, Ctrl+Tab switcher). They render nothing
          while closed, and their `role="dialog"` is what occludes the native page underneath. */}
      {mahoBrowser.overlays}
    </div>
  );
}


function ActivitySidebar({
  activity,
  state,
  projects,
  activeProjectId,
  ...props
}: {
  activity: WorkspaceActivitySource;
  state: WorkspaceState;
  projects: RegisteredProject[];
  activeProjectId: string;
} & Omit<ComponentProps<typeof Sidebar>,
  "agents" | "unreadWorktreePaths" | "activityByWorktreePath" | "activityByWorktreeKey" | "emptyWorkspaceIds">) {
  const { activityByWorktreeKey, ...live } = useWorkspaceActivity(activity, selectSidebarActivity, sameShallow);
  const emptyWorkspaceIds = useWorkspaceActivity(
    activity,
    (views) => emptySidebarWorkspaceIds(projects, activeProjectId, liveStateOf(views, state), views.parkedSnapshots),
    sameStrings,
  );
  return (
    <Sidebar
      {...props}
      projects={projects}
      activeProjectId={activeProjectId}
      {...live}
      {...(activityByWorktreeKey ? { activityByWorktreeKey } : {})}
      emptyWorkspaceIds={emptyWorkspaceIds}
    />
  );
}


export function loadProjects(): RegisteredProject[] {
  try {
    const raw = getMigratedItem(PROJECTS_STORAGE_KEY);
    if (!raw) return [DEFAULT_PROJECT];
    const parsed = JSON.parse(raw) as RegisteredProject[];
    if (!Array.isArray(parsed)) return [DEFAULT_PROJECT];
    // An explicitly stored empty array means the user removed every project on
    // purpose; boot into the genuine empty state instead of resurrecting the
    // default startup project.
    if (parsed.length === 0) return [];
    const valid = parsed
      .filter(
        (project) =>
          project &&
          typeof project.workspaceId === "string" &&
          typeof project.repoRoot === "string" &&
          hasValidProjectTarget(project) &&
          (project.repoRoot !== "/" || project.target?.kind === "ssh" || project.target?.kind === "pairedDaemon") &&
          project.repoRoot !== "\\",
      )
      .map((project): RegisteredProject => {
        const metadata = {
        workspaceId: project.workspaceId,
        repoRoot: project.repoRoot,
        hostLabel: typeof project.hostLabel === "string" ? project.hostLabel : undefined,
        gitCommonDir: typeof project.gitCommonDir === "string" ? project.gitCommonDir : undefined,
        gitRemote:
          typeof project.gitRemote === "string"
            ? project.gitRemote
            : project.gitRemote === null
              ? null
              : undefined,
        // Entries persisted before gitRoot existed can only be git projects
        // (the old backend rejected non-git folders), and their repoRoot was
        // already the canonical git root. Only an explicit null means non-git.
        gitRoot:
          typeof project.gitRoot === "string"
            ? project.gitRoot
            : project.gitRoot === null
              ? null
              : project.repoRoot,
        };
        if (project.target?.kind === "pairedDaemon") {
          return { ...metadata, target: project.target, remoteWorkspaceId: project.remoteWorkspaceId as string };
        }
        return { ...metadata, target: project.target };
      });
    if (valid.length !== parsed.length) console.error("Ignored invalid stored project records; invalid targets cannot be opened locally.");
    return valid;
  } catch {
    return [DEFAULT_PROJECT];
  }
}

function loadActiveProjectId() {
  try {
    return getMigratedItem(ACTIVE_PROJECT_STORAGE_KEY) || DEFAULT_WORKSPACE_ID;
  } catch {
    return DEFAULT_WORKSPACE_ID;
  }
}

/** A secondary window's own active project selection (namespaced key); null for the primary. */
function loadWindowActiveProjectId(): string | null {
  const key = windowScopedStorageKey(ACTIVE_PROJECT_STORAGE_KEY);
  if (key === ACTIVE_PROJECT_STORAGE_KEY) return null;
  try {
    return window.localStorage.getItem(key);
  } catch {
    return null;
  }
}

function loadSidebarOpen() {
  try {
    const raw = getMigratedItem(SIDEBAR_OPEN_STORAGE_KEY);
    return raw !== null ? raw !== "false" : true;
  } catch {
    return true;
  }
}

export default App;
