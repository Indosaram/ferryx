import { act, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { setMailTransport, type MailTransport } from "../../../../shellTransport";
import { ScheduleComputerContext, type ScheduleComputer } from "../../../schedule_handoff";
import type { SendLaterItem } from "../../../types";
import { ScheduleHandoffPanel } from "../ScheduleHandoffPanel";

const { toast } = vi.hoisted(() => ({ toast: vi.fn() }));
vi.mock("../../ui/Toast", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../ui/Toast")>();
  return { ...actual, useToast: () => ({ toast }) };
});
vi.mock("../../ui/ConfirmDialog", () => ({ useConfirm: () => async () => true }));

const row = (over: Partial<SendLaterItem> = {}): SendLaterItem => ({
  id: "r1",
  account_id: "a",
  to_addresses: "[]",
  cc_addresses: null,
  bcc_addresses: null,
  subject: "hello",
  body_html: null,
  body_text: "body",
  scheduled_at: "2026-09-05T12:00:00Z",
  status: "pending",
  created_at: "2026-09-05T11:00:00Z",
  mode: "confirm",
  ...over,
});

const ok = (value: unknown) => ({ ok: true, resultJson: JSON.stringify(value) });
const failed = (message: string) => ({ ok: false, resultJson: message });
const state = (name: string) => ok({ state: name, scheduled_at: null, error: null });

let rows: SendLaterItem[];
let localCalls: [string, readonly unknown[]][];
let computerCalls: string[];
let answers: Record<string, () => ReturnType<typeof ok>>;

const local = {
  kind: "mobile",
  syncScheduleNotifications: vi.fn(),
  setOutboxNotice: vi.fn(),
  async call(method: string, args: readonly unknown[]) {
    localCalls.push([method, args]);
    if (method === "ListScheduledSends") return ok(rows);
    if (method === "ListAccounts") return ok([{ id: "a", email: "Me@example.test" }]);
    if (method === "BeginScheduleHandoff") {
      rows = [row({ status: "handing_off", handoff_id: "h1", handoff_host: "paired:desk", handoff_label: "Desk" })];
      return ok({ schedule_id: "h1", account_email: "Me@example.test" });
    }
    return ok({ changed: true });
  },
} as unknown as MailTransport;

const computer: ScheduleComputer = {
  key: "paired:desk",
  label: "Desk",
  transport: {
    kind: "remote",
    async call(method: string) {
      computerCalls.push(method);
      if (method === "ListAccounts") return ok([{ id: "other", email: "me@example.test" }]);
      return answers[method]!();
    },
  } as unknown as MailTransport,
};

const settle = () => act(async () => { await vi.advanceTimersByTimeAsync(0); });
const mount = async (paired: ScheduleComputer | null = computer) => {
  render(
    <ScheduleComputerContext.Provider value={paired}>
      <ScheduleHandoffPanel refreshKey={0} />
    </ScheduleComputerContext.Provider>,
  );
  await settle();
};
const settled = () => localCalls.filter(([method]) => method === "SettleScheduleHandoff").map(([, args]) => args[2]);
const click = async (name: RegExp) => {
  fireEvent.click(screen.getByRole("button", { name }));
  await settle();
};
const handed = () =>
  row({ status: "handed_off", handoff_id: "h1", handoff_host: "paired:desk", handoff_label: "Desk" });

describe("ScheduleHandoffPanel", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.clearAllMocks();
    rows = [row()];
    localCalls = [];
    computerCalls = [];
    answers = {};
    setMailTransport(local);
  });
  afterEach(() => {
    vi.useRealTimers();
    setMailTransport(null);
  });

  it("offers nothing without a computer that takes schedules", async () => {
    await mount(null);

    expect(screen.queryByRole("button")).toBeNull();
  });

  it("records the reference only after the computer acknowledged", async () => {
    answers.AcceptScheduleHandoff = () => state("pending");
    answers.QueryScheduleHandoff = () => state("pending");
    await mount();

    await click(/Desk/);

    expect(settled()[0]).toBe("pending");
  });

  it("keeps local sending blocked while the answer is lost", async () => {
    answers.AcceptScheduleHandoff = () => failed("connection lost");
    answers.QueryScheduleHandoff = () => failed("connection lost");
    await mount();

    await click(/Desk/);

    expect(settled()).toEqual([]);
    expect(computerCalls).not.toContain("CancelScheduleHandoff");
  });

  it("releases a refused handoff only through the computer's cancel", async () => {
    answers.AcceptScheduleHandoff = () => failed("SCHEDULE_HANDOFF_REFUSED: attachments are too large to hand off");
    answers.CancelScheduleHandoff = () => state("cancelled");
    await mount();

    await click(/Desk/);

    expect(computerCalls).toContain("CancelScheduleHandoff");
    expect(settled()).toEqual(["released"]);
  });

  it("does not take back a schedule that is being sent", async () => {
    rows = [handed()];
    answers.QueryScheduleHandoff = () => state("pending");
    answers.CancelScheduleHandoff = () => state("sending");
    await mount();

    await click(/Keep it on this phone|이 휴대전화에 두기/);

    expect(settled()).not.toContain("released");
    expect(settled()).toContain("sending");
  });

  it("resends the same id when the computer never received it", async () => {
    rows = [row({ status: "handing_off", handoff_id: "h1", handoff_host: "paired:desk", handoff_label: "Desk" })];
    answers.QueryScheduleHandoff = () => state("not_found");
    answers.AcceptScheduleHandoff = () => state("pending");
    await mount();

    expect(localCalls.find(([method]) => method === "BeginScheduleHandoff")?.[1][3]).toBe("h1");
    expect(computerCalls).toContain("AcceptScheduleHandoff");
  });
});
