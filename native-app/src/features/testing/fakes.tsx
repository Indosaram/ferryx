import { createNavigationContainerRef, NavigationContainer, type ParamListBase } from "@react-navigation/native";
import type { NativeStackNavigationOptions } from "@react-navigation/native-stack";
import { act } from "@testing-library/react-native";
import { GestureHandlerRootView } from "react-native-gesture-handler";
import { initialWindowMetrics, SafeAreaProvider } from "react-native-safe-area-context";

import { ConnectionProvider } from "../../connection/ConnectionProvider";
import type { Engine } from "../../connection/engine";
import { initialState } from "../../connection/machine";
import { fakeAccess, fakeApp, fakeNetwork, FakeSocket, SESSION } from "../../connection/testing/fakes";
import type { LiveConnection, RequestOptions, ResponseLike, RoutePreferences, Target } from "../../connection/types";
import type { PhoneData } from "../../../modules/ferryx-migration";
import { RootStack } from "../../navigation/RootStack";
import { createMemoryThemeStorage, ThemeProvider } from "../../ui";
import { AccountProvider } from "../account/AccountProvider";
import { MachinesProvider } from "../machines/MachinesProvider";
import { WorktreesProvider } from "../worktrees/WorktreesProvider";
import { memoryHosts } from "./memoryHosts";

export const MAC: Target = { kind: "account", machineId: "m", name: "Mac" };

type Reply = { status?: number; json?: unknown; bytes?: Uint8Array };
export type Asked = { path: string; method: string; body: unknown; headers: Record<string, string> };

/** A computer whose answers the test decides by path. What it does not know is 404, as on a real one. */
export function fakeHost(routes: Record<string, (asked: Asked) => Reply | Promise<Reply>>) {
  const asked: Asked[] = [];
  const sockets: FakeSocket[] = [];
  const connection: LiveConnection = {
    route: "relay",
    async fetch(path: string, init: RequestOptions = {}): Promise<ResponseLike> {
      init.signal?.throwIfAborted();
      const entry: Asked = { path, method: init.method ?? "GET", body: typeof init.body === "string" ? JSON.parse(init.body) : null, headers: { ...init.headers } };
      asked.push(entry);
      const route = routes[`${entry.method} ${path.split("?")[0]}`];
      const { status = 200, json, bytes } = route ? await route(entry) : { status: 404 };
      return { status, headers: {}, body: bytes ?? new TextEncoder().encode(json === undefined ? "" : JSON.stringify(json)) };
    },
    async openSocket(path: string) {
      const socket = new FakeSocket(path);
      sockets.push(socket);
      return socket;
    },
    probe: async () => "alive",
    onRoute: () => () => {},
    closed: new Promise(() => {}),
    close() {},
  };
  return { connection, send: connection.fetch.bind(connection), asked, sockets, of: (path: string) => asked.filter((entry) => entry.path.startsWith(path)), socket: (path: string) => sockets.filter((socket) => socket.path === path).at(-1) };
}

const PREFERENCES: RoutePreferences = { transport: "auto", directPath: true };

export function engineFor(live: LiveConnection | null): Engine {
  const base = initialState({ identity: true, online: true, visible: true });
  const link = { state: () => base, connection: () => live, subscribe: () => () => {}, restart() {} };
  return {
    access: { session: () => SESSION },
    app: fakeApp().port,
    network: fakeNetwork().port,
    continuity: { session: () => null, read: async () => null },
    take: () => ({ link, update() {}, release() {} }),
    preferences: () => PREFERENCES,
    setPreferences() {},
    subscribe: () => () => {},
    dispose() {},
  } as unknown as Engine;
}

export const goTo = createNavigationContainerRef<ParamListBase>();

/** A phone without an account. */
const PHONE = { session: () => null, hosts: () => [], lastTarget: () => null, attachIdentity: () => "ready", pendingSignIn: () => null, accountOrigin: () => "https://account.example", sessionExpired: () => false, preference: () => null, subscribe: () => () => {} } as unknown as PhoneData;

/** The app's own navigator, opened on a screen of a feature. */
export function App({ live, screen, params }: { live: LiveConnection | null; screen: string; params: object }) {
  return (
    <GestureHandlerRootView>
      <SafeAreaProvider initialMetrics={initialWindowMetrics}>
        <ThemeProvider storage={createMemoryThemeStorage()}>
          <ConnectionProvider access={fakeAccess().port} hosts={memoryHosts()} engine={engineFor(live)}>
            <AccountProvider data={PHONE}>
              <MachinesProvider>
                <WorktreesProvider>
                  <NavigationContainer ref={goTo} initialState={{ index: 1, routes: [{ name: "Home" }, { name: screen, params }] }}>
                    <RootStack notices={[]} />
                  </NavigationContainer>
                </WorktreesProvider>
              </MachinesProvider>
            </AccountProvider>
          </ConnectionProvider>
        </ThemeProvider>
      </SafeAreaProvider>
    </GestureHandlerRootView>
  );
}

/** Presses a button of the native header or an entry of its menu. The system draws both, so no test finds them on the screen. */
export async function pressHeader(label: string) {
  const options: NativeStackNavigationOptions = goTo.getCurrentOptions() ?? {};
  const items = options.unstable_headerRightItems?.({}) ?? [];
  const entries = items.flatMap((item): { type: string; label: string; onPress?: () => void }[] => (item.type === "menu" ? [...item.menu.items] : item.type === "button" ? [item] : []));
  const entry = entries.find((one) => one.label === label && one.onPress);
  if (!entry) throw new Error(`the header has no "${label}"`);
  await act(async () => entry.onPress?.());
}
