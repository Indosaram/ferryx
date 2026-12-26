// What a conversation's composer holds that storage cannot: the staged images, and the sends this
// window made with the images they carried. It outlives the chat view, which is drawn anew when
// another computer takes over the bot or another bot is chosen, and is found by bot and thread.
import { useEffect } from "react";

import { loadDraft, loadUnconfirmed, moveBotDrafts, onDraftsRevoked, otherHostTargets, type SupervisorDraftTarget, type UnconfirmedSend } from "../../remote/chat/composer/draftStorage";
import type { TurnAttachment } from "../../lib/supervisorChatTypes";
import type { StagedImage } from "./SupervisorModelPicker";

const NO_IMAGES: readonly StagedImage[] = [];
const staged = new Map<string, { readonly hostId: string; readonly images: readonly StagedImage[] }>();
const listeners = new Set<() => void>();
/**
 * `serving` is null for a thread shown while nothing told what serves the bot, or once that changed
 * without a chat. `reopen`: the next chat view of the bot opens it, whatever serves the bot.
 * `left`: the panel it was opened in under a stand-in id went away before the bot list answered.
 */
type OpenConversation = SupervisorDraftTarget & { readonly serving: string | null; readonly reopen?: boolean; readonly left?: boolean };
const openConversations = new Map<string, OpenConversation>();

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

/** Which of the app's chat views a surface is: each one has its own open conversation. */
export const chatView = (variant: "desktop" | "mobile", compact: boolean): string => `${variant}${compact ? ":compact" : ""}`;

const openKey = (supervisorId: string, view: string) => JSON.stringify([supervisorId, view]);

/** The conversation `view` shows for a bot, and what served the bot meanwhile (null: not known). */
export function keepOpenConversation(target: SupervisorDraftTarget, view: string, serving: string | null): void {
  const key = openKey(target.supervisorId, view);
  const open = openConversations.get(key);
  openConversations.set(key, { ...target, serving: serving ?? (open?.threadId === target.threadId ? open.serving : null) });
}

export function forgetOpenConversation(supervisorId: string, view: string): void {
  openConversations.delete(openKey(supervisorId, view));
}

/**
 * Tells what serves a bot while its panel is on screen, with or without a chat in it. A link that
 * drops and returns ends at the same computer, so the change itself has to be kept.
 */
export function useServing(supervisorId: string, view: string, serving: string | null): void {
  useEffect(() => {
    if (serving === null) return;
    const key = openKey(supervisorId, view);
    const open = openConversations.get(key);
    if (open && open.serving !== serving) openConversations.set(key, { ...open, serving: null });
  }, [supervisorId, view, serving]);
}

/**
 * Stands in for the bot's id in `view` while the bot list cannot be read: the panel then shows the
 * bot this computer hosts without knowing which one that is.
 */
export const unlistedBot = (view: string): string => `${UNLISTED}${view}`;
export const isUnlistedBot = (supervisorId: string): boolean => supervisorId.startsWith(UNLISTED);
const UNLISTED = "unlisted:";

/** The bots that stand-in ids turned out to be. */
const listedAs = new Map<string, string>();

/** The bot a stand-in id turned out to be; any other id as it is. */
export const listedBot = (supervisorId: string): string => listedAs.get(supervisorId) ?? supervisorId;

/** The panel `view` showed under a stand-in id is off the screen. */
export function leaveUnlisted(view: string): void {
  const key = openKey(unlistedBot(view), view);
  const open = openConversations.get(key);
  if (open) openConversations.set(key, { ...open, left: true });
}

/**
 * The list told that the panel `view` showed under a stand-in id was `botId`'s: what was written,
 * staged, sent and picked there becomes that bot's. The conversation on screen stays open. One left
 * earlier comes back only for what is unsent in it: that panel never told what served the bot.
 */
export function adoptUnlisted(view: string, botId: string): void {
  const from = unlistedBot(view);
  listedAs.set(from, botId);
  moveBotDrafts(window.localStorage, from, botId);
  for (const [key, { hostId, images }] of [...staged]) {
    const [supervisorId, threadId] = JSON.parse(key) as [string, string];
    if (supervisorId !== from) continue;
    staged.delete(key);
    staged.set(stagedKey(botId, threadId), { hostId, images: [...stagedImages(botId, threadId), ...images] });
  }
  for (const [requestId, own] of ownSends) {
    if (own.target.supervisorId === from) ownSends.set(requestId, { ...own, target: { ...own.target, supervisorId: botId } });
  }
  const open = openConversations.get(openKey(from, view));
  if (!open) return;
  openConversations.delete(openKey(from, view));
  const adopted = { hostId: open.hostId, supervisorId: botId, threadId: open.threadId };
  if (open.left && !holdsUnsent(adopted)) return;
  openConversations.set(openKey(botId, view), { ...adopted, serving: null, reopen: true });
}

/** Whether a conversation has text, images or a send that nothing confirmed. */
export function holdsUnsent(target: SupervisorDraftTarget): boolean {
  if (stagedImages(target.supervisorId, target.threadId).length > 0) return true;
  for (const { target: sent } of ownSends.values()) {
    if (sent.supervisorId === target.supervisorId && sent.threadId === target.threadId) return true;
  }
  const storage = window.localStorage;
  return [target, ...otherHostTargets(storage, target)].some(
    (kept) => loadDraft(storage, kept).text !== "" || loadUnconfirmed(storage, kept).length > 0,
  );
}

/**
 * The conversation a new chat view opens instead of the latest: the one it showed, when something
 * else serves the bot now (another computer, a dropped link, a link that came back), or one that
 * still holds something unsent. While `serving` is not known (null), nothing counts as a change.
 */
export function openConversation(supervisorId: string, view: string, serving: string | null): string | null {
  const own = openConversations.get(openKey(supervisorId, view));
  if (own && (own.reopen || (serving !== null && own.serving !== serving) || holdsUnsent(own))) return own.threadId;
  for (const open of openConversations.values()) {
    if (open.supervisorId === supervisorId && holdsUnsent(open)) return open.threadId;
  }
  return null;
}

onDraftsRevoked((revokes) => {
  for (const [key, { hostId }] of openConversations) if (revokes(hostId)) openConversations.delete(key);
  for (const [key, { hostId, images }] of staged) {
    if (!revokes(hostId)) continue;
    staged.delete(key);
    for (const image of images) safeRevokeObjectUrl(image.url);
  }
  for (const [requestId, own] of ownSends) if (revokes(own.target.hostId)) ownSends.delete(requestId);
  for (const listener of listeners) listener();
});
