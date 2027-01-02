import {
  adoptRemoteAll,
  adoptRemoteArchivedGoals,
  decodeJsonSafe,
  errorOf,
  fetchRemoteDevicePermission,
  fetchSupervisorConversation,
  fetchSupervisorMemory,
  fetchSupervisorSnapshot,
  getRemoteSetup,
  hasSupervisorCapability,
  postSupervisorMemory,
  postSupervisorRequest,
  runRemoteSetup,
  setRemoteLanePaused,
  shareSecretPayload,
  standbyHolderOf,
  startRemoteSupervisor,
} from "../remoteSupervisorApi";
import {
  HOST_UNKNOWN,
  SUPERVISOR_CAPABILITY,
  SUPERVISOR_OFFLINE,
  SUPERVISOR_STANDBY,
  SecretSharePort,
} from "../types";
import {
  FakeClock,
  FakeTransport,
  createTestApiDeps,
  jsonResponse,
  rawTextResponse,
} from "./testHelpers";

describe("remoteSupervisorApi", () => {
  const deps = createTestApiDeps();

  test("decodeJsonSafe catches SyntaxError and non-SyntaxError text() throws (Defect #4)", async () => {
    expect(await decodeJsonSafe(rawTextResponse(200, "{bad"))).toBeNull();
    expect(
      await decodeJsonSafe({
        status: 200,
        ok: true,
        text: () => Promise.reject(new TypeError("TextDecoder failed")),
      }),
    ).toBeNull();
  });

  test("errorOf maps nested envelope, legacy envelope, status fallbacks, and HOST_UNKNOWN", () => {
    const nested = errorOf(
      jsonResponse(400, {}),
      { error: { code: "BAD_INPUT", message: "missing field" } },
      deps,
    );
    expect(nested).toEqual({
      code: "BAD_INPUT",
      message: "missing field",
      status: 400,
    });

    const legacy = errorOf(
      jsonResponse(409, {}),
      { code: "ALREADY_RUNNING", message: "busy" },
      deps,
    );
    expect(legacy).toEqual({
      code: "ALREADY_RUNNING",
      message: "busy",
      status: 409,
    });

    expect(errorOf(jsonResponse(400, {}), null, deps).code).toBe("INVALID_REQUEST");
    expect(errorOf(jsonResponse(403, {}), null, deps).code).toBe("FORBIDDEN");
    expect(errorOf(jsonResponse(404, {}), null, deps).code).toBe("NOT_FOUND");
    expect(errorOf(jsonResponse(409, {}), null, deps).code).toBe("CONFLICT");
    expect(errorOf(jsonResponse(503, {}), null, deps).code).toBe(
      "SUPERVISOR_UNAVAILABLE",
    );
    expect(errorOf(jsonResponse(500, {}), null, deps).code).toBe("HTTP_ERROR");

    const hostUnknown = errorOf(
      jsonResponse(502, {}),
      { message: "relay: unknown host" },
      deps,
    );
    expect(hostUnknown).toEqual({
      code: HOST_UNKNOWN,
      message: `ERR:${HOST_UNKNOWN}`,
      status: 502,
    });
  });

  test("standbyHolderOf extracts holderMachineId and holderLabel on 409 SUPERVISOR_STANDBY", () => {
    const fromDetails = standbyHolderOf(409, {
      error: {
        code: SUPERVISOR_STANDBY,
        details: { holderMachineId: "m-2", holderLabel: "Studio Mac" },
      },
    });
    expect(fromDetails).toEqual({
      holderMachineId: "m-2",
      holderLabel: "Studio Mac",
    });

    const fromEnvelope = standbyHolderOf(409, {
      code: SUPERVISOR_STANDBY,
      holderMachineId: "m-3",
    });
    expect(fromEnvelope).toEqual({
      holderMachineId: "m-3",
      holderLabel: null,
    });

    expect(standbyHolderOf(400, { code: SUPERVISOR_STANDBY, holderMachineId: "m-2" })).toBeNull();
  });

  test("fetchRemoteDevicePermission validates permission and supervisorV1 capability", async () => {
    const transport = new FakeTransport();
    transport.enqueueResponse(
      jsonResponse(200, {
        permission: "control",
        capabilities: [SUPERVISOR_CAPABILITY],
      }),
    );
    const res = await fetchRemoteDevicePermission(transport.fetch);
    expect(res).toEqual({
      permission: "control",
      capabilities: [SUPERVISOR_CAPABILITY],
    });
    expect(hasSupervisorCapability(res?.capabilities)).toBe(true);

    transport.enqueueResponse(
      jsonResponse(200, { permission: "admin", capabilities: [] }),
    );
    const unknownPerm = await fetchRemoteDevicePermission(transport.fetch);
    expect(unknownPerm).toEqual({ permission: null, capabilities: [] });

    transport.enqueueError(new Error("network down"));
    expect(await fetchRemoteDevicePermission(transport.fetch)).toBeNull();
  });

  test("fetchSupervisorSnapshot handles 200, 404 unsupported, non-object 200, and offline", async () => {
    const transport = new FakeTransport();

    transport.enqueueResponse(
      jsonResponse(200, { setupRequired: false, lanes: [], sessions: [], version: 7 }),
    );
    const ok = await fetchSupervisorSnapshot(transport.fetch, deps);
    expect(ok.kind).toBe("ok");
    if (ok.kind === "ok") {
      expect(ok.snapshot.version).toBe(7);
    }

    transport.enqueueResponse(jsonResponse(404, {}));
    expect(await fetchSupervisorSnapshot(transport.fetch, deps)).toEqual({
      kind: "unsupported",
    });

    transport.enqueueResponse(jsonResponse(200, ["not-an-object"]));
    const invalid = await fetchSupervisorSnapshot(transport.fetch, deps);
    expect(invalid.kind).toBe("error");
    if (invalid.kind === "error") {
      expect(invalid.error.code).toBe("INVALID_RESPONSE");
    }

    transport.enqueueError(new Error("socket hang up"));
    const offline = await fetchSupervisorSnapshot(transport.fetch, deps);
    expect(offline.kind).toBe("error");
    if (offline.kind === "error") {
      expect(offline.error.code).toBe(SUPERVISOR_OFFLINE);
      expect(offline.error.status).toBeNull();
    }
  });

  test("injected clock timeout maps stalled request to OFFLINE", async () => {
    const clock = new FakeClock();
    const transport = new FakeTransport();
    transport.enqueueHandler(() => new Promise(() => {}));

    const pending = fetchSupervisorSnapshot(transport.fetch, deps, {
      clock,
      timeoutMs: 5_000,
    });
    clock.advanceBy(5_000);
    const result = await pending;
    expect(result.kind).toBe("error");
    if (result.kind === "error") {
      expect(result.error.code).toBe(SUPERVISOR_OFFLINE);
    }
  });

  test("setRemoteLanePaused, startRemoteSupervisor, and adoptRemoteArchivedGoals defaults", async () => {
    const transport = new FakeTransport();

    transport.enqueueResponse(jsonResponse(200, { changed: true }));
    const paused = await setRemoteLanePaused(transport.fetch, "lane-1", true, deps);
    expect(paused).toEqual({
      kind: "ok",
      value: { laneKey: "lane-1", paused: true, changed: true },
    });

    transport.enqueueResponse(jsonResponse(200, { started: true }));
    expect(await startRemoteSupervisor(transport.fetch, deps)).toEqual({
      kind: "ok",
      value: { started: true },
    });

    transport.enqueueResponse(jsonResponse(200, { adopted: ["g1", "g2"] }));
    expect(
      await adoptRemoteArchivedGoals(transport.fetch, ["g1", "g2", "g3"], deps),
    ).toEqual({ kind: "ok", value: { adopted: 2 } });

    transport.enqueueResponse(jsonResponse(200, {}));
    expect(
      await adoptRemoteArchivedGoals(transport.fetch, ["g1", "g2", "g3"], deps),
    ).toEqual({ kind: "ok", value: { adopted: 3 } });
  });

  test("setup and adopt-all endpoints map 403 cleanly (Defect #5)", async () => {
    const transport = new FakeTransport();
    transport.enqueueResponse(jsonResponse(403, {}));
    const setupRes = await getRemoteSetup(transport.fetch, deps);
    expect(setupRes.kind).toBe("error");
    if (setupRes.kind === "error") {
      expect(setupRes.error.code).toBe("FORBIDDEN");
    }

    transport.enqueueResponse(jsonResponse(200, { ready: true }));
    const runRes = await runRemoteSetup(
      transport.fetch,
      { importMemory: true, projects: ["p1"] },
      deps,
    );
    expect(runRes).toEqual({ kind: "ok", value: { ready: true } });

    transport.enqueueResponse(jsonResponse(200, { count: 4 }));
    expect(await adoptRemoteAll(transport.fetch, deps)).toEqual({
      kind: "ok",
      value: { count: 4 },
    });
  });

  test("request, conversation, and memory endpoints validate JSON object answers", async () => {
    const transport = new FakeTransport();

    transport.enqueueResponse(jsonResponse(200, { ok: true }));
    expect(
      await postSupervisorRequest(transport.fetch, { type: "ping" }, deps),
    ).toEqual({ kind: "ok", value: { ok: true } });

    transport.enqueueResponse(jsonResponse(200, { messages: [] }));
    expect(
      await fetchSupervisorConversation(transport.fetch, "proj 1", 42, deps),
    ).toEqual({ kind: "ok", value: { messages: [] } });
    expect(transport.requests[1].path).toBe(
      "/api/v1/supervisor/conversation?projectId=proj+1&after=42",
    );

    transport.enqueueResponse(jsonResponse(200, { rules: [] }));
    expect(await fetchSupervisorMemory(transport.fetch, deps)).toEqual({
      kind: "ok",
      value: { rules: [] },
    });

    transport.enqueueResponse(jsonResponse(200, { updated: true }));
    expect(
      await postSupervisorMemory(transport.fetch, { type: "teach" }, deps),
    ).toEqual({ kind: "ok", value: { updated: true } });
  });

  test("shareSecretPayload attaches sealedPayload and throws result.code on failure", async () => {
    const sent: unknown[] = [];
    const okPort: SecretSharePort = {
      send(req) {
        sent.push(req);
        return Promise.resolve({ ok: true });
      },
    };
    await shareSecretPayload(
      okPort,
      "ask-1",
      "req-1",
      { ciphertext: "abc" },
      deps,
    );
    expect(sent[0]).toEqual({
      endpoint: "/api/v1/inbox/answer",
      body: {
        askId: "ask-1",
        answer: "",
        requestId: "req-1",
        sealedPayload: { ciphertext: "abc" },
      },
    });

    const failPort: SecretSharePort = {
      send: () => Promise.resolve({ ok: false, code: "SECRET_REJECTED" }),
    };
    await expect(
      shareSecretPayload(failPort, "ask-1", "req-1", { ciphertext: "abc" }, deps),
    ).rejects.toThrow("SECRET_REJECTED");
  });
});
