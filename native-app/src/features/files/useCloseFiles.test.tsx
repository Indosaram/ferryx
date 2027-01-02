import { NavigationContainer } from "@react-navigation/native";
import { createNativeStackNavigator } from "@react-navigation/native-stack";
import { act, render } from "@testing-library/react-native";
import { createContext, useContext } from "react";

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
