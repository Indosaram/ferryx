// The newest page of every chat that was opened, kept on the phone so that it is there at once and
// without a network. Each file is encrypted; its key goes when the person signs out.
import * as Crypto from "expo-crypto";
import { Directory, File, Paths } from "expo-file-system";

import type { Clock } from "../../../connection/types";
import type { HistoryPage } from "./shared";

/** Chats kept; the ones opened longest ago go first. */
const CHATS = 60;
const CHARS = 1_500_000;
/** A page that changes all the time is not written each time. */
const WRITE_MS = 4_000;
const ROOT = "chats";

export type StoredChat = { readonly page: HistoryPage; /** The last message that was seen. */ readonly seen: string | null };

/** The part of the stored phone data that holds the key, and whose it is. */
export interface ChatKeys {
  session(): { readonly token: string } | null;
  chatKey(): string | null;
  setChatKey(key: string): Promise<void>;
  subscribe(listener: () => void): () => void;
}

export type ChatCache = ReturnType<typeof createChatCache>;

const root = () => new Directory(Paths.cache, ROOT);

export function createChatCache(keys: ChatKeys, clock: Clock) {
  const waiting = new Map<string, { chat: StoredChat; cancel: () => void }>();
  /** Counts the changes of the account: what began before one may leave nothing behind. */
  let era = 0;
  let making: Promise<Crypto.AESEncryptionKey | null> | null = null;
  let held: { text: string; key: Promise<Crypto.AESEncryptionKey> } | null = null;

  function clear(): void {
    era += 1;
    held = making = null;
    for (const { cancel } of waiting.values()) cancel();
    waiting.clear();
    if (root().exists) root().delete();
  }

  function openKey(): Promise<Crypto.AESEncryptionKey> | null {
    const text = keys.chatKey();
    if (text === null) return null;
    if (held?.text !== text) held = { text, key: Crypto.AESEncryptionKey.import(text, "base64") };
    return held.key;
  }

  /** One key for everyone who asks while it is made. Null when the person signed out meanwhile. */
  function makeKey(): Promise<Crypto.AESEncryptionKey | null> {
    return openKey() ?? (making ??= generate(era).finally(() => (making = null)));
  }

  async function generate(mine: number): Promise<Crypto.AESEncryptionKey | null> {
    // Whatever is there was written with a key that is gone.
    if (root().exists) root().delete();
    const key = await Crypto.AESEncryptionKey.generate();
    const text = await key.encoded("base64");
    if (mine !== era) return null;
    await keys.setChatKey(text);
    if (mine !== era) return null;
    held = { text, key: Promise.resolve(key) };
    return key;
  }

  const fileOf = async (name: string) => new File(root(), await Crypto.digestStringAsync(Crypto.CryptoDigestAlgorithm.SHA256, name));

  function prune(): void {
    const files = root().list().filter((entry) => entry instanceof File);
    files.sort((a, b) => (b.modificationTime ?? 0) - (a.modificationTime ?? 0));
    for (const file of files.slice(CHATS)) file.delete();
  }

  async function write(name: string, { page, seen }: StoredChat): Promise<void> {
    const mine = era;
    const key = await makeKey();
    if (!key) return;
    let chars = 0;
    let from = page.turns.length;
    while (from > 0 && (chars += JSON.stringify(page.turns[from - 1]).length) <= CHARS) from -= 1;
    const text = JSON.stringify({ v: 1, page: { ...page, turns: page.turns.slice(from) }, seen });
    const sealed = await (await Crypto.aesEncryptAsync(new TextEncoder().encode(text), key)).combined();
    const file = await fileOf(name);
    // Signed out meanwhile: nothing of the account may come back.
    if (mine !== era) return;
    root().create({ intermediates: true, idempotent: true });
    file.write(sealed);
    prune();
  }

  const flush = (name: string): Promise<void> => {
    const entry = waiting.get(name);
    if (!entry) return Promise.resolve();
    entry.cancel();
    waiting.delete(name);
    return write(name, entry.chat).catch((error: unknown) => console.warn("A chat could not be kept on the phone", (error as Error).name));
  };

  let token = keys.session()?.token;
  let readable = keys.chatKey() !== null;
  // The app ended between the sign-out and the removal of the files.
  if (!readable) clear();
  const stop = keys.subscribe(() => {
    const [nowToken, nowReadable] = [keys.session()?.token, keys.chatKey() !== null];
    if (nowToken !== token || (readable && !nowReadable)) clear();
    [token, readable] = [nowToken, nowReadable];
  });

  return {
    async read(name: string): Promise<StoredChat | null> {
      const key = openKey();
      if (!key) return null;
      const file = await fileOf(name);
      if (!file.exists) return null;
      try {
        const sealed = Crypto.AESSealedData.fromCombined(await file.bytes());
        const { v, page, seen } = JSON.parse(new TextDecoder().decode(await Crypto.aesDecryptAsync(sealed, await key))) as { v: number } & StoredChat;
        return v === 1 ? { page, seen } : null;
      } catch {
        // Half written, or changed by something else: the computer has the original.
        file.delete();
        return null;
      }
    },
    keep(name: string, chat: StoredChat): void {
      const before = waiting.get(name);
      if (before) before.chat = chat;
      else waiting.set(name, { chat, cancel: clock.after(WRITE_MS, () => void flush(name)) });
    },
    /** Writes what waits: the chat closes, or the app goes away. */
    flush: () => Promise.all([...waiting.keys()].map(flush)).then(() => {}),
    dispose(): void {
      stop();
    },
  };
}
