// A phone for tests of the account and machine screens: the real stored state, navigation and link
// state machine over an account service and computers that the test decides.
import { createHash } from "node:crypto";

import { CommonActions, createNavigationContainerRef, NavigationContainer } from "@react-navigation/native";
import type { NativeStackNavigationOptions } from "@react-navigation/native-stack";
import { act, fireEvent, render, screen } from "@testing-library/react-native";
import type { ReactElement, ReactNode } from "react";
import { GestureHandlerRootView } from "react-native-gesture-handler";
import { SafeAreaProvider, initialWindowMetrics } from "react-native-safe-area-context";

import { PhoneData } from "../../../modules/ferryx-migration";
import { UpgradeStorage } from "../../../modules/ferryx-migration/src/storage";
import { ConnectionProvider } from "../../connection/ConnectionProvider";
import type { ContinuityPorts } from "../../connection/continuity";
import type { Engine } from "../../connection/engine";
import { ConnectionError } from "../../connection/faults";
import { createLink, type Link } from "../../connection/link";
import { fakeApp, fakeConnection, fakeNetwork, manualClock, settle } from "../../connection/testing/fakes";
import type { AccountSession, Clock, ContinuityPointer, LiveConnection, ResponseLike, Route, RoutePreferences, SessionTarget, Target } from "../../connection/types";
import { RootStack, type RootStackParamList } from "../../navigation/RootStack";
import { strings } from "../../strings";
import { createMemoryThemeStorage, ThemeProvider } from "../../ui";
import { AccountProvider } from "../account/AccountProvider";
import type { AccountComputer, AccountService } from "../account/service";
import { AlertsProvider } from "../alerts/AlertsProvider";
import { MachinesProvider } from "../machines/MachinesProvider";
import { WorktreesProvider } from "../worktrees/WorktreesProvider";
import { type PhoneMail, PhoneMailProvider } from "../mail/data";

export const RELAY = "https://relay.ferryx.dev";
const sha256 = (text: string) => createHash("sha256").update(text).digest("hex");

export const SIGNED_IN = {
  ferryx_remote_token_account: "account-1",
  "ferryx.account.tokenOrigin": RELAY,
  "ferryx.account.email": "me@example.com",
  "ferryx.chatDrafts.account": sha256("me"),
};
const ATTIC = `${RELAY}/host/attic`;
/** A computer that was paired without the account. */
export const PAIRED = {
  ferryx_remote_hosts: JSON.stringify({
    activeHostId: null,
    hosts: { [ATTIC]: {
      hostId: ATTIC, machineId: "attic", name: "Attic", displayName: "Attic", address: RELAY, relayOrigin: RELAY, transport: "relay",
      deviceToken: "attic-1", attachPublicKey: "attic-key", enrollmentEpoch: "3", directHints: [{ type: "lan", url: "http://10.0.0.5:43821", priority: 30 }],
    } },
  }),
};
export const DRAFT = { "ferryx.chatDraft.a": '{"text":"half a thought","attachments":[]}' };

export const refused = (code: string, status?: number, details?: Record<string, unknown>) => new ConnectionError(code, code, status, undefined, details);
export const computer = (machineId: string, more: Partial<AccountComputer> = {}): AccountComputer => ({
  machineId, machineRecordId: `record-${machineId}`, enrollmentEpoch: "1", online: true, name: machineId, platform: "macos", lastSeenAt: 1_798_000_000, ...more,
});
export const answer = (body: unknown, status = 200): ResponseLike => ({ status, headers: {}, body: new TextEncoder().encode(JSON.stringify(body)) });

/** A connection whose computer answers `routes`; any other path is unknown to it. */
export function openComputer(routes: Record<string, () => ResponseLike | Promise<ResponseLike>> = {}) {
  const fake = fakeConnection();
  const asked: { path: string; body: unknown }[] = [];
  const routeListeners = new Set<(route: Route) => void>();
  const connection: LiveConnection = Object.assign(fake.connection, {
    onRoute(listener: (route: Route) => void) {
      routeListeners.add(listener);
      return () => void routeListeners.delete(listener);
    },
    probe: async () => "alive" as const,
    async fetch(path: string, init: { body?: unknown } = {}) {
      asked.push({ path, body: typeof init.body === "string" ? JSON.parse(init.body) : undefined });
      return (await routes[path]?.()) ?? answer({ code: "NOT_FOUND" }, 404);
    },
  });
  return { ...fake, connection, asked, changeRoute: (route: Route) => routeListeners.forEach((listener) => listener(route)) };
}

