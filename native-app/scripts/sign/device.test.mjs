import { expect, test } from "bun:test";
import { chooseProfile } from "./device.mjs";
import { TEAM_ID } from "./targets.mjs";

const profile = (expires, certificates, devices = ["PHONE"], id = `${TEAM_ID}.*`) => ({
  expires, certificates, devices, entitlements: { "application-identifier": id, "get-task-allow": true },
});
const pick = profiles => chooseProfile(profiles, { device: "PHONE", identities: ["MINE"], now: new Date("2027-01-01") });

test("takes the wildcard profile that lists the phone and matches a key of this Mac", () => {
  const good = profile("2027-08-13", ["OTHER", "MINE"]);
  const others = [profile("2028-01-01", ["OTHER"]), profile("2028-01-01", ["MINE"], ["TABLET"]),
    profile("2028-01-01", ["MINE"], ["PHONE"], `${TEAM_ID}.com.ferryx.mobile`), profile("2026-01-01", ["MINE"])];
  expect(pick([...others, good])).toEqual({ profile: good, identity: "MINE" });
  expect(() => pick(others)).toThrow("no development wildcard profile");
});
