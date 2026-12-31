export const PROJECTS_STORAGE_KEY = "ferryx.projects";
export const ACTIVE_PROJECT_STORAGE_KEY = "ferryx.active-project";
export const SIDEBAR_OPEN_STORAGE_KEY = "ferryx.sidebar.open";
export const SIDEBAR_WIDTH_STORAGE_KEY = "ferryx.sidebar.width";
/** The desktop Activity Bar's last selected mode (`supervisor`, `worktrees`, `browser`, `remoteDesktop`, `mail`). */
export const ACTIVITY_MODE_STORAGE_KEY = "ferryx.activity.mode";
export const SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY = "ferryx.sidebar.collapsedProjects";
export const SIDEBAR_WORKTREE_ORDER_STORAGE_KEY = "ferryx.sidebar.worktreeOrder";
/** Per-group durable outbox entries (`ferryx.sidebar.worktreeOrderOutbox.<encodedGroupId>`). */
export const SIDEBAR_WORKTREE_ORDER_OUTBOX_PREFIX = "ferryx.sidebar.worktreeOrderOutbox.";

export function worktreeOrderOutboxStorageKey(groupId: string): string {
  return `${SIDEBAR_WORKTREE_ORDER_OUTBOX_PREFIX}${encodeURIComponent(groupId)}`;
}
/** Worktrees deleted here whose sessions are not all closed yet, per project. */
export const DELETED_WORKTREES_STORAGE_KEY = "ferryx.worktrees.deleted";
export const TERMINAL_SETTINGS_STORAGE_KEY = "ferryx.terminal.settings";
/** Persist redacted, compressed terminal scrollback tails across daemon restarts and reboots ("true" | "false"). */
export const TERMINAL_PERSIST_SCROLLBACK_STORAGE_KEY = "ferryx.terminal.persistScrollbackAcrossReboots";
/** Named terminal profiles and the one in use (`terminalProfiles.ts`); absent = no profiles. */
export const TERMINAL_PROFILES_STORAGE_KEY = "ferryx.terminal.profiles";
/** The editor a file path clicked in a terminal opens in: "system", "vscode", "cursor" or "zed". */
export const FILE_LINK_EDITOR_STORAGE_KEY = "ferryx.terminal.fileLinkEditor";
export const NOTIFICATION_SETTINGS_STORAGE_KEY = "ferryx.settings.notifications:v1";
export const APPEARANCE_SETTINGS_STORAGE_KEY = "ferryx.settings.appearance";
export const APPEARANCE_SETTINGS_LEGACY_BACKUP_KEY = "ferryx.settings.appearance.legacyBackup";
export const BROWSER_SETTINGS_STORAGE_KEY = "ferryx.settings.browser";
export const BROWSER_HISTORY_STORAGE_KEY = "ferryx.browser.history";
export const BROWSER_HISTORY_ENABLED_STORAGE_KEY = "ferryx.browser.history.enabled";
/** Opt-in external Chrome CDP bridge (127.0.0.1 loopback only): "true" or "false"; default false. */
export const BROWSER_EXTERNAL_CHROME_ENABLED_STORAGE_KEY = "ferryx.browser.externalChromeEnabled";
/** Configurable loopback TCP port for the opt-in external Chrome CDP bridge (default 9222). */
export const BROWSER_EXTERNAL_CHROME_PORT_STORAGE_KEY = "ferryx.browser.externalChromePort";
/** URL-keyed scroll positions restored on revisit; cleared together with browsing history. */
export const BROWSER_SCROLL_STORAGE_KEY = "ferryx.browser.scroll-positions";
/** Per-tab back/forward stacks (browser id -> entries), restored with the tab; never private tabs. */
export const BROWSER_TAB_NAVIGATION_STORAGE_KEY = "ferryx.browser.tab-navigation";
/** Recently closed browser tabs and panes (newest last) for reopen-closed; never private tabs. */
export const BROWSER_CLOSED_TABS_STORAGE_KEY = "ferryx.browser.closed-tabs:v1";
/** Today auto-archive idle window in hours (default 12); invalid values fall back to the default. */
export const BROWSER_AUTO_ARCHIVE_HOURS_STORAGE_KEY = "ferryx.browser.autoArchiveHours";
/** Global browser store: Spaces, folders, favorites/pinned/today tabs, archive, MRU, split refs. */
export const BROWSER_STORE_STORAGE_KEY = "ferryx.browser.store:v1";
/** Pre-sync backup of `ferryx.browser.store:v1` preserved untouched on one-time registry import. */
export const BROWSER_STORE_PRE_SYNC_STORAGE_KEY = "ferryx.browser.store:v1.pre-sync";
/** One-shot guard: legacy worktree browser tabs have been copied into the global store. */
export const BROWSER_STORE_MIGRATION_KEY = "ferryx.browser.store.migrated:v1";
/** Browser mode's 2-way split ratio (0.25-0.75), persisted so the divider keeps its place. */
export const BROWSER_SPLIT_RATIO_STORAGE_KEY = "ferryx.browser.splitRatio";
/** Session id -> agent type map for Browser Worktree Chat sessions, persisted across restarts. */
export const BROWSER_CHAT_SESSION_AGENTS_STORAGE_KEY = "ferryx.browserChat.sessionAgentTypes";
/** Browser Adblock state fallback when outside Tauri or before the native backend initializes. */
export const BROWSER_ADBLOCK_FALLBACK_STORAGE_KEY = "ferryx.browser.adblock.fallback:v1";
/** Browser ephemeral sub-profiles fallback when outside Tauri. */
export const BROWSER_SUB_PROFILES_FALLBACK_STORAGE_KEY = "ferryx.browser.subProfiles.fallback:v1";
/** Browser context awareness fallback state and indexed entries when outside Tauri. */
export const BROWSER_CONTEXT_AWARENESS_FALLBACK_STORAGE_KEY = "ferryx.browser.contextAwareness.fallback:v1";
/** Browser routines local fallback persisted when the Hub cron daemon is parked or outside Tauri. */
export const BROWSER_ROUTINES_FALLBACK_STORAGE_KEY = "ferryx.browser.routines.fallback:v1";
/** Per-channel browser task routing opt-in map (`{ [channelId]: boolean }`); never holds tokens. */
export const BROWSER_CHANNELS_ROUTING_STORAGE_KEY = "ferryx.browser.channels.routing:v1";
export const GENERAL_SETTINGS_STORAGE_KEY = "ferryx.settings.general";
/** MCP settings UI preferences (selected client snippet tab: "claude" | "codex" | "cursor"). */
export const MCP_UI_SETTINGS_STORAGE_KEY = "ferryx.settings.mcp";
export const SHORTCUT_OVERRIDES_STORAGE_KEY = "ferryx.settings.shortcuts";
export const SHORTCUT_PRESET_STORAGE_KEY = "ferryx.shortcuts.preset";
/** Recently jumped targets in the desktop Command Palette (non-private items only). */
export const COMMAND_PALETTE_MRU_STORAGE_KEY = "ferryx.commandPalette.mru:v1";
export const DISMISSED_UPDATE_VERSION_STORAGE_KEY = "ferryx.update.dismissedVersion";
export const UPDATE_CHANNEL_STORAGE_KEY = "ferryx.update.channel";
/** Download a found update in the background instead of only when the user asks: "true" or "false". */
export const UPDATE_BACKGROUND_DOWNLOAD_STORAGE_KEY = "ferryx.updater.backgroundDownload";
export const PERMISSIONS_ONBOARDING_DISMISSED_STORAGE_KEY = "ferryx.permissions.onboarding-dismissed";
export const SSH_CONFIG_PATH_STORAGE_KEY = "ferryx.ssh.configPath";
export const REMOTE_INSTALLATION_ID_STORAGE_KEY = "ferryx.remote.installation-id";
/**
 * Per-host direct-route record prefix: `ferryx.remote.directCandidates.<hostId>` holds the host's
 * direct candidates, its transport preference and the last authenticated winning route. Read
 * through `readRemoteDirectCandidatesItem`, which falls back to the legacy
 * `ferryx_remote_direct_candidates_<hostId>` key.
 */