export type PhoneOptions = {
  stored?: Record<string, string>;
  computers?: AccountComputer[];
  service?: Partial<AccountService>;
  /** Opens a connection to a computer; the default opens one that answers nothing. */
  open?: (target: Target) => Promise<LiveConnection>;
  notices?: string[];
  /** The session that the account opened last, on any device. */
  lastSession?: ContinuityPointer | null;
  /** The mail of this phone. Without it the app runs as if it had no mail engine. */
  mail?: PhoneMail;
  /** What the app has around its screens, where a test is about it. */
  around?: (screens: ReactElement) => ReactElement;
};

function WithMail({ phone, clock, children }: { phone?: PhoneMail; clock: Clock; children: ReactNode }) {
  return phone ? <PhoneMailProvider enablePush={() => Promise.reject(new Error("no push in tests"))} phone={phone} clock={clock} device={SILENT}>{children}</PhoneMailProvider> : children;
}
const SILENT = { handOffBytes: async () => true, playNewMailSound() {} };

/** The app behind its start, as it is once the stored state was read. */
export async function openPhone({ stored = {}, computers = [], service: given, open = async () => openComputer().connection, notices = [], lastSession = null, mail, around = (screens) => screens }: PhoneOptions = {}) {
  const kept = new Map(Object.entries({ "ferryx.remote.installation-id": "phone-1", ...stored }));
  const storage = new UpgradeStorage(
    {
      async upgradeStoreRecord(entries: { key: string; value: string | undefined }[]) {
        for (const { key, value } of entries) void (value === undefined ? kept.delete(key) : kept.set(key, value));
      },
    },
    [...kept].map(([key, value]) => ({ key, value })),
  );
  const data = await PhoneData.open(storage, {
    deviceName: "My phone", randomUUID: () => "id", sha256Hex: async (text) => sha256(text), attachPublicKey: async () => "key",
    repairKey: async () => undefined, clearCar: async () => undefined,
  });
  const [clock, network, app] = [manualClock(), fakeNetwork(), fakeApp()];
  const service = {
    requestLogin: jest.fn(async () => "handle-1"),
    pollLogin: jest.fn(async () => ({ status: "pending" }) as const),
    logout: jest.fn(async () => undefined),
    deleteAccount: jest.fn(async () => undefined),
    entitlement: jest.fn(async () => { throw refused("NOT_FOUND", 404); }),
    computers: jest.fn(async () => computers),
    findRequest: jest.fn(async () => { throw refused("MACHINE_REQUEST_NOT_FOUND", 404); }),
    approve: jest.fn(async () => undefined),
    deny: jest.fn(async () => undefined),
    ...given,
  } as AccountService;
  const opened: Target[] = [];
  const pointer = { now: lastSession };
  const engine = testEngine({ data, clock, network, app, pointer }, (target) => {
    opened.push(target);
    return open(target);
  });
  const navigation = createNavigationContainerRef<RootStackParamList>();
  await render(
    <GestureHandlerRootView>
      <SafeAreaProvider initialMetrics={initialWindowMetrics}>
        <ThemeProvider storage={createMemoryThemeStorage()}>
          <ConnectionProvider access={data} hosts={data} engine={engine}>
            <AlertsProvider data={data} clock={clock}>
              <AccountProvider data={data} service={service} clock={clock}>
                <MachinesProvider clock={clock}>
                  <WithMail phone={mail} clock={clock}>
                    <WorktreesProvider clock={clock}>
                      <NavigationContainer ref={navigation}>
                        {around(<RootStack notices={notices} />)}
                      </NavigationContainer>
                    </WorktreesProvider>
                  </WithMail>
                </MachinesProvider>
              </AccountProvider>
            </AlertsProvider>
          </ConnectionProvider>
        </ThemeProvider>
      </SafeAreaProvider>
    </GestureHandlerRootView>,
  );
  await act(settle);
  return {
    data, kept, service, engine, network, app, opened, navigation, pointer,
    /** Presses the button that the screen in front has in its system header. */
    async header(label: string) {
      const { unstable_headerRightItems: right, unstable_headerLeftItems: left } = navigation.getCurrentOptions() as NativeStackNavigationOptions;
      const button = [left, right].flatMap((items) => items?.({ canGoBack: false }) ?? []).find((item) => "label" in item && item.label === label);
      if (button?.type !== "button") throw new Error(`The header has no button "${label}"`);
      await act(async () => button.onPress());
    },
    /** Chooses an entry of a menu button in that header. */
    async headerMenu(label: string, entry: string) {
      const { unstable_headerRightItems: right } = navigation.getCurrentOptions() as NativeStackNavigationOptions;
      const button = right?.({ canGoBack: false }).find((item) => "label" in item && item.label === label);
      const chosen = button?.type === "menu" ? button.menu.items.find((item) => item.type === "action" && item.label === entry) : undefined;
      if (chosen?.type !== "action") throw new Error(`The header has no "${entry}" under "${label}"`);
      await act(async () => chosen.onPress());
      await act(settle);
    },
    /** Types in the search field that the screen in front has in its system header. */
    async search(query: string) {
      const { headerSearchBarOptions: field } = navigation.getCurrentOptions() as NativeStackNavigationOptions;
      if (!field?.onChangeText) throw new Error("The header has no search field");
      const { onChangeText } = field;
      await act(async () => onChangeText({ nativeEvent: { text: query } } as Parameters<typeof onChangeText>[0]));
    },
    /** Chooses an entry of the menu that a long press on a row, or a press on a menu button, opens. */
    async choose(testID: string, entry: string) {
      await fireEvent(screen.getByTestId(testID), "accessibilityAction", { nativeEvent: { actionName: entry } });
      await act(settle);
    },
    back: () => navigation.goBack(),
    navigate: (screen: string) => navigation.dispatch(CommonActions.navigate(screen)),
    /** Lets time pass, then everything that waited for it. */
    async pass(ms: number) {
      await act(async () => {
        clock.advance(ms);
        await settle();
      });
    },
    settled: () => act(settle),
    /** The screen in front. */
    current: () => navigation.getCurrentRoute() as { name: string; params?: object } | undefined,
  };
}

