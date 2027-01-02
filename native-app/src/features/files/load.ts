import type { Computer } from "../preview/computer";
import { textOf } from "../preview/computer";
import { broken, type Failure, failureOf, unreachable } from "./failures";
import { closeStream, type MediaCore, openMedia } from "./media";
import type { PageDocument, PageSource } from "./protocol";
import { readStream } from "./ranges";
import { type BinaryKind, type FileRead, type FileReadSend, isStreamableRemoteMediaPath, type OpenedStream, openWorktreeFileStream, readWholeFile, toBase64, WORKTREE_FILE_STREAM_OPEN_ROUTE } from "./reference";

const READ_ROUTE = "/api/v1/workspace/worktree-file-read";
/** Without a proxy, a stream this small is read into the viewer; a larger one is offered as a download. */
export const INLINE_BYTES = 16 * 1024 * 1024;

/** Whose files are read: those a session showed or those of a worktree. */
export type FilePlace = Readonly<{ sessionId: string; registryId?: string } | { worktreeId: string }>;
export type FileRequest = Readonly<Record<string, unknown>>;

export const requestFor = (place: FilePlace, path: string): FileRequest => ({ ...place, path });

/** The reading part of the shared protocol speaks in text; the connection speaks in bytes. */
export const sender = (send: Computer["send"], route = READ_ROUTE): FileReadSend => async (body, options) => {
  const answer = await send(route, { method: "POST", headers: { "Content-Type": "application/json" }, body, signal: options?.signal });
  return { status: answer.status, body: textOf(answer.body) };
};

export type Opened = Readonly<{
  path: string;
  line: number | null;
  document: PageDocument;
  /** The proxy's address, which the page needs as its own origin to read from it. */
  origin: string | null;
  size: number | null;
  stream: OpenedStream | null;
  /** Ends what keeps the file open. */
  close: () => Promise<void>;
}>;

export type Outcome = Readonly<
  | { kind: "opened"; file: Opened }
  | { kind: "empty"; path: string }
  /** Cannot be read by ranges here: only a download shows it. */
  | { kind: "large"; stream: OpenedStream }
  | { kind: "failed"; failure: Failure }
>;

export type LoadPorts = Pick<Computer, "send" | "proxyRoute"> & { core: () => MediaCore };
export type LoadOptions = Readonly<{ signal: AbortSignal; line?: number; onProgress: (percent: number) => void }>;

const nothing = async () => {};
const nameOf = (path: string) => path.split(/[\\/]/).pop() || path;
const extensionOf = (path: string) => /\.([^.]+)$/.exec(nameOf(path))?.[1]?.toLowerCase() ?? "";

function textDocument(path: string, { text, language, line }: FileRead): PageDocument {
  const name = nameOf(path);
  // A link to a line wants the source, where lines are.
  const source: PageDocument = { kind: "text", text, name, language, line };
  if (line !== null) return source;
  switch (extensionOf(path)) {
    case "md":
    case "markdown":
    case "mdx":
      return { kind: "markdown", text };
    case "html":
    case "htm":
      return { kind: "html", text };
    case "csv":
    case "tsv":
      return { kind: "csv", text, name };
    case "ipynb":
      return { kind: "notebook", text };
    default:
      return source;
  }
}

function binaryDocument(kind: BinaryKind, name: string, source: PageSource): PageDocument | null {
  switch (kind) {
    case "image":
    case "audio":
    case "video":
      return { kind, source, name };
    case "pdf":
      return { kind, source };
    case "asset":
      return null;
  }
}

export async function loadFile(ports: LoadPorts, request: FileRequest & { path: string }, options: LoadOptions): Promise<Outcome> {
  try {
    if (isStreamableRemoteMediaPath(request.path)) {
      const streamed = await loadStream(ports, request, options);
      if (streamed) return streamed;
    }
    return await loadWhole(ports, request, options);
  } catch (error) {
    options.signal.throwIfAborted();
    return { kind: "failed", failure: unreachable(error) };
  }
}

/** Null when the computer's Ferryx is older than streams. */
async function loadStream(ports: LoadPorts, request: FileRequest, { signal, onProgress }: LoadOptions): Promise<Outcome | null> {
  const outcome = await openWorktreeFileStream(sender(ports.send, WORKTREE_FILE_STREAM_OPEN_ROUTE), request, { signal });
  if (!outcome.ok) return outcome.unsupported ? null : { kind: "failed", failure: failureOf(outcome.response) };
  const { stream } = outcome;
  if (stream.kind === "asset") return { kind: "large", stream };
  const opened = (source: PageSource, origin: string | null, close: () => Promise<void>): Outcome => {
    const document = binaryDocument(stream.kind, nameOf(stream.relPath), source);
    return document ? { kind: "opened", file: { path: stream.relPath, line: null, document, origin, size: stream.size, stream, close } } : { kind: "large", stream };
  };
  try {
    const media = await openMedia(ports, ports.core(), stream, signal);
    return opened({ url: media.url }, `${new URL(media.url).origin}/`, media.close);
  } catch (error) {
    if (signal.aborted) {
      await closeStream(ports.send, stream);
      signal.throwIfAborted();
    }
    console.warn("no loopback stream for this file", error);
  }
  if (stream.size > INLINE_BYTES) return { kind: "large", stream };
  let bytes: Uint8Array | null;
  try {
    bytes = await readStream(ports.send, stream, { signal, onProgress });
  } finally {
    await closeStream(ports.send, stream);
  }
  if (!bytes) return { kind: "failed", failure: broken("the stream ended early") };
  return opened({ base64: toBase64(bytes), mediaType: stream.mediaType }, null, nothing);
}

async function loadWhole({ send }: LoadPorts, request: FileRequest & { path: string }, { signal, line, onProgress }: LoadOptions): Promise<Outcome> {
  const outcome = await readWholeFile(sender(send), line === undefined ? request : { ...request, line }, {
    signal,
    onProgress: (loaded, total) => onProgress(Math.floor((loaded / total) * 100)),
  });
  if (!outcome?.ok) return { kind: "failed", failure: failureOf(outcome?.response ?? null) };
  const { file } = outcome;
  const path = file.relPath;
  if (!file.kind || !file.bytes) {
    if (file.text === "") return { kind: "empty", path };
    return { kind: "opened", file: { path, line: file.line, document: textDocument(path, file), origin: null, size: file.text.length, stream: null, close: nothing } };
  }
  if (file.bytes.length === 0) return { kind: "empty", path };
  const document = binaryDocument(file.kind, nameOf(path), { base64: toBase64(file.bytes), mediaType: file.mediaType ?? "application/octet-stream" });
  if (!document) return { kind: "failed", failure: failureOf({ status: 415, body: JSON.stringify({ error: { code: "FILE_BINARY" } }) }) };
  return { kind: "opened", file: { path, line: null, document, origin: null, size: file.bytes.length, stream: null, close: nothing } };
}
