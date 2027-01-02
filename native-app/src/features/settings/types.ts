import type { ReactNode } from "react";

import type { IconName } from "../../ui/icons";

// ---------------------------------------------------------------------------
// Shared external UI / platform dependency interfaces (sources not shown)
// ---------------------------------------------------------------------------

/** Localization helper matching the contract's `tr(en, ko)` usage. */
export type TranslateFn = (en: string, ko: string) => string;

/** Haptic feedback adapter (source of `../../ui/haptics` not shown). */
export type HapticKind = "commit" | "success" | "error";
export type HapticFn = (kind: HapticKind) => void;

/** Minimal theme palette needed for raw React Native Text / TextInput elements. */
export interface SettingsSurfaceColors {
  readonly text: string;
  readonly textSecondary: string;
  readonly surface: string;
  readonly border: string;
  readonly inputBorder: string;
  readonly danger: string;
}

export const DEFAULT_SURFACE_COLORS: SettingsSurfaceColors = {
  text: "#111827",
  textSecondary: "#4B5563",
  surface: "#F3F4F6",
  border: "#D1D5DB",
  inputBorder: "#9CA3AF",
  danger: "#B91C1C",
};

/**
 * Font scale threshold matching `LARGE_TEXT` in `../../ui/tokens` (source not shown).
 * CHECK: Verify this threshold matches `LARGE_TEXT` exported by `native-app/src/ui/tokens.ts`.
 */
export const LARGE_TEXT_SCALE = 1.3;

// ---------------------------------------------------------------------------
// 1. Composer Setting Pills
// ---------------------------------------------------------------------------

export type ComposerAccessMode = "supervised" | "auto-accept-edits" | "auto" | "full-access" | "plan";

export interface ComposerOptionItem {
  readonly value: string;
  readonly label: string;
  readonly description?: string;
  readonly disabled?: boolean;
}

export interface ComposerOptionSection {
  readonly testId: string;
  readonly label: string;
  readonly current?: string;
  readonly options: readonly ComposerOptionItem[];
  readonly onSelect: (value: string) => void;
}

export interface ComposerAccessConfig {
  readonly current: ComposerAccessMode;
  readonly modes: readonly ComposerAccessMode[];
  readonly onChange: (mode: ComposerAccessMode) => void;
}

export interface ComposerModelPickerProps {
  readonly modelId: string | null;
  readonly effort?: string;
  readonly onEffortChange?: (effort: string) => void;
  readonly favorites: readonly string[];
  readonly onToggleFavorite: (key: string) => void;
  readonly notice?: string;
  readonly mobile: boolean;
  readonly onSelect: (harnessId: string, modelId: string, close: () => void) => void;
}

export interface ComposerModelConfig {
  readonly label?: string;
  readonly placeholder?: string;
  readonly modelId: string | null;
  readonly valueLabel?: string;
  readonly logo?: string | null;
  readonly notice?: string;
  readonly effort?: string;
  readonly onEffortChange?: (effort: string) => void;
  readonly onSelect: (harnessId: string, modelId: string, close: () => void) => void;
}

export interface ComposerLevelConfig {
  readonly testId: string;
  readonly label: string;
  readonly current: string;
  readonly levels: readonly string[];
  readonly formatLevel?: (level: string) => string;
  readonly onChange: (level: string) => void;
}

/** Persistent favorites store (source of `supervisorModelFavorites` not shown). */
export interface ModelFavoritesStore {
  readonly read: () => Promise<readonly string[]> | readonly string[];
  readonly write: (favorites: readonly string[]) => Promise<void> | void;
}

export interface ComposerSettingPillsStrings {
  readonly accessPillLabel: string;
  readonly permissionSectionLabel: string;
  readonly defaultModelLabel: string;
  readonly defaultModelPlaceholder: string;
  readonly tunePillLabel: string;
  readonly loadingLabel: string;
  readonly offlineLabel: string;
  readonly emptyOptionsTitle: string;
  readonly emptyOptionsMessage: string;
  readonly retryLabel: string;
  readonly accessChoices: Readonly<Record<ComposerAccessMode, { readonly label: string; readonly description: string }>>;
}