export const REMOTE_DIRECT_CANDIDATES_PREFIX = "ferryx.remote.directCandidates.";
/** Pre-rename per-host direct candidate key prefix, still written by the remote app until it moves. */
export const LEGACY_REMOTE_DIRECT_CANDIDATES_PREFIX = "ferryx_remote_direct_candidates_";
/** Per-host phone-alert opt-in: `ferryx.remote.phoneAlerts.<hostId>` is present while this phone's push token is registered there. */
export const REMOTE_PHONE_ALERTS_PREFIX = "ferryx.remote.phoneAlerts.";
/** Voice dictation vocabulary hints (project and agent names) passed to the recognizer. */
export const VOICE_DICTIONARY_HINTS_STORAGE_KEY = "ferryx.voice.dictionaryHints";
/** Remote terminal typing surface: "direct" (keystrokes stream) or "line" (edit, then send). */
export const REMOTE_TERMINAL_INPUT_MODE_STORAGE_KEY = "ferryx.remote.terminalInputMode";
export const REMOTE_TERMINAL_FONT_SIZE_STORAGE_KEY = "ferryx.remote.terminalFontSize";
/** Customizable mobile terminal key dock favorites and packs (JSON). */
export const MOBILE_KEY_DOCK_CONFIG_STORAGE_KEY = "ferryx.mobile.keyDockConfig:v1";
/** Web/mobile WebRTC direct path to an account machine: "0" turns it off; on when unset. */
export const REMOTE_DIRECT_PATH_STORAGE_KEY = "ferryx.remote.directPath";
/** Remote terminal "Keep screen on" (Screen Wake Lock) preference: "true" or "false". */
export const REMOTE_KEEP_SCREEN_ON_STORAGE_KEY = "ferryx.remote.keepScreenOn";
/** Per-host opt-in to auto-forward clicked remote localhost URLs into a split local CEF browser tab. */
export const REMOTE_AUTO_FORWARD_LOCALHOST_STORAGE_KEY = "ferryx.remote.autoForwardLocalhost";
export const RD_STATS_OVERLAY_STORAGE_KEY = "ferryx.rd.statsOverlay";
export const RD_PLAYOUT_MODE_STORAGE_KEY = "ferryx.rd.playoutMode";
export const RD_SCALE_MODE_STORAGE_KEY = "ferryx.rd.scaleMode";
export const RD_AUDIO_MUTED_STORAGE_KEY = "ferryx.rd.audioMuted";
export const RD_AUDIO_VOLUME_STORAGE_KEY = "ferryx.rd.audioVolume";
export const RD_REMAP_CMD_TO_CTRL_STORAGE_KEY = "ferryx.rd.remapCmdToCtrl";
export const RD_IME_MODE_STORAGE_KEY = "ferryx.rd.imeMode";
/** The microphone input device chosen for remote desktop sessions; the switch is never saved. */
export const RD_MIC_DEVICE_STORAGE_KEY = "ferryx.rd.micDevice";
/** Dragged session-controls position as JSON `{ "x", "y" }` fractions of the pane; absent = top centre. */
export const RD_TOOLBAR_POSITION_STORAGE_KEY = "ferryx.rd.toolbarPosition";
/** Starred models in the supervisor composer's model picker: a JSON list of `<harnessId>/<modelId>`. */
export const SUPERVISOR_MODEL_FAVORITES_STORAGE_KEY = "ferryx.supervisor.modelFavorites";
/** The supervisor bot the panel and the chat show; absent = the one this machine hosts. */
export const SUPERVISOR_BOT_STORAGE_KEY = "ferryx.supervisor.bot";
/** Tool calls in chat (t3code Settings -> Chat). Device-local, like the reference. */
export const PANE_CHAT_TOOL_CALL_VISIBILITY_STORAGE_KEY = "ferryx.paneChat.toolCallVisibility";
/** Screen reader announcements (t3code Settings -> Chat). Device-local, like the reference. */
export const PANE_CHAT_ANNOUNCE_LEVEL_STORAGE_KEY = "ferryx.paneChat.announceLevel";
export const PANE_CHAT_RENDER_MATH_STORAGE_KEY = "ferryx.paneChat.renderMath";
export const WORKTREE_DISK_UNUSED_DAYS_KEY = "ferryx.worktree-disk.unused-days";
export const FILE_OPEN_TARGETS_STORAGE_KEY = "ferryx.fileOpen.targets";
/** General > "Advanced features": shows the browser, DAG, supervisor and their settings. */
export const ADVANCED_FEATURES_STORAGE_KEY = "ferryx.ui.advancedFeatures";
/** Agents > Usage: auto-resume paused panes on provider usage-limit reset ("true" | "false", default false). */
export const AGENTS_AUTO_RESUME_ON_LIMIT_RESET_STORAGE_KEY = "ferryx.agents.autoResumeOnLimitReset";
/** General > "Reveal new worktrees in the sidebar": "true" or "false", absent means on. */
export const SIDEBAR_REVEAL_ON_WORKTREE_CREATE_STORAGE_KEY = "ferryx.sidebar.revealOnWorktreeCreate";
/** General > "Show worktrees in the sidebar": "true" lists every worktree; absent or "false" hides them. */
export const SIDEBAR_SHOW_WORKTREES_STORAGE_KEY = "ferryx.sidebar.showWorktrees";
/** Last account sidebar document seen by this desktop, per account: `<prefix><accountId>`. Never `ferryx.projects`. */
export const ACCOUNT_SIDEBAR_DOC_PREFIX = "ferryx.account.sidebarDoc.";
/** One queued account sidebar intent per key: `<prefix><accountId>.<epochMs>-<uuid>`. */
export const ACCOUNT_SIDEBAR_PENDING_PREFIX = "ferryx.account.sidebarPending.";
/** The last account sidebar intents the server refused (400/413), per account: `<prefix><accountId>`. */
export const ACCOUNT_SIDEBAR_REJECTED_PREFIX = "ferryx.account.sidebarRejected.";
/**
 * This machine's own projects that belong in the account document but have no key yet (a paired
 * host or SSH mapping still unknown), per account: `<prefix><accountId>`, a JSON list of workspace ids.
 */
