// Types of shared.js. ui/ is checked by its own, looser tsconfig, so its types are written out here.
import type { ReferenceTargetRef } from "../transcript/contract";

type TargetRef = ReferenceTargetRef["target"];

// Chips, limits and the text around the cursor.
export type ChipKind = "thread" | "pr" | "file";
export interface ChipItem {
  readonly id: string;
  readonly kind: ChipKind;
  readonly label: string;
  readonly detail?: string;
}
export type ChipTrigger = "@" | "#" | "$";
export declare function chipTriggerAt(text: string, caret: number, trigger: ChipTrigger): { readonly start: number; readonly end: number; readonly query: string } | null;
export declare function chipMarkdown(item: ChipItem): string;
export declare function citationMarkdown(citation: { readonly messageId: string; readonly text: string }, comment: string): string;
export declare const LARGE_PASTE_BYTES: number;
export declare function isPromptTooLong(text: string): boolean;
export declare function promptLengthMessage(text: string): string;
export declare function formatFileSize(bytes: number): string;
export declare function slashTokenAt(text: string, caret: number): { readonly start: number; readonly token: string } | null;
export declare function slashCommandText(name: string): string;
export declare function slashNameMatches(name: string, token: string): boolean;
export declare const STOP_ARM_MS: number;

// Recall of earlier messages.
export interface RecallState {
  readonly recalled: string;
  readonly index: number;
}
export declare const INITIAL_RECALL: RecallState;
export declare function stepRecall(input: {
  readonly state: RecallState;
  readonly prompts: readonly string[];
  readonly direction: "up" | "down";
  readonly composerEmpty: boolean;
  readonly text: string;
  readonly caret: number;
}): RecallState | null;

// What is stored on the phone.
export type TextStorage = Pick<Storage, "getItem" | "setItem" | "removeItem" | "key" | "length">;
export interface StashedPrompt {
  readonly id: string;
  readonly text: string;
  readonly attachmentNames: readonly string[];
  readonly savedAt: number;
}
export declare function readStashes(storage: TextStorage): readonly StashedPrompt[];
export declare function stashableDraft(text: string, attachmentNames: readonly string[]): StashedPrompt | null;
export declare function saveStash(storage: TextStorage, entry: StashedPrompt): readonly StashedPrompt[];
export declare function removeStash(storage: TextStorage, id: string): readonly StashedPrompt[];
export declare class ReferenceDraftStore {
  constructor(storage: () => TextStorage);
  subscribe(listener: () => void): () => void;
  read(target: ReferenceTargetRef): { readonly text: string };
  refresh(target: ReferenceTargetRef): void;
  /** Reads one name of the storage again; any other name is passed over. */
  refreshStorageKey(storageKey: string): void;
  set(target: ReferenceTargetRef, value: string | ((previous: string) => string)): void;
  /** Adds what was written under one name to what is there under the other. */
  move(from: ReferenceTargetRef, to: ReferenceTargetRef): void;
}
export interface HeldMessage {
  readonly id: string;
  readonly text: string;
}
export declare class ReferenceQueueStore {
  constructor(storage: () => TextStorage);
  subscribe(listener: () => void): () => void;
  read(owner: ReferenceTargetRef): readonly HeldMessage[];
  refresh(owner: ReferenceTargetRef): void;
  refreshStorageKey(storageKey: string): void;
  add(owner: ReferenceTargetRef, text: string): HeldMessage;
  edit(owner: ReferenceTargetRef, id: string, text: string): void;
  remove(owner: ReferenceTargetRef, id: string): void;
  move(from: ReferenceTargetRef, to: ReferenceTargetRef): void;
}

// Requests.
export declare const REFERENCE_SUBMIT_MAX_CHARS: number;
export declare const REFERENCE_WORKSPACE_FILES_V1: string;
export declare function canonicalReferenceRegistryId(registryId: string): string;
export declare function referenceChatRoute(sessionId: string, suffix: string): string;
export declare function referenceDraftKey(target: ReferenceTargetRef): string;
export declare function referenceTargetKey(target: ReferenceTargetRef): string;
export declare function referenceNativeKindFromRegistryId(registryId: string): string;
export declare function referenceNativeKindIsNative(kind: string): boolean;

// Files of a message.
export interface FileReceipt {
  readonly receipt: { readonly attachmentId: string; readonly mediaType: string; readonly sizeBytes: number };
  readonly displayName: string;
  /** "@" and the path of the file on the computer, as the message names it. */
  readonly mentionText: string;
}
export declare function referenceFileLimitMessage(code: unknown, details?: unknown): string | null;
export declare function referenceMentionInsertion(current: string, path: string, caret: number): { readonly text: string; readonly caret: number };
export declare function referenceMentionPathOf(mentionText: string): string | null;
/** The words of a message without the files it names. */
export declare function referenceSentWords(text: string): string;
export declare function stageReferenceChatFile(
  deps: {
    readonly transport: {
      stage(target: TargetRef, payload: unknown, signal: AbortSignal): Promise<unknown>;
      cancel(target: TargetRef, attachmentId: string): Promise<boolean>;
      remove(target: TargetRef, attachmentId: string): Promise<boolean>;
    };
    readonly digest: (bytes: Uint8Array) => Promise<string>;
  },
  target: ReferenceTargetRef,
  file: { readonly name: string; readonly type: string; readonly size: number; arrayBuffer(): Promise<ArrayBuffer> },
  signal: AbortSignal,
  usage: { readonly fileCount: number; readonly turnBytes: number },
): Promise<FileReceipt>;

// The computer's own queue of messages that wait for the end of the turn.
export declare const SEND_QUEUE_CAPABILITY: string;
export interface QueuedRow {
  readonly id: string;
  readonly text: string;
  readonly state: "queued" | "sending" | "unknown" | "failed";
  readonly reason?: string | null;
}
export type QueueParams =
  | { readonly action: "list" }
  | { readonly action: "enqueue"; readonly text: string; readonly unconfirmed?: boolean; readonly migrated?: boolean }
  | { readonly action: "edit"; readonly id: string; readonly text: string }
  | { readonly action: "remove" | "sendNow" | "retry"; readonly id: string };
export type Reply =
  | { readonly ok: true; readonly data: unknown }
  | { readonly ok: false; readonly code: string; readonly message: string; readonly details?: unknown };
export declare function parseSendQueueRows(data: unknown): readonly QueuedRow[] | null;
/** The computer's answer says that it took nothing. */
export declare function queuedNothing(reply: Reply): boolean;
export declare function migrateLegacyFollowUpQueue(
  target: ReferenceTargetRef,
  call: (target: ReferenceTargetRef, params: QueueParams, requestId: string) => Promise<Reply>,
  storage: TextStorage,
): Promise<string | null>;
