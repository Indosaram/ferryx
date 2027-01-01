import type { PhoneData } from "../../modules/ferryx-migration";

type Shown = Pick<PhoneData, "session" | "sessionExpired" | "attachIdentity" | "retryIdentity" | "subscribe" | "transport" | "directPath">;

/** The stored state of a phone without an account, as far as the first screen asks. */
export const phoneData = (change: Partial<Shown> = {}) =>
  ({
    session: () => null,
    sessionExpired: () => false,
    attachIdentity: () => "ready",
    retryIdentity: async () => {},
    subscribe: () => () => {},
    transport: () => "auto",
    directPath: () => true,
    ...change,
  }) as Shown as PhoneData;