export const ACCOUNT_SIDEBAR_UNKEYED_PREFIX = "ferryx.account.sidebarUnkeyed.";
/**
 * Account project keys this desktop has already seen in, backfilled to, or removed from the
 * account sidebar document, per account: `<prefix><accountId>`, a JSON list of `<machineId>/<workspaceId>`.
 */
export const ACCOUNT_SIDEBAR_SYNCED_KEYS_PREFIX = "ferryx.account.sidebarSyncedKeys.";
/**
 * Collapse changes this desktop made by itself (an empty group, a reveal, a new unsynced project)
 * while the account sidebar document is the source, per account: `<prefix><accountId>`. Local only.
 */
export const ACCOUNT_SIDEBAR_COLLAPSE_OVERRIDES_PREFIX = "ferryx.account.sidebarCollapseOverrides.";

/**
 * Workspace ids removed through the account whose sessions this desktop's daemon could not end
 * because it predates `CloseWorkspaceSessions`: a JSON list, cleared as closes succeed.
 */
export const SESSIONS_KEPT_ON_REMOVE_STORAGE_KEY = "ferryx.account.sessionsKeptOnRemove";

export function accountSidebarDocStorageKey(accountId: string): string {
  return `${ACCOUNT_SIDEBAR_DOC_PREFIX}${accountId}`;
}

