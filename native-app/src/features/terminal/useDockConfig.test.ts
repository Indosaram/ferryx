import { renderHook } from "@testing-library/react-native";

import { addFavoriteKey } from "./shared";
import { useDockConfig } from "./useDockConfig";

let mockStored: string | null = null;
jest.mock("../account/AccountProvider", () => {
  const data = {
    preference: () => mockStored,
    async setPreference(_name: string, value: string | null) {
      await Promise.resolve();
      if (value === "fails") throw new Error("disk full");
      mockStored = value;
    },
  };
  return { useAccount: () => ({ data }), usePhoneData: (read: (values: typeof data) => unknown) => read(data) };
});

it("two quick changes are both kept", async () => {
  const { result } = await renderHook(useDockConfig);
  const [, change] = result.current;
  const add = (label: string) => change((now) => addFavoriteKey(now, { label, sequence: label }));
  expect(await Promise.all([add("one"), add("two")])).toEqual([true, true]);
  expect(JSON.parse(mockStored!).favorites.map(({ label }: { label: string }) => label)).toEqual(["one", "two"]);
});
