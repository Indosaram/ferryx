import { describe, expect, test } from "bun:test";
import { entitlementsFor, planSigning } from "./sign.mjs";
import { APP_GROUP, CARPLAY_ENTITLEMENT, SIGN_TARGETS, TEAM_ID } from "./targets.mjs";

const now = new Date("2027-01-01T00:00:00Z");
const CERTIFICATE = "A".repeat(40);
const profile = (bundleId, entitlements = {}) => ({
  name: bundleId,
  expires: "2027-06-15T04:15:39Z",
  deviceCount: 2,
  certificates: [CERTIFICATE],
  entitlements: {
    "application-identifier": `${TEAM_ID}.${bundleId}`,
    "get-task-allow": false,
    "com.apple.security.application-groups": [APP_GROUP],
    "keychain-access-groups": [`${TEAM_ID}.*`],
    ...(bundleId === "com.ferryx.mobile" && { "aps-environment": "production" }),
    ...entitlements,
  },
});
const profiles = SIGN_TARGETS.map(({ bundleId }) => profile(bundleId));
const bundles = SIGN_TARGETS.map(({ bundleId }) => ({ bundleId, path: `/x/${bundleId}` }));
const plan = (changes = {}) =>
  planSigning(changes.bundles ?? bundles, changes.profiles ?? profiles, { identity: CERTIFICATE, now, ...changes.options });

describe("planSigning", () => {
  test("gives every bundle the profile of its own bundle id", () => {
    const { jobs, problems } = plan();
    expect(problems).toEqual([]);
    expect(jobs.map(job => [job.bundle.bundleId, job.profile.name])).toEqual(
      SIGN_TARGETS.map(({ bundleId }) => [bundleId, bundleId]),
    );
  });

  test("refuses a profile without the App Group and names the entitlement", () => {
    const bad = profile("com.ferryx.mobile.notify", { "com.apple.security.application-groups": [] });
    const { problems } = plan({ profiles: profiles.map(p => (p.name === bad.name ? bad : p)) });
    expect(problems).toHaveLength(1);
    expect(problems[0]).toContain("com.apple.security.application-groups");
  });

  test("refuses a wrong app id and an unknown extension", () => {
    const renamed = [{ bundleId: "com.ferryx.mobile.next", path: "/x/Ferryx.app" }, ...bundles.slice(1)];
    expect(plan({ bundles: renamed }).problems.join("\n")).toContain("com.ferryx.mobile.next");
    const extra = [...bundles, { bundleId: "com.ferryx.mobile.widget", path: "/x/W.appex" }];
    expect(plan({ bundles: extra }).problems).toEqual(["W.appex has the unknown bundle id com.ferryx.mobile.widget"]);
  });

  test("refuses a missing extension, a missing profile and a foreign certificate", () => {
    expect(plan({ bundles: bundles.slice(0, 3) }).problems).toHaveLength(1);
    expect(plan({ profiles: profiles.slice(0, 3) }).problems).toHaveLength(1);
    expect(plan({ options: { identity: "B".repeat(40) } }).problems).toHaveLength(4);
  });

  test("the Tauri mode needs CarPlay, and a CarPlay app cannot be signed without the mode", () => {
    expect(plan({ options: { tauri: true } }).problems.join("\n")).toContain(CARPLAY_ENTITLEMENT);
    const carplay = [{ ...bundles[0], carplayScene: true }, ...bundles.slice(1)];
    expect(plan({ bundles: carplay }).problems.join("\n")).toContain("--tauri");
  });
});

describe("entitlementsFor", () => {
  test("keeps the app's keychain group first and gives push only to the app", () => {
    const [app, notify] = SIGN_TARGETS.map((target, index) => entitlementsFor(target, profiles[index]));
    expect(app["keychain-access-groups"]).toEqual([
      `${TEAM_ID}.com.ferryx.mobile`,
      `${TEAM_ID}.com.ferryx.mobile.push-seal`,
    ]);
    expect(app["aps-environment"]).toBe("production");
    expect(notify["keychain-access-groups"]).toEqual([`${TEAM_ID}.com.ferryx.mobile.push-seal`]);
    expect(notify).not.toHaveProperty("aps-environment");
  });
});