/** The key prefix shared by every queued intent of one account, ending in the `.` before `<epochMs>`. */
export function accountSidebarPendingKeyPrefix(accountId: string): string {
  return `${ACCOUNT_SIDEBAR_PENDING_PREFIX}${accountId}.`;
}

export function accountSidebarRejectedStorageKey(accountId: string): string {
  return `${ACCOUNT_SIDEBAR_REJECTED_PREFIX}${accountId}`;
}

export function accountSidebarUnkeyedStorageKey(accountId: string): string {
  return `${ACCOUNT_SIDEBAR_UNKEYED_PREFIX}${accountId}`;
}

export function accountSidebarSyncedKeysStorageKey(accountId: string): string {
  return `${ACCOUNT_SIDEBAR_SYNCED_KEYS_PREFIX}${accountId}`;
}

export function accountSidebarCollapseOverridesStorageKey(accountId: string): string {
  return `${ACCOUNT_SIDEBAR_COLLAPSE_OVERRIDES_PREFIX}${accountId}`;
}

/**
 * The per-mode sidebar width key: `ferryx.sidebar.width.<mode>`.
 *
 * The mode is passed in rather than imported so this module keeps owning every key string while
 * `sidebarPersistence.ts` owns what a mode is; a per-mode key is never a legacy counterpart of the
 * shared `SIDEBAR_WIDTH_STORAGE_KEY`, so it stays out of `LEGACY_STORAGE_KEY_MAP`.
 */
export function sidebarWidthStorageKey(mode: string): string {
  return `${SIDEBAR_WIDTH_STORAGE_KEY}.${mode}`;
}

/** The canonical per-host direct-route key: `ferryx.remote.directCandidates.<hostId>`. */
export function remoteDirectCandidatesStorageKey(hostId: string): string {
  return `${REMOTE_DIRECT_CANDIDATES_PREFIX}${hostId}`;
}

