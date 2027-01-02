import { act, fireEvent, screen } from "@testing-library/react-native";
import { Alert, type AlertButton } from "react-native";

import { SIGNED_IN } from "../../testing/phone";
import { MailError, type Wire } from "../data";
import { openSettings } from "./testing";

const sync = (state: Wire.DecisionSync["state"]): Wire.DecisionSync => ({ state, lastSyncedAt: 0, error: null });

test("the sync makes a key, shows its recovery code, and asks before a reset", async () => {
  const ask = jest.spyOn(Alert, "alert").mockImplementation(() => undefined);
  const { fake, press, settled } = await openSettings("MailBehavior", {
    MailSyncConfigure: () => sync("notSetUp"),
    MailSyncCreate: () => sync("on"),
    MailSyncRecovery: () => ({ code: "ABCD-1234", qrSvg: "<svg/>" }),
    MailSyncReset: () => sync("notSetUp"),
  }, {}, SIGNED_IN);
  await press("sync-create");
  await press("sync-recovery-toggle");
  expect(screen.getByTestId("sync-recovery-code").props.children).toBe("ABCD-1234");
  await press("sync-reset");
  expect(fake.called("MailSyncReset")).toEqual([]);
  await act(async () => (ask.mock.calls[0]?.[2] as AlertButton[])[1]?.onPress?.());
  await settled();
  expect(fake.called("MailSyncReset")).toEqual([[]]);
  expect(screen.queryByTestId("sync-recovery-code")).toBeNull();
  ask.mockRestore();
});

test("a wrong recovery code keeps asking for one", async () => {
  const { fake, press } = await openSettings("MailBehavior", {
    MailSyncConfigure: () => sync("needsKey"),
    MailSyncJoin: () => {
      throw new MailError("MAIL_SYNC_INVALID_CODE", "wrong");
    },
  }, {}, SIGNED_IN);
  await fireEvent.changeText(screen.getByTestId("sync-code-input"), "WRONG-CODE");
  await press("sync-join");
  expect(fake.called("MailSyncJoin")).toEqual([["WRONG-CODE"]]);
  expect(screen.getByTestId("sync-code-input").props.value).toBe("WRONG-CODE");
});
