/**
 * Ranged reads of POST /api/v1/workspace/worktree-file-read and capability-token HTTP Range
 * media streams on /api/v1/workspace/worktree-file-stream-open + /worktree-file-stream/{token}.
 */
import { FILE_PREVIEW_LIMITS, isStreamableRemoteMediaPath } from "../lib/filePreviewTypes";
import { ASSET_LIMITS, fromBase64, type ReadAsset } from "../lib/previewAssets";

export { isStreamableRemoteMediaPath };

export const WORKTREE_FILE_STREAM_OPEN_ROUTE = "/api/v1/workspace/worktree-file-stream-open";
export const WORKTREE_FILE_STREAM_PREFIX = "/api/v1/workspace/worktree-file-stream/";
/** Raw binary Range chunk size when a PWA pulls streamable media over an E2E tunnel. */
export const PWA_STREAM_CHUNK_BYTES = 1024 * 1024;
/** Maximum inline Blob size buffered in JS RAM for a plain browser (PWA) over Relay E2E. */
export const PWA_RELAY_INLINE_MEDIA_MAX_BYTES = 64 * 1024 * 1024;
/** Maximum Blob download size in plain browsers without streaming `showSaveFilePicker`. */
export const PWA_RELAY_BLOB_DOWNLOAD_MAX_BYTES = 256 * 1024 * 1024;

export type FileReadResponse = { readonly status: number; readonly body: string };

export type FileReadSendOptions = {
  readonly signal?: AbortSignal;
  readonly machineId?: string | null;
};

/** One POST to the file-read route of the computer the session runs on; null when unreachable. */
export type FileReadSend = (body: string, options?: FileReadSendOptions) => Promise<FileReadResponse | null>;

/** Mirrors the host's ceilings: images as on the desktop, other binaries as its remote files. */
export const REMOTE_BINARY_LIMITS = {
  image: FILE_PREVIEW_LIMITS.imageMaxBytes,
  other: 8 * 1024 * 1024,
} as const;

export type BinaryKind = "image" | "audio" | "video" | "pdf" | "asset";

export type FileRead = {
  readonly relPath: string;
  readonly text: string;
  readonly language: string | null;
  readonly line: number | null;
  readonly kind: BinaryKind | null;
  readonly mediaType: string | null;
  readonly size: number | null;
  /** The whole file of a binary kind, assembled from every chunk. */
  readonly bytes: Uint8Array | null;
};

export type FileReadOutcome =
  | { readonly ok: true; readonly file: FileRead }
  | { readonly ok: false; readonly response: FileReadResponse | null };

type Chunk = Omit<FileRead, "bytes"> & {
  readonly data: Uint8Array | null;
  readonly offset: number;
  readonly eof: boolean;
  readonly version: string | null;
};

export function errorCode(body: string): string | null {
  try {
    const parsed = JSON.parse(body) as { error?: { code?: unknown }; code?: unknown } | null;
    const code = parsed?.error?.code ?? parsed?.code;
    return typeof code === "string" && code ? code : null;
  } catch (error) {
    if (error instanceof SyntaxError) return null;
    throw error;
  }
}

function parseChunk(body: string): Chunk | null {
  let value: Record<string, unknown> | null;
  try {
    value = JSON.parse(body) as Record<string, unknown> | null;
  } catch (error) {
    if (error instanceof SyntaxError) return null;
    throw error;
  }
  if (!value || typeof value.relPath !== "string" || typeof value.text !== "string") return null;
  const kind =
    value.kind === "image" || value.kind === "audio" || value.kind === "video" || value.kind === "pdf" || value.kind === "asset"
      ? value.kind
      : null;
  if (kind && typeof value.dataBase64 !== "string") return null;
  return {
    relPath: value.relPath,
    text: value.text,
    language: typeof value.language === "string" ? value.language : null,
    line: typeof value.line === "number" && value.line > 0 ? value.line : null,
    kind,
    mediaType: typeof value.mediaType === "string" ? value.mediaType : null,
    size: typeof value.size === "number" ? value.size : null,
    data: kind ? fromBase64(value.dataBase64 as string) : null,
    offset: typeof value.offset === "number" ? value.offset : 0,
    eof: value.eof !== false,
    version: typeof value.version === "string" ? value.version : null,
  };
}

