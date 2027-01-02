import { createContext, type ReactNode, useCallback, useContext, useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";

import type { HandOffAction } from "../../../../modules/ferryx-mail-background";
import { useConnection, useEngine } from "../../../connection/ConnectionProvider";
import type { Link } from "../../../connection/link";
import type { Clock, Target } from "../../../connection/types";
import { strings } from "../../../strings";
import { phoneClock, useAccount } from "../../account/AccountProvider";
import { useRosterState } from "../../machines/MachinesProvider";
import { soundForNewMail } from "./behavior";
import { type ComputerMail, createComputerMail } from "./computer";
import { createDueMail, type DueMail, type DueMailNow } from "./dueMail";
import { type HandoffComputer, SCHEDULE_HANDOFF_CAPABILITY } from "./handoff";
import { createLocalMail, type LocalMail, type LocalMailNow } from "./localMail";
import { MailStoreProvider } from "./MailProvider";
import { createPhoneMail, type PhoneMail, type PhoneMailNative } from "./phone";
import { createMailRequests, type MailRequest, type MailRequests } from "./requests";
import type { MailSource } from "./source";
import { createMailStore, type MailStore } from "./store";

/** What the phone does for mail outside the engine. */
export type MailDevice = {
  handOffBytes(bytes: Uint8Array, name: string, action: HandOffAction): Promise<boolean>;
  playNewMailSound(): void;
};

/** One place to read mail from. `machine` is null for this phone. */
export type MailPlace = { id: string; label: string; machine: string | null };

export type PhoneMailNow = {
  phone: PhoneMail;
  local: LocalMail;
  due: DueMail;
  requests: MailRequests;
  /** This phone first, then the computers that can be reached. */
  places: readonly MailPlace[];
  place: MailPlace;
  choose(id: string): void;
  /** The mail of a computer that is not chosen, until `release`. Null when it cannot be reached. */
  reach(id: string): { mail: ComputerMail; release: () => void } | null;
  /** The computer of `place`, and its connection while there is one. */
  computer: { target: Target; link: Link | null; mail: ComputerMail | null } | null;
};

const PhoneMailContext = createContext<PhoneMailNow | null>(null);
const PHONE = "phone";

export type PhoneMailProviderProps = {
  children: ReactNode;
  /** The permission question and the push token of this phone (plan todo 10). */
  enablePush?: PhoneMailNative["enablePush"];
  /** Only tests give these. */
  phone?: PhoneMail;
  device?: MailDevice;
  clock?: Clock;
};

const noPush: PhoneMailNative["enablePush"] = () => Promise.reject(Object.assign(new Error("this build has no push service"), { code: "PUSH_UNAVAILABLE" }));

/** Owns the mail of this phone and of the chosen computer. Sits below the MachinesProvider. */
export function PhoneMailProvider({ children, enablePush = noPush, phone: givenPhone, device: givenDevice, clock = phoneClock }: PhoneMailProviderProps) {
  const engine = useEngine();
  const { data } = useAccount();
  const { machines } = useRosterState();
  const [chosen, choose] = useState(PHONE);

  const device = useMemo(() => givenDevice ?? (require("../../../../modules/ferryx-mail-background") as typeof import("../../../../modules/ferryx-mail-background")).mailFiles, [givenDevice]);
  const [mail, setMail] = useState<{ phone: PhoneMail; local: LocalMail; due: DueMail; requests: MailRequests } | null>(null);
  useEffect(() => {
    const phone = givenPhone ?? createPhoneMail((require("./native") as typeof import("./native")).phoneMailNative(enablePush), engine.app);
    const local = createLocalMail(phone, { get: () => data.session(), subscribe: (listener) => data.subscribe(listener) });
    const due = createDueMail(phone, clock, strings.mail.due);
    const requests = createMailRequests(phone);
    const look = () => requests.setReady(local.get().state === "ready");
    look();
    const stop = local.subscribe(look);
    setMail({ phone, local, due, requests });
    return () => {
      stop();
      setMail(null);
      for (const part of [requests, due, local, phone]) part.dispose();
    };
  }, [givenPhone, enablePush, engine, data, clock]);

  const places = useMemo((): MailPlace[] => [
    { id: PHONE, label: strings.mail.thisPhone, machine: null },
    ...machines.flatMap(({ key, name, target }) => (target ? [{ id: key, label: name, machine: key }] : [])),
  ], [machines]);
  // A computer that is gone leaves this phone's mail.
  const place = places.find(({ id }) => id === chosen) ?? places[0]!;
  const target = machines.find(({ key }) => key === place.machine)?.target ?? null;
  const link = useConnection(target);

  const reach = useCallback(
    (id: string) => {
      const target = machines.find(({ key }) => key === id)?.target;
      if (!target) return null;
      const { link, release } = engine.take(target);
      const mail = createComputerMail(id, link, { clock, app: engine.app, network: engine.network, random: Math.random, handOffBytes: device.handOffBytes });
      return {
        mail,
        release() {
          mail.dispose();
          release();
        },
      };
    },
    [machines, engine, device, clock],
  );

  const [opened, setComputer] = useState<ComputerMail | null>(null);
  // For one render after a switch the last computer is still there.
  const computer = opened?.id === place.machine ? opened : null;
  useEffect(() => {
    if (!link || place.machine === null) return;
    const mine = createComputerMail(place.machine, link, { clock, app: engine.app, network: engine.network, random: Math.random, handOffBytes: device.handOffBytes });
    setComputer(mine);
    return () => {
      setComputer(null);
      mine.dispose();
    };
  }, [link, place.machine, engine, device, clock]);

  const source: MailSource | null = place.machine === null ? (mail?.phone ?? null) : computer;
  const [store, setStore] = useState<MailStore | null>(null);
  useEffect(() => {
    if (!source) return;
    const mine = createMailStore(source, { clock, network: engine.network });
    const silence = soundForNewMail(mine, () => device.playNewMailSound());
    setStore(mine);
    return () => {
      setStore(null);
      silence();
      mine.dispose();
    };
  }, [source, engine, device, clock]);

  const value = useMemo(
    (): PhoneMailNow | null => (mail ? { ...mail, places, place, choose, reach, computer: target && { target, link, mail: computer } } : null),
    [mail, places, place, reach, target, link, computer],
  );
  if (!value) return null;
  return (
    <PhoneMailContext.Provider value={value}>
      {/* A store of the place before this one is never shown as this one's. */}
      <MailStoreProvider store={store?.source === source ? store : null}>{children}</MailStoreProvider>
    </PhoneMailContext.Provider>
  );
}

/** Null where the app runs without its mail engine. */
export const usePhoneMailNow = (): PhoneMailNow | null => useContext(PhoneMailContext);

export function usePhoneMail(): PhoneMailNow {
  const mail = usePhoneMailNow();
  if (!mail) throw new Error("usePhoneMail needs a PhoneMailProvider above it");
  return mail;
}

const nothing = () => () => {};
const NO_MAIL: LocalMailNow = { state: "none", unread: 0 };

/** Whether this phone has mail, for the screens around the mailbox. */
export function useLocalMail(): LocalMailNow {
  const local = usePhoneMailNow()?.local;
  return useSyncExternalStore(local?.subscribe ?? nothing, local?.get ?? (() => NO_MAIL));
}

/** Hears what asks for this phone's mail from outside, once each, while mounted. */
export function useMailRequests(handler: (request: MailRequest) => void): void {
  const requests = usePhoneMailNow()?.requests;
  const latest = useRef(handler);
  latest.current = handler;
  useEffect(() => requests?.handle((request) => latest.current(request)), [requests]);
}

/** Scheduled mail that this phone has to ask about. */
export function useDueMail(): DueMailNow {
  const { due } = usePhoneMail();
  return useSyncExternalStore(due.subscribe, due.get);
}

/** The computers that can take over scheduled mail of this phone, while a screen asks for them. */
export function useHandoffComputers(): readonly HandoffComputer[] {
  const { places, reach } = usePhoneMail();
  const [computers, setComputers] = useState<readonly HandoffComputer[]>([]);
  useEffect(() => {
    let wanted = true;
    const held = places.flatMap(({ id, label, machine }) => {
      const computer = machine === null ? null : reach(id);
      return computer ? [{ ...computer, label }] : [];
    });
    for (const { mail, label } of held) {
      mail.capabilities().then(
        (can) => {
          if (wanted && can.has(SCHEDULE_HANDOFF_CAPABILITY)) setComputers((now) => [...now, { label, source: mail }]);
        },
        // It is away, and is not offered.
        () => undefined,
      );
    }
    return () => {
      wanted = false;
      setComputers([]);
      for (const { release } of held) release();
    };
  }, [places, reach]);
  return computers;
}
