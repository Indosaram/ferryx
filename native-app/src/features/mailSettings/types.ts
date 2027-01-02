import type { ComponentType } from "react";

export type LoadStatus = "loading" | "ready" | "empty" | "unavailable" | "error";

export interface MailSettingsError {
  readonly code?: string;
  readonly message?: string;
  readonly detail?: string;
}

export interface BridgeResult {
  readonly ok: boolean;
  readonly resultJson?: string;
  readonly error?: MailSettingsError;
}

export interface MailAccount {
  readonly id: string;
  readonly email: string;
  readonly displayName: string;
  readonly provider: string;
  readonly status: string;
}

export interface AccountDisplayEntry {
  readonly color?: string;
  readonly alias?: string;
}

export interface AccountDisplayState {
  readonly colors: Readonly<Record<string, string>>;
  readonly aliases: Readonly<Record<string, string>>;
  readonly aiExcluded: readonly string[];
  readonly order: readonly string[];
}

export type OAuthProvider = "gmail" | "outlook";
export type IncomingProtocol = "imap" | "pop3";
export type MailEncryption = "Tls" | "StartTls" | "None";
export type Pop3Encryption = "Tls" | "StartTls";

export interface MailServerTrustState {
  readonly blocked: boolean;
  readonly pin: string | null;
  readonly reset: () => void;
  readonly noteFailure: (reason: string) => boolean;
}

export interface ExchangeSetupProps {
  readonly onBack: () => void;
  readonly onSuccess: () => void;
}

export interface EditAccountModalProps {
  readonly accountId: string;
  readonly onClose: () => void;
  readonly onSaved: () => void;
}

export interface IncomingProtocolFieldsProps {
  readonly protocol: IncomingProtocol;
  readonly deleteAfterDownload: boolean;
  readonly disabled: boolean;
  readonly onChangeProtocol: (next: IncomingProtocol) => void;
  readonly onChangeDeleteAfterDownload: (next: boolean) => void;
}

export interface MailServerTrustPanelProps {
  readonly trust: MailServerTrustState;
  readonly probeCertificate: (requestJson: string) => Promise<unknown>;
}

export interface MailAccountsExternalComponents {
  readonly ExchangeSetup: ComponentType<ExchangeSetupProps>;
  readonly EditAccountModal: ComponentType<EditAccountModalProps>;
  readonly IncomingProtocolFields: ComponentType<IncomingProtocolFieldsProps>;
  readonly MailServerTrustPanel: ComponentType<MailServerTrustPanelProps>;
}

export interface MailSettingsTheme {
  readonly colors: {
    readonly text: string;
    readonly textSecondary: string;
    readonly surface: string;
    readonly raised: string;
    readonly border: string;
    readonly inputBorder: string;
    readonly primary: string;
    readonly onPrimary: string;
    readonly success: string;
    readonly danger: string;
    readonly control: string;
  };
  readonly space: {
    readonly xs: number;
    readonly s: number;
    readonly m: number;
    readonly l: number;
    readonly xl: number;
  };
  readonly radius: {
    readonly control: number;
    readonly card: number;
  };
  /** Font scale threshold at which controls stack vertically for readability. */
  readonly largeTextScale: number;
}

export const DEFAULT_MAIL_SETTINGS_THEME: MailSettingsTheme = {
  colors: {
    text: "#111827",
    textSecondary: "#4B5563",
    surface: "#FFFFFF",
    raised: "#F3F4F6",
    border: "#D1D5DB",
    inputBorder: "#9CA3AF",
    primary: "#2563EB",
    onPrimary: "#FFFFFF",
    success: "#15803D",
    danger: "#B91C1C",
    control: "#E5E7EB",
  },
  space: { xs: 4, s: 8, m: 12, l: 16, xl: 24 },
  radius: { control: 10, card: 14 },
  largeTextScale: 1.3,
};

export interface ConfirmOptions {
  readonly title: string;
  readonly message: string;
  readonly confirmLabel: string;
  readonly cancelLabel: string;
  readonly destructive?: boolean;
}

export type TranslateFn = (key: string, params?: Readonly<Record<string, string | number>>) => string;

export interface MailAccountsActions {
  readonly mailListAccounts: () => Promise<BridgeResult>;
  readonly mailBeginOAuth: (provider: OAuthProvider) => Promise<BridgeResult>;
  readonly mailOAuthCancel: (state: string) => Promise<void>;
  /**
   * CHECK: Contract Defect #2 notes that correlating OAuth completion by diffing preOAuthIds
   * fails on re-authentication and false-positives on concurrent adds. Provide state-based
   * status lookup on the bridge; if omitted, the screen falls back to checking account state
   * on foreground and surfaces a CHECK warning.
   */
  readonly mailOAuthStatus?: (state: string) => Promise<{ readonly completed: boolean }>;
  readonly mailProbeServerCertificate: (requestJson: string) => Promise<BridgeResult>;
  readonly mailTestConnection: (requestJson: string) => Promise<BridgeResult>;
  readonly mailAddAccount: (requestJson: string) => Promise<BridgeResult>;
  readonly mailDeleteAccount: (accountId: string) => Promise<BridgeResult>;
  readonly mailReconnectAccount: (accountId: string) => Promise<BridgeResult>;
  readonly loadAccountDisplay: () => Promise<AccountDisplayState>;
  readonly setAccountColor: (accountId: string, color: string) => Promise<void>;
  readonly setAccountAlias: (accountId: string, alias: string) => Promise<void>;
  readonly setAccountAiAccess: (accountId: string, enabled: boolean) => Promise<void>;
  readonly setAccountOrder: (ids: readonly string[]) => Promise<void>;
  readonly subscribeAccountsChanged: (listener: () => void) => () => void;
  readonly openAuthUrl: (url: string) => Promise<void>;
  readonly confirm: (options: ConfirmOptions) => Promise<boolean>;
}

