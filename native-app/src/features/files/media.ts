// Large files play and open by ranges: the computer opens a stream, and the Rust core serves it to the
// viewer on 127.0.0.1 behind a secret address.
import type { Computer, Send } from "../preview/computer";
import type { ProxyRoute } from "../preview/proxyRoute";
import { type OpenedStream, WORKTREE_FILE_STREAM_PREFIX } from "./reference";

export interface MediaCore {
  startMediaStream(route: ProxyRoute, streamToken: string, options?: { signal: AbortSignal }): Promise<{ streamId: string; url: string }>;
  stopMediaStream(streamId: string): Promise<unknown>;
}

/** The library is loaded with the first large file, as Jest and a failed start have none. */
export function rustMedia(): MediaCore {
  const { bindings } = require("../../../modules/ferryx-core/src") as typeof import("../../../modules/ferryx-core/src");
  return bindings;
}

export type OpenedMedia = { url: string; close: () => Promise<void> };

/** Tells the computer that nobody reads the stream any more. It also forgets it by itself in time. */
export async function closeStream(send: Send, { streamToken }: OpenedStream): Promise<void> {
  await send(`${WORKTREE_FILE_STREAM_PREFIX}${encodeURIComponent(streamToken)}`, { method: "DELETE" }).catch((error: unknown) => {
    console.warn("the computer could not be told to close a stream", error);
  });
}

export async function openMedia({ send, proxyRoute }: Pick<Computer, "send" | "proxyRoute">, core: MediaCore, stream: OpenedStream, signal: AbortSignal): Promise<OpenedMedia> {
  const route = await proxyRoute(signal);
  const { streamId, url } = await core.startMediaStream(route, stream.streamToken, { signal });
  const close = async () => {
    try {
      await core.stopMediaStream(streamId);
    } finally {
      await closeStream(send, stream);
    }
  };
  if (signal.aborted) {
    await close();
    signal.throwIfAborted();
  }
  return { url, close };
}
