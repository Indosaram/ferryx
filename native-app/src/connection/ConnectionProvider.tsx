import { createContext, type ReactNode, useContext, useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { AppState } from "react-native";

import { createEngine, type Engine, networkOf } from "./engine";
import type { Link } from "./link";
import type { AppStatePort, PhoneAccess, RouteMemory, RoutePreferences, Target } from "./types";

const EngineContext = createContext<Engine | null>(null);

/** "inactive" is a glance at the control center, not a move to the background. */
const appState: AppStatePort = {
  visible: () => AppState.currentState !== "background",
  subscribe(listener) {
    const subscription = AppState.addEventListener("change", (state) => listener(state !== "background"));
    return () => subscription.remove();
  },
};

const DEFAULTS: RoutePreferences = { transport: "auto", directPath: true };

export type ConnectionProviderProps = {
  access: PhoneAccess;
  routes: RouteMemory;
  children: ReactNode;
  /** Only tests give one. */
  engine?: Engine;
};

/** Owns every connection of the app. */
export function ConnectionProvider({ access, routes, children, engine: given }: ConnectionProviderProps) {
  const engine = useMemo(
    () => given ?? createEngine({ access, routes, network: networkOf(null), app: appState, clientBuild: "native", preferences: DEFAULTS }),
    [given, access, routes],
  );
  useEffect(() => () => engine.dispose(), [engine]);
  return <EngineContext.Provider value={engine}>{children}</EngineContext.Provider>;
}

export function useEngine(): Engine {
  const engine = useContext(EngineContext);
  if (!engine) throw new Error("useEngine needs a ConnectionProvider above it");
  return engine;
}

/** Keeps a connection to `target` while the component is mounted. */
export function useConnection(target: Target | null): Link | null {
  const engine = useEngine();
  const [link, setLink] = useState<Link | null>(null);
  const key = target && (target.kind === "account" ? target.machineId : target.computer.hostId);
  const latest = useRef(target);
  latest.current = target;
  useEffect(() => {
    if (!latest.current || key === null) return;
    const held = engine.take(latest.current);
    setLink(held.link);
    return () => {
      setLink(null);
      held.release();
    };
  }, [engine, key]);
  return link;
}

const nothing = () => () => {};

export function useLinkState(link: Link | null) {
  return useSyncExternalStore(link?.subscribe ?? nothing, () => link?.state() ?? null);
}

export function usePreferences(): [RoutePreferences, (next: RoutePreferences) => void] {
  const engine = useEngine();
  return [useSyncExternalStore(engine.subscribe, engine.preferences), engine.setPreferences];
}