/** A refusal the client detects itself, in the shape the host would answer. */
function refused(status: number, code: string): FileReadOutcome {
  return { ok: false, response: { status, body: JSON.stringify({ error: { code } }) } };
}

/** Max concurrent ranged chunk requests once total size and chunk stride are known. */
export const REMOTE_FILE_READ_CONCURRENCY = 8;

export type ReadWholeFileOptions = FileReadSendOptions & {
  readonly onProgress?: (loaded: number, total: number) => void;
};

/** Returns null for an unreadable payload. */
export async function readWholeFile(
  send: FileReadSend,
  request: Readonly<Record<string, unknown>>,
  { signal, machineId, onProgress }: ReadWholeFileOptions,
): Promise<FileReadOutcome | null> {
  const post = async (body: Readonly<Record<string, unknown>>, reqSignal: AbortSignal | undefined = signal) => {
    reqSignal?.throwIfAborted();
    const response = await send(JSON.stringify(body), { signal: reqSignal, machineId });
    reqSignal?.throwIfAborted();
    return response;
  };
  let response = await post({ ...request, includeBinary: true });
  // A computer without `worktreeFileReadV2` rejects the fields it does not know.
  if (response?.status === 400 && errorCode(response.body) === "INVALID_REQUEST" && !request.assetRefs) {
    const { registryId: _registryId, ...plain } = request;
    response = await post(plain);
  }
  if (!response || response.status !== 200) return { ok: false, response };
  const first = parseChunk(response.body);
  if (!first) return null;
  const { data, offset: _offset, eof, version, ...meta } = first;
  if (!data) return { ok: true, file: { ...meta, bytes: null } };

  const ceiling = first.kind === "image" ? REMOTE_BINARY_LIMITS.image : REMOTE_BINARY_LIMITS.other;
  const size = first.size ?? data.length;
  if (size > ceiling) return refused(413, "FILE_TOO_LARGE");
  if (eof) return { ok: true, file: { ...meta, bytes: data } };
  if (!version || data.length > size) return null;

  const bytes = new Uint8Array(size);
  bytes.set(data);
  let loaded = data.length;
  onProgress?.(loaded, size);

  // Pipeline remaining chunks with bounded concurrency when total size and stride are known.
  const chunkSize = data.length;
  let serialFallbackOffset: number | null = null;
  if (first.size !== null && chunkSize > 0 && loaded < size) {
    const offsets: number[] = [];
    for (let off = loaded; off < size; off += chunkSize) {
      offsets.push(off);
    }

    if (offsets.length > 1) {
      const pipelineController = new AbortController();
      const onCallerAbort = () => pipelineController.abort(signal?.reason);
      if (signal) {
        if (signal.aborted) {
          signal.throwIfAborted();
        }
        signal.addEventListener("abort", onCallerAbort, { once: true });
      }

      type PipelineTerminal =
        | { readonly kind: "outcome"; readonly value: FileReadOutcome | null }
        | { readonly kind: "short" };
      // Per-slot received byte count so we can safely recover a contiguous prefix on short non-EOF chunks.
      const receivedLens = new Int32Array(offsets.length).fill(-1);
      const state: {
        firstTerminal: PipelineTerminal | null;
        workerError: unknown;
        cursor: number;
      } = { firstTerminal: null, workerError: null, cursor: 0 };

      const worker = async () => {
        while (state.firstTerminal === null && state.workerError === null && !pipelineController.signal.aborted) {
          const slot = state.cursor++;
          if (slot >= offsets.length) return;
          const expectedOffset = offsets[slot]!;
          const expectedLen = Math.min(chunkSize, size - expectedOffset);
          let next: FileReadResponse | null;
          try {
            next = await post(
              { ...request, includeBinary: true, offset: expectedOffset, version },
              pipelineController.signal,
            );
          } catch (err) {
            if (signal?.aborted) {
              if (state.workerError === null) state.workerError = err;
              return;
            }
            if (pipelineController.signal.aborted) return;
            if (state.workerError === null) {
              state.workerError = err;
              pipelineController.abort();
            }
            return;
          }
          if (state.firstTerminal !== null || state.workerError !== null || pipelineController.signal.aborted) return;
          if (!next || next.status !== 200) {
            state.firstTerminal = { kind: "outcome", value: { ok: false, response: next } };
            pipelineController.abort();
            return;
          }
          const chunk = parseChunk(next.body);
          if (!chunk?.data) {
            state.firstTerminal = { kind: "outcome", value: null };
            pipelineController.abort();
            return;
          }
          if (chunk.version !== version || chunk.size !== size) {
            state.firstTerminal = { kind: "outcome", value: refused(409, "FILE_CHANGED") };
            pipelineController.abort();
            return;
          }
          if (chunk.offset !== expectedOffset || expectedOffset + chunk.data.length > size) {
            state.firstTerminal = { kind: "outcome", value: null };
            pipelineController.abort();
            return;
          }
          if (chunk.data.length === 0 && !chunk.eof) {
            state.firstTerminal = { kind: "outcome", value: null };
            pipelineController.abort();
            return;
          }
          bytes.set(chunk.data, expectedOffset);
          receivedLens[slot] = chunk.data.length;
          if (chunk.data.length < expectedLen) {
            if (chunk.eof) {
              state.firstTerminal = { kind: "outcome", value: refused(409, "FILE_CHANGED") };
            } else {
              // Server returned a shorter non-EOF chunk than chunk 0's stride: fall back to serial from the first gap.
              state.firstTerminal = { kind: "short" };
            }
            pipelineController.abort();
            return;
          }
          loaded += chunk.data.length;
          onProgress?.(Math.min(loaded, size), size);
        }
      };

      try {
        const poolSize = Math.min(REMOTE_FILE_READ_CONCURRENCY, offsets.length);
        await Promise.all(Array.from({ length: poolSize }, worker));
      } finally {
        signal?.removeEventListener("abort", onCallerAbort);
      }

      if (signal?.aborted) signal.throwIfAborted();
      if (state.workerError !== null) throw state.workerError;
      if (state.firstTerminal !== null) {
        if (state.firstTerminal.kind === "outcome") return state.firstTerminal.value;
        // Recompute contiguous filled prefix from chunk 0 onward for serial fallback.
        let contiguous = chunkSize;
        for (let i = 0; i < offsets.length; i++) {
          const got = receivedLens[i]!;
          if (got < 0) break;
          contiguous += got;
          const expectedLen = Math.min(chunkSize, size - offsets[i]!);
          if (got < expectedLen) break;
        }
        serialFallbackOffset = contiguous;
      } else {
        if (loaded !== size) return refused(409, "FILE_CHANGED");
        return { ok: true, file: { ...meta, bytes } };
      }
    }
  }

  // Serial path: single remaining chunk, unknown size, or fallback after a short non-EOF chunk.
  let serialLoaded = serialFallbackOffset ?? loaded;
  let done = serialLoaded >= size;
  let firstSerialIter = serialFallbackOffset === null;
  while (!done) {
    if (!firstSerialIter) onProgress?.(serialLoaded, size);
    firstSerialIter = false;
    const next = await post({ ...request, includeBinary: true, offset: serialLoaded, version });
    if (!next || next.status !== 200) return { ok: false, response: next };
    const chunk = parseChunk(next.body);
    if (!chunk?.data) return null;
    if (chunk.version !== version || chunk.size !== size) return refused(409, "FILE_CHANGED");
    if (chunk.offset !== serialLoaded || serialLoaded + chunk.data.length > size) return null;
    if (chunk.data.length === 0 && !chunk.eof) return null;
    bytes.set(chunk.data, serialLoaded);
    serialLoaded += chunk.data.length;
    done = chunk.eof;
  }
  if (serialLoaded !== size) return refused(409, "FILE_CHANGED");
  return { ok: true, file: { ...meta, bytes } };
}

