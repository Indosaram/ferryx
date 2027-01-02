import { render } from "@testing-library/react-native";

import type { Target } from "../../connection/types";
import { type Computer, useComputer } from "./computer";

jest.mock("../../connection/ConnectionProvider", () => ({
  useConnection: () => null,
  useEngine: () => ({ access: { session: () => null } }),
  useLinkState: () => undefined,
}));

const TARGET: Target = { kind: "account", machineId: "m1", name: "Mac" };

const pendingAfterMicrotasks = async () => {
  for (let i = 0; i < 6; i++) await Promise.resolve();
  return "pending";
};

test("send and proxyRoute reject when aborted before a link exists", async () => {
  const box: { computer: Computer | null } = { computer: null };
  function Probe() {
    box.computer = useComputer(TARGET);
    return null;
  }
  await render(<Probe />);

  const sendAbort = new AbortController();
  const sending = box.computer!.send("/ping", { signal: sendAbort.signal });
  sendAbort.abort(new Error("cancelled"));
  const sendState = await Promise.race([
    sending.then(() => "resolved", () => "rejected"),
    pendingAfterMicrotasks(),
  ]);
  expect(sendState).toBe("rejected");

  const routeAbort = new AbortController();
  const routing = box.computer!.proxyRoute(routeAbort.signal);
  routeAbort.abort(new Error("cancelled"));
  const routeState = await Promise.race([
    routing.then(() => "resolved", () => "rejected"),
    pendingAfterMicrotasks(),
  ]);
  expect(routeState).toBe("rejected");
});
