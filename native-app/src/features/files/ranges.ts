import type { Send } from "../preview/computer";
import { type FetchStreamRange, type OpenedStream, pipeRawStreamRanges, WORKTREE_FILE_STREAM_PREFIX } from "./reference";

export type ReadOptions = Readonly<{ signal: AbortSignal; onProgress: (percent: number) => void }>;

/** Reads an opened stream over the connection of the app, one range after the other. */
export function pipeStream(send: Send, stream: OpenedStream, { signal, onProgress }: ReadOptions, onChunk: (chunk: Uint8Array) => void): Promise<boolean> {
  const fetchRange: FetchStreamRange = (token, range, options) =>
    send(`${WORKTREE_FILE_STREAM_PREFIX}${encodeURIComponent(token)}`, { headers: { Range: range }, signal: options?.signal });
  return pipeRawStreamRanges(fetchRange, stream, {
    signal,
    onProgress: (loaded, total) => total > 0 && onProgress(Math.floor((loaded / total) * 100)),
    onChunk,
  });
}

/** Null when the stream ended before its size. */
export async function readStream(send: Send, stream: OpenedStream, options: ReadOptions): Promise<Uint8Array | null> {
  const bytes = new Uint8Array(stream.size);
  let at = 0;
  const whole = await pipeStream(send, stream, options, (chunk) => {
    bytes.set(chunk, at);
    at += chunk.length;
  });
  return whole ? bytes : null;
}
