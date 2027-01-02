import {
  AGENT_SEND_DELAY_DEFAULT,
  AGENT_SEND_DELAY_KEY,
  createAgentSendDelayController,
  parseAgentSendDelay,
} from "../agentSendDelay";
import type { SettingsTransport } from "../sendPorts";
import { createDeferred, flushMicrotasks } from "./testHelpers";

describe("parseAgentSendDelay", () => {
  it("accepts valid options and rejects trailing garbage (Contract §8 fix)", () => {
    expect(parseAgentSendDelay("10")).toBe(10);
    expect(parseAgentSendDelay('"20"')).toBe(20);
    expect(parseAgentSendDelay(60)).toBe(60);
    expect(parseAgentSendDelay("10abc")).toBe(AGENT_SEND_DELAY_DEFAULT);
    expect(parseAgentSendDelay("0")).toBe(AGENT_SEND_DELAY_DEFAULT);
    expect(parseAgentSendDelay("45")).toBe(AGENT_SEND_DELAY_DEFAULT);
    expect(parseAgentSendDelay(null)).toBe(AGENT_SEND_DELAY_DEFAULT);
  });
});

describe("createAgentSendDelayController", () => {
  it("blocks edits while initial load is in flight (Contract §8 fix)", async () => {
    const loadDeferred = createDeferred<unknown>();
    const setSpy = jest.fn(async () => undefined);
    const transport: SettingsTransport = {
      getAppSetting: () => loadDeferred.promise,
      setAppSetting: setSpy,
    };
    const ctrl = createAgentSendDelayController(transport);

    const loadPromise = ctrl.load();
    expect(ctrl.get().loading).toBe(true);
    expect(await ctrl.select(60)).toBe(false);
    expect(setSpy).not.toHaveBeenCalled();

    loadDeferred.resolve("20");
    await loadPromise;
    expect(ctrl.get()).toEqual({ value: 20, loading: false, saving: false, errorCode: null });
  });

  it("optimistically updates and reverts on save failure", async () => {
    const saveDeferred = createDeferred<void>();
    const transport: SettingsTransport = {
      getAppSetting: async () => "20",
      setAppSetting: () => saveDeferred.promise,
    };
    const ctrl = createAgentSendDelayController(transport);
    await ctrl.load();

    const savePromise = ctrl.select(60);
    expect(ctrl.get()).toEqual({ value: 60, loading: false, saving: true, errorCode: null });

    saveDeferred.reject({ code: "SAVE_FAILED", message: "offline" });
    expect(await savePromise).toBe(false);
    expect(ctrl.get()).toEqual({
      value: 20,
      loading: false,
      saving: false,
      errorCode: "SAVE_FAILED",
    });
  });

  it("writes stringified integer under AGENT_SEND_DELAY_KEY", async () => {
    const setSpy = jest.fn(async () => undefined);
    const transport: SettingsTransport = {
      getAppSetting: async () => {
        throw new Error("offline");
      },
      setAppSetting: setSpy,
    };
    const ctrl = createAgentSendDelayController(transport);
    await ctrl.load();
    expect(ctrl.get().value).toBe(AGENT_SEND_DELAY_DEFAULT);

    expect(await ctrl.select(10)).toBe(true);
    await flushMicrotasks();
    expect(setSpy).toHaveBeenCalledWith(AGENT_SEND_DELAY_KEY, "10");
  });
});
