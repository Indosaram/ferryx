/**
 * Shared types, constants, props interfaces, and external dependency contracts
 * for attachments, signatures, undo send, and scheduled send.
 *
 * CHECK: Contract Section 5 marks signature editor, storage, per-account
 * selection, insertion/stripping logic, and server calls as NOT SHOWN.
 * Only `SignatureSplitParts` / `splitBody` is declared below; no signature
 * editor screen is invented.
 */

export const MAX_FILE_SIZE = 25 * 1024 * 1024; // 25 MiB
export const MAX_TOTAL_SIZE = 50 * 1024 * 1024; // 50 MiB
export const MAX_FILE_COUNT = 10;

export const AGENT_SEND_DELAY_KEY = "agent.mail_send_delay_seconds" as const;
export const AGENT_SEND_DELAY_OPTIONS = [10, 20, 30, 60] as const;
export type AgentSendDelaySeconds = (typeof AGENT_SEND_DELAY_OPTIONS)[number];
export const AGENT_SEND_DELAY_DEFAULT: AgentSendDelaySeconds = 30;

export const SCHEDULE_HANDOFF_CAPABILITY = "mailScheduleHandoffV1" as const;
export const SCHEDULE_HANDOFF_REFUSED = "SCHEDULE_HANDOFF_REFUSED" as const;

export type NotifyKind = "success" | "error" | "warning";
export type NotifyFn = (kind: NotifyKind, message: string) => void;

/**
 * External UI / utility functions whose source is not shown in the shared
 * component bundle. Provided via props so screens remain decoupled and testable.
 */
export interface ThemeColors {
  readonly surface: string;
  readonly raised: string;
  readonly control: string;
  readonly border: string;
  readonly inputBorder: string;
  readonly text: string;
  readonly textSecondary: string;
  readonly textTertiary: string;
  readonly primary: string;
  readonly onPrimary: string;
  readonly link: string;
  readonly danger: string;
  readonly onDanger: string;
  readonly warning: string;
  readonly success: string;
}

export type HapticKind = "commit" | "success" | "error";

export interface UiTokens {
  readonly space: {
    readonly xs: number;
    readonly s: number;
    readonly m: number;
    readonly l: number;
    readonly xl: number;
    readonly xxl: number;
  };
  readonly radius: {
    readonly control: number;
    readonly card: number;
  };
  readonly largeTextScale: number;
}

export interface BaseExternalDeps {
  readonly colors: ThemeColors;
  readonly tokens: UiTokens;
  readonly haptic: (kind: HapticKind) => void;
  readonly now?: () => number;
}

export interface AttachmentsExternalDeps extends BaseExternalDeps {
  /** Contract Section 4 references `safeAttachmentName(file.name)` (source NOT SHOWN). */
  readonly safeAttachmentName: (filename: string) => string;
}

export interface ScheduleExternalDeps extends BaseExternalDeps {
  /** Formats an ISO timestamp for display using the user's locale. */
  readonly formatScheduleDateTime: (isoString: string) => string;
}

/**
 * Contract Section 5: only signature boundary reference in source.
 * Signature editor, storage, per-account selection, and server calls are NOT SHOWN.
 */
export interface SignatureSplitParts {
  readonly userText: string;
  readonly signatureText: string;
  readonly quoteText: string;
  readonly signatureHtml?: string;
  readonly quoteHtml?: string;
}

export interface SignatureExternalDeps {
  readonly splitBody: (body: string, bodyHtml: string) => SignatureSplitParts;
}

/* -------------------------------------------------------------------------- */
/* Attachments                                                                */
/* -------------------------------------------------------------------------- */

export interface ComposeAttachment {
  readonly filename: string;
  readonly mime_type: string;
  /**
   * Base64-encoded file payload (without data-URL prefix).
   * CHECK: Contract Section 4 stores full base64 strings in JS memory; on
   * native mobile, 25–50 MiB base64 payloads can trigger OOM. Verify whether
   * native should pass file URIs instead.
   */
  readonly data: string;
}

export interface IncomingAttachmentFile {
  readonly name: string;
  readonly size: number;
  readonly mimeType?: string;
  /** Reads the picked file into raw base64 (without data-URL prefix). */
  readonly readBase64: () => Promise<string>;
}

export interface AttachmentsSheetProps {
  readonly isOpen: boolean;
  readonly attachments: readonly ComposeAttachment[];
  readonly loading: boolean;
  readonly offline: boolean;
  readonly error?: string | null;
  readonly providerSizeLimitBytes?: number;
  readonly onPickFiles: () => Promise<readonly IncomingAttachmentFile[]>;
  readonly onAddAttachments: (added: readonly ComposeAttachment[]) => void;
  readonly onRemoveAttachment: (index: number) => void;
  readonly onClearAttachments: () => void;
  readonly onOpenAttachment: (attachment: ComposeAttachment) => Promise<void> | void;
  readonly onRetry?: () => void;
  readonly onClose: () => void;
  readonly onNotify: NotifyFn;
  readonly deps: AttachmentsExternalDeps;
}

