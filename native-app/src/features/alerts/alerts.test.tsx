import { act, fireEvent, screen } from "@testing-library/react-native";
import { Alert } from "react-native";

import type { ResponseLike } from "../../connection/types";
import { answer, computer, layOut, openComputer, openPhone, openRow, PAIRED, type PhoneOptions, SIGNED_IN } from "../testing/phone";
import { phonePush } from "./testing/fakePush";

const HOST = "https://relay.ferryx.dev/host/attic";
const ON = { "ferryx.remote.phoneAlerts.studio": "1", "ferryx.remote.pushGrant.studio": "grant-1", "ferryx.remote.pushToken.studio": "token-1" };
const ok = () => answer({ ok: true });
const ROUTES = {
  "/api/v1/push/apns": () => answer({ ok: true, grant: "grant-1" }),
  "/api/v1/push/seal-key": ok,
  "/api/v1/push/apns/unsubscribe": () => answer(null, 204),
  "/api/v1/push/preferences": ok,
  "/api/v1/push/panel-presence": ok,
  "/api/v1/push/test": () => answer({ sent: 1, delivered: 1, removed: 0 }),
};
type Routes = Record<string, () => ResponseLike | Promise<ResponseLike>>;

beforeEach(() => {
  phonePush.reset();
  jest.spyOn(Alert, "alert").mockImplementation(() => undefined);
});

async function phoneWith(routes: Routes = {}, options: PhoneOptions = {}) {
  const studio = openComputer({ ...ROUTES, ...routes });
  const phone = await openPhone({ stored: SIGNED_IN, computers: [computer("studio")], open: async () => studio.connection, ...options });
  const asked = (path: string) => studio.asked.filter((call) => call.path === `/api/v1/push/${path}`).map((call) => call.body);
  return { ...phone, studio, asked };
}

async function settingsOf(routes?: Routes, options?: PhoneOptions) {
  const phone = await phoneWith(routes, options);
  await layOut("machines");
  await openRow("machine-account:studio");
  await phone.settled();
  await press("open-alerts");
  await phone.settled();
  return phone;
}

const press = async (testID: string) => {
  await fireEvent.press(screen.getByTestId(testID));
  await act(async () => new Promise<void>((resolve) => setImmediate(resolve)));
};

describe("turning alerts on", () => {
  it("asks for the permission, registers with the choices, and hands the key over before it counts as on", async () => {
    phonePush.permission = "ask";
    const { asked, kept } = await settingsOf();
    expect(phonePush.calls).toEqual([]);
    await press("phone-alerts");
    expect(phonePush.calls).toEqual(["ask", "reset grant-1"]);
    expect(asked("apns")).toEqual([{
      token: "token-1", sandbox: false, phoneNeedsInput: true, phoneFinishedMode: "longTurns", phoneErrorEnabled: true,
      phoneLoudness: { decision: null, finished: null, error: null },
    }]);
    expect(asked("seal-key")).toEqual([{ sealKeyB64: phonePush.keys.get("grant-1") }]);
    expect(Object.fromEntries([...kept].filter(([key]) => key.endsWith(".studio")))).toEqual(ON);
    expect(screen.getByTestId("phone-alerts")).toBeChecked();
  });

  it("sends the known key with the registration, and keeps the count of alerts", async () => {
    phonePush.keys.set("grant-1", "known-key");
    const { asked } = await settingsOf({}, { stored: { ...SIGNED_IN, "ferryx.remote.pushGrant.studio": "grant-1" } });
    await press("phone-alerts");
    expect(asked("apns")).toMatchObject([{ sealKeyB64: "known-key" }]);
    expect([asked("seal-key"), phonePush.calls]).toEqual([[], ["ask"]]);
  });

  it("takes the registration back when the computer does not take the key", async () => {
    const { asked, data } = await settingsOf({ "/api/v1/push/seal-key": () => answer({ message: "the key store is full" }, 500) });
    await press("phone-alerts");
    expect(asked("apns/unsubscribe")).toHaveLength(1);
    expect(data.alerts("studio").on).toBe(false);
    expect(screen.getByText(/the key store is full/)).toBeTruthy();
    expect(screen.getByTestId("phone-alerts")).not.toBeChecked();
  });

  it("says why without the permission, and leads to the settings", async () => {
    phonePush.permission = "ask";
    phonePush.answer = "denied";
    const { asked, app } = await settingsOf();
    await press("phone-alerts");
    expect(asked("apns")).toEqual([]);
    expect(screen.getByText(/Notifications are turned off for Ferryx/)).toBeTruthy();
    await fireEvent.press(screen.getByText("Settings"));
    expect(phonePush.calls).toContain("settings");
    // The person allowed them there.
    phonePush.permission = "granted";
    await act(async () => app.show(true));
    expect(screen.queryByText(/Notifications are turned off/)).toBeNull();
  });

  it("passes on what Apple said", async () => {
    phonePush.tokenError = "no valid aps-environment entitlement";
    await settingsOf();
    await press("phone-alerts");
    expect(screen.getByText(/no valid aps-environment entitlement/)).toBeTruthy();
  });

  it("says that a computer cannot reach Android phones, and that a build cannot be reached", async () => {
    phonePush.provider = "fcm";
    const { asked } = await settingsOf();
    await press("phone-alerts");
    expect(asked("fcm")).toHaveLength(1);
    expect(screen.getByText(/cannot send alerts to this kind of phone yet/)).toBeTruthy();
  });

  it("says so when the build has no push service", async () => {
    phonePush.provider = null;
    await settingsOf();
    expect(screen.getByText("This build of Ferryx cannot receive alerts.")).toBeTruthy();
    expect(screen.getByTestId("phone-alerts")).toBeDisabled();
  });
});

