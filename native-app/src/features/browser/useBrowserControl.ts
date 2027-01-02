import { useEffect, useMemo, useRef, useState } from "react";
import { AppState } from "react-native";

import type { LiveConnection } from "../../connection/types";
import type { PagePoint } from "./geometry";
import { OPENING, openStream, type Stream, type StreamState } from "./browserStream";
import { buildPointClickParams, createRemoteInputQueue, type Driver, type DriverState, type Frame, reconcileMapRevision, type RemoteInput, useRemoteBrowserDriver } from "./reference";
import { codeOf, keyAllowed, type Refusal, refusal, refusalOf, textFits } from "./refusals";

export type OpenStream = typeof openStream;
type Live = Pick<LiveConnection, "openSocket">;

export function useBrowserStream(live: Live | null, browserId: string, open: OpenStream = openStream) {
  const [state, setState] = useState<StreamState>(OPENING);
  const [attempt, setAttempt] = useState(0);
  const stream = useRef<Stream | null>(null);
  const closed = useRef(false);
  const hidden = useRef(false);
  const resumed = useRef(false);
  const frameAtResume = useRef<Frame | null>(null);
  const lastFrame = useRef<Frame | null>(null);
  const again = useRef(() => setAttempt((count) => count + 1)).current;

  // A new connection to the computer opens the picture again by itself.
  useEffect(() => {
    closed.current = false;
    resumed.current = false;
    setState(OPENING);
    if (!live) return;
    const mine = open(live, browserId, (next) => {
      if (stream.current !== mine) return;
      closed.current = next.status === "closed";
      lastFrame.current = next.frame;
      if (next.frame && next.frame !== frameAtResume.current) resumed.current = false;
      setState(next);
      if (next.status === "closed" && resumed.current) {
        resumed.current = false;
        again();
      }
    });
    stream.current = mine;
    mine.setVisible(AppState.currentState !== "background");
    return () => {
      stream.current = null;
      mine.stop();
    };
  }, [live, browserId, open, attempt, again]);
  useEffect(() => {
    const watch = AppState.addEventListener("change", (next) => {
      if (next === "inactive") return;
      const active = next === "active";
      if (!active) {
        hidden.current = true;
        resumed.current = false;
      }
      stream.current?.setVisible(active);
      if (active) {
        const returning = hidden.current;
        hidden.current = false;
        if (closed.current) again();
        else if (returning) {
          resumed.current = true;
          frameAtResume.current = lastFrame.current;
        }
      }
    });
    return () => watch.remove();
  }, [again]);
  const shown = useRef((frame: Frame) => stream.current?.shown(frame)).current;
  return { state, shown, reconnect: again };
}

const newest = (a: string | undefined, b: string | undefined): string => {
  if (a && b) return BigInt(a) > BigInt(b) ? a : b;
  return a ?? b ?? "1";
};

export type Control = Readonly<{
  driverState: DriverState;
  supports: (command: string) => boolean;
  refused: Refusal | null;
  dismiss: () => void;
  refuse: (code: string) => void;
  claim: () => void;
  release: () => void;
  navigate: (url: string) => void;
  go: (where: "back" | "forward" | "reload") => void;
  show: () => void;
  click: (at: PagePoint) => void;
  /** A finger starts to scroll. What it set in motion may still run after control was given back. */
  scrollStart: () => void;
  scroll: (at: PagePoint, way: { deltaX: number; deltaY: number }) => void;
  key: (key: string) => void;
  /** Types into the field that has the focus on the page. */
  type: (text: string) => void;
  fill: (reference: string, text: string) => void;
}>;

/**
 * Input to the page. The first input takes control by itself while nobody else has it; control
 * that somebody else has, or took back, is taken only with the button.
 */
