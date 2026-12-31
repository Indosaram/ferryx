import { describe, expect, test } from "bun:test";
import { profileProblems, setProblems } from "./check-profiles.mjs";
import { APP_GROUP, CARPLAY_ENTITLEMENT, SIGN_TARGETS } from "./targets.mjs";

const now = new Date("2027-01-01T00:00:00Z");
const profile = (bundleId, entitlements = {}, fields = {}) => ({
  name: bundleId,
  expires: "2027-06-15T04:15:39Z",
  deviceCount: 3,
  entitlements: {
    "application-identifier": `5DUM8WPB4C.${bundleId}`,
    "get-task-allow": false,
    "com.apple.security.application-groups": [APP_GROUP],
    "keychain-access-groups": ["5DUM8WPB4C.*", "com.apple.token"],
    ...(bundleId === "com.ferryx.mobile" && { "aps-environment": "production" }),
    ...entitlements,
  },
  ...fields,
});

describe("profileProblems", () => {
  test("accepts a complete profile for every target", () => {
    for (const { bundleId } of SIGN_TARGETS) expect(profileProblems(profile(bundleId), { now })).toEqual([]);
  });

  test.each([
    ["com.apple.security.application-groups", undefined],
    ["com.apple.security.application-groups", []],
    ["aps-environment", undefined],
    ["aps-environment", "development"],
    ["keychain-access-groups", ["5DUM8WPB4C.com.ferryx.mobile"]],
  ])("names %s when it is %p", (entitlement, value) => {
    const problems = profileProblems(profile("com.ferryx.mobile", { [entitlement]: value }), { now });
    expect(problems).toHaveLength(1);
    expect(problems[0]).toContain(entitlement);
  });

  test("a development profile needs the development push environment", () => {
    const development = { "get-task-allow": true, "aps-environment": "development" };
    expect(profileProblems(profile("com.ferryx.mobile", development), { now })).toEqual([]);
  });

  test("CarPlay is required only when asked for, and only of the app", () => {
    expect(profileProblems(profile("com.ferryx.mobile"), { now, carplay: true })[0]).toContain(CARPLAY_ENTITLEMENT);
    expect(profileProblems(profile("com.ferryx.mobile.share"), { now, carplay: true })).toEqual([]);
  });

  test("rejects an expired profile and another app's profile", () => {
    expect(profileProblems(profile("com.ferryx.mobile", {}, { expires: "2026-12-31T00:00:00Z" }), { now })).toHaveLength(1);
    expect(profileProblems(profile("com.ferryx.app"), { now })).toHaveLength(1);
  });
});

describe("setProblems", () => {
  const complete = SIGN_TARGETS.map(({ bundleId }) => profile(bundleId));

  test("needs one kind of profile for every target", () => {
    expect(setProblems(complete)).toEqual([]);
    expect(setProblems(complete.slice(1))).toHaveLength(1);
    expect(setProblems([...complete.slice(1), profile("com.ferryx.mobile", {}, { deviceCount: 0 })])).toHaveLength(1);
  });
});
