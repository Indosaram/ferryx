import { strings } from "../../strings";
import { refused, RELAY } from "../testing/phone";
import { enteredCode, joinError, scannedCode } from "./joinCode";

const say = strings.machines.addComputer.errors;

test.each([
  ["abcd efgh", { code: "ABCD-EFGH" }],
  ["ABCD-2345", { code: "ABCD-2345" }],
  ["abcd-efg", null],
  ["abcd-efgh9", null],
  [`${RELAY}/approve?code=abcd-efgh`, { code: "ABCD-EFGH" }],
  ["https://evil.test/approve?code=ABCD-EFGH", { error: "otherServer" }],
])("typed: %s", (text, expected) => expect(enteredCode(text, RELAY)).toEqual(expected));

test.each([
  [`${RELAY}/approve?code=ABCD-EFGH`, { code: "ABCD-EFGH" }],
  ["ABCDEFGH", { code: "ABCD-EFGH" }],
  ["https://relay.ferryx.dev.evil.test/approve?code=ABCD-EFGH", { error: "otherServer" }],
  ["http://relay.ferryx.dev/approve?code=ABCD-EFGH", { error: "otherServer" }],
  [`${RELAY}/login?code=ABCD-EFGH`, { error: "notFerryx" }],
  [`${RELAY}/approve`, { error: "notFerryx" }],
  ["WIFI:S:home;;", { error: "notFerryx" }],
])("scanned: %s", (text, expected) => expect(scannedCode(text, RELAY)).toEqual(expected));

test("each refusal has its own sentence", () => {
  expect(joinError(refused("MACHINE_REQUEST_EXPIRED", 410))).toBe(say.expired);
  expect(joinError(refused("MACHINE_REQUEST_FOREIGN_ACCOUNT", 403))).toBe(say.foreign);
  expect(joinError(refused("SOMETHING", 500))).toBe(say.failed);
  expect(joinError(new TypeError("Network request failed"))).toBe(say.unreachable);
});
