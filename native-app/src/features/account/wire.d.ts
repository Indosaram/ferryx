import type { AccountSession, Clock } from "../../connection/types";
import type { ConnectionError } from "../../connection/faults";

export interface ServicePorts {
  fetch(url: string, init?: RequestInit): Promise<Response>;
  clock: Clock;
}

/** A computer of the account, as the service lists it. */
export interface AccountComputer {
  machineId: string;
  machineRecordId: string;
  enrollmentEpoch: string;
  relayOrigin?: string;
  online: boolean;
  /** What people call it. */
  name?: string;
  platform?: string;
  /** Seconds since 1970. */
  lastSeenAt?: number;
}

export function listComputers(ports: ServicePorts, session: AccountSession, signal?: AbortSignal): Promise<AccountComputer[]>;
/** Ends with REQUEST_TIMEOUT when nothing answers. */
export function request(ports: ServicePorts, url: string, init: RequestInit): Promise<Response>;
/** The typed error of a refused answer, without the server's sentence. `fallback` is the code of one that names none. */
export function refusal(response: Response, fallback: string): Promise<ConnectionError>;