/* -------------------------------------------------------------------------- */
/* Undo Send & Agent Send Delay                                               */
/* -------------------------------------------------------------------------- */

export interface UndoSendToastProps {
  readonly delaySeconds: number;
  readonly offsetIndex?: number;
  readonly offline: boolean;
  readonly onUndo: () => void;
  readonly onComplete: () => void;
  readonly deps: BaseExternalDeps;
}

export interface AgentSendDelaySaveResult {
  readonly ok: boolean;
  readonly error?: string;
}

export interface AgentSendDelayScreenProps {
  /** Raw string value read from `GetAppSetting(AGENT_SEND_DELAY_KEY)`. */
  readonly storedValue: string | null | undefined;
  readonly loading: boolean;
  readonly offline: boolean;
  readonly error?: string | null;
  readonly onSaveDelay: (seconds: AgentSendDelaySeconds) => Promise<AgentSendDelaySaveResult>;
  readonly onRetry?: () => void;
  readonly deps: BaseExternalDeps;
}

/* -------------------------------------------------------------------------- */
/* Scheduled Send & Schedule Handoff                                          */
/* -------------------------------------------------------------------------- */

export type SendLaterMode = "confirm" | "auto";

export type SendLaterStatus =
  | "pending"
  | "sending"
  | "sent"
  | "cancelled"
  | "failed"
  | "handing_off"
  | "handed_off";

export type HandoffStateName =
  | "not_found"
  | "pending"
  | "sending"
  | "sent"
  | "cancelled"
  | "failed"
  | "uncertain";

export interface SendLaterItem {
  readonly id: string;
  readonly account_id: string;
  readonly mode: SendLaterMode;
  readonly status: SendLaterStatus;
  /** ISO-8601 timestamp string. */
  readonly scheduled_at: string;
  /** JSON-encoded array of recipient strings, or legacy raw RFC 2822 string. */
  readonly to_addresses: string;
  readonly subject: string;
  readonly body_text: string;
  readonly last_error?: string | null;
  readonly handoff_host?: string | null;
  readonly handoff_label?: string | null;
}

export interface SendLaterChange {
  readonly changed: boolean;
  readonly status?: SendLaterStatus;
  readonly cancelled?: boolean;
}

export interface PairedComputer {
  readonly key: string;
  readonly label: string;
}

export type HandoffOutcome =
  | { readonly kind: "refused" }
  | { readonly kind: "checking" }
  | { readonly kind: "owned"; readonly state: HandoffStateName }
  | { readonly kind: "released" }
  | { readonly kind: "dropped" };

export type CopyHandoffResult = "copied" | "sent" | "sending";

export interface SchedulePickerSheetProps {
  readonly notice?: string;
  readonly loading?: boolean;
  readonly offline: boolean;
  readonly error?: string | null;
  readonly onSelectTime: (scheduledAtIso: string) => Promise<void> | void;
  readonly onRetry?: () => void;
  readonly onClose: () => void;
  readonly onNotify: NotifyFn;
  readonly deps: ScheduleExternalDeps;
}

export interface ScheduledSendPromptSheetProps {
  readonly items: readonly SendLaterItem[];
  readonly tappedId?: string | null;
  readonly dismissedIds: readonly string[];
  readonly computer?: PairedComputer | null;
  readonly eligibleAccountIds: ReadonlySet<string>;
  readonly loading: boolean;
  readonly offline: boolean;
  readonly error?: string | null;
  readonly onSendNow: (id: string) => Promise<SendLaterChange>;
  readonly onHandOff: (id: string) => Promise<HandoffOutcome>;
  readonly onReschedule: (id: string, scheduledAtIso: string) => Promise<SendLaterChange>;
  readonly onCancel: (id: string) => Promise<SendLaterChange>;
  readonly onDismiss: (id: string) => void;
  readonly onRetry?: () => void;
  readonly onNotify: NotifyFn;
  readonly deps: ScheduleExternalDeps;
}

export interface ScheduleHandoffScreenProps {
  readonly items: readonly SendLaterItem[];
  readonly computer?: PairedComputer | null;
  readonly eligibleAccountIds: ReadonlySet<string>;
  readonly eligibilityError?: string | null;
  readonly loading: boolean;
  readonly refreshing?: boolean;
  readonly offline: boolean;
  readonly error?: string | null;
  readonly onRefresh?: () => void;
  readonly onRetryEligibility?: () => void;
  readonly onHandOff: (id: string) => Promise<HandoffOutcome>;
  readonly onTakeBack: (id: string) => Promise<HandoffOutcome>;
  readonly onRescheduleOnComputer: (id: string, scheduledAtIso: string) => Promise<boolean>;
  readonly onCancelOnComputer: (id: string) => Promise<HandoffOutcome>;
  readonly onDropHandoff: (id: string) => Promise<void>;
  readonly onCopyToDraft: (id: string) => Promise<CopyHandoffResult>;
  readonly onNotify: NotifyFn;
  readonly deps: ScheduleExternalDeps;
}
