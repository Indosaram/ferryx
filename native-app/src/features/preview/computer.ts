// The computer a screen works with: its connection, and plain requests over it.
import { useEffect, useMemo, useRef, useState } from "react";

import { useConnection, useEngine, useLinkState } from "../../connection/ConnectionProvider";
import type { Link } from "../../connection/link";
import type { LiveConnection, RequestOptions, ResponseLike, Target } from "../../connection/types";
import { type ProxyRoute, proxyRouteTo } from "./proxyRoute";

export type Send = (path: string, init?: RequestOptions) => Promise<ResponseLike>;

export type Computer = Readonly<{
  target: Target;
  link: Link | null;
  /** Null while there is no connection; it changes with every new one. */
  live: LiveConnection | null;
  send: Send;
  /** A new route for a loopback proxy, which dials the computer by itself. */
  proxyRoute: (signal: AbortSignal) => Promise<ProxyRoute>;
}>;

/** The first connection of a link, or a rejection when the signal says nobody waits any more. */
export function connected(link: Link, signal?: AbortSignal): Promise<LiveConnection> {
  const now = link.connection();
  if (now) return Promise.resolve(now);
  return new Promise((resolve, reject) => {
    const settle = (act: () => void) => {
      stop();
      signal?.removeEventListener("abort", abandon);
      act();
    };
    const abandon = () => settle(() => reject(signal?.reason ?? new Error("aborted")));
    const stop = link.subscribe(() => {
      const live = link.connection();
      if (live) settle(() => resolve(live));
    });
    if (signal?.aborted) abandon();
    else signal?.addEventListener("abort", abandon, { once: true });
  });
}

/** The connection to `target`, held while the screen is open. */
export function useComputer(target: Target): Computer {
  const engine = useEngine();
  const link = useConnection(target);
  useLinkState(link);
  const live = link?.connection() ?? null;
  const holder = useRef({ link, target });
  holder.current = { link, target };
  const [waiting] = useState(() => new Set<(link: Link) => void>());
  useEffect(() => {
    if (!link) return;
    for (const go of waiting) go(link);
    waiting.clear();
  }, [link, waiting]);

  const calls = useMemo(() => {
    /** The link exists from the first effect on; a request made before waits for it. */
    const linked = (signal?: AbortSignal) => {
      if (signal?.aborted) return Promise.reject(signal.reason ?? new Error("aborted"));
      if (holder.current.link) return Promise.resolve(holder.current.link);
      return new Promise<Link>((resolve, reject) => {
        const finish = (link: Link) => {
          signal?.removeEventListener("abort", abandon);
          resolve(link);
        };
        const abandon = () => {
          waiting.delete(finish);
          reject(signal?.reason ?? new Error("aborted"));
        };
        waiting.add(finish);
        signal?.addEventListener("abort", abandon, { once: true });
      });
    };
    const open = async (signal?: AbortSignal) => connected(await linked(signal), signal);
    return {
      send: (async (path, init) => (await open(init?.signal)).fetch(path, init)) satisfies Send,
      async proxyRoute(signal: AbortSignal) {
        const { route } = await open(signal);
        return proxyRouteTo({ fetch: (url, init) => fetch(url, init), session: () => engine.access.session() }, holder.current.target, route, signal);
      },
    };
  }, [engine, waiting]);
  return { target, link, live, ...calls };
}

export const textOf = (body: Uint8Array): string => new TextDecoder().decode(body);
