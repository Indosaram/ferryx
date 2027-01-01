// Stands in for the stored state of the phone until plan todo 5 brings it. It reports that the
// identity is not there, so nothing is dialed and the core makes no identity of its own.
import type { PhoneAccess, RouteMemory } from "./types";

export const waitingAccess: PhoneAccess = {
  session: () => null,
  attachIdentity: () => "importing",
  pins: { get: () => null, record: () => {}, forget: () => {} },
  sessionEnded: () => {},
  subscribe: () => () => {},
};

export const waitingRoutes: RouteMemory = { replaceHints: () => {}, rememberRoute: () => {} };
