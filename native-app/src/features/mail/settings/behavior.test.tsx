import { act, fireEvent, screen } from "@testing-library/react-native";

import { deferred } from "../../../connection/testing/fakes";
import { MailError } from "../data";
import { assistantDelayOf } from "./BehaviorScreen";
import { isOn, openSettings } from "./testing";
import { behaviorWords as say } from "./words/behavior";

const PREFS = "mail_behavior_prefs";
const DELAY = "agent.mail_send_delay_seconds";

/** Answers with what was stored last. */
function keep(stored: Record<string, unknown>) {
  return {
    stored,
    GetAppSetting: (key: string) => (key in stored ? JSON.stringify(stored[key]) : null),
    SetAppSetting: (key: string, value: unknown) => void (stored[key] = value) as unknown as null,
  };
}

test("a changed setting keeps what this app does not know", async () => {
  const { stored, ...answers } = keep({ [PREFS]: { version: 1, revision: 2, sidebar_width: 280, auto_save_drafts: true } });
  const app = await openSettings("MailBehavior", answers);
  await app.press("behavior-auto-save");
  expect(stored[PREFS]).toEqual({ version: 1, revision: 3, sidebar_width: 280, auto_save_drafts: false });
  await app.choose("behavior-undo-send", say.composition.seconds(10));
  expect(stored[PREFS]).toMatchObject({ revision: 4, sidebar_width: 280, auto_save_drafts: false, undo_send_delay: 10 });
});

test("a refused change goes back to what is stored", async () => {
  const { stored, ...answers } = keep({ [PREFS]: { version: 1, auto_save_drafts: true } });
  const write = deferred<null>();
  const app = await openSettings("MailBehavior", { ...answers, SetAppSetting: () => write.promise });
  await app.press("behavior-auto-save");
  expect(isOn("behavior-auto-save")).toBe(false);
  await act(async () => write.reject(new MailError("MAIL_FAILED", "disk full")));
  await app.settled();
  expect(isOn("behavior-auto-save")).toBe(true);
});

test("settings that cannot be read are not shown as if they were the defaults", async () => {
  let down = true;
  const app = await openSettings("MailBehavior", {
    GetAppSetting: (key) => {
      if (down && key === PREFS) throw new MailError("MAIL_UNAVAILABLE", "down");
      return key === PREFS ? JSON.stringify({ auto_save_drafts: false }) : null;
    },
  });
  expect(screen.queryByTestId("behavior-auto-save")).toBeNull();
  down = false;
  await fireEvent.press(screen.getByText(say.retry));
  await app.settled();
  expect(isOn("behavior-auto-save")).toBe(false);
});

test("the delay of an assistant is a setting of its own", async () => {
  const { stored, ...answers } = keep({ [DELAY]: 20 });
  const app = await openSettings("MailBehavior", answers);
  await app.choose("behavior-agent-send-delay", say.composition.seconds(60));
  expect(stored[DELAY]).toBe("60");
  expect([10, "60", 0, "bad", null].map(assistantDelayOf)).toEqual([10, 60, 30, 30, 30]);
});