/** Assets of the document `request` names, read through the same ranged route. */
export function remoteAssetReader(
  send: FileReadSend,
  request: Readonly<Record<string, unknown>>,
  machineId: string | null | undefined,
): ReadAsset {
  return async (chain, signal) => {
    const outcome = await readWholeFile(send, { ...request, assetRefs: chain }, { signal, machineId });
    if (outcome?.ok && outcome.file.bytes && outcome.file.mediaType) {
      if (outcome.file.bytes.length > ASSET_LIMITS.fileBytes) throw new Error("file is too large");
      return { mediaType: outcome.file.mediaType, bytes: outcome.file.bytes };
    }
    const response = outcome && !outcome.ok ? outcome.response : null;
    throw new Error((response && errorCode(response.body)) ?? "unavailable");
  };
}

export type OpenedWorktreeMediaStream = {
  readonly streamToken: string;
  readonly relPath: string;
  readonly kind: BinaryKind;
  readonly mediaType: string;
  readonly size: number;
  readonly version: string;
};

export type OpenStreamOutcome =
  | { readonly ok: true; readonly stream: OpenedWorktreeMediaStream }
  | { readonly ok: false; readonly unsupported: boolean; readonly response: FileReadResponse | null };

export function parseOpenedStream(body: string): OpenedWorktreeMediaStream | null {
  let value: Record<string, unknown> | null;
  try {
    value = JSON.parse(body) as Record<string, unknown> | null;
  } catch (error) {
    if (error instanceof SyntaxError) return null;
    throw error;
  }
  if (
    !value ||
    typeof value.streamToken !== "string" ||
    !value.streamToken ||
    typeof value.relPath !== "string" ||
    typeof value.mediaType !== "string" ||
    typeof value.size !== "number" ||
    !Number.isSafeInteger(value.size) ||
    value.size < 0
  ) {
    return null;
  }
  const kind =
    value.kind === "image" || value.kind === "audio" || value.kind === "video" || value.kind === "pdf"
      ? value.kind
      : null;
  if (!kind) return null;
  return {
    streamToken: value.streamToken,
    relPath: value.relPath,
    kind,
    mediaType: value.mediaType,
    size: value.size,
    version: typeof value.version === "string" ? value.version : "",
  };
}

