import { afterEach, beforeEach, expect, it, vi } from "vitest";

vi.mock("../api", () => ({ getAccount: vi.fn(), startOAuth2: vi.fn(async () => "state"), reconnectAccount: vi.fn(async () => undefined) }));

import * as api from "../api";
import { getMailTransport, setMailTransport } from "../../shellTransport";
import { reconnectMailAccount } from "../reconnect";
import type { AccountResponse } from "../types";

beforeEach(() => {
  vi.clearAllMocks();
});
afterEach(() => {
  setMailTransport(null);
});

it.each([
  ["oauth2_gmail", "imap", "gmail"],
  ["oauth2_outlook", "imap", "outlook"],
  ["oauth2_outlook", "graph", "outlook_graph"],
  ["password", "imap", null],
])("repairs a phone account of type %s over %s", async (authType, protocol, provider) => {
  setMailTransport({ ...getMailTransport(), kind: "mobile" });
  vi.mocked(api.getAccount).mockResolvedValue({ auth_type: authType, protocol } as AccountResponse);

  await reconnectMailAccount("acc-1");

  expect(vi.mocked(api.startOAuth2).mock.calls).toEqual(provider ? [[provider, "acc-1"]] : []);
  expect(vi.mocked(api.reconnectAccount).mock.calls).toEqual(provider ? [] : [["acc-1"]]);
});
