import { createAgentSendDelayController } from "../agentSendDelay";
import type { SettingsTransport } from "../sendPorts";

describe("AgentSendDelayController", () => {
  it("resets saving to false when load rejects while a select is in flight", async () => {
    let resolveSet: (() => void) | null = null;
    const setAppSetting = jest
      .fn<Promise<void>, [string, string]>()
      .mockImplementationOnce(
        () =>
          new Promise<void>((resolve) => {
            resolveSet = resolve;
          }),
      )
      .mockResolvedValue(undefined);

    const getAppSetting = jest.fn<Promise<unknown>, [string]>().mockRejectedValueOnce(new Error("boom"));

    const controller = createAgentSendDelayController({
      getAppSetting,
      setAppSetting,
    } as unknown as SettingsTransport);

    const firstSelect = controller.select(60);
    expect(controller.get().saving).toBe(true);

    await controller.load();
    expect(controller.get().loading).toBe(false);
    expect(controller.get().saving).toBe(false);

    resolveSet?.();
    await firstSelect;

    const secondResult = await controller.select(20);
    expect(secondResult).toBe(true);
    expect(controller.get().value).toBe(20);
    expect(setAppSetting).toHaveBeenCalledTimes(2);
    controller.dispose();
  });
});
