import { useEffect, useRef } from "react";

import { push } from "../../../modules/ferryx-push";
import { useEngine } from "../../connection/ConnectionProvider";
import { faultOf } from "../../connection/faults";
import type { LiveConnection } from "../../connection/types";
import { useAccount, usePhoneData } from "../account/AccountProvider";
import { reportPresence } from "./alerts";

/** The computer forgets a phone that is silent for 120 s. */
const HEARTBEAT_MS = 45_000;

/**
 * For the screens that show decisions: while one is in front (`shown`), the computer sends no alert
 * about them.
 */
export function usePanelPresence(connection: LiveConnection | null, shown: boolean): void {
  const { app } = useEngine();
  const { clock } = useAccount();
  const privacySilence = usePhoneData((data) => data.privacySilence());
  /** In order, also across a change of the props: "hidden" must not overtake the "visible" after it. */
  const reports = useRef<Promise<void>>(Promise.resolve());
  useEffect(() => {
    if (!connection || !shown) return;
    const report = (visible: boolean) => {
      reports.current = reports.current
        .then(async () => reportPresence(connection, { visible, screenCaptured: await push.captured(), privacySilence }))
        .catch((error: unknown) => console.warn("The computer does not know what this phone shows", faultOf(error).code));
    };
    const now = () => report(app.visible());
    now();
    const stopBeat = clock.every(HEARTBEAT_MS, () => app.visible() && report(true));
    const stopApp = app.subscribe(now);
    const captured = push.addListener("captured", now);
    return () => {
      stopBeat();
      stopApp();
      captured.remove();
      report(false);
    };
  }, [connection, shown, app, clock, privacySilence]);
}
