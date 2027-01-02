import { fireEvent, screen } from "@testing-library/react-native";

import { computer, layOut, openPhoneAtComputers, openRow, PAIRED, pressInList, SIGNED_IN } from "../testing/phone";

jest.mock("../../connection/ConnectionStrip", () => {
  const mockReact = jest.requireActual("react");
  const mockRN = jest.requireActual("react-native");
  return {
    ConnectionStrip: ({ onSignIn }: { onSignIn?: () => void }) =>
      onSignIn ? mockReact.createElement(mockRN.Pressable, { testID: "strip-sign-in", onPress: onSignIn }) : null,
  };
});

afterEach(() => jest.restoreAllMocks());

test("tapping sign-in on MachineToolsScreen returns to MachineScreen", async () => {
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN, computers: [computer("studio")] });
  await layOut("machines");
  await openRow("machine-account:studio");
  await phone.settled();
  await fireEvent.press(screen.getByTestId("open-tools"));
  await phone.settled();
  expect(phone.navigation.getCurrentRoute()).toMatchObject({ name: "MachineTools" });
  await fireEvent.press(screen.getByTestId("strip-sign-in"));
  expect(phone.navigation.getCurrentRoute()).toMatchObject({ name: "Machine" });
});

test("re-signing from a paired computer forgets it without ending the account session", async () => {
  const phone = await openPhoneAtComputers({ stored: { ...SIGNED_IN, ...PAIRED }, computers: [computer("studio")] });
  await layOut("machines");
  await pressInList(screen.getByTestId(/^machine-paired:/));
  await phone.settled();
  await fireEvent.press(screen.getByTestId("strip-sign-in"));
  await phone.settled();
  expect(phone.data.hosts()).toHaveLength(0);
  expect(phone.data.session()).not.toBeNull();
});

test("a storage failure while forgetting a computer during sign-in is caught", async () => {
  const warn = jest.spyOn(console, "warn").mockImplementation(() => {});
  const phone = await openPhoneAtComputers({ stored: { ...SIGNED_IN, ...PAIRED } });
  jest.spyOn(phone.data, "forgetHost").mockRejectedValueOnce(new Error("disk full"));
  await layOut("machines");
  await pressInList(screen.getByTestId(/^machine-paired:/));
  await phone.settled();
  await fireEvent.press(screen.getByTestId("strip-sign-in"));
  await phone.settled();
  expect(warn).toHaveBeenCalledWith("A computer was not removed", "Error");
  expect(phone.data.session()).not.toBeNull();
});
