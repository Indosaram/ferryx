// What a conversation's composer holds that storage cannot: the staged images, and the sends this
// window made with the images they carried. It outlives the chat view, which is drawn anew when
// another computer takes over the bot or another bot is chosen, and is found by bot and thread.
import { loadDraft, loadUnconfirmed, onDraftsRevoked, otherHostTargets, type SupervisorDraftTarget, type UnconfirmedSend } from "../../remote/chat/composer/draftStorage";
import type { TurnAttachment } from "../../lib/supervisorChatTypes";
import type { StagedImage } from "./SupervisorModelPicker";

const NO_IMAGES: readonly StagedImage[] = [];
const staged = new Map<string, { readonly hostId: string; readonly images: readonly StagedImage[] }>();
const listeners = new Set<() => void>();
const openConversations = new Map<string, SupervisorDraftTarget & { readonly chosen: boolean }>();
const shownViews = new Map<string, number>();

/** The sends whose outcome is not known, by request id. */
export const ownSends = new Map<
  string,
  {
    readonly target: SupervisorDraftTarget;
    readonly send: UnconfirmedSend;
    readonly images: { readonly attachments: readonly TurnAttachment[]; readonly imageIds: readonly string[] };
  }
>();

const stagedKey = (supervisorId: string, threadId: string) => JSON.stringify([supervisorId, threadId]);

export function safeCreateObjectUrl(file: File): string | null {
  try {
    return URL.createObjectURL(file);
  } catch {
    return null;
  }
}

export function safeRevokeObjectUrl(url: string | null | undefined): void {
  if (!url) return;
  try {
    URL.revokeObjectURL(url);
  } catch {
    /* ignore */
  }
}

export function onStagedImages(listener: () => void): () => void {
  listeners.add(listener);
  return () => void listeners.delete(listener);
}

export function stagedImages(supervisorId: string, threadId: string): readonly StagedImage[] {
  return staged.get(stagedKey(supervisorId, threadId))?.images ?? NO_IMAGES;
}

/** The preview URL of an image is released once the image leaves the composer. */
export function setStagedImages(target: SupervisorDraftTarget, images: readonly StagedImage[]): void {
  const key = stagedKey(target.supervisorId, target.threadId);
  for (const old of staged.get(key)?.images ?? NO_IMAGES) if (!images.includes(old)) safeRevokeObjectUrl(old.url);
  if (images.length > 0) staged.set(key, { hostId: target.hostId, images });
  else staged.delete(key);
  for (const listener of listeners) listener();
}

/** A new conversation got its thread: what was staged for it goes along. */
export function moveStagedImages(from: SupervisorDraftTarget, to: SupervisorDraftTarget): void {
  const images = stagedImages(from.supervisorId, from.threadId);
  if (images.length === 0) return;
  staged.delete(stagedKey(from.supervisorId, from.threadId));
  setStagedImages(to, images);
}

/** The conversation a bot has open. `chosen`: a person or a link opened it, or it is being written in. */
export function keepOpenConversation(target: SupervisorDraftTarget, chosen = true): void {
  openConversations.set(target.supervisorId, { ...target, chosen });
}

/** Counts a chat view as on screen until the returned function runs. */
export function showView(view: string): () => void {
  shownViews.set(view, (shownViews.get(view) ?? 0) + 1);
  return () => void shownViews.set(view, (shownViews.get(view) ?? 1) - 1);
}

function holdsUnsent(target: SupervisorDraftTarget): boolean {
  if (stagedImages(target.supervisorId, target.threadId).length > 0) return true;
  for (const { target: sent } of ownSends.values()) {
    if (sent.supervisorId === target.supervisorId && sent.threadId === target.threadId) return true;
  }
  const storage = window.localStorage;
  return [target, ...otherHostTargets(storage, target)].some(
    (kept) => loadDraft(storage, kept).text !== "" || loadUnconfirmed(storage, kept).length > 0,
  );
}

export function forgetOpenConversation(supervisorId: string): void {
  openConversations.delete(supervisorId);
}

/**
 * The conversation a new chat view opens instead of the latest. A view that replaces the same one in
 * a single step (its computer changed, or the link dropped) is drawn while the old one is still on
 * screen, and keeps what that showed. Any other view returns only to what is still unsent.
 */
export function openConversation(supervisorId: string, view: string): { readonly threadId: string; readonly chosen: boolean } | null {
  const open = openConversations.get(supervisorId);
  return open && ((shownViews.get(view) ?? 0) > 0 || holdsUnsent(open)) ? open : null;
}

onDraftsRevoked((revokes) => {
  for (const [supervisorId, { hostId }] of openConversations) if (revokes(hostId)) openConversations.delete(supervisorId);
  for (const [key, { hostId, images }] of staged) {
    if (!revokes(hostId)) continue;
    staged.delete(key);
    for (const image of images) safeRevokeObjectUrl(image.url);
  }
  for (const [requestId, own] of ownSends) if (revokes(own.target.hostId)) ownSends.delete(requestId);
  for (const listener of listeners) listener();
});
