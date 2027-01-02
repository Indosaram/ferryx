import { createContext, type ReactNode, useCallback, useContext, useEffect, useMemo, useSyncExternalStore } from "react";

import type { PhoneData } from "../../../modules/ferryx-migration";
import { useEngine } from "../../connection/ConnectionProvider";
import { ConnectionError, faultOf } from "../../connection/faults";
import type { AccountSession, Clock } from "../../connection/types";
import { internalBuild } from "../../internalBuild";
import { useAlerts } from "../alerts/AlertsProvider";
import { type AccountService, createAccountService } from "./service";
import { createSignIn, type SignIn } from "./signIn";

export const phoneClock: Clock = {
  now: () => Date.now(),
  after(ms, callback) {
    const timer = setTimeout(callback, ms);
    return () => clearTimeout(timer);
  },
  every(ms, callback) {
    const timer = setInterval(callback, ms);
    return () => clearInterval(timer);
  },
};

/** An internal build can be made for an account service on the computer that runs the simulator. */
function buildOrigin(): string | null {
  return (internalBuild() && process.env.EXPO_PUBLIC_FERRYX_ACCOUNT_ORIGIN) || null;
}

export type Account = {
  service: AccountService;
  clock: Clock;
  signIn: SignIn;
  session(): AccountSession | null;
  /** Ends the session of this phone when the service says it is over, and says whether it did. */
  refused(session: AccountSession, error: unknown): boolean;
  /** Gives the session up and asks for a new one. Unsent texts stay. */
  signInAgain(): void;
  /** Unsent texts go with it. The service is told, but not waited for. */
  signOut(): Promise<void>;
  /**
   * Deletes the account at the service, then signs out. A refusal keeps everything. When only the
   * signing out fails the error is `NOT_REMOVED_HERE`, and the next call tries that part again.
   */
  remove(confirmEmail: string): Promise<void>;
};

const AccountContext = createContext<(Account & { data: PhoneData }) | null>(null);

export type AccountProviderProps = {
  data: PhoneData;
  children: ReactNode;
  /** Only tests give these. */
  service?: AccountService;
  clock?: Clock;
};

/** The account of this phone. Sits below the ConnectionProvider. */
export function AccountProvider({ data, children, service: given, clock = phoneClock }: AccountProviderProps) {
  const { app } = useEngine();
  const { leaveAccount } = useAlerts();
  const account = useMemo(() => {
    const service = given ?? createAccountService({ fetch: (url, init) => fetch(url, init), clock });
    const signIn = createSignIn({ service, clock, app, origin: () => buildOrigin() ?? data.accountOrigin(), links: { read: () => (data.session() ? null : data.pendingSignIn()), keep: (link) => data.keepPendingSignIn(link) }, signedIn: (session) => data.signIn(session) });
    /** The token of an account that the service deleted and this phone still holds. */
    let deleted: string | null = null;
    return {
      data,
      service,
      clock,
      signIn,
      session: () => data.session(),
      refused(session: AccountSession, error: unknown) {
        if (faultOf(error).code !== "UNAUTHORIZED") return false;
        data.sessionEnded(session);
        return true;
      },
      signInAgain() {
        const session = data.session();
        if (session) data.sessionEnded(session);
      },
      async signOut() {
        // Needs the session, and waits for no computer that is away.
        await leaveAccount();
        const session = data.session();
        if (session) service.logout(session).catch((error: unknown) => console.warn("The account service was not told of the sign-out", faultOf(error).code));
        await data.signOut();
      },
      async remove(confirmEmail: string) {
        const session = data.session();
        if (!session) return;
        if (deleted !== session.token) await service.deleteAccount(session, confirmEmail);
        deleted = session.token;
        await leaveAccount();
        await data.signOut().catch(() => {
          throw new ConnectionError("NOT_REMOVED_HERE", "the account is deleted, its data on this phone is not");
        });
      },
    };
  }, [given, clock, data, app, leaveAccount]);
  useEffect(() => {
    account.signIn.resume();
    let signedIn = data.session() !== null;
    const stop = data.subscribe(() => {
      const active = data.session() !== null;
      const becameSignedIn = active && !signedIn;
      signedIn = active;
      if (becameSignedIn) account.signIn.cancel();
    });
    return () => {
      stop();
      account.signIn.dispose();
    };
  }, [account, data]);
  return <AccountContext.Provider value={account}>{children}</AccountContext.Provider>;
}

export function useAccount(): Account & { data: PhoneData } {
  const account = useContext(AccountContext);
  if (!account) throw new Error("useAccount needs an AccountProvider above it");
  return account;
}

/** One answer of the stored state, as it is now. `read` has to give a plain value. */
export function usePhoneData<T extends string | number | boolean | null>(read: (data: PhoneData) => T): T {
  const { data } = useAccount();
  return useSyncExternalStore(useCallback((listener) => data.subscribe(listener), [data]), () => read(data));
}

/** True while the phone holds a session. */
export const useSignedIn = () => usePhoneData((data) => data.session() !== null);
