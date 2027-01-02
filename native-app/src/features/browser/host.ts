// Plain requests to the computer in the shape the shared browser code expects, and its event socket.
import { useEffect, useMemo, useRef } from "react";

import type { LiveConnection } from "../../connection/types";
import { type Computer, type Send, textOf } from "../preview/computer";
import type { HostRequest } from "./reference";

export function hostRequest(send: Send): HostRequest {
  return async (path, init) => {
    const { status, body } = await send(path, init);
    const text = textOf(body);
    return { status, ok: status >= 200 && status < 300, text: async () => text, json: async () => JSON.parse(text) as unknown };
  };
}

export const useHostRequest = ({ send }: Computer): HostRequest => useMemo(() => hostRequest(send), [send]);

const EVENTS_PATH = "/api/v1/events";
const FIRST_WAIT_MS = 1_000;
const LONGEST_WAIT_MS = 30_000;

/** Listens to the computer's events until stopped, over a socket of its own. `onMissed` says that it was opened again and events may be lost. */
export function listenToEvents(live: Pick<LiveConnection, "openSocket">, onEvent: (event: unknown) => void, onMissed: () => void = () => {}): () => void {
  let stopped = false;
  let opened = false;
  let wait = FIRST_WAIT_MS;
  let timer: ReturnType<typeof setTimeout> | undefined;
  let close = () => {};
  const again = () => {
    if (stopped) return;
    timer = setTimeout(open, wait);
    wait = Math.min(wait * 2, LONGEST_WAIT_MS);
  };
  const open = () => {
    live.openSocket(EVENTS_PATH).then(
      (socket) => {
        if (stopped) return socket.close();
        close = () => socket.close();
        socket.onclose = again;
        if (opened) onMissed();
        opened = true;
        socket.onmessage = ({ data }) => {
          wait = FIRST_WAIT_MS;
          let event: unknown;
          try {
            event = JSON.parse(typeof data === "string" ? data : textOf(data));
          } catch (error) {
            return console.warn("the computer sent an event that is not JSON", error);
          }
          onEvent(event);
        };
      },
      (error: unknown) => {
        if (!stopped) console.warn("the computer's events could not be read", error);
        again();
      },
    );
  };
  open();
  return () => {
    stopped = true;
    clearTimeout(timer);
    close();
  };
}

export function useHostEvents({ live }: Computer, onEvent: (event: unknown) => void, onMissed?: () => void): void {
  const latest = useRef({ onEvent, onMissed });
  latest.current = { onEvent, onMissed };
  useEffect(() => (live ? listenToEvents(live, (event) => latest.current.onEvent(event), () => latest.current.onMissed?.()) : undefined), [live]);
}
