import type { DueMail, DueMailNow } from "../../data/dueMail";
import { MailError } from "../../data/errors";
import type { HandoffOutcome } from "../../data/handoff";
import type {
  HandoffOperations,
  HandoffTarget,
  ScheduledSendTransport,
  SendLaterItem,
} from "../sendPorts";
import {
  computeSchedulePresets,
  createSchedulePickerController,
  DEFAULT_CUSTOM_TIME,
  validateCustomSchedule,
} from "../schedulePicker";
import {
  createScheduledSendPromptController,
  createScheduleHandoffController,
  formatRecipientsDisplay,
  getHandoffRowActions,
  getHandoffRowStatus,
  HANDOFF_REFRESH_MS,
  parseCancelScheduledSendAnswer,
  parseSendLaterChange,
} from "../scheduledSend";
import { createDeferred, createFakeClock, flushMicrotasks } from "./testHelpers";

const makeRow = (overrides: Partial<SendLaterItem> = {}): SendLaterItem => ({
  id: "row-1",
  account_id: "acc-1",
  mode: "confirm",
  status: "pending",
  scheduled_at: "2027-01-02T03:00:00.000Z",
  to_addresses: '["alice@example.com","bob@example.com"]',
  subject: "Hello",
  body_text: "Body",
  last_error: null,
  handoff_id: null,
  handoff_host: null,
  handoff_label: null,
  cc_addresses: null,
  bcc_addresses: null,
  body_html: null,
  created_at: "2027-01-01T03:00:00.000Z",
  ...overrides,
});

function createFakeDueMail(initial: DueMailNow) {
  let snapshot = initial;
  const listeners = new Set<() => void>();
  const refresh = jest.fn(async () => undefined);
  const due: DueMail = {
    get: () => snapshot,
    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    refresh,
    dispose: () => listeners.clear(),
  };
  return {
    due,
    refresh,
    set(next: DueMailNow) {
      snapshot = next;
      for (const l of [...listeners]) l();
    },
  };
}