/** The pre-rename per-host key: `ferryx_remote_direct_candidates_<hostId>`. */
export function legacyRemoteDirectCandidatesStorageKey(hostId: string): string {
  return `${LEGACY_REMOTE_DIRECT_CANDIDATES_PREFIX}${hostId}`;
}

/** The per-host phone-alert opt-in key: `ferryx.remote.phoneAlerts.<hostId>`. */
export function remotePhoneAlertsStorageKey(hostId: string): string {
  return `${REMOTE_PHONE_ALERTS_PREFIX}${hostId}`;
}

/**
 * Reads a host's direct-route record, copying a legacy-only value forward to the canonical key.
 *
 * Unlike `getMigratedItem`, the legacy entry is kept: the remote app still reads and writes it
 * until it moves to the canonical key, and consuming it here would lose that app's hints.
 * `removeRemoteDirectCandidatesItem` clears both names so a removal cannot be resurrected.
 */
export function readRemoteDirectCandidatesItem(
  hostId: string,
  storage: Pick<Storage, "getItem" | "setItem"> | null = typeof window !== "undefined" && window.localStorage ? window.localStorage : null,
): string | null {
  if (!storage) return null;
  try {
    const canonicalKey = remoteDirectCandidatesStorageKey(hostId);
    const value = storage.getItem(canonicalKey);
    if (value !== null) return value;
    const legacy = storage.getItem(legacyRemoteDirectCandidatesStorageKey(hostId));
    if (legacy === null) return null;
    try {
      storage.setItem(canonicalKey, legacy);
    } catch {
      // ignore quota or disabled storage error; the legacy value is still returned
    }
    return legacy;
  } catch {
    return null;
  }
}

/** Removes a host's direct-route record under both its canonical and legacy names. */
export function removeRemoteDirectCandidatesItem(
  hostId: string,
  storage: Pick<Storage, "removeItem"> | null = typeof window !== "undefined" && window.localStorage ? window.localStorage : null,
): void {
  if (!storage) return;
  try {
    storage.removeItem(remoteDirectCandidatesStorageKey(hostId));
    storage.removeItem(legacyRemoteDirectCandidatesStorageKey(hostId));
  } catch {
    // ignore disabled storage
  }
}

export const LEGACY_STORAGE_KEY_MAP: Record<string, string[]> = {
  [PROJECTS_STORAGE_KEY]: ["rorca.projects", "orca.projects"],
  [ACTIVE_PROJECT_STORAGE_KEY]: ["rorca.active-project", "orca.active-project"],
  [SIDEBAR_OPEN_STORAGE_KEY]: ["orca.sidebar.open", "rorca.sidebar.open"],
  [SIDEBAR_WIDTH_STORAGE_KEY]: ["orca.sidebar.width", "rorca.sidebar.width"],
  [SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY]: ["rorca.sidebar.collapsedProjects", "orca.sidebar.collapsedProjects"],
  [TERMINAL_SETTINGS_STORAGE_KEY]: ["orca.terminal.settings", "rorca.terminal.settings"],
  [NOTIFICATION_SETTINGS_STORAGE_KEY]: ["rorca:settings:notifications:v1", "orca:settings:notifications:v1"],
  [GENERAL_SETTINGS_STORAGE_KEY]: ["rorca.settings.general", "orca.settings.general"],
  [REMOTE_INSTALLATION_ID_STORAGE_KEY]: ["rorca.remote.installation-id", "orca.remote.installation-id"],
};

export function getMigratedItem(
  key: string,
  // `removeItem` is optional: callers legitimately pass narrower storage shims
  // (see terminalSettings.ts). Migration
  // consumes the legacy key when the shim supports it and otherwise degrades to
  // the old copy-forward behaviour rather than forcing every caller to widen.
  storage: (Pick<Storage, "getItem" | "setItem"> & Partial<Pick<Storage, "removeItem">>) | null = typeof window !== "undefined" && window.localStorage ? window.localStorage : null,
): string | null {
  if (!storage) return null;
  const value = storage.getItem(key);
  if (value !== null) return value;

  const legacyKeys = LEGACY_STORAGE_KEY_MAP[key] ?? MAIL_LEGACY_STORAGE_KEY_MAP[key] ?? [];
  for (const legacyKey of legacyKeys) {
    const legacyVal = storage.getItem(legacyKey);
    if (legacyVal !== null) {
      try {
        storage.setItem(key, legacyVal);
        // Migration is ONE-SHOT: consume the legacy entry once it has been copied
        // forward. Leaving it behind makes every reset*() helper ineffective --
        // they delete only the canonical key, so the next load re-reads the legacy
        // blob and resurrects the user's pre-upgrade settings. "Reset to defaults"
        // could never complete for anyone upgrading from an orca/rorca build.
        storage.removeItem?.(legacyKey);
      } catch {
        // ignore quota or disabled storage error
      }
      return legacyVal;
    }
  }
  return null;
}

