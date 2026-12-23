import { Channel, invoke } from "@tauri-apps/api/core";

import type { TunnelWebSocket } from "../remote/attachTunnel";
import { remoteHostStore } from "../state/remoteHostStore";
import { codedError } from "./pairedBrowserTabs";

const CLOSED = 0;
const BINARY = 1;

/**
 * The gateway socket of one browser tab on a paired host, carried by the local daemon
 * (`cmd_paired_browser_*`). Closing it ends this viewer only; the tab keeps running.
 */
export async function openPairedBrowserSocket(hostId: string, browserId: string): Promise<TunnelWebSocket> {
  const generation = remoteHostStore.getState().hosts[hostId]?.generation;
  if (!generation) throw codedError({ code: "HOST_UNKNOWN" });

  // The host greets as soon as the socket opens, before the client has attached its handler.
  const early: (Uint8Array | string)[] = [];
  let onmessage: TunnelWebSocket["onmessage"] = null;
  let sending: Promise<unknown> = Promise.resolve();
  let streamId = "";
  const ended = () => {
    if (socket.readyState === 3) return;
    socket.readyState = 3;
    socket.onclose?.({ code: 1006, reason: "", wasClean: false });
  };
  const socket: TunnelWebSocket = {
    readyState: 1,
    binaryType: "arraybuffer",
    onopen: null,
    onerror: null,
    onclose: null,
    get onmessage() {
      return onmessage;
    },
    set onmessage(handler) {
      onmessage = handler;
      if (handler) for (const data of early.splice(0)) handler({ data });
    },
    send(data) {
      if (socket.readyState !== 1) return;
      const text = typeof data === "string" ? data : new TextDecoder().decode(data);
      // Commands run concurrently in the backend, so each send waits for the one before it.
      sending = sending.then(() => invoke("cmd_paired_browser_send", { streamId, text })).catch(ended);
    },
    close() {
      if (socket.readyState === 3) return;
      socket.readyState = 3;
      void invoke("cmd_paired_browser_detach", { streamId }).catch(() => undefined);
    },
  };
  const channel = new Channel<ArrayBuffer>((message) => {
    const bytes = new Uint8Array(message);
    if (bytes[0] === CLOSED) {
      ended();
      return;
    }
    if (socket.readyState !== 1) return;
    const payload = bytes.subarray(1);
    const data = bytes[0] === BINARY ? payload : new TextDecoder().decode(payload);
    if (onmessage) onmessage({ data });
    else early.push(data);
  });
  try {
    streamId = await invoke<string>("cmd_paired_browser_attach", { hostId, generation, browserId, channel });
  } catch (error) {
    // A paired machine may control every tab the host shares, so a refusal means it no longer shares this one.
    if ((error as { code?: unknown } | null)?.code === "BROWSER_FORBIDDEN") throw codedError({ code: "BROWSER_NOT_FOUND" });
    throw codedError(error);
  }
  return socket;
}
