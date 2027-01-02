// A computer with a chat for tests. What its agent wrote is `chat.turns`; a test changes it and says so.
import { createCipheriv, createDecipheriv, createHash, randomBytes, randomUUID } from "node:crypto";

import { act, screen } from "@testing-library/react-native";
import { type Ref, useImperativeHandle } from "react";
import { Text } from "react-native";

import { layOut } from "../../testing/phone";
import { agent, studioPhone } from "../../worktrees/screenTesting";
import { answer, refusal } from "../../worktrees/testing";
import type { ComposerHandle, ComposerProps } from "./contract";

export const said = (id: string, text: string, more: object = {}) => ({ id, role: "user", startedAt: "2027-01-01T10:00:00Z", source: "typed", parts: [{ kind: "text", text }], ...more });
export const answered = (id: string, parts: readonly object[], more: object = {}) => ({ id, role: "assistant", startedAt: "2027-01-01T10:00:01Z", endedAt: "2027-01-01T10:01:13Z", parts, ...more });
export const words = (text: string, more: object = {}) => ({ kind: "text", text, ...more });
export const tool = (name: string, more: object = {}) => ({ kind: "tool", name, summary: "", input: "", output: "", status: "completed", ...more });
export const PICTURE = "iVBORw0KGgo=";

export type ChatWorld = {
  turns: readonly object[];
  page: Record<string, unknown>;
  /** Older pages by the offset that asks for them. */
  older: Record<string, Record<string, unknown>>;
  refuse: string | null;
  capabilities: Record<string, unknown>;
  routes: Record<string, (query: URLSearchParams) => ReturnType<typeof answer> | Promise<ReturnType<typeof answer>>>;
};

export function chatWorld(turns: readonly object[], more: Partial<ChatWorld> = {}) {
  const world: ChatWorld = { turns, page: {}, older: {}, refuse: null, capabilities: {}, routes: {}, ...more };
  const asked: URL[] = [];
  let generation = 1;
  const pageOf = (fields: Record<string, unknown>) => ({ source: "claude-transcript", availability: "native", turns: world.turns, hasMore: false, generation: String(generation), cursor: { streamId: "s", offset: 100 }, ...fields });
  const respond = (path: string) => {
    const url = new URL(path, "http://computer");
    asked.push(url);
    const own = world.routes[url.pathname];
    if (own) return own(url.searchParams);
    if (url.pathname === "/api/v1/capabilities") return answer({ daemonEpoch: "7", referenceHostId: "studio", referenceOwnerId: "owner", capabilities: [], ...world.capabilities });
    if (url.pathname === "/api/v1/reference-chat/one/history") {
      if (world.refuse) return refusal(world.refuse, world.refuse === "NOT_FOUND" ? 404 : 409);
      const offset = url.searchParams.get("cursor");
      return answer(pageOf(offset === null ? world.page : (world.older[offset] ?? {})));
    }
    if (url.pathname === "/api/v1/reference-chat/one/image") return answer({ mediaType: "image/png", contentBase64: PICTURE, thumbnail: url.searchParams.get("thumbnail") === "true" });
    return undefined;
  };
  const routes = new Proxy({}, {
    get: (_, route) => {
      const [method, path = ""] = String(route).split(" ");
      if (method !== "GET") return undefined;
      const known = ["/api/v1/workspace/", "/api/v1/sessions?"].some((start) => path.startsWith(start)) || path === "/api/v1/sessions";
      return known ? undefined : () => respond(path);
    },
  }) as Record<string, () => ReturnType<typeof answer>>;
  return { world, asked, routes, next: () => void (generation += 1), of: (end: string) => asked.filter(({ pathname }) => pathname.endsWith(end)) };
}