/**
 * Keys of stores that no longer exist, with their legacy `rorca.` / `orca.` names. The desktop
 * Inbox kept a per-desktop notification history here (one key per window, `<key>@<window>` for
 * secondary windows) until the Supervisor panel replaced it. `agentAccount.lastUsed` preselected
 * an account in the removed account launch dialog.
 */
export const RETIRED_STORAGE_KEYS: readonly string[] = [
  "ferryx.notifications.history:v1",
  "rorca.notifications.history:v1",
  "orca.notifications.history:v1",
  "ferryx.agentAccount.lastUsed",
];

/**
 * Prefixes of retired per-session stores. Compat: `ferryx.diffNotes.<worktreePath>` held the
 * removed Changes panel's line notes.
 */
export const RETIRED_SESSION_STORAGE_PREFIXES: readonly string[] = ["ferryx.diffNotes."];

/** Deletes every `sessionStorage` key under a retired prefix. Safe to run on every start. */
export function removeRetiredSessionStorageKeys(
  storage: Pick<Storage, "length" | "key" | "removeItem"> | null = typeof window !== "undefined" && window.sessionStorage ? window.sessionStorage : null,
): void {
  if (!storage) return;
  try {
    const doomed: string[] = [];
    for (let index = 0; index < storage.length; index += 1) {
      const key = storage.key(index);
      if (key && RETIRED_SESSION_STORAGE_PREFIXES.some((prefix) => key.startsWith(prefix))) doomed.push(key);
    }
    for (const key of doomed) storage.removeItem(key);
  } catch {
    // ignore disabled storage
  }
}

/** Deletes every retired key, window-scoped copies included. Safe to run on every start. */
export function removeRetiredStorageKeys(
  storage: Pick<Storage, "length" | "key" | "removeItem"> | null = typeof window !== "undefined" && window.localStorage ? window.localStorage : null,
): void {
  if (!storage) return;
  try {
    const doomed: string[] = [];
    for (let index = 0; index < storage.length; index += 1) {
      const key = storage.key(index);
      if (key && RETIRED_STORAGE_KEYS.some((retired) => key === retired || key.startsWith(`${retired}@`))) doomed.push(key);
    }
    for (const key of doomed) storage.removeItem(key);
  } catch {
    // ignore disabled storage
  }
}

export function getOrCreateInstallationId(
  storage: (Pick<Storage, "getItem" | "setItem"> & Partial<Pick<Storage, "removeItem">>) | null = typeof window !== "undefined" && window.localStorage ? window.localStorage : null,
): string {
  const existing = getMigratedItem(REMOTE_INSTALLATION_ID_STORAGE_KEY, storage);
  if (existing && existing.trim().length > 0) {
    return existing.trim();
  }
  const next = typeof crypto !== "undefined" && typeof crypto.randomUUID === "function"
    ? crypto.randomUUID()
    : `${Date.now()}-${Math.random().toString(36).slice(2)}`;
  if (storage) {
    try {
      storage.setItem(REMOTE_INSTALLATION_ID_STORAGE_KEY, next);
    } catch {
      // ignore quota or disabled storage error
    }
  }
  return next;
}

