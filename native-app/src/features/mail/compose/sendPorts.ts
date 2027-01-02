// Ports and real wire-type re-exports for sending mail (attachments, signatures,
// undo send, agent send delay, and scheduled send / handoff).
// Kept separate from `./ports` so existing compose modules are not disturbed.
import type { Clock, NetworkPort } from "../../../connection/types";
import type { HandoffOutcome } from "../data/handoff";
import type {
  ComposeAttachment,
  HandoffState,
  SendLaterChange,
  SendLaterItem,
} from "../data/wire";

export type {
  Clock,
  ComposeAttachment,
  HandoffOutcome,
  HandoffState,
  NetworkPort,
  SendLaterChange,
  SendLaterItem,
};

export type HandoffStateName = HandoffState["state"];

/** Network connectivity status port for offline queue flushing. */
export interface NetworkStatus {
  isOnline(): boolean;
  subscribe(listener: (online: boolean) => void): () => void;
}

/** Adapts the engine's `NetworkPort` (`../../../connection/types`) to `NetworkStatus`. */
export function networkStatusFromPort(port: NetworkPort): NetworkStatus {
  return {
    isOnline: () => port.online(),
    subscribe: (listener) => port.subscribe(({ online }) => listener(online)),
  };
}

/** Descriptor for a native file selected by the user. */
export interface SelectedFile {
  readonly uri: string;
  readonly name: string;
  readonly size: number;
  readonly mimeType?: string | null;
}

/** Port for reading a native file URI as base64. */
export interface AttachmentFileReader {
  /** Resolves to raw base64 (without `data:...;base64,` prefix) or a data URL. */
  readAsBase64(uri: string): Promise<string>;
}

/** Port for filename sanitization. */
export interface AttachmentSanitizer {
  safeAttachmentName(name: string): string;
}

/** Split compose body parts returned by `splitBody`. */
export interface BodyParts {
  readonly userText: string;
  readonly signatureText: string;
  readonly quoteText: string;
  readonly signatureHtml: string;
  readonly quoteHtml: string;
}

/** Port for separating user body, signature, and quoted reply. */
export interface BodySplitter {
  splitBody(bodyText: string, bodyHtml: string): BodyParts;
}

/** Normalized answer for `CancelScheduledSend` (handles both `changed` and `cancelled`). */
export interface CancelScheduledSendResult {
  readonly cancelled: boolean;
  readonly changed: boolean;
  readonly status?: string;
}

/** Transport for phone-local scheduled-send actions. */
export interface ScheduledSendTransport {
  listScheduledSends(): Promise<readonly SendLaterItem[]>;
  sendScheduledNow(id: string): Promise<unknown>;
  cancelScheduledSend(id: string): Promise<unknown>;
  rescheduleScheduledSend(id: string, scheduledAt: string): Promise<unknown>;
}

/** Minimal computer identity for schedule handoff panels (`id` matches `source.id` / `handoff_host`). */
export interface HandoffTarget {
  readonly id: string;
  readonly label: string;
}

/**
 * Port wrapping `../data/handoff.ts` so controllers can be unit-tested with an
 * injected transport without requiring a full `MailSource`.
 */
export interface HandoffOperations {
  handOffSchedule(id: string, target: HandoffTarget): Promise<HandoffOutcome>;
  refreshHandoff(row: SendLaterItem, target: HandoffTarget): Promise<HandoffOutcome>;
  cancelHandoff(
    row: SendLaterItem,
    target: HandoffTarget,
    then: "released" | "dropped",
  ): Promise<HandoffOutcome>;
  rescheduleHandoff(row: SendLaterItem, target: HandoffTarget, at: string): Promise<boolean>;
  dropHandoff(row: SendLaterItem): Promise<void>;
  copyHandoffToDraft(
    row: SendLaterItem,
    target: HandoffTarget | null,
  ): Promise<"copied" | "sent" | "sending">;
  handoffAccounts(target: HandoffTarget): Promise<ReadonlySet<string>>;
}

/** Transport for reading/writing app settings (`GetAppSetting` / `SetAppSetting`). */
export interface SettingsTransport {
  getAppSetting(key: string): Promise<unknown>;
  setAppSetting(key: string, value: string): Promise<void>;
}

/** Transport for idempotent mail dispatch after undo-send countdown expires. */
export interface SendTransport<TPayload> {
  send(idempotencyKey: string, payload: TPayload): Promise<void>;
}
