import { createContext, type ReactNode, useContext, useEffect, useState } from "react";

import type { PhoneData } from "../../../modules/ferryx-migration";
import { push } from "../../../modules/ferryx-push";
import { useEngine } from "../../connection/ConnectionProvider";
import type { Clock } from "../../connection/types";
import { type Alerts, createAlerts } from "./alerts";

const AlertsContext = createContext<Alerts | null>(null);

/** Keeps the computers able to alert this phone. Above the AccountProvider, whose sign-out ends that. */
export function AlertsProvider({ data, clock, children }: { data: PhoneData; clock: Clock; children: ReactNode }) {
  const engine = useEngine();
  const [alerts, setAlerts] = useState<Alerts | null>(null);
  useEffect(() => {
    const mine = createAlerts({ push, data, engine, clock });
    setAlerts(mine);
    const renew = () => void mine.renew();
    renew();
    const token = push.addListener("token", renew);
    const stop = engine.app.subscribe((visible) => visible && renew());
    return () => {
      token.remove();
      stop();
      mine.dispose();
    };
  }, [data, engine, clock]);
  return alerts && <AlertsContext.Provider value={alerts}>{children}</AlertsContext.Provider>;
}

export function useAlerts(): Alerts {
  const alerts = useContext(AlertsContext);
  if (!alerts) throw new Error("useAlerts needs an AlertsProvider above it");
  return alerts;
}