export const ONBOARDING_STORAGE_KEY = "ferryx.onboarding.v1";
export const WHATS_NEW_SEEN_VERSION_STORAGE_KEY = "ferryx.whatsNew.seenVersion";
export const WHATS_NEW_PENDING_STORAGE_KEY = "ferryx.whatsNew.pending";
export const NOTIFICATION_PERMISSION_HINT_STORAGE_KEY = "ferryx.hints.notificationPermission";
/** One pre-guidance toast per OS permission prompt: `ferryx.hints.permissionPreGuidance.<key>`. */
export const PERMISSION_PRE_GUIDANCE_STORAGE_PREFIX = "ferryx.hints.permissionPreGuidance.";
export const SETUP_PROGRESS_HINT_STORAGE_KEY = "ferryx.hints.setupProgress";
export const FILE_PREVIEW_WORD_WRAP_STORAGE_KEY = "ferryx.filePreview.wordWrap";
export const FILE_PREVIEW_MARKDOWN_FONT_SIZE_STORAGE_KEY = "ferryx.filePreview.markdownFontSize";
export const FILE_PREVIEW_MARKDOWN_WIDE_STORAGE_KEY = "ferryx.filePreview.markdownWide";
/** Outside-project worktree paths the user already answered in the import prompt. */
export const EXTERNAL_WORKTREE_PROMPTED_STORAGE_KEY = "ferryx.worktrees.externalPrompted";
/** Workspace ids whose outside-project worktree prompt the user turned off ("Don't ask again"). */
export const EXTERNAL_WORKTREE_PROMPT_MUTED_STORAGE_KEY = "ferryx.worktrees.externalPromptMuted";
/** Whether automatic turn-boundary checkpoints are enabled for managed git worktrees ("true" | "false", default true). */
export const WORKTREE_AUTO_TURN_CHECKPOINTS_STORAGE_KEY = "ferryx.worktree.autoTurnCheckpoints";
/** Approved `.ferryx/actions.json` manifest digests keyed by canonical workspace root. */
export const WORKSPACE_ACTIONS_TRUSTED_REPOS_STORAGE_KEY = "ferryx.workspaceActions.trustedRepos:v1";
/** Supervisor setup next-action kinds whose banner the user dismissed ("Not now"). */
export const SUPERVISOR_SETUP_BANNER_DISMISSED_STORAGE_KEY = "ferryx.supervisor.setupBannerDismissed";
export const RD_HOST_MACS_STORAGE_KEY = "ferryx.rd.hostMacs";
/** Remote desktop quality preset per host id (`{ [hostId]: presetId }`); machines differ in link and display. */
export const RD_HOST_QUALITY_STORAGE_KEY = "ferryx.rd.hostQuality";
/**
 * The Maho Mini / Peek pane's own geometry: `{ x, y, width, height }` as JSON.
 *
 * Peek is a floating card over the canvas edge, so its size and place are the user's, not the
 * layout's: they are restored across opens and clamped by `mahoMiniPanePrefs.ts` on read.
 */
export const MAHO_MINI_PANE_PREFS_STORAGE_KEY = "ferryx.maho.miniPane.prefs";

/** Feature tips the user has already been shown (ids from `FEATURE_TIPS`). */
export const FEATURE_TIPS_SEEN_IDS_STORAGE_KEY = "ferryx.tips.seenIds";
/** Master off switch for feature tips. */
export const FEATURE_TIPS_DISABLED_STORAGE_KEY = "ferryx.tips.disabled";
/** Total agent spawns ever observed; the star-nag threshold is measured against this. */
export const AGENTS_SPAWNED_TOTAL_STORAGE_KEY = "ferryx.agentsSpawnedTotal";
/** Set once the user starred, opened the repo, or disabled the star prompt. */
export const STAR_NAG_COMPLETED_STORAGE_KEY = "ferryx.starNag.completed";
/** Spawns required after `starNagBaselineAgents` before the next prompt; doubles on each defer. */
export const STAR_NAG_NEXT_THRESHOLD_STORAGE_KEY = "ferryx.starNag.nextThreshold";
/** Spawn total captured when the threshold prompt was last deferred. */
export const STAR_NAG_BASELINE_AGENTS_STORAGE_KEY = "ferryx.starNag.baselineAgents";
/** Epoch ms before which the threshold prompt stays silent. */
export const STAR_NAG_DEFERRED_UNTIL_STORAGE_KEY = "ferryx.starNag.deferredUntil";
/** App version whose agent-value-moment was already used. */
export const STAR_NAG_VALUE_MOMENT_APP_VERSION_STORAGE_KEY = "ferryx.starNag.valueMomentAppVersion";
/** Master off switch for the star prompt. */
export const STAR_NAG_DISABLED_STORAGE_KEY = "ferryx.starNag.disabled";



/** Mail UI language chosen explicitly by the user ("en" | "ko"); absent means mail follows the app language. */
export const MAIL_LANGUAGE_OVERRIDE_STORAGE_KEY = "ferryx.mail.language";