export interface MailAccountsHelpers {
  readonly t: TranslateFn;
  readonly accountPalette: readonly string[];
  readonly inkOn: (hexColor: string) => string;
  readonly orderAccounts: (
    accountIds: readonly string[],
    display: AccountDisplayState,
  ) => readonly string[];
  readonly classifyFailure: (
    error: MailSettingsError | undefined,
    fallback: string,
    unavailableFallback: string,
  ) => { readonly status: "unavailable" | "error"; readonly message: string };
  readonly localizedOAuthError: (code: string | undefined) => string | null;
  readonly mailSettingsFailureKey: (
    error: MailSettingsError | undefined,
    fallbackKey: string,
  ) => string;
  readonly errorDetail: (error: MailSettingsError | undefined) => string | null;
  readonly useMailServerTrust: () => MailServerTrustState;
}

export interface MailAccountsScreenProps {
  readonly isOffline: boolean;
  readonly actions: MailAccountsActions;
  readonly helpers: MailAccountsHelpers;
  readonly components: MailAccountsExternalComponents;
  readonly theme?: MailSettingsTheme;
}

// --- Mail Rules & Gatekeeper ---

export const RULE_FIELDS = ["from", "to", "subject", "body", "has_attachment"] as const;
export type RuleField = (typeof RULE_FIELDS)[number];

export const RULE_OPERATORS = [
  "contains",
  "not_contains",
  "equals",
  "not_equals",
  "starts_with",
  "ends_with",
] as const;
export type RuleOperator = (typeof RULE_OPERATORS)[number];

export const RULE_ACTIONS = [
  "move_to_folder",
  "mark_read",
  "mark_unread",
  "add_star",
  "remove_star",
  "delete",
] as const;
export type RuleActionType = (typeof RULE_ACTIONS)[number];

export type GatekeeperTab = "pending" | "approved" | "blocked";

export interface RuleCondition {
  readonly field: RuleField;
  readonly operator: RuleOperator;
  readonly value: string;
}

export interface RuleAction {
  readonly type: RuleActionType;
  readonly value: string | null;
}

export interface MailRule {
  readonly id: string;
  readonly account_id: string;
  readonly name: string;
  readonly priority: number;
  readonly is_enabled: boolean;
  readonly stop_processing: boolean;
  readonly conditions: readonly RuleCondition[];
  readonly actions: readonly RuleAction[];
}

export interface ScreenedSender {
  readonly account_id: string;
  readonly sender_email: string;
  readonly sender_name?: string;
}

export interface MailFolder {
  readonly name: string;
}

export interface MailRulesAccountSummary {
  readonly id: string;
  readonly email: string;
}

export interface MailRulesActions {
  readonly mailListAccounts: () => Promise<BridgeResult>;
  readonly mailListRules: (accountId: string) => Promise<BridgeResult>;
  readonly mailUpsertRule: (requestJson: string) => Promise<BridgeResult>;
  readonly mailDeleteRule: (ruleId: string) => Promise<BridgeResult>;
  readonly mailReorderRules: (accountId: string, ruleIdsJson: string) => Promise<BridgeResult>;
  readonly listFolders: (accountId: string) => Promise<readonly MailFolder[]>;
  readonly getAppSetting: (key: "mail.gatekeeper_enabled") => Promise<string>;
  readonly setGatekeeperEnabled: (enabled: boolean) => Promise<void>;
  readonly listScreenedSenders: (
    accountId: undefined,
    tab: GatekeeperTab,
  ) => Promise<readonly ScreenedSender[]>;
  readonly approveSender: (accountId: string, senderEmail: string) => Promise<void>;
  /**
   * CHECK: Contract states `api.blockSender(sender.account_id, sender.sender_email, true)`
   * with the 3rd boolean parameter's meaning `NOT SHOWN`. Verify what `true` controls
   * (e.g., move existing messages / delete history) before shipping.
   */
  readonly blockSender: (
    accountId: string,
    senderEmail: string,
    flag: boolean,
  ) => Promise<void>;
  readonly unblockSender: (accountId: string, senderEmail: string) => Promise<void>;
  readonly subscribeRulesChanged: (listener: () => void) => () => void;
  readonly subscribeAccountsChanged: (listener: () => void) => () => void;
  readonly confirm: (options: ConfirmOptions) => Promise<boolean>;
}

export interface MailRulesHelpers {
  readonly t: TranslateFn;
  readonly classifyFailure: (
    error: MailSettingsError | undefined,
    fallback: string,
    unavailableFallback: string,
  ) => { readonly status: "unavailable" | "error"; readonly message: string };
  readonly mailSettingsFailureKey: (
    error: MailSettingsError | undefined,
    fallbackKey: string,
  ) => string;
}

export interface MailRulesScreenProps {
  readonly isOffline: boolean;
  readonly actions: MailRulesActions;
  readonly helpers: MailRulesHelpers;
  readonly theme?: MailSettingsTheme;
}