describe("schedulePicker", () => {
  it("computes 6 presets and next Monday accurately", () => {
    // Saturday Jan 2, 2027 10:00 local -> next Monday is Jan 4, 2027 09:00 local.
    const now = new Date(2027, 0, 2, 10, 0, 0, 0);
    const clock = createFakeClock(now.getTime());
    const presets = computeSchedulePresets(clock);

    expect(presets).toHaveLength(6);
    expect(presets[0]!.timestampMs).toBe(now.getTime() + 3_600_000);
    const nextMon = new Date(presets[5]!.timestampMs);
    expect(nextMon.getDay()).toBe(1);
    expect(nextMon.getHours()).toBe(9);
  });

  it("rejects invalid custom time without throwing RangeError and resets both fields on close (Contract §8 fix)", async () => {
    const clock = createFakeClock(new Date(2027, 0, 2, 10, 0, 0, 0).getTime());
    expect(validateCustomSchedule("2027-01-03", "", clock)).toEqual({
      ok: false,
      reason: "invalidDateTime",
    });
    expect(validateCustomSchedule("2027-02-30", "09:00", clock)).toEqual({
      ok: false,
      reason: "invalidDateTime",
    });
    expect(validateCustomSchedule("2027-01-02", "09:00", clock)).toEqual({
      ok: false,
      reason: "pastTime",
    });

    const onSelect = jest.fn();
    const onClose = jest.fn();
    const ctrl = createSchedulePickerController({ clock, onSelect, onClose });
    ctrl.setCustomDate("2027-01-03");
    ctrl.setCustomTime("15:30");
    ctrl.close();

    expect(ctrl.get().customDate).toBe("");
    expect(ctrl.get().customTime).toBe(DEFAULT_CUSTOM_TIME);
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("prevents double-tap duplicate selections", async () => {
    const clock = createFakeClock(new Date(2027, 0, 2, 10, 0, 0, 0).getTime());
    const gate = createDeferred<void>();
    const onSelect = jest.fn(() => gate.promise);
    const ctrl = createSchedulePickerController({ clock, onSelect, onClose: jest.fn() });

    const first = ctrl.selectPreset("in1Hour");
    const second = ctrl.selectPreset("in2Hours");
    expect(await second).toBe(false);
    expect(onSelect).toHaveBeenCalledTimes(1);

    gate.resolve();
    expect(await first).toBe(true);
  });
});

describe("scheduledSend parsers & ScheduledSendPromptController", () => {
  it("parses server answers safely without unsafe casts", () => {
    expect(parseSendLaterChange({ changed: true, status: "sending" })).toEqual({
      changed: true,
      status: "sending",
    });
    expect(parseCancelScheduledSendAnswer({ cancelled: false })).toEqual({
      cancelled: false,
      changed: false,
      status: undefined,
    });
    expect(formatRecipientsDisplay('["a@x.com","b@x.com"]')).toBe("a@x.com, b@x.com");
    expect(formatRecipientsDisplay("raw@x.com")).toBe("raw@x.com");
  });

  it("prioritizes tapped notification item, guards double taps, and clears dismissed on foreground", async () => {
    const r1 = makeRow({ id: "r1" });
    const r2 = makeRow({ id: "r2" });
    const fakeDue = createFakeDueMail({ waiting: [r1, r2], due: [r1, r2], allowed: true });
    const gate = createDeferred<unknown>();
    const transport: ScheduledSendTransport = {
      listScheduledSends: async () => [r1, r2],
      sendScheduledNow: jest.fn(() => gate.promise),
      cancelScheduledSend: jest.fn(async () => ({ cancelled: false })),
      rescheduleScheduledSend: jest.fn(async () => ({ changed: true })),
    };
    const handoff = {} as HandoffOperations;
    const notices: unknown[] = [];

    const ctrl = createScheduledSendPromptController({
      due: fakeDue.due,
      transport,
      handoff,
      onNotice: (n) => notices.push(n),
    });

    await ctrl.onNotificationTap("r2");
    expect(ctrl.get().current?.id).toBe("r2");

    // Double-tap sendNow while busy is ignored; dismiss while busy is ignored.
    const send1 = ctrl.sendNow();
    const send2 = ctrl.sendNow();
    ctrl.dismiss();
    expect(ctrl.get().busy).toBe(true);

    gate.resolve({ changed: true, status: "pending" });
    await Promise.all([send1, send2]);

    expect(transport.sendScheduledNow).toHaveBeenCalledTimes(1);
    expect(notices).toContainEqual({ kind: "notSent" });
    expect(ctrl.get().current?.id).toBe("r1"); // r2 was dismissed on pending response

    await ctrl.onForeground();
    expect(ctrl.get().dismissedIds.size).toBe(0);
    expect(ctrl.get().current?.id).toBe("r2");
  });
});

describe("ScheduleHandoffController", () => {
  it("clears stale eligibility on failure and retries on refresh (Contract §8 fix)", async () => {
    const clock = createFakeClock(1_000);
    const computer: HandoffTarget = { id: "pc-1", label: "Work Mac" };
    const offer = makeRow({ id: "offer-1", account_id: "acc-1" });
    let failEligibility = true;

    const transport: ScheduledSendTransport = {
      listScheduledSends: async () => [offer],
      sendScheduledNow: async () => ({ changed: true }),
      cancelScheduledSend: async () => ({ cancelled: true }),
      rescheduleScheduledSend: async () => ({ changed: true }),
    };
    const handoff: HandoffOperations = {
      handOffSchedule: jest.fn(async (): Promise<HandoffOutcome> => ({ kind: "owned", state: "pending" })),
      refreshHandoff: jest.fn(async (): Promise<HandoffOutcome> => ({ kind: "owned", state: "pending" })),
      cancelHandoff: jest.fn(async (): Promise<HandoffOutcome> => ({ kind: "released" })),
      rescheduleHandoff: jest.fn(async () => true),
      dropHandoff: jest.fn(async () => undefined),
      copyHandoffToDraft: jest.fn(async () => "copied"),
      handoffAccounts: jest.fn(async () => {
        if (failEligibility) throw new MailError("MAIL_UNREACHABLE", "offline");
        return new Set(["acc-1"]);
      }),
    };

    const ctrl = createScheduleHandoffController({ clock, transport, handoff });
    await ctrl.setComputer(computer);
    expect(ctrl.get().offers).toHaveLength(0);
    expect(ctrl.get().eligibilityError).toBe("MAIL_UNREACHABLE");

    failEligibility = false;
    clock.advance(HANDOFF_REFRESH_MS);
    await flushMicrotasks();

    expect(ctrl.get().eligibilityError).toBeNull();
    expect(ctrl.get().offers.map((r) => r.id)).toEqual(["offer-1"]);
  });

  it("prevents duplicate copy dialogs and classifies row status/actions accurately", async () => {
    const clock = createFakeClock(1_000);
    const computer: HandoffTarget = { id: "pc-1", label: "Work Mac" };
    const handedRow = makeRow({
      id: "h-1",
      status: "handed_off",
      handoff_host: "pc-1",
      handoff_id: "hid-1",
      last_error: null,
    });
    const uncertainRow = makeRow({
      id: "h-2",
      status: "handed_off",
      handoff_host: "pc-1",
      handoff_id: "hid-2",
      last_error: "uncertain",
    });

    expect(getHandoffRowStatus(handedRow)).toBe("waiting");
    expect(getHandoffRowStatus(uncertainRow)).toBe("uncertain");
    expect(getHandoffRowActions(handedRow, computer)).toEqual({
      canTakeBack: true,
      canReschedule: true,
      canCancel: true,
      canRemove: false,
      canCopy: true,
    });
    expect(getHandoffRowActions(uncertainRow, computer)).toEqual({
      canTakeBack: false,
      canReschedule: false,
      canCancel: false,
      canRemove: true,
      canCopy: true,
    });

    const copyGate = createDeferred<"copied" | "sent" | "sending">();
    const transport: ScheduledSendTransport = {
      listScheduledSends: async () => [handedRow, uncertainRow],
      sendScheduledNow: async () => ({ changed: true }),
      cancelScheduledSend: async () => ({ cancelled: true }),
      rescheduleScheduledSend: async () => ({ changed: true }),
    };
    const handoff: HandoffOperations = {
      handOffSchedule: jest.fn(async (): Promise<HandoffOutcome> => ({ kind: "checking" })),
      refreshHandoff: jest.fn(async (): Promise<HandoffOutcome> => ({ kind: "owned", state: "pending" })),
      cancelHandoff: jest.fn(async (): Promise<HandoffOutcome> => ({ kind: "released" })),
      rescheduleHandoff: jest.fn(async () => true),
      dropHandoff: jest.fn(async () => undefined),
      copyHandoffToDraft: jest.fn(() => copyGate.promise),
      handoffAccounts: jest.fn(async () => new Set(["acc-1"])),
    };

    const ctrl = createScheduleHandoffController({ clock, transport, handoff });
    await ctrl.setComputer(computer);

    expect(ctrl.requestCopy("h-1")).toBe(true);
    expect(ctrl.requestCopy("h-2")).toBe(false); // Blocked while a copy confirm is open.

    const confirmPromise = ctrl.confirmCopy();
    expect(ctrl.get().busy).toBe(true);
    expect(ctrl.requestCopy("h-2")).toBe(false); // Blocked while busy.

    copyGate.resolve("copied");
    expect(await confirmPromise).toBe("copied");
    expect(ctrl.get().busy).toBe(false);
    // Polling skipped uncertainRow (has `last_error`) and only refreshed handedRow.
    expect(handoff.refreshHandoff).not.toHaveBeenCalledWith(uncertainRow, computer);
  });
});