/**
 * Opens an unbounded capability-token HTTP Range stream on the paired host. Returns
 * `unsupported: true` when talking to an older host that predates `worktreeFileStreamV1`.
 */
export async function openWorktreeFileStream(
  sendOpen: FileReadSend,
  request: Readonly<Record<string, unknown>>,
  options: FileReadSendOptions,
): Promise<OpenStreamOutcome> {
  options.signal?.throwIfAborted();
  const response = await sendOpen(JSON.stringify(request), options);
  // Parse a 200 streamToken BEFORE checking abort so callers that closed while open was in flight
  // can immediately DELETE the opened stream token instead of leaking a server FD until idle TTL.
  if (response?.status === 200) {
    const parsed = parseOpenedStream(response.body);
    if (parsed) return { ok: true, stream: parsed };
  }
  options.signal?.throwIfAborted();
  if (!response) return { ok: false, unsupported: false, response: null };
  if (response.status === 404 || response.status === 405) {
    const code = errorCode(response.body);
    // Older hosts return route-level 404/405 with empty body or generic NOT_FOUND / METHOD_NOT_ALLOWED.
    // Hosts that implement worktreeFileStreamV1 return typed FILE_NOT_FOUND / SESSION_NOT_FOUND / WORKTREE_NOT_FOUND.
    if (!code || code === "NOT_FOUND" || code === "METHOD_NOT_ALLOWED") {
      return { ok: false, unsupported: true, response };
    }
  }
  if (response.status !== 200) {
    return { ok: false, unsupported: false, response };
  }
  return { ok: false, unsupported: false, response: null };
}

