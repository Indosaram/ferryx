import type { ContinuityPorts } from "./continuity";
import type { Link } from "./link";
import type { AppStatePort, NetworkPort, HostMemory, PhoneAccess, RoutePreferences, Target } from "./types";

export interface EngineOptions {
  access: PhoneAccess;
  hosts: HostMemory;
  network: NetworkPort;
  app: AppStatePort;
  clientBuild: string;
}

export interface Engine {
  readonly network: NetworkPort;
  readonly app: AppStatePort;
  readonly access: PhoneAccess;
  /** The one connection to a computer. It stays open until everyone who took it has released it. */
  take(target: Target): {
    link: Link;
    /** Takes the newest record of the same computer; one that was paired anew is connected anew. */
    update(target: Target): void;
    release(): void;
  };
  preferences(target: Target): RoutePreferences;
  /** Applies to open connections at once. */
  setPreferences(target: Target, next: RoutePreferences): void;
  subscribe(listener: () => void): () => void;
  /** Removes what proves the identity of a computer, when it is removed or paired anew. */
  forget(machineId: string): Promise<void>;
  readonly continuity: ContinuityPorts;
  /** For a terminal socket: its own name and a hash the computer checks. */
  input(): { clientInstanceId: string; sha256Hex(text: string): Promise<string> };
  dispose(): void;
}

export function createEngine(options: EngineOptions): Engine;

/** The part of expo-network the engine reads. */
export interface ExpoNetwork {
  getNetworkStateAsync(): Promise<NetworkState>;
  addNetworkStateListener(listener: (state: NetworkState) => void): { remove(): void };
}

interface NetworkState {
  type?: string;
  isConnected?: boolean;
}

/** Without a module the phone counts as online and no change is ever seen. */
export function networkOf(module: ExpoNetwork | null): NetworkPort;
