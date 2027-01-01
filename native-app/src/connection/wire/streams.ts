import type { TunnelTransport } from "../../../../packages/remote-core/src/tunnel";

import { ConnectionError } from "../faults";
import type { DirectRoute } from "./routed";
import type { OpenedTransport } from "./tunnels";

/**
 * A direct path made of separate streams: one shared by the requests, opened again when it ended,
 * and one for each socket. The path is over when a new stream cannot be opened.
 */
export function directRouteOver(
  route: DirectRoute["route"],
  first: OpenedTransport,
  openStream: () => Promise<OpenedTransport>,
): DirectRoute {
  let http: OpenedTransport | null = first;
  let opening: Promise<OpenedTransport> | null = null;
  let over = false;
  const streams = new Set<OpenedTransport>([first]);
  let end!: (reason: string) => void;
  const closed = new Promise<string>((resolve) => {
    end = resolve;
  });

  function close(reason = "closed"): void {
    if (over) return;
    over = true;
    for (const stream of streams) stream.close();
    streams.clear();
    end(reason);
  }

  async function open(): Promise<OpenedTransport> {
    const stream = await openStream().catch((error: unknown) => {
      close("channel_closed");
      throw error;
    });
    if (over) {
      stream.close();
      throw new ConnectionError("CONNECTION_CLOSED", "the direct path was closed");
    }
    for (const known of streams) if (known.transport.isClosed) streams.delete(known);
    streams.add(stream);
    return stream;
  }

  const shared = (): Promise<OpenedTransport> => {
    if (http && !http.transport.isClosed) return Promise.resolve(http);
    opening ??= open()
      .then((stream) => (http = stream))
      .finally(() => {
        opening = null;
      });
    return opening;
  };

  const transport: TunnelTransport = {
    fetchLike: async (path, init) => (await shared()).transport.fetchLike(path, init),
    openWebSocket,
    close: () => close(),
    get isClosed() {
      return over;
    },
  };

  async function openWebSocket(path: string, headers?: Record<string, string>) {
    const stream = await open();
    try {
      return await stream.transport.openWebSocket(path, headers);
    } catch (error) {
      stream.close();
      streams.delete(stream);
      throw error;
    }
  }

  return { route, transport, openWebSocket, closed, close: () => close() };
}
