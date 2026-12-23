/**
 * Remote Browser screencast subscription lifecycle hook (§4.3, Phase 5)
 *
 * State flow: opening -> ready -> streaming/paused -> closing -> closed
 * Reconnect = new single-use ticket + new subscription; NO mutation auto-replay.
 * Frame buffer cleared on background / host change.
 * Object URLs released on replace and unmount.
 * Stale seq discarded for decode order enforcement.
 */

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { HostEndpoint } from "../state/remoteHostStore";
import { BrowserClient } from "./browserClient";
import type {
  BrowserFrame,
  BrowserHelloMessage,
  BrowserStateMessage,
  BrowserSubscribeOptions,
} from "./browserProtocol";
import type { TunnelWebSocket } from "./attachTunnel";
import { remoteSocketTarget } from "./remoteClient";

export type RemoteBrowserStatus =
  | "opening"
  | "ready"
  | "streaming"
  | "paused"
  | "closing"
  | "closed";

export interface UseRemoteBrowserOptions {
  baseUrl: string;
  browserId: string | null;
  deviceToken: string;
  options?: BrowserSubscribeOptions;
  enabled?: boolean;
  host?: HostEndpoint | null;
  /** Opens the tab's socket instead of dialing `baseUrl`. */
  openSocket?: () => Promise<TunnelWebSocket>;
}

export interface UseRemoteBrowserResult {
  status: RemoteBrowserStatus;
  frame: BrowserFrame | null;
  imageUrl: string | null;
  browserState: BrowserStateMessage | null;
  hello: BrowserHelloMessage | null;
  error: Error | null;
  client: BrowserClient | null;
  /** Active screencast subscription id, needed to claim the driver lease. */
  subscriptionId?: string | null;
  reconnect: () => void;
  sendAck: (streamId: number, seq: number) => void;
  confirmPresented: (streamId: number, seq: number) => void;
}