export function useBrowserControl(state: StreamState, browserId: string): Control {
  const { client, frame, hello, page, subscriptionId } = state;
  const meta = frame?.metadata;
  const driver = useRemoteBrowserDriver({
    client,
    browserId,
    subscriptionId,
    browserInstanceId: meta?.browserInstanceId ?? hello?.browserInstanceId ?? null,
    desktopEpoch: meta?.desktopEpoch ?? hello?.desktopEpoch ?? null,
    documentGeneration: newest(meta?.documentGeneration, page?.documentGeneration),
    viewportRevision: meta?.viewportRevision ?? null,
    snapshotId: page?.snapshotId,
    mapRevision: reconcileMapRevision(page?.mapRevision),
  });
  const [refused, setRefused] = useState<Refusal | null>(null);
  const now = useRef({ driver, frame, hello });
  now.current = { driver, frame, hello };

  // After Release only something the person does takes control again, not what was still on its way.
  const released = useRef(false);
  const claimed = useRef(false);
  if (driver.driverState !== "claiming") claimed.current = false;

  const calls = useMemo(() => {
    const fail = (error: unknown) => {
      // The notice about who has control says this already.
      if (codeOf(error) !== "BROWSER_DRIVER_BUSY") setRefused(refusalOf(error));
    };
    const supports = (command: string) => now.current.hello?.supportedCommands.includes(command) ?? false;
    let claiming: Promise<void> | null = null;
    const startClaim = () => {
      if (!claiming) {
        const current = now.current.driver
          .claim()
          .then(() => {
            if (!released.current) claimed.current = true;
          })
          .finally(() => {
            if (claiming === current) claiming = null;
          });
        claiming = current;
      }
      return claiming;
    };
    const ready = async () => {
      if (claiming) {
        await claiming;
        return !released.current;
      }
      const { driverState } = now.current.driver;
      if (driverState === "viewing") {
        await startClaim();
        return !released.current;
      }
      return driverState === "driving" || (driverState === "claiming" && claimed.current);
    };
    const mean = () => void (released.current = false);
    const queue = createRemoteInputQueue(async (input) => {
      if (!released.current && (await ready())) await now.current.driver.input(input);
    }, fail);
    const run = (action: (driver: Driver) => Promise<unknown>) => {
      mean();
      setRefused(null);
      queue.run(async () => (!released.current && (await ready()) ? action(now.current.driver) : undefined)).catch(fail);
    };
    const refuse = (code: string) => setRefused(refusal(code));
    const push = (input: RemoteInput) => {
      if (!supports(input.command)) return refuse("INPUT_TOO_OLD");
      mean();
      queue.push(input);
    };
    return {
      supports,
      refuse,
      dismiss: () => setRefused(null),
      claim: () => {
        mean();
        setRefused(null);
        startClaim().catch(fail);
      },
      release: () => {
        released.current = true;
        claimed.current = false;
        now.current.driver.release().catch(fail);
      },
      navigate: (url: string) => run((to) => to.navigate(url)),
      go: (where: "back" | "forward" | "reload") => run((to) => to[where]()),
      show: () => void now.current.driver.show().catch(fail),
      click: (at: PagePoint) => {
        const seen = now.current.frame;
        if (!seen) return;
        if (!supports("click")) return refuse("INPUT_TOO_OLD");
        run((to) => {
          // A page that only repainted since the tap is still the page that was tapped.
          const latest = now.current.frame;
          const same =
            latest?.metadata.streamId === seen.metadata.streamId &&
            latest.metadata.documentGeneration === seen.metadata.documentGeneration &&
            latest.metadata.viewportRevision === seen.metadata.viewportRevision;
          return to.click(buildPointClickParams({ ...at, frame: same ? latest : seen }));
        });
      },
      scrollStart: mean,
      scroll: (at: PagePoint, way: { deltaX: number; deltaY: number }) => {
        if (!released.current) push({ command: "scroll", ...at, ...way });
      },
      key: (key: string) => {
        if (!keyAllowed(key)) return refuse("KEY_NOT_ALLOWED");
        if (supports("keypress")) push({ command: "keypress", key, repeat: 1 });
        else run((to) => to.keypress(key));
      },
      type: (text: string) => {
        if (!textFits(text)) return refuse("PAYLOAD_TOO_LARGE");
        if (supports("insertText")) push({ command: "insertText", text });
        else run((to) => to.fill("active", text));
      },
      fill: (reference: string, text: string) => {
        if (!textFits(text)) return refuse("PAYLOAD_TOO_LARGE");
        run((to) => to.fill(reference, text));
      },
    };
  }, []);
  return { driverState: driver.driverState, refused, ...calls };
}