/** Opens the chat of a session in the whole app. */
export async function openChat(turns: readonly object[], { session = {}, state, ...more }: Partial<ChatWorld> & { session?: object; state?: string } = {}) {
  const chat = chatWorld(turns, more);
  const { phone, studio } = await studioPhone({ sessions: [agent("one", { providerSession: { id: "p1" }, ...session })], routes: chat.routes, open: "session:one" });
  await phone.settled();
  if (state) await act(async () => studio.say({ type: "agent_state", target: { sessionId: "one", daemonEpoch: "7" }, state, agent: "claude" }));
  await phone.settled();
  if (screen.queryByTestId("transcript")) await layOut("transcript");
  await phone.settled();
  return {
    ...chat,
    phone,
    studio,
    /** The agent wrote: the phone reads again. */
    async write(next: readonly object[], state?: string) {
      chat.world.turns = next;
      chat.next();
      if (state !== undefined) {
        await act(async () => studio.say({ type: "agent_state", target: { sessionId: "one", daemonEpoch: "7" }, state, agent: "claude" }));
      }
      await phone.pass(3_000);
      await phone.settled();
      if (screen.queryByTestId("transcript")) await layOut("transcript");
    },
  };
}

/** The message box of the other half of the chat. */
export const composed: { props: ComposerProps | null; readonly calls: [string, unknown][] } = { props: null, calls: [] };
export function FakeComposer({ ref, ...props }: ComposerProps & { ref?: Ref<ComposerHandle> }) {
  composed.props = props;
  useImperativeHandle(ref, () => ({
    quote: (quote) => void composed.calls.push(["quote", quote]),
    suggest: (text) => void composed.calls.push(["suggest", text]),
    send: (text) => void composed.calls.push(["send", text]),
  }));
  return <Text testID="composer">composer</Text>;
}

/** The files of the phone in memory, as expo-file-system shows them. */
export const disk = new Map<string, Uint8Array>();
export function fakeFiles() {
  const join = (parts: readonly unknown[]) => parts.map((part) => (typeof part === "string" ? part : (part as { uri: string }).uri)).join("/");
  class File {
    readonly uri: string;
    constructor(...parts: unknown[]) {
      this.uri = join(parts);
    }
    get exists() {
      return disk.has(this.uri);
    }
    get modificationTime() {
      return Date.now() + [...disk.keys()].indexOf(this.uri);
    }
    bytes = async () => disk.get(this.uri)!;
    write(content: Uint8Array | string) {
      disk.delete(this.uri);
      disk.set(this.uri, typeof content === "string" ? Buffer.from(content) : content);
    }
    delete = () => void disk.delete(this.uri);
  }
  class Directory {
    readonly uri: string;
    constructor(...parts: unknown[]) {
      this.uri = join(parts);
    }
    private inside = () => [...disk.keys()].filter((uri) => uri.startsWith(`${this.uri}/`));
    get exists() {
      return this.inside().length > 0;
    }
    create() {}
    list = () => this.inside().map((uri) => new File(uri));
    delete = () => this.inside().forEach((uri) => disk.delete(uri));
  }
  return { File, Directory, Paths: { cache: "cache:" } };
}

/** AES-GCM as expo-crypto offers it, from Node. */
export function fakeCrypto() {
  class AESEncryptionKey {
    constructor(readonly raw: Buffer) {}
    static generate = async () => new AESEncryptionKey(randomBytes(32));
    static import = async (text: string) => new AESEncryptionKey(Buffer.from(text, "base64"));
    encoded = async () => this.raw.toString("base64");
  }
  const sealed = (bytes: Uint8Array) => ({ bytes, combined: async () => bytes });
  return {
    randomUUID,
    AESEncryptionKey,
    AESSealedData: { fromCombined: sealed },
    CryptoDigestAlgorithm: { SHA256: "SHA-256" },
    digestStringAsync: async (_: string, text: string) => createHash("sha256").update(text).digest("hex"),
    async aesEncryptAsync(plain: Uint8Array, { raw }: AESEncryptionKey) {
      const iv = randomBytes(12);
      const cipher = createCipheriv("aes-256-gcm", raw, iv);
      return sealed(Buffer.concat([iv, cipher.update(plain), cipher.final(), cipher.getAuthTag()]));
    },
    async aesDecryptAsync({ bytes }: { bytes: Uint8Array }, { raw }: AESEncryptionKey) {
      const decipher = createDecipheriv("aes-256-gcm", raw, bytes.subarray(0, 12));
      decipher.setAuthTag(bytes.subarray(-16));
      return new Uint8Array(Buffer.concat([decipher.update(bytes.subarray(12, -16)), decipher.final()]));
    },
  };
}
