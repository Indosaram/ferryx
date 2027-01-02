import type { Link } from "../../connection/link";
import type { LiveConnection, SocketLike } from "../../connection/types";

export type Json = Readonly<Record<string, unknown>>;
export type Tap = {
  /** A control message, before the terminal's socket handles it. */
  heard(message: Json): void;
  sent(message: Json): void;
  /** Why the computer did not open a socket. */
  refused(error: unknown): void;
};

export function parseJson(text: string): Json | null {
  try {
    const value: unknown = JSON.parse(text);
    return typeof value === "object" && value !== null && !Array.isArray(value) ? (value as Json) : null;
  } catch {
    return null;
  }
}

/** Screens are by far the largest messages, and the host writes their type first. */
export const isGrid = (data: string) => data.startsWith('{"type":"grid');

/**
 * `link` with an ear on the sockets opened through it. The socket of a terminal keeps to itself what
 * a screen needs to know: the generation of a paired computer, who holds a terminal, and which input
 * is still on its way.
 */
export function tapped(link: Link, tap: Tap): Link {
  const wrapped = new WeakMap<LiveConnection, LiveConnection>();
  const real = new WeakMap<LiveConnection, LiveConnection>();

  function wrap(connection: LiveConnection): LiveConnection {
    const known = wrapped.get(connection);
    if (known) return known;
    const own: LiveConnection = {
      get route() {
        return connection.route;
      },
      fetch: (path, init) => connection.fetch(path, init),
      async openSocket(path) {
        tap.refused(null);
        try {
          return listen(await connection.openSocket(path), tap);
        } catch (error) {
          tap.refused(error);
          throw error;
        }
      },
      probe: () => connection.probe(),
      onRoute: (listener) => connection.onRoute(listener),
      closed: connection.closed,
      close: () => connection.close(),
    };
    wrapped.set(connection, own);
    real.set(own, connection);
    return own;
  }

  return {
    ...link,
    connection() {
      const connection = link.connection();
      return connection && wrap(connection);
    },
    suspect: (connection) => link.suspect(real.get(connection) ?? connection),
    refuse: (connection, fault) => link.refuse(real.get(connection) ?? connection, fault),
  };
}

function listen(socket: SocketLike, tap: Tap): SocketLike {
  return {
    get readyState() {
      return socket.readyState;
    },
    send(data) {
      socket.send(data);
      const message = typeof data === "string" && data.startsWith("{") ? parseJson(data) : null;
      if (message) tap.sent(message);
    },
    close: (code, reason) => socket.close(code, reason),
    get onmessage() {
      return socket.onmessage;
    },
    set onmessage(receive) {
      socket.onmessage = receive && ((event) => {
        const { data } = event;
        const message = typeof data === "string" && data.startsWith("{") && !isGrid(data) ? parseJson(data) : null;
        if (message) tap.heard(message);
        receive(event);
      });
    },
    get onclose() {
      return socket.onclose;
    },
    set onclose(receive) {
      socket.onclose = receive;
    },
  };
}
