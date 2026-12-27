import { describe, expect, test } from "bun:test";
import { mailSettingsWarning } from "./mail-settings.mjs";

const named = (args, env) => [...(mailSettingsWarning(args, env) ?? "").matchAll(/FERRYX_\w+/g)].map(([name]) => name);

describe("mail settings of a release build", () => {
  test("each platform's missing or blank settings are named", () => {
    expect(named(["ios", "build", "--export-method", "app-store-connect"], {}))
      .toEqual(["FERRYX_GOOGLE_IOS_CLIENT_ID", "FERRYX_MAIL_GMAIL_TOPIC"]);
    expect(named(["android", "build", "--aab"], { FERRYX_MAIL_GMAIL_TOPIC: "projects/p/topics/t", FERRYX_GOOGLE_SERVER_CLIENT_ID: " " }))
      .toEqual(["FERRYX_MICROSOFT_ANDROID_SIGNATURE_HASH", "FERRYX_GOOGLE_SERVER_CLIENT_ID"]);
  });

  test("a configured release and a build that is not a release say nothing", () => {
    expect(mailSettingsWarning(["ios", "build"], { FERRYX_GOOGLE_IOS_CLIENT_ID: "id", FERRYX_MAIL_GMAIL_TOPIC: "topic" })).toBeNull();
    for (const args of [["ios", "build", "--debug"], ["android", "build", "-d"], ["android", "dev"], ["info"], []]) {
      expect(mailSettingsWarning(args, {})).toBeNull();
    }
  });
});