export type StreamRangeResponse = {
  readonly status: number;
  readonly body: Uint8Array;
};

export type FetchStreamRangeFn = (
  streamToken: string,
  rangeHeader: string,
  options?: FileReadSendOptions,
) => Promise<StreamRangeResponse | null>;

export type PipeRawStreamOptions = ReadWholeFileOptions & {
  readonly onChunk: (chunk: Uint8Array) => Promise<void> | void;
};

/**
 * Streams raw binary Range chunks from `/api/v1/workspace/worktree-file-stream/{token}` to an
 * incremental consumer (`onChunk`) with O(chunk) memory usage.
 */
export async function pipeRawStreamRanges(
  fetchRange: FetchStreamRangeFn,
  stream: OpenedWorktreeMediaStream,
  { signal, machineId, onProgress, onChunk }: PipeRawStreamOptions,
): Promise<boolean> {
  if (!Number.isSafeInteger(stream.size) || stream.size < 0) return false;
  if (stream.size === 0) {
    onProgress?.(0, 0);
    return true;
  }
  let offset = 0;
  while (offset < stream.size) {
    signal?.throwIfAborted();
    onProgress?.(offset, stream.size);
    const end = Math.min(stream.size - 1, offset + PWA_STREAM_CHUNK_BYTES - 1);
    const res = await fetchRange(stream.streamToken, `bytes=${offset}-${end}`, {
      signal,
      machineId,
    });
    signal?.throwIfAborted();
    if (!res || (res.status !== 200 && res.status !== 206) || res.body.length === 0) {
      return false;
    }
    // A 200 OK for a non-zero offset means an intermediary ignored the Range header and sent from byte 0.
    if (res.status === 200 && offset > 0) return false;
    const take = Math.min(res.body.length, stream.size - offset);
    const slice = take === res.body.length ? res.body : res.body.subarray(0, take);
    await onChunk(slice);
    offset += take;
    if (res.status === 200 && offset < stream.size) return false;
  }
  onProgress?.(stream.size, stream.size);
  return true;
}

/**
 * Reads raw binary Range chunks into an array of chunk slices (avoiding a single monolithic
 * `new Uint8Array(stream.size)` upfront allocation before creating a `Blob`).
 */
export async function readRawStreamChunks(
  fetchRange: FetchStreamRangeFn,
  stream: OpenedWorktreeMediaStream,
  options: ReadWholeFileOptions,
): Promise<Uint8Array[] | null> {
  const chunks: Uint8Array[] = [];
  const ok = await pipeRawStreamRanges(fetchRange, stream, {
    ...options,
    onChunk: (chunk) => {
      chunks.push(chunk);
    },
  });
  return ok ? chunks : null;
}

/**
 * Reads raw binary Range chunks from `/api/v1/workspace/worktree-file-stream/{token}` with no
 * base64 overhead (used by web/PWA clients over Relay E2E when no loopback proxy is available).
 */
export async function readRawStreamRanges(
  fetchRange: FetchStreamRangeFn,
  stream: OpenedWorktreeMediaStream,
  options: ReadWholeFileOptions,
): Promise<Uint8Array | null> {
  const chunks = await readRawStreamChunks(fetchRange, stream, options);
  if (!chunks) return null;
  if (chunks.length === 0) return new Uint8Array(0);
  if (chunks.length === 1) return chunks[0]!;
  const out = new Uint8Array(stream.size);
  let offset = 0;
  for (const chunk of chunks) {
    out.set(chunk, offset);
    offset += chunk.length;
  }
  return out;
}
