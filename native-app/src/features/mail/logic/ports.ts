import { MailError } from "../data/errors";

/**
 * Injected clock matching the shape used in `arrivals.ts` and `dueMail.ts`.
 * Declared here because `../../../connection/types` is not shown in the contract.
 */
export interface Clock {
  now(): number;
  after(ms: number, fn: () => void): () => void;
}

/**
 * Minimal email fields required by SmartInboxList.
 * CHECK: The contract references `is_pinned`, `smart_category`, `id`, and unread/sender
 * fields without showing `EmailSummary` in `wire.ts`. Verify exact property names
 * (`is_read`, `sender_email`, `sender_name`, `sender`) against `wire.ts`.
 */
export interface SmartInboxEmail {
  readonly id: string;
  readonly is_pinned?: boolean;
  readonly smart_category?: string | null;
  readonly is_read?: boolean;
  readonly sender?: string;
  readonly sender_email?: string;
  readonly sender_name?: string | null;
}

/**
 * Request body for scheduling a delayed send.
 * CHECK: `SendLaterRequest` is not shown in `wire.ts`; verify exact compose fields.
 */
export interface ComposeSendRequest {
  readonly account_id?: string;
  readonly to: readonly string[];
  readonly cc?: readonly string[];
  readonly bcc?: readonly string[];
  readonly subject: string;
  readonly body: string;
  readonly [key: string]: unknown;
}

export interface SendLaterRequest extends ComposeSendRequest {
  readonly scheduled_at: string;
}

/**
 * Minimal scheduled-send row matching fields observed in `dueMail.ts`, `handoff.ts`,
 * and `undo_send.ts`.
 */
export interface SendLaterItem {
  readonly id: string;
  readonly account_id?: string;
  readonly scheduled_at: string;
  readonly subject?: string;
  readonly mode?: string;
  readonly status: string;
}

export interface UndoSendApi {
  scheduleSend(request: SendLaterRequest): Promise<unknown>;
  cancelScheduledSend(id: string): Promise<unknown>;
  listScheduledSends(accountId?: string): Promise<unknown>;
}

/**
 * Minimal calendar event fields observed in `CalendarEventList.tsx`.
 * CHECK: `CalendarEvent` schema is not shown in `wire.ts`; verify exact nullable fields.
 */
export interface CalendarEvent {
  readonly id: string;
  readonly summary: string;
  readonly dtstart: string;
  readonly dtend?: string | null;
  readonly all_day: boolean;
  readonly location?: string | null;
  readonly rsvp_status?: string | null;
}

export interface CalendarAccount {
  readonly id: string;
  readonly auth_type?: string | null;
  readonly provider?: string | null;
}

export interface CalendarSyncResult {
  readonly reauthorize_required: boolean;
  readonly events_upserted: number;
  readonly events_deleted: number;
}

export interface CalendarApi {
  listCalendarEvents(accountId?: string): Promise<unknown>;
  syncGoogleCalendar(accountId: string): Promise<unknown>;
}

export interface OnboardingAccount {
  readonly id: string;
  readonly email: string;
}

export interface OnboardingAccountsApi {
  deleteAccount(account: OnboardingAccount): Promise<void>;
}

export interface OfflineQueueStorage<TSerialized> {
  load(): Promise<TSerialized | null>;
  save(snapshot: TSerialized): Promise<void>;
}

export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function parseSendLaterItem(raw: unknown): SendLaterItem {
  if (!isRecord(raw)) {
    throw new MailError("INVALID_RESPONSE", "Expected scheduled send object");
  }
  const { id, scheduled_at, status, account_id, subject, mode } = raw;
  if (typeof id !== "string" || id.length === 0) {
    throw new MailError("INVALID_RESPONSE", "Scheduled send item is missing a valid id");
  }
  if (typeof scheduled_at !== "string" || scheduled_at.length === 0) {
    throw new MailError("INVALID_RESPONSE", "Scheduled send item is missing scheduled_at");
  }
  if (typeof status !== "string" || status.length === 0) {
    throw new MailError("INVALID_RESPONSE", "Scheduled send item is missing status");
  }
  return {
    id,
    scheduled_at,
    status,
    ...(typeof account_id === "string" ? { account_id } : {}),
    ...(typeof subject === "string" ? { subject } : {}),
    ...(typeof mode === "string" ? { mode } : {}),
  };
}

export function parseSendLaterList(raw: unknown): readonly SendLaterItem[] {
  if (!Array.isArray(raw)) {
    throw new MailError("INVALID_RESPONSE", "Expected array of scheduled sends");
  }
  return raw.map(parseSendLaterItem);
}

export type ParsedCancelAnswer =
  | { readonly kind: "explicit"; readonly cancelled: boolean }
  | { readonly kind: "legacy" };

export function parseCancelScheduledSendAnswer(raw: unknown): ParsedCancelAnswer {
  if (isRecord(raw) && typeof raw.cancelled === "boolean") {
    return { kind: "explicit", cancelled: raw.cancelled };
  }
  return { kind: "legacy" };
}

export function parseCalendarEvent(raw: unknown): CalendarEvent {
  if (!isRecord(raw)) {
    throw new MailError("INVALID_RESPONSE", "Expected calendar event object");
  }
  const { id, summary, dtstart, dtend, all_day, location, rsvp_status } = raw;
  if (typeof id !== "string" || id.length === 0) {
    throw new MailError("INVALID_RESPONSE", "Calendar event is missing id");
  }
  if (typeof summary !== "string") {
    throw new MailError("INVALID_RESPONSE", "Calendar event is missing summary");
  }
  if (typeof dtstart !== "string") {
    throw new MailError("INVALID_RESPONSE", "Calendar event is missing dtstart");
  }
  if (typeof all_day !== "boolean") {
    throw new MailError("INVALID_RESPONSE", "Calendar event is missing all_day flag");
  }
  return {
    id,
    summary,
    dtstart,
    all_day,
    dtend: typeof dtend === "string" ? dtend : null,
    location: typeof location === "string" ? location : null,
    rsvp_status: typeof rsvp_status === "string" ? rsvp_status : null,
  };
}

export function parseCalendarEvents(raw: unknown): readonly CalendarEvent[] {
  if (!Array.isArray(raw)) {
    throw new MailError("INVALID_RESPONSE", "Expected array of calendar events");
  }
  return raw.map(parseCalendarEvent);
}

export function parseCalendarSyncResult(raw: unknown): CalendarSyncResult {
  if (!isRecord(raw)) {
    throw new MailError("INVALID_RESPONSE", "Expected calendar sync result object");
  }
  const { reauthorize_required, events_upserted, events_deleted } = raw;
  if (typeof reauthorize_required !== "boolean") {
    throw new MailError("INVALID_RESPONSE", "Calendar sync result missing reauthorize_required");
  }
  if (typeof events_upserted !== "number" || !Number.isFinite(events_upserted) || events_upserted < 0) {
    throw new MailError("INVALID_RESPONSE", "Calendar sync result has invalid events_upserted");
  }
  if (typeof events_deleted !== "number" || !Number.isFinite(events_deleted) || events_deleted < 0) {
    throw new MailError("INVALID_RESPONSE", "Calendar sync result has invalid events_deleted");
  }
  return { reauthorize_required, events_upserted, events_deleted };
}
