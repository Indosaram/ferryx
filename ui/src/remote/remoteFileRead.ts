/**
 * Ranged reads of POST /api/v1/workspace/worktree-file-read: a binary file arrives in bounded
 * chunks that all carry the version of the first one.
 */
import { FILE_PREVIEW_LIMITS } from "../lib/filePreviewTypes";
import { ASSET_LIMITS, fromBase64, type ReadAsset } from "../lib/previewAssets";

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