export function useRemoteBrowser({
  baseUrl,
  browserId,
  deviceToken,
  options,
  enabled = true,
  host = null,
  openSocket,
}: UseRemoteBrowserOptions): UseRemoteBrowserResult {
  const [status, setStatus] = useState<RemoteBrowserStatus>(
    enabled && browserId ? "opening" : "closed",
  );
  const [frame, setFrame] = useState<BrowserFrame | null>(null);
  const [imageUrl, setImageUrl] = useState<string | null>(null);
  const [browserState, setBrowserState] = useState<BrowserStateMessage | null>(null);
  const [hello, setHello] = useState<BrowserHelloMessage | null>(null);
  const [error, setError] = useState<Error | null>(null);
  const [reconnectNonce, setReconnectNonce] = useState(0);

  const clientRef = useRef<BrowserClient | null>(null);
  const [client, setClient] = useState<BrowserClient | null>(null);
  const [subscriptionId, setSubscriptionId] = useState<string | null>(null);
  const currentStreamIdRef = useRef<number | null>(null);
  const lastDecodedSeqRef = useRef<number>(-1);
  const currentUrlRef = useRef<string | null>(null);
  const ackDeadlineTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  const clearAckDeadline = useCallback(() => {
    if (ackDeadlineTimerRef.current !== null) {
      clearTimeout(ackDeadlineTimerRef.current);
      ackDeadlineTimerRef.current = null;
    }
  }, []);

  // Decompose options to prevent infinite useEffect triggers from object identity
  const format = options?.format ?? "jpeg";
  const quality = options?.quality ?? 70;
  const intervalMs = options?.intervalMs;
  const maxEdge = options?.maxEdge;

  const subscribeOptions = useMemo<BrowserSubscribeOptions>(() => {
    const opts: BrowserSubscribeOptions = { format, quality };
    if (intervalMs !== undefined) opts.intervalMs = intervalMs;
    if (maxEdge !== undefined) opts.maxEdge = maxEdge;
    return opts;
  }, [format, quality, intervalMs, maxEdge]);

  const clearFrameBuffer = useCallback(() => {
    clearAckDeadline();
    if (currentUrlRef.current) {
      URL.revokeObjectURL(currentUrlRef.current);
      currentUrlRef.current = null;
    }
    setImageUrl(null);
    setFrame(null);
  }, [clearAckDeadline]);

  const reconnect = useCallback(() => {
    // Tear down current connection immediately
    if (clientRef.current) {
      clientRef.current.close();
      clientRef.current = null;
    }
    setClient(null);
    clearFrameBuffer();
    // Increment reconnect nonce to trigger fresh connection with new ticket and new subscription
    // NO mutation auto-replay is performed
    setReconnectNonce((n) => n + 1);
  }, [clearFrameBuffer]);

  const confirmPresented = useCallback((streamId: number, seq: number) => {
    clearAckDeadline();
    const isHidden = typeof document !== "undefined" && (document.visibilityState === "hidden" || document.hidden);
    if (isHidden) return;
    if (clientRef.current) {
      if (typeof (clientRef.current as unknown as { sendAck?: (s: number, q: number) => void }).sendAck === "function") {
        (clientRef.current as unknown as { sendAck: (s: number, q: number) => void }).sendAck(streamId, seq);
      } else {
        clientRef.current.ackFrame(streamId, seq);
      }
    }
  }, [clearAckDeadline]);

  const sendAck = confirmPresented;

  // Handle background / visibility change: pause active decoding, clear frame buffer, and send pause signal (§4.3, R10)
  useEffect(() => {
    const handleVisibilityChange = () => {
      const isHidden = typeof document !== "undefined" && (document.visibilityState === "hidden" || document.hidden);
      if (isHidden) {
        clearFrameBuffer();
        setStatus((s) => (s === "streaming" ? "paused" : s));
        if (clientRef.current && currentStreamIdRef.current !== null && browserId) {
          try {
            clientRef.current.pause(browserId, currentStreamIdRef.current);
          } catch {
            // Ignored if socket closed
          }
        }
      } else {
        // Returned to visible: cleanly request frame continuation without stranding unacknowledged frames or double-subscribing
        setStatus((s) => (s === "paused" ? "streaming" : s));
        if (clientRef.current && currentStreamIdRef.current !== null && browserId) {
          try {
            clientRef.current.resume(browserId, currentStreamIdRef.current);
          } catch {
            // Ignored if socket closed
          }
        }
      }
    };
    document.addEventListener("visibilitychange", handleVisibilityChange);
    return () => {
      document.removeEventListener("visibilitychange", handleVisibilityChange);
    };
  }, [clearFrameBuffer, browserId]);

  // Unconditional frame reference cleanup and object URL revocation on unmount
  useEffect(() => {
    return () => {
      clearFrameBuffer();
    };
  }, [clearFrameBuffer]);

  // Main connection effect
  useEffect(() => {
    if (!enabled || !browserId) {
      clearFrameBuffer();
      setClient(null);
      setStatus("closed");
      return;
    }

    let cancelled = false;
    const abortController = new AbortController();
    setStatus("opening");
    setError(null);

    async function init() {
      try {
        const target = `/api/v1/browser/${encodeURIComponent(browserId!)}`;
        // Inside the encrypted tunnel when the base has one, else a target-bound single-use ticket.
        // A ticketed URL is dialed by BrowserClient itself so its handlers attach before any frame.
        const socket = openSocket
          ? await openSocket()
          : await remoteSocketTarget(baseUrl, target, deviceToken, abortController.signal);
        if (cancelled) {
          if (typeof socket !== "string") socket.close();
          return;
        }

        const client = new BrowserClient(socket);
        clientRef.current = client;
        setClient(client);

        client.onClose(() => {
          if (!cancelled) {
            setStatus("closed");
          }
        });

        client.onError((err) => {
          if (!cancelled) {
            setError(err instanceof Error ? err : new Error(String(err)));
          }
        });

        client.onState((stateMsg) => {
          if (cancelled) return;
          setBrowserState(stateMsg);
          if (stateMsg.paused) {
            setStatus("paused");
          } else if (stateMsg.loading) {
            // Document loading
          }
        });

        client.onFrame((incomingFrame) => {
          if (cancelled) return;

          // Background throttling: pause active frame decoding and DO NOT send ACKs when document is hidden (§4.3, R10)
          if (typeof document !== "undefined" && (document.visibilityState === "hidden" || document.hidden)) {
            return;
          }

          // Drop frames until the subscription yields a stream id, then only accept that stream
          if (
            currentStreamIdRef.current === null ||
            incomingFrame.metadata.streamId !== currentStreamIdRef.current
          ) {
            return;
          }

          // Decode order enforcement: stale seq discarded
          if (incomingFrame.seq <= lastDecodedSeqRef.current) {
            return;
          }
          lastDecodedSeqRef.current = incomingFrame.seq;

          // Release previous object URL immediately
          if (currentUrlRef.current) {
            URL.revokeObjectURL(currentUrlRef.current);
            currentUrlRef.current = null;
          }

          // Create new object URL for this frame
          const blob = new Blob([incomingFrame.imageBytes as unknown as BlobPart], {
            type: incomingFrame.format === "jpeg" ? "image/jpeg" : "image/png",
          });
          const newUrl = URL.createObjectURL(blob);
          currentUrlRef.current = newUrl;

          setImageUrl(newUrl);
          setFrame(incomingFrame);
          // One-shot ACK deadline timer: enforces ACK window expiry without 1s polling (R4-13).
          clearAckDeadline();
          ackDeadlineTimerRef.current = setTimeout(() => {
            ackDeadlineTimerRef.current = null;
            if (cancelled) return;
            setError(new Error("ACK deadline expired: unconfirmed frame presentation stalled"));
            if (clientRef.current) {
              clientRef.current.close();
            }
            setStatus("closed");
          }, 10000);
          setStatus((prev) => (prev === "paused" ? "streaming" : prev));

          // Presentation-gated ACK: do NOT ACK immediately here on blob creation.
          // ACK is confirmed by UI presentation layer via confirmPresented(streamId, seq).
        });

        // Wait for browserHello from server
        const helloMsg = await client.waitForHello();
        if (cancelled) {
          client.close();
          return;
        }
        setHello(helloMsg);
        setStatus("ready");

        // Automatically issue subscription once ready
        const subMsg = await client.subscribe(subscribeOptions);
        if (cancelled) {
          client.close();
          return;
        }
        currentStreamIdRef.current = subMsg.streamId;
        setSubscriptionId(subMsg.subscriptionId);
        lastDecodedSeqRef.current = -1;
        setStatus("streaming");
      } catch (err) {
        if (!cancelled) {
          setError(err instanceof Error ? err : new Error(String(err)));
          setStatus("closed");
        }
      }
    }

    init();

    return () => {
      cancelled = true;
      abortController.abort();
      setStatus("closing");
      if (clientRef.current) {
        clientRef.current.close();
        clientRef.current = null;
      }
      setClient(null);
      setSubscriptionId(null);
      clearFrameBuffer();
      currentStreamIdRef.current = null;
      lastDecodedSeqRef.current = -1;
      setStatus("closed");
    };
  }, [
    baseUrl,
    browserId,
    deviceToken,
    openSocket,
    enabled,
    host,
    format,
    quality,
    intervalMs,
    maxEdge,
    reconnectNonce,
    clearAckDeadline,
    clearFrameBuffer,
  ]);

  // Viewer heartbeat loop: emit heartbeats independently of driver ownership while actively connected (R4-13).
  // Skips heartbeat while this viewer is backgrounded. A page hidden on the host still needs it:
  // no frame arrives then, so only the heartbeat tells that the host closed or replaced the tab.
  const hiddenOnHost = status === "paused" && browserState?.pauseReason === "hidden";
  useEffect(() => {
    if (!clientRef.current || (status !== "streaming" && status !== "ready" && !hiddenOnHost)) {
      return;
    }

    let stopped = false;
    const timer = setInterval(async () => {
      if (clientRef.current) {
        try {
          await clientRef.current.heartbeat();
        } catch (err) {
          if (stopped) return;
          // Closing here fires no close event, so the viewer has to be told as well.
          clientRef.current?.close();
          setError(err instanceof Error ? err : new Error(String(err)));
          setStatus("closed");
        }
      }
    }, 5000);

    return () => {
      stopped = true;
      clearInterval(timer);
    };
  }, [status, hiddenOnHost]);

  // Live readiness deadline timer: tears down stalled connection if status does not reach streaming (R4-13)
  useEffect(() => {
    if (status !== "opening" && status !== "ready") {
      return;
    }

    const timer = setTimeout(() => {
      setError(new Error("Readiness deadline expired: screencast did not reach streaming state"));
      if (clientRef.current) {
        clientRef.current.close();
      }
      setStatus("closed");
    }, 10000);

    return () => clearTimeout(timer);
  }, [status]);

  // Clear any armed one-shot ACK deadline timer whenever we leave the streaming state.
  useEffect(() => {
    if (status !== "streaming") {
      clearAckDeadline();
    }
  }, [status, clearAckDeadline]);

  return {
    status,
    frame,
    imageUrl,
    browserState,
    hello,
    error,
    client,
    subscriptionId,
    reconnect,
    sendAck,
    confirmPresented,
  };
}
