import { createContext, type ReactNode, useContext, useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import * as Network from "expo-network";
import { AppState } from "react-native";

import { clientBuild } from "../internalBuild";
import { createEngine, type Engine, networkOf } from "./engine";
import type { Link } from "./link";
import type { AppStatePort, HostMemory, PhoneAccess, RoutePreferences, Target } from "./types";

const EngineContext = createContext<Engine | null>(null);

/** "inactive" is a glance at the control center, not a move to the background. */
const appState: AppStatePort = {
  visible: () => AppState.currentState !== "background",
  subscribe(listener) {
    const subscription = AppState.addEventListener("change", (state) => listener(state !== "background"));
    return () => subscription.remove();
  },
};

export type ConnectionProviderProps = {
  access: PhoneAccess;
  hosts: HostMemory;
  children: ReactNode;
  /** Only tests give one. */
  engine?: Engine;
};

/** Owns every connection of the app. */
export function ConnectionProvider({ access, hosts, children, engine: given }: ConnectionProviderProps) {
  const engine = useMemo(
    () => given ?? createEngine({ access, hosts, network: networkOf(Network), app: appState, clientBuild: clientBuild() }),
    [given, access, hosts],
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
  const held = useRef<ReturnType<Engine["take"]> | null>(null);
  useEffect(() => {
    latest.current = target;
    if (target) held.current?.update(target);
  }, [target]);
  useEffect(() => {
    if (!latest.current || key === null) return;
    const mine = engine.take(latest.current);
    held.current = mine;
    setLink(mine.link);
    return () => {
      held.current = null;
      setLink(null);
      mine.release();
    };
  }, [engine, key]);
  return link;
}

const nothing = () => () => {};

export function useLinkState(link: Link | null) {
  return useSyncExternalStore(link?.subscribe ?? nothing, () => link?.state() ?? null);
}

export function usePreferences(target: Target): [RoutePreferences, (next: RoutePreferences) => void] {
  const engine = useEngine();
  return [useSyncExternalStore(engine.subscribe, () => engine.preferences(target)), (next) => engine.setPreferences(target, next)];
}