/** As above, on the screen of the computers, which home leads to. */
export async function openPhoneAtComputers(options: PhoneOptions) {
  const phone = await openPhone(options);
  await phone.header(strings.home.computers);
  return phone;
}

/** The list renders rows once the native side has reported its size. */
export async function layOut(testID: string) {
  await fireEvent(screen.getByTestId(testID), "layout", { nativeEvent: { layout: { x: 0, y: 0, width: 390, height: 700 } } });
}

/** Presses something inside a list, whose rows are not laid out here: the library's own `press` ignores those. */
export const pressInList = (element: ReturnType<typeof screen.getByTestId>) => fireEvent(element, "click", {});
export const openRow = (testID: string) => pressInList(screen.getByTestId(testID));

/** Holds something inside a list until it answers. The test uses jest's timers. */
export async function holdRow(testID: string) {
  const row = screen.getByTestId(testID);
  const event = { persist() {}, currentTarget: null, nativeEvent: { pageX: 0, pageY: 0, touches: [], changedTouches: [], timestamp: 0 } };
  await fireEvent(row, "responderGrant", event);
  await act(async () => jest.advanceTimersByTime(1_000));
  await fireEvent(row, "responderTerminate", event);
}

type World = { data: PhoneData; clock: ReturnType<typeof manualClock>; network: ReturnType<typeof fakeNetwork>; app: ReturnType<typeof fakeApp>; pointer: { now: ContinuityPointer | null } };

function testEngine({ data, clock, network, app, pointer }: World, open: (target: Target) => Promise<LiveConnection>) {
  const links = new Map<string, { link: Link; users: number }>();
  const choices = new Map<string, RoutePreferences>();
  const listeners = new Set<() => void>();
  const idOf = (target: Target) => (target.kind === "account" ? target.machineId : target.computer.hostId);
  const forgotten: string[] = [];
  const engine = {
    network: network.port,
    app: app.port,
    access: data,
    input: () => ({ clientInstanceId: "phone-1", sha256Hex: async (text: string) => sha256(text) }),
    continuity: {
      session: () => data.session(),
      read: async () => pointer.now,
      async write(_session: AccountSession, revision: number, target: SessionTarget) {
        pointer.now = { ...target, revision: revision + 1 };
        return pointer.now;
      },
    } satisfies ContinuityPorts,
    take(target: Target) {
      const key = `${target.kind}:${idOf(target)}`;
      const entry = links.get(key) ?? {
        link: createLink(() => open(target), target.kind === "account", { clock, network: network.port, app: app.port, access: data, random: () => 0, warn: () => {} }),
        users: 0,
      };
      links.set(key, entry);
      entry.users += 1;
      entry.link.want();
      return {
        link: entry.link,
        update() {},
        release() {
          entry.users -= 1;
          if (entry.users > 0) return;
          entry.link.dispose();
          links.delete(key);
        },
      };
    },
    preferences(target: Target) {
      const known = choices.get(idOf(target)) ?? { transport: "auto", directPath: true };
      choices.set(idOf(target), known);
      return known;
    },
    setPreferences(target: Target, next: RoutePreferences) {
      choices.set(idOf(target), next);
      for (const listener of [...listeners]) listener();
    },
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    async forget(machineId: string) {
      forgotten.push(machineId);
    },
    dispose() {
      for (const { link } of links.values()) link.dispose();
    },
  };
  return Object.assign(engine as unknown as Engine, { forgotten, connections: links });
}