export interface ComposerSettingPillsProps {
  readonly only?: "access" | "model";
  readonly disabled?: boolean;
  readonly loading?: boolean;
  readonly offline?: boolean;
  readonly error?: string;
  readonly onRetry?: () => void;
  readonly access?: ComposerAccessConfig;
  readonly modeSections?: readonly ComposerOptionSection[];
  readonly model?: ComposerModelConfig;
  readonly level?: ComposerLevelConfig;
  readonly tuneSections?: readonly ComposerOptionSection[];
  /** Controlled favorites list; if omitted, loaded via `favoritesStore`. */
  readonly favorites?: readonly string[];
  readonly favoritesStore?: ModelFavoritesStore;
  readonly onFavoritesChange?: (next: readonly string[]) => void;
  /** External renderer for `<SupervisorModelPicker>` (source not shown). */
  readonly renderModelPicker?: (props: ComposerModelPickerProps) => ReactNode;
  /** External renderer for `<HarnessLogo>` (source not shown). */
  readonly renderHarnessLogo?: (logo: string | undefined) => ReactNode;
  readonly strings?: Partial<ComposerSettingPillsStrings>;
  readonly colors?: SettingsSurfaceColors;
}

// ---------------------------------------------------------------------------
// 2. Chat Draft Storage & Revocation
// ---------------------------------------------------------------------------

export interface DraftAttachment {
  readonly attachmentId: string;
  readonly mediaType: string;
  readonly sizeBytes: number;
  readonly sha256?: string;
  readonly name?: string;
}

export interface StoredChatDraft {
  readonly text: string;
  readonly attachments: readonly DraftAttachment[];
}

export interface LegacyTargetRef {
  readonly hostId: string;
  readonly ownerId: string;
  readonly epoch: string;
  readonly backendSessionId: string;
}

export interface ScopedDraftTarget {
  readonly hostId: string;
  readonly supervisorId?: string | null;
  readonly sessionId?: string | null;
  readonly threadId?: string | null;
}

export type DraftTarget = LegacyTargetRef | ScopedDraftTarget;

export interface SaveDraftResult {
  readonly ok: boolean;
  readonly quotaExceeded: boolean;
}

export type DraftRevocationPredicate = (hostId: string) => boolean;
export type DraftRevocationListener = (revokes: DraftRevocationPredicate) => void;

/** Async native KV storage adapter (replaces synchronous Web `Storage`). */
export interface DraftKeyValueStore {
  readonly getAllKeys: () => Promise<readonly string[]>;
  readonly getItem: (key: string) => Promise<string | null>;
  readonly setItem: (key: string, value: string) => Promise<void>;
  readonly removeItem: (key: string) => Promise<void>;
}

export interface DraftStorageController {
  readonly saveDraft: (target: DraftTarget, draft: StoredChatDraft) => Promise<SaveDraftResult>;
  readonly loadDraft: (target: DraftTarget) => Promise<StoredChatDraft>;
  readonly draftRevocation: (hostId: string) => number;
  readonly onDraftsRevoked: (listener: DraftRevocationListener) => () => void;
  readonly revokeDrafts: (hostId?: string) => Promise<void>;
}

// ---------------------------------------------------------------------------
// 3. Saved Secrets Settings
// ---------------------------------------------------------------------------

export type NativeSecretErrorCode =
  | "USER_CANCELLED"
  | "BIOMETRIC_UNAVAILABLE"
  | "BIOMETRY_LOCKED"
  | "INVALID_SECRET_NAME"
  | "INVALID_SECRET_VALUE"
  | "SECRET_NOT_FOUND"
  | "SECRET_STORE_FAILED";

export interface NativeSecretStoreError {
  readonly code: NativeSecretErrorCode;
  readonly message?: string;
}

/** Local biometric secret store adapter (source of `nativeSecretStore` not shown). */
export interface NativeSecretStore {
  readonly listNames: () => Promise<readonly string[]>;
  readonly save: (name: string, value: string) => Promise<void>;
  readonly remove: (name: string) => Promise<void>;
}

export interface SavedSecretsStrings {
  readonly heading: string;
  readonly nonNativeNotice: string;
  readonly helperCopy: string;
  readonly loadingLabel: string;
  readonly emptyTitle: string;
  readonly offlineStatus: string;
  readonly offlineHint: string;
  readonly nameLabel: string;
  readonly namePlaceholder: string;
  readonly valueLabel: string;
  readonly valuePlaceholder: string;
  readonly saveButton: string;
  readonly deleteLabel: (name: string) => string;
  readonly confirmDeleteTitle: (name: string) => string;
  readonly confirmDeleteAction: string;
  readonly cancelAction: string;
  readonly retryAction: string;
  readonly errors: Readonly<Record<NativeSecretErrorCode, string>>;
}

