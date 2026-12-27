// @vitest-environment node
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { describe, expect, it } from "vitest";
import {
  buildDeepLink,
  classifySchemaCompatibility,
  decisionDeepLink,
  failedDeliveryState,
  isHeldDeliveryState,
  parseCanonicalDeliveryState,
  parseDeepLink,
  sessionDeepLink,
} from "./canonicalOutcome";
import {
  SCHEMA_MAJOR,
  TEAM_MACHINE_CAPABILITIES,
  type DeepLinkPanel,
  type GitWriteReceipt,
  type MutationFailedEvent,
  type SchemaCompatibility,
  type SchemaGate,
} from "./scopedContracts";
import { parseInputControlMessage } from "./terminalProtocol";

// The same fixture `remote::machine_protocol::tests` round-trips through the Rust wire types.
const golden = JSON.parse(
  readFileSync(resolve(__dirname, "../../../src-tauri/src/remote/fixtures/tm_wire_golden.json"), "utf8"),
);

describe("team-machine golden wire parity", () => {
  it("freezes the schema major and capability strings", () => {
    expect(golden.schemaMajor).toBe(SCHEMA_MAJOR);
    expect(golden.capabilities).toEqual([...TEAM_MACHINE_CAPABILITIES]);
  });

  it("parses inputAck and inputReset frames and refuses incomplete ones", () => {
    expect(parseInputControlMessage(golden.inputAck)).toEqual(golden.inputAck);
    expect(parseInputControlMessage(golden.inputReset)).toEqual(golden.inputReset);
    expect(parseInputControlMessage({ type: "inputAck", clientInstanceId: "c-1", inputEpoch: 2 })).toBeNull();
    expect(parseInputControlMessage({ ...golden.inputReset, nextEpoch: -1 })).toBeNull();
    expect(parseInputControlMessage({ type: "pong" })).toBeNull();
  });

  it("keeps a legacy remoteWrite free of the sequenced-input fields", () => {
    expect(Object.keys(golden.remoteWrite.legacy).sort()).toEqual(["data", "generation", "type"]);
    expect(golden.remoteWrite.sequenced).toMatchObject({ inputEpoch: 2, inputSeq: 9, clientInstanceId: "c-1" });
  });

  it("omits unset optional fields on mutation and git receipts", () => {
    const minimal: MutationFailedEvent = golden.mutationFailedEvent.minimal;
    expect("rollbackRevision" in minimal).toBe(false);
    const full: MutationFailedEvent = golden.mutationFailedEvent.full;
    expect(full.rollbackRevision).toBe(41);
    const receipt: GitWriteReceipt = golden.gitWriteReceipt;
    expect([receipt.op, receipt.status]).toEqual(["push", "applied"]);
  });

  it("round-trips every canonical delivery state and holds only unknown", () => {
    const states = golden.canonicalDeliveryStates.map(parseCanonicalDeliveryState);
    expect(states).toEqual(golden.canonicalDeliveryStates);
    expect(states.map(isHeldDeliveryState)).toEqual([false, false, false, true]);
    expect(parseCanonicalDeliveryState({ ...golden.canonicalDeliveryStates[3], held: false })).toBeNull();
    expect(parseCanonicalDeliveryState({ state: "partial" })).toBeNull();
    expect(failedDeliveryState("OPERATION_OUTCOME_UNKNOWN", "lost")).toEqual({
      state: "unknown",
      code: "OPERATION_OUTCOME_UNKNOWN",
      message: "lost",
      held: true,
    });
    expect(
      parseCanonicalDeliveryState({ state: "failed", code: "OPERATION_OUTCOME_UNKNOWN", message: "lost" }),
    ).toMatchObject({ state: "unknown", held: true });
  });

  it("classifies schema compatibility like the host", () => {
    for (const testCase of golden.schemaCompatibility as {
      local: SchemaGate;
      peer: SchemaGate;
      expected: SchemaCompatibility;
    }[]) {
      expect(classifySchemaCompatibility(testCase.local, testCase.peer)).toBe(testCase.expected);
    }
    const current: SchemaGate = { schemaMajor: SCHEMA_MAJOR, schemaFingerprint: "sha256:aa" };
    expect(classifySchemaCompatibility(current, { schemaMajor: SCHEMA_MAJOR + 1 })).toBe("incompatible");
    expect(classifySchemaCompatibility({}, current)).toBe("compatibleSkew");
  });

  it("builds and parses the canonical deep links byte-for-byte", () => {
    for (const testCase of golden.deepLinks as { panel: DeepLinkPanel; sessionRef: string; link: string }[]) {
      expect(buildDeepLink(testCase.panel, testCase.sessionRef)).toBe(testCase.link);
      expect(parseDeepLink(testCase.link)).toEqual({ panel: testCase.panel, sessionRef: testCase.sessionRef });
    }
    expect(decisionDeepLink("local:pty-1")).toBe("/?panel=decision&session=local%3Apty-1");
    expect(sessionDeepLink("local:pty-1")).toBe("/?panel=session&session=local%3Apty-1");
    for (const junk of [
      "/?panel=decision",
      "/?session=local%3Apty-1",
      "/?panel=terminal&session=x",
      "/?panel=decision&session=",
      "/?panel=decision&session=%zz",
      "/?panel=decision&session=x&extra=1",
      "?panel=decision&session=x",
    ]) {
      expect(parseDeepLink(junk)).toBeNull();
    }
  });
});