describe("the choices", () => {
  it("go to the computer while alerts are on, and back when it refuses", async () => {
    let status = 200;
    const { asked, data } = await settingsOf({ "/api/v1/push/preferences": () => answer({ message: "read-only" }, status) }, { stored: { ...SIGNED_IN, ...ON } });
    await press("alert-errors");
    expect(asked("preferences")).toMatchObject([{ phoneErrorEnabled: false, phoneNeedsInput: true }]);
    expect(data.alertChoices("studio").phoneErrorEnabled).toBe(false);
    status = 403;
    await press("alert-needs-input");
    expect(screen.getByText(/read-only/)).toBeTruthy();
    expect(data.alertChoices("studio").phoneNeedsInput).toBe(true);
    expect(screen.getByTestId("alert-needs-input")).toBeChecked();
  });

  it("stay on the phone while alerts are off", async () => {
    const { asked, kept } = await settingsOf();
    await press("alert-needs-input");
    expect(asked("preferences")).toEqual([]);
    expect(JSON.parse(kept.get("ferryx.remote.phoneAlertPrefs.studio")!)).toMatchObject({ phoneNeedsInput: false, phoneFinishedMode: "longTurns" });
  });

  it("tells the computer about privacy silence", async () => {
    phonePush.captured = true;
    const { asked, data } = await settingsOf();
    await press("privacy-silence");
    expect(data.privacySilence()).toBe(true);
    expect(asked("panel-presence")).toEqual([{ visible: false, screenCaptured: true, privacySilence: true }]);
  });
});

it("sends a test alert only while alerts are on, and says what came of it", async () => {
  let reply = answer({ sent: 1, delivered: 1 });
  const { asked } = await settingsOf({ "/api/v1/push/test": () => reply }, { stored: { ...SIGNED_IN, ...ON } });
  const send = () => press("send-test-alert");
  await send();
  expect(screen.getByText(/Test alert sent/)).toBeTruthy();
  reply = answer({ sent: 1, delivered: 0 });
  await send();
  expect(screen.getByText(/could not reach this phone/)).toBeTruthy();
  reply = answer({ code: "NOT_FOUND" }, 404);
  await send();
  expect(screen.getByText(/does not know this phone any more/)).toBeTruthy();
  await press("phone-alerts");
  await send();
  expect(asked("test")).toHaveLength(3);
});

describe("the registration", () => {
  it("follows a new token, without a question to the person", async () => {
    phonePush.keys.set("grant-1", "known-key");
    const { asked, data, settled } = await phoneWith({}, { stored: { ...SIGNED_IN, ...ON } });
    expect(asked("apns")).toEqual([]);
    phonePush.token = "token-2";
    await act(async () => phonePush.emit("token"));
    await settled();
    expect(asked("apns")).toMatchObject([{ token: "token-2", sealKeyB64: "known-key" }]);
    expect([data.alerts("studio").token, phonePush.calls]).toEqual(["token-2", []]);
  });

  it("ends with the sign-out, with its key and its choices", async () => {
    phonePush.keys.set("grant-1", "key").set("grant-2", "attic-key");
    const attic = { [`ferryx.remote.phoneAlerts.${HOST}`]: "1", [`ferryx.remote.pushGrant.${HOST}`]: "grant-2", [`ferryx.remote.pushToken.${HOST}`]: "token-1" };
    const phone = await phoneWith({}, { stored: { ...SIGNED_IN, ...ON, ...PAIRED, ...attic } });
    await phone.header("Account");
    await press("sign-out");
    const answers = jest.mocked(Alert.alert).mock.lastCall?.[2];
    await act(async () => answers?.find(({ style }) => style === "destructive")?.onPress?.());
    await phone.settled();
    const { asked, kept } = phone;
    expect(asked("apns/unsubscribe")).toHaveLength(1);
    expect([...kept.keys()].filter((key) => key.endsWith(".studio"))).toEqual([]);
    // A computer that was paired without the account goes on.
    expect([...phonePush.keys.keys()]).toEqual(["grant-2"]);
  });
});

describe("a tapped alert", () => {
  const TAP = { url: "/?panel=decision&session=mac%3As1", grant: "grant-1" };

  it("opens its computer with what it is about, also when it started the app", async () => {
    phonePush.tap = TAP;
    const { current } = await phoneWith({}, { stored: { ...SIGNED_IN, ...ON } });
    expect(current()).toMatchObject({ name: "Machine", params: { machine: "account:studio", alert: { panel: "decision", sessionRef: "mac:s1" } } });
  });

  it("stays where it is for a link that no computer writes, and lists the computers for a stranger's", async () => {
    const { current, settled } = await settingsOf({}, { stored: { ...SIGNED_IN, ...ON } });
    const tap = async (next: typeof TAP) => {
      phonePush.tap = next;
      await act(async () => phonePush.emit("tap"));
      await settled();
    };
    await tap({ url: "https://evil.test/?panel=decision", grant: "grant-1" });
    expect(current()?.name).toBe("Alerts");
    await tap({ ...TAP, grant: "stranger" });
    expect(current()?.name).toBe("Machines");
  });
});

it("lists the computers in the account's settings when there are several", async () => {
  const phone = await phoneWith({}, { stored: { ...SIGNED_IN, ...ON }, computers: [computer("studio"), computer("attic")] });
  await phone.header("Account");
  await press("open-alerts");
  expect(screen.getByTestId("alerts-of-studio")).toHaveTextContent(/On/);
  await press("alerts-of-attic");
  expect(phone.current()).toMatchObject({ name: "Alerts", params: { machine: "account:attic" } });
  expect(screen.getByTestId("phone-alerts")).not.toBeChecked();
});