// Mail pane UI state. Each key replaces a `maho-*` key of the Maho mail UI; `getMigratedItem`
// copies the old value forward once (MAIL_LEGACY_STORAGE_KEY_MAP below).
/** Calendar week start ("0" Sunday ... "6"), mirrored from the backend `calendar.week_start` setting. */
export const MAIL_CALENDAR_WEEK_START_STORAGE_KEY = "ferryx.mail.calendar.weekStart";
/** Mail list density: "comfortable" | "compact". */
export const MAIL_DENSITY_STORAGE_KEY = "ferryx.mail.density";
/** Mail inbox grouping mode: "smart" | "classic". */
export const MAIL_INBOX_MODE_STORAGE_KEY = "ferryx.mail.inboxMode";
/** Expanded folder-tree node ids as a JSON array. */
export const MAIL_FOLDER_TREE_EXPANDED_STORAGE_KEY = "ferryx.mail.folderTreeExpanded";
/** Last behavior prefs the backend answered, painted before it answers again. */
export const MAIL_BEHAVIOR_PREFS_CACHE_STORAGE_KEY = "ferryx.mail.behaviorPrefsCache:v1";
/** Set once the mail onboarding tour finished. */
export const MAIL_ONBOARDING_COMPLETED_STORAGE_KEY = "ferryx.mail.onboardingCompleted";
/** Set once the HTML-translation hint was shown. */
export const MAIL_HTML_TRANSLATION_HINT_STORAGE_KEY = "ferryx.mail.htmlTranslationHintShown";
/** Recent search queries (JSON array). */
export const MAIL_SEARCH_HISTORY_STORAGE_KEY = "ferryx.mail.searchHistory";
/** Mail sidebar collapsed: "true" | "false". */
export const MAIL_SIDEBAR_COLLAPSED_STORAGE_KEY = "ferryx.mail.sidebarCollapsed";
/** Toolbar layout cache (JSON). */
export const MAIL_TOOLBAR_CONFIG_CACHE_STORAGE_KEY = "ferryx.mail.toolbarConfigCache";
/** Translation provider config (JSON). */
export const MAIL_TRANSLATION_CONFIG_STORAGE_KEY = "ferryx.mail.translationConfig";

/** `maho-*` keys of the Maho mail UI, read once and moved to their `ferryx.mail.*` key. */
export const MAIL_LEGACY_STORAGE_KEY_MAP: Record<string, string[]> = {
  [MAIL_CALENDAR_WEEK_START_STORAGE_KEY]: ["maho-calendar.week_start"],
  [MAIL_DENSITY_STORAGE_KEY]: ["maho-density"],
  [MAIL_FOLDER_TREE_EXPANDED_STORAGE_KEY]: ["maho-folder-tree-expanded"],
  [MAIL_BEHAVIOR_PREFS_CACHE_STORAGE_KEY]: ["maho-mail-behavior-prefs-cache-v1"],
  [MAIL_ONBOARDING_COMPLETED_STORAGE_KEY]: ["maho-onboarding-completed"],
  [MAIL_HTML_TRANSLATION_HINT_STORAGE_KEY]: ["maho-qwen-html-translation-hint-shown"],
  [MAIL_SEARCH_HISTORY_STORAGE_KEY]: ["maho-search-history"],
  [MAIL_SIDEBAR_COLLAPSED_STORAGE_KEY]: ["maho-sidebar-collapsed"],
  [MAIL_TOOLBAR_CONFIG_CACHE_STORAGE_KEY]: ["maho-toolbar-config-cache"],
  [MAIL_TRANSLATION_CONFIG_STORAGE_KEY]: ["maho-translation-config"],
};

/**
 * Retired mail keys. `maho-mail-list-snapshot-v1` held the subjects, senders and snippets of the
 * last 50 inbox emails in plain localStorage; mail content must not persist outside the store.
 */
export const MAIL_RETIRED_STORAGE_KEYS: readonly string[] = ["maho-mail-list-snapshot-v1"];

/** A mail pane key's value, migrated from its `maho-*` key on first read. */
export function getMailItem(key: string): string | null {
  try {
    return getMigratedItem(key);
  } catch {
    return null;
  }
}

/** Writes a mail pane key; storage being full or disabled is not an error. */
export function setMailItem(key: string, value: string): void {
  try {
    window.localStorage.setItem(key, value);
  } catch {
    // ignore quota or disabled storage
  }
}
