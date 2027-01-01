import { createContext, useCallback, useContext, useEffect, useRef, useState } from "react";
import { AppState } from "react-native";

import type { MigrationChoice } from "../../modules/ferryx-migration";
import { coreFailure } from "../coreStart";
import { type Phone, type Started, startPhone } from "./startPhone";

/** A start that ends sooner shows no sign of loading. */
const LOADING_AFTER_MS = 1_000;

const PhoneContext = createContext<Phone | null>(null);
export const PhoneProvider = PhoneContext.Provider;
/** Null when Rust did not start: then nothing stored can be read or changed. */
export const usePhone = (): Phone | null => useContext(PhoneContext);

export type PhoneStart = { started: Started | null; loading: boolean; tryAgain(choice?: MigrationChoice): void };

/** Starts the phone's stored state, once at a time. */
export function usePhoneStart(): PhoneStart {
  const [started, setStarted] = useState<Started | null>(null);
  const [loading, setLoading] = useState(false);
  const running = useRef(false);

  const run = useCallback((choice?: MigrationChoice) => {
    if (running.current || coreFailure) return;
    running.current = true;
    void startPhone(choice).then((next) => {
      running.current = false;
      setLoading(false);
      setStarted(next);
    });
  }, []);

  useEffect(() => {
    run();
    const timer = setTimeout(() => setLoading(running.current), LOADING_AFTER_MS);
    return () => clearTimeout(timer);
  }, [run]);

  // These two end without the user's doing anything in the app.
  const waits = started?.state === "blocked" && (started.notice === "locked" || started.notice === "background");
  useEffect(() => {
    if (!waits) return;
    const look = () => {
      if (AppState.currentState === "active") run();
    };
    const subscription = AppState.addEventListener("change", look);
    // It can have come to the front before this listener was there.
    if (started?.state === "blocked" && started.notice === "background") look();
    return () => subscription.remove();
  }, [waits, started, run]);

  const tryAgain = useCallback((choice?: MigrationChoice) => {
    setStarted(null);
    setLoading(true);
    run(choice);
  }, [run]);
  return { started, loading, tryAgain };
}
