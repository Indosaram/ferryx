import { NavigationContainer } from "@react-navigation/native";
import { createNativeStackNavigator } from "@react-navigation/native-stack";
import { act, render } from "@testing-library/react-native";
import { createContext, useContext } from "react";

import type { PairedComputer } from "../../connection/types";
import { goTo, MAC } from "../testing/fakes";
import { useCloseFiles } from "./useCloseFiles";

type Where = Parameters<typeof useCloseFiles>[0];
const Place = createContext<Where>({ computer: MAC, place: { sessionId: "s1" } });
const Session = () => {
  useCloseFiles(useContext(Place));
  return null;
};
const Nothing = () => null;
const Stack = createNativeStackNavigator();
const app = (where: Where) => (
  <Place value={where}>
    <NavigationContainer ref={goTo}>
      <Stack.Navigator>
        <Stack.Screen name="Session" component={Session} />
        {["Settings", "FileViewer", "FileOutline"].map((name) => (
          <Stack.Screen key={name} name={name} component={Nothing} />
        ))}
      </Stack.Navigator>
    </NavigationContainer>
  </Place>
);
const names = () => goTo.getRootState()!.routes.map(({ name }) => name);

test.each<[string, Where]>([
  ["session", { computer: MAC, place: { sessionId: "s2" } }],
  ["worktree", { computer: MAC, place: { worktreeId: "w2" } }],
  ["computer", { computer: { kind: "account", machineId: "other", name: "Mac" }, place: { sessionId: "s1" } }],
])("open files close when the %s changes, and nothing else does", async (_what, next) => {
  const view = await render(app({ computer: MAC, place: { sessionId: "s1" } }));
  await act(async () => {
    for (const name of ["Settings", "FileViewer", "FileViewer", "FileOutline"]) goTo.navigate(name, { at: name }, { pop: false });
  });
  await view.rerender(app({ computer: { ...MAC, name: "renamed" }, place: { sessionId: "s1" } }));
  expect(names()).toContain("FileOutline");
  await view.rerender(app(next));
  expect(names()).toEqual(["Session", "Settings"]);
});

test("paired computer metadata changes keep open files open, while switching paired computers closes them", async () => {
  const paired = {
    hostId: "h1",
    machineId: "m1",
    deviceToken: "tok-1",
    hints: [],
    lastRoute: { kind: "lan", url: "ws://192.168.0.5:4000/attach" },
  } as unknown as PairedComputer;
  const view = await render(app({ computer: { kind: "paired", computer: paired, name: "Desk" }, place: { sessionId: "s1" } }));
  await act(async () => {
    for (const name of ["Settings", "FileViewer", "FileOutline"]) goTo.navigate(name, { at: name }, { pop: false });
  });
  const updated = {
    ...paired,
    deviceToken: "tok-2",
    lastRoute: { kind: "lan", url: "ws://192.168.0.9:4000/attach" },
  } as unknown as PairedComputer;
  await view.rerender(app({ computer: { kind: "paired", computer: updated, name: "Desk" }, place: { sessionId: "s1" } }));
  expect(names()).toContain("FileOutline");
  const other = { ...paired, machineId: "m2" } as unknown as PairedComputer;
  await view.rerender(app({ computer: { kind: "paired", computer: other, name: "Desk" }, place: { sessionId: "s1" } }));
  expect(names()).toEqual(["Session", "Settings"]);
});
