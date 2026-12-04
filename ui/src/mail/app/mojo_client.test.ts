import { beforeEach, describe, expect, it, vi } from "vitest";

type Handler = (event: { payload: unknown }) => void;
const mocks = vi.hoisted(() => ({
  invoke: vi.fn(),
  listen: vi.fn(),
  openUrl: vi.fn(),
  handlers: new Map<string, Handler>(),
}));
vi.mock("@tauri-apps/api/core", () => ({ invoke: (...args: unknown[]) => mocks.invoke(...args) }));
vi.mock("@tauri-apps/api/event", () => ({ listen: (...args: unknown[]) => mocks.listen(...args) }));
vi.mock("@tauri-apps/plugin-opener", () => ({ openUrl: (...args: unknown[]) => mocks.openUrl(...args) }));

async function load() {
  vi.resetModules();
  return import("./mojo_client");
}

function fire(payload: unknown) {
  const handler = mocks.handlers.get("mail://event");
  if (!handler) throw new Error("mail://event listener not registered");
  handler({ payload });
}

beforeEach(() => {
  mocks.handlers.clear();
  mocks.invoke.mockReset().mockResolvedValue(null);
  mocks.openUrl.mockReset().mockResolvedValue(undefined);
  mocks.listen.mockReset().mockImplementation(async (name: string, handler: Handler) => {
    mocks.handlers.set(name, handler);
    return () => mocks.handlers.delete(name);
  });
});

describe("mail transport", () => {
  it("sends a UI method to the daemon with its positional arguments, BigInt as text", async () => {
    mocks.invoke.mockResolvedValueOnce([{ id: "e1" }]);
    const { handler } = await load();
    const result = await handler.listEmails("acc", "inbox", 50n, 0n);
    expect(mocks.invoke).toHaveBeenCalledWith("cmd_mail_call", { method: "ListEmails", args: ["acc", "inbox", "50", "0"] });
    expect(result).toEqual({ ok: true, resultJson: '[{"id":"e1"}]' });
  });

  it("answers values the UI parses back, including no value and a bare string", async () => {
    const { handler } = await load();
    mocks.invoke.mockResolvedValueOnce(null);
    const moved = await handler.moveEmail("e1", "spam");
    expect(JSON.parse(moved.resultJson)).toBeNull();
    mocks.invoke.mockResolvedValueOnce("compact");
    const setting = await handler.getAppSetting("mail.density");
    expect(JSON.parse(setting.resultJson)).toBe("compact");
  });

  it("answers a backend refusal as the not-ok result the UI already handles", async () => {
    mocks.invoke.mockRejectedValueOnce({ code: "MAIL_FAILED", message: "no such email" });
    const { handler } = await load();
    expect(await handler.getEmail("missing")).toEqual({ ok: false, resultJson: "no such email" });
  });

  it("routes backend events to the callback router listeners and stops after removal", async () => {
    const { callbackRouter } = await load();
    const arrivals: unknown[][] = [];
    const id = callbackRouter.onNewMail.addListener((...args: unknown[]) => arrivals.push(args));
    let accountsChanged = 0;
    callbackRouter.onAccountsChanged.addListener(() => accountsChanged++);
    await vi.waitFor(() => expect(mocks.handlers.has("mail://event")).toBe(true));
    expect(mocks.invoke).toHaveBeenCalledWith("cmd_mail_watch");

    fire({ kind: "newMail", accountId: "a", emailId: "e", messageId: "m", sender: "s", subject: "t", cursor: 1, epoch: 2 });
    fire({ kind: "accountsChanged", accountId: "a" });
    expect(arrivals).toEqual([["a", "e", "m"]]);
    expect(accountsChanged).toBe(1);

    callbackRouter.removeListener(id);
    fire({ kind: "newMail", accountId: "a", emailId: "e2", messageId: "m2", sender: "s", subject: "t", cursor: 2, epoch: 2 });
    expect(arrivals).toHaveLength(1);
  });

  it("opens the OAuth consent page in the system browser and returns its state", async () => {
    mocks.invoke.mockResolvedValueOnce({ state: "st", auth_url: "https://accounts.example/consent" });
    const { handler } = await load();
    const started = await handler.beginOAuth("gmail", "");
    expect(mocks.invoke).toHaveBeenCalledWith("cmd_mail_call", { method: "OAuthLoopbackSignIn", args: ["gmail", "{}"] });
    expect(mocks.openUrl).toHaveBeenCalledWith("https://accounts.example/consent");
    expect(started).toEqual({ ok: true, errorJson: "", state: "st" });
  });
});