export interface SavedSecretsScreenProps {
  /** Mirrors `isMobileCompanion()`. Defaults to `true` in the native Expo app. */
  readonly isNativeCompanion?: boolean;
  readonly offline?: boolean;
  readonly store: NativeSecretStore;
  readonly haptic?: HapticFn;
  /** Optional icon override for delete buttons; defaults to `"close"` (from shown icons). */
  readonly deleteIcon?: IconName;
  readonly strings?: Partial<SavedSecretsStrings>;
  readonly colors?: SettingsSurfaceColors;
}

// ---------------------------------------------------------------------------
// 4. Phone Supervisor Settings
// ---------------------------------------------------------------------------

export interface SupervisorFetchInit {
  readonly method?: string;
  readonly headers?: Readonly<Record<string, string>>;
  readonly body?: string;
}

export interface SupervisorFetchResponse {
  readonly status: number;
  readonly body: string | Uint8Array;
}

/** Transport adapter for authenticated requests to the paired computer (source not shown). */
export type SupervisorFetch = (path: string, init?: SupervisorFetchInit) => Promise<SupervisorFetchResponse>;

export interface SupervisorRefusal {
  readonly code: string;
  readonly message: string;
}

export interface ProjectMemoryRow {
  readonly repoIdentity: string;
  readonly label?: string;
  readonly enabled: boolean;
}

export interface ProjectMemoryActions {
  readonly list: () => Promise<readonly ProjectMemoryRow[]>;
  readonly set: (repoIdentity: string, enabled: boolean) => Promise<readonly ProjectMemoryRow[]>;
}

export interface HubCronIpcReply {
  readonly status: number;
  readonly value: unknown;
}

export interface PhoneCronClient {
  readonly request: (method: string, path: string, body?: unknown) => Promise<HubCronIpcReply>;
}

export type SupervisorAccessState =
  | { readonly access: "checking" }
  | { readonly access: "ready" }
  | { readonly access: "viewOnly" }
  | { readonly access: "unsupported" }
  | { readonly access: "offline"; readonly error: unknown }
  | { readonly access: "error"; readonly refusal: SupervisorRefusal };

/** Optional reconnect scheduler hook (source of `useReconnectRetry` not shown). */
export type ReconnectRetryHook = (active: boolean, onRetry: () => void) => void;

export interface SupervisorSettingsStrings {
  readonly checkingLabel: string;
  readonly slowMessage: string;
  readonly offlineTitle: string;
  readonly offlineStatus: string;
  readonly viewOnly: string;
  readonly unsupported: string;
  readonly retryLabel: string;
  readonly projectMemoryTitle: string;
  readonly projectMemoryEmpty: string;
  readonly automationsTitle: string;
  readonly automationsEmpty: string;
  readonly requestFailed: (status: number) => string;
  readonly invalidCronReply: (method: string, path: string) => string;
}

export interface SupervisorSettingsScreenProps {
  readonly fetchLike: SupervisorFetch;
  /** External offline flag (e.g. device has no network). */
  readonly offline?: boolean;
  /** Optional custom parser matching `parseProjectMemory` (source not shown). */
  readonly parseProjectMemory?: (decoded: unknown) => readonly ProjectMemoryRow[];
  /** Optional reconnect retry hook matching `useReconnectRetry` (source not shown). */
  readonly useReconnectRetry?: ReconnectRetryHook;
  /** External renderer for `<ProjectMemorySwitches>` (source not shown). */
  readonly renderProjectMemory?: (actions: ProjectMemoryActions) => ReactNode;
  /** External renderer for `<AutomationsPanel>` (source not shown). */
  readonly renderAutomations?: (client: PhoneCronClient) => ReactNode;
  /** External renderer for `<SupervisorReconnecting>` (source not shown). */
  readonly renderReconnecting?: (props: { readonly error: unknown; readonly onRetry: () => void }) => ReactNode;
  /** Optional translator matching `tr(en, ko)` (source not shown). */
  readonly tr?: TranslateFn;
  readonly strings?: Partial<SupervisorSettingsStrings>;
}
