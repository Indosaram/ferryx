import { act, render } from "@testing-library/react-native";

import { ConnectionProvider } from "../../connection/ConnectionProvider";
import type { Engine } from "../../connection/engine";
import { fakeApp, manualClock, settle } from "../../connection/testing/fakes";
import { openComputer } from "../testing/phone";
import { usePanelPresence } from "./usePanelPresence";
import { phonePush } from "./testing/fakePush";

const mockClock = manualClock();
jest.mock("../account/AccountProvider", () => ({ useAccount: () => ({ clock: mockClock }), usePhoneData: () => false }));

it("tells the computer while decisions are shown, and that they are gone", async () => {
  phonePush.reset();
  const app = fakeApp();
  const studio = openComputer();
  const Panel = ({ shown }: { shown: boolean }) => {
    usePanelPresence(studio.connection, shown);
    return null;
  };
  const tree = (shown: boolean) => (
    <ConnectionProvider access={{} as never} hosts={{} as never} engine={{ app: app.port, dispose() {} } as unknown as Engine}>
      <Panel shown={shown} />
    </ConnectionProvider>
  );
  const warnings = jest.spyOn(console, "warn").mockImplementation(() => undefined);
  const reports = () => studio.asked.splice(0).map(({ body }) => body);
  const view = await render(tree(true));
  await act(settle);
  const shown = { visible: true, screenCaptured: false, privacySilence: false };
  expect(reports()).toEqual([shown]);
  await act(async () => mockClock.advance(45_000));
  expect(reports()).toEqual([shown]);
  phonePush.captured = true;
  await act(async () => phonePush.emit("captured", { captured: true }));
  expect(reports()).toEqual([{ ...shown, screenCaptured: true }]);
  await act(async () => app.show(false));
  await act(async () => mockClock.advance(45_000));
  expect(reports()).toEqual([{ ...shown, visible: false, screenCaptured: true }]);
  await view.rerender(tree(false));
  await act(settle);
  expect(reports()).toEqual([{ ...shown, visible: false, screenCaptured: true }]);
  await act(async () => mockClock.advance(90_000));
  expect(reports()).toEqual([]);
  // Gone and back at once, while the computer is slow: the last word is that it is shown.
  let answerFirst = () => {};
  const fetch = jest.spyOn(studio.connection, "fetch").mockImplementationOnce(async () => {
    await new Promise<void>((resolve) => (answerFirst = resolve));
    return { status: 204, headers: {}, body: new Uint8Array() };
  });
  await act(async () => app.show(true));
  await view.rerender(tree(true));
  await view.rerender(tree(false));
  await view.rerender(tree(true));
  await act(settle);
  await act(async () => answerFirst());
  await act(settle);
  expect(fetch.mock.calls.map(([, init]) => JSON.parse(init!.body as string).visible)).toEqual([true, false, true]);
  warnings.mockRestore();
});
