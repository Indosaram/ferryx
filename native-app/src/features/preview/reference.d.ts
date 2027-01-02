export type HomeRelay = { readonly homeOrigin: string; readonly routeEpoch: number };
export interface HomeRelayRoute {
  current(): HomeRelay | null;
  answered(home: HomeRelay | null): void;
}
export function accountHomeRelayRoute(relayUrl: string, machineId: string): HomeRelayRoute;
export function homeRelayOf(value: unknown, relayOrigin: string): HomeRelay | null;
export function normalizeAccountOrigin(value: unknown): string | null;
/** Asks the home relay of a computer first and the canonical one when that has no session to give. */
export function dialRelay<T>(dial: {
  relayOrigin: string;
  machineId: string;
  route: HomeRelayRoute;
  allocate(origin: string, signal?: AbortSignal): Promise<{ sessionId: string }>;
  open(origin: string, sessionId: string, signal?: AbortSignal): T | Promise<T>;
}): Promise<T>;
