import { ConnectionError, faultOf } from "./faults";

test("a stopped account carries what the service said about its plan", () => {
  const details = { plan: "free", status: "stopped", graceEndsAt: 1_798_000_000, stoppedAt: 1_798_000_100 };
  expect(faultOf(new ConnectionError("REMOTE_SUSPENDED", "", 402, undefined, details))).toEqual({
    code: "PLAN_LIMIT",
    plan: { suspended: true, plan: "free", graceEndsAt: 1_798_000_000, stoppedAt: 1_798_000_100 },
  });
});

test("a full plan is no stopped account, and values that are no numbers are left out", () => {
  const details = { plan: "", limit: 3, used: "4", stoppedAt: -1 };
  expect(faultOf(new ConnectionError("PLAN_LIMIT_REACHED", "", 402, undefined, details))).toEqual({
    code: "PLAN_LIMIT",
    plan: { suspended: false, limit: 3 },
  });
});
