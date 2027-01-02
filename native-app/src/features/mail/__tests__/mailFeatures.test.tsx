import { act, fireEvent, render, waitFor } from "@testing-library/react-native";
import * as ReactNative from "react-native";

import { AgentSendDelayScreen } from "../AgentSendDelayScreen";
import { AttachmentsSheet } from "../AttachmentsSheet";
import { estimateBase64Bytes, isDangerousAttachment, parseAgentSendDelay } from "../attachmentSafety";
import { ScheduleHandoffScreen } from "../ScheduleHandoffScreen";
import { SchedulePickerSheet } from "../SchedulePickerSheet";
import { ScheduledSendPromptSheet } from "../ScheduledSendPromptSheet";
import type {
  AttachmentsExternalDeps,
  BaseExternalDeps,
  ComposeAttachment,
  ScheduleExternalDeps,
  SendLaterItem,
} from "../types";
import { UndoSendToast } from "../UndoSendToast";

const baseDeps = (nowValue = Date.UTC(2027, 0, 2, 12, 0, 0)): BaseExternalDeps => ({
  colors: {
    surface: "#ffffff",
    raised: "#f5f5f5",
    control: "#eeeeee",
    border: "#dddddd",
    inputBorder: "#cccccc",
    text: "#111111",
    textSecondary: "#555555",
    textTertiary: "#888888",
    primary: "#0066cc",
    onPrimary: "#ffffff",
    link: "#0066cc",
    danger: "#cc0000",
    onDanger: "#ffffff",
    warning: "#aa6600",
    success: "#008800",
  },
  tokens: {
    space: { xs: 4, s: 8, m: 12, l: 16, xl: 24, xxl: 32 },
    radius: { control: 10, card: 14 },
    largeTextScale: 1.4,
  },
  haptic: jest.fn(),
  now: () => nowValue,
});

const attachmentDeps = (nowValue?: number): AttachmentsExternalDeps => ({
  ...baseDeps(nowValue),
  safeAttachmentName: (name) => name.replace(/[/\\]/g, "_"),
});

const scheduleDeps = (nowValue?: number): ScheduleExternalDeps => ({
  ...baseDeps(nowValue),
  formatScheduleDateTime: (iso) => `FMT:${iso}`,
});

const sampleDueItem: SendLaterItem = {
  id: "sched-1",
  account_id: "acct-1",
  mode: "confirm",
  status: "pending",
  scheduled_at: "2027-01-02T11:55:00.000Z",
  to_addresses: JSON.stringify(["alice@example.com", "bob@example.com"]),
  subject: "Weekly update",
  body_text: "Here is the update.",
  last_error: null,
};

describe("attachmentSafety", () => {
  it("flags dangerous MIME types even with parameters (fixes Section 8 defect)", () => {
    expect(isDangerousAttachment({ filename: "note.txt", mimeType: "text/html; charset=utf-8" })).toBe(true);
    expect(isDangerousAttachment({ filename: "invoice.pdf.exe", mimeType: "application/pdf" })).toBe(true);
    expect(isDangerousAttachment({ filename: "report.pdf", mimeType: "application/pdf" })).toBe(false);
  });

  it("computes decoded base64 size accurately without padding overcount", () => {
    // "Man" -> "TWFu" (3 bytes); "Ma" -> "TWE=" (2 bytes); "M" -> "TQ==" (1 byte)
    expect(estimateBase64Bytes("TWFu")).toBe(3);
    expect(estimateBase64Bytes("TWE=")).toBe(2);
    expect(estimateBase64Bytes("TQ==")).toBe(1);
  });

  it("rejects trailing garbage when parsing agent send delay (fixes Section 8 defect)", () => {
    expect(parseAgentSendDelay("10")).toBe(10);
    expect(parseAgentSendDelay("10abc")).toBe(30);
    expect(parseAgentSendDelay("0")).toBe(30);
    expect(parseAgentSendDelay(null)).toBe(30);
  });
});

describe("AttachmentsSheet", () => {
  it("renders loading, empty, error, offline, and largest-text states", () => {
    jest.spyOn(ReactNative, "useWindowDimensions").mockReturnValue({
      width: 390,
      height: 844,
      scale: 3,
      fontScale: 2.0,
    });

    const onNotify = jest.fn();
    const commonProps = {
      isOpen: true,
      attachments: [] as readonly ComposeAttachment[],
      offline: true,
      onPickFiles: jest.fn(async () => []),
      onAddAttachments: jest.fn(),
      onRemoveAttachment: jest.fn(),
      onClearAttachments: jest.fn(),
      onOpenAttachment: jest.fn(),
      onClose: jest.fn(),
      onNotify,
      deps: attachmentDeps(),
    };

    const loadingView = render(<AttachmentsSheet {...commonProps} loading={true} error={null} />);
    expect(loadingView.getByLabelText("Loading attachments")).toBeTruthy();
    expect(loadingView.getByText(/Offline/)).toBeTruthy();

    const emptyErrorView = render(
      <AttachmentsSheet {...commonProps} loading={false} error="Could not load attachments." />,
    );
    expect(emptyErrorView.getByText("Could not load attachments.")).toBeTruthy();
    expect(emptyErrorView.getByText("No attachments")).toBeTruthy();
  });

  it("requires confirmation before opening a dangerous attachment", async () => {
    const onOpenAttachment = jest.fn();
    const dangerousItem: ComposeAttachment = {
      filename: "payload.html",
      mime_type: "text/html; charset=utf-8",
      data: "PGgxPkhlbGxvPC9oMT4=",
    };

    const view = render(
      <AttachmentsSheet
        isOpen={true}
        attachments={[dangerousItem]}
        loading={false}
        offline={false}
        onPickFiles={jest.fn(async () => [])}
        onAddAttachments={jest.fn()}
        onRemoveAttachment={jest.fn()}
        onClearAttachments={jest.fn()}
        onOpenAttachment={onOpenAttachment}
        onClose={jest.fn()}
        onNotify={jest.fn()}
        deps={attachmentDeps()}
      />,
    );

    fireEvent.press(view.getByTestId("attachment-row-0"));
    expect(onOpenAttachment).not.toHaveBeenCalled();
    expect(view.getByTestId("dangerous-attachment-confirm")).toBeTruthy();

    fireEvent.press(view.getByTestId("confirm-open-dangerous"));
    await waitFor(() => expect(onOpenAttachment).toHaveBeenCalledWith(dangerousItem));
  });

  it("keeps valid files when another file in the same batch fails to read", async () => {
    const onAddAttachments = jest.fn();
    const onNotify = jest.fn();

    const view = render(
      <AttachmentsSheet
        isOpen={true}
        attachments={[]}
        loading={false}
        offline={false}
        onPickFiles={jest.fn(async () => [
          { name: "good.txt", size: 4, mimeType: "text/plain", readBase64: async () => "Z29vZA==" },
          {
            name: "bad.txt",
            size: 4,
            mimeType: "text/plain",
            readBase64: async () => {
              throw new Error("disk error");
            },
          },
        ])}
        onAddAttachments={onAddAttachments}
        onRemoveAttachment={jest.fn()}
        onClearAttachments={jest.fn()}
        onOpenAttachment={jest.fn()}
        onClose={jest.fn()}
        onNotify={onNotify}
        deps={attachmentDeps()}
      />,
    );

    fireEvent.press(view.getByText("Add files"));
    await waitFor(() => expect(onAddAttachments).toHaveBeenCalledTimes(1));
    expect(onAddAttachments).toHaveBeenCalledWith([
      { filename: "good.txt", mime_type: "text/plain", data: "Z29vZA==" },
    ]);
    expect(onNotify).toHaveBeenCalledWith("error", "Could not read one attachment.");
  });
});

describe("UndoSendToast", () => {
  beforeEach(() => {
    jest.useFakeTimers();
  });

  afterEach(() => {
    jest.useRealTimers();
  });

  it("prevents double-tap from invoking onUndo twice", () => {
    const onUndo = jest.fn();
    const onComplete = jest.fn();
    const view = render(
      <UndoSendToast
        delaySeconds={5}
        offline={false}
        onUndo={onUndo}
        onComplete={onComplete}
        deps={baseDeps()}
      />,
    );

    const btn = view.getByTestId("undo-send-button");
    fireEvent.press(btn);
    fireEvent.press(btn);

    expect(onUndo).toHaveBeenCalledTimes(1);
    expect(onComplete).not.toHaveBeenCalled();
  });

  it("completes based on wall-clock deadline and handles delaySeconds <= 0", () => {
    const onCompleteImmediate = jest.fn();
    render(
      <UndoSendToast
        delaySeconds={0}
        offline={false}
        onUndo={jest.fn()}
        onComplete={onCompleteImmediate}
        deps={baseDeps()}
      />,
    );
    expect(onCompleteImmediate).toHaveBeenCalledTimes(1);

    let clock = Date.UTC(2027, 0, 2, 12, 0, 0);
    const onComplete = jest.fn();
    render(
      <UndoSendToast
        delaySeconds={3}
        offline={true}
        onUndo={jest.fn()}
        onComplete={onComplete}
        deps={{ ...baseDeps(), now: () => clock }}
      />,
    );

    clock += 3100;
    act(() => {
      jest.advanceTimersByTime(300);
    });
    expect(onComplete).toHaveBeenCalledTimes(1);
  });
});

describe("AgentSendDelayScreen", () => {
  it("reverts selection and shows ErrorNote when save fails", async () => {
    const onSaveDelay = jest.fn(async () => ({ ok: false, error: "Save failed." }));
    const view = render(
      <AgentSendDelayScreen
        storedValue="30"
        loading={false}
        offline={false}
        onSaveDelay={onSaveDelay}
        deps={baseDeps()}
      />,
    );

    fireEvent.press(view.getByTestId("delay-option-60"));
    await waitFor(() => expect(view.getByText("Save failed.")).toBeTruthy());
    expect(view.getByTestId("delay-option-30").props.accessibilityState).toMatchObject({
      checked: true,
    });
  });

  it("disables options while offline and shows loading state", () => {
    const loadingView = render(
      <AgentSendDelayScreen
        storedValue="30"
        loading={true}
        offline={false}
        onSaveDelay={jest.fn(async () => ({ ok: true }))}
        deps={baseDeps()}
      />,
    );
    expect(loadingView.getByLabelText("Loading send delay setting")).toBeTruthy();

    const onSaveDelay = jest.fn(async () => ({ ok: true }));
    const offlineView = render(
      <AgentSendDelayScreen
        storedValue="30"
        loading={false}
        offline={true}
        onSaveDelay={onSaveDelay}
        deps={baseDeps()}
      />,
    );
    fireEvent.press(offlineView.getByTestId("delay-option-10"));
    expect(onSaveDelay).not.toHaveBeenCalled();
  });
});

describe("SchedulePickerSheet", () => {
  it("rejects malformed time without throwing RangeError and blocks past times", () => {
    const onSelectTime = jest.fn();
    const onNotify = jest.fn();
    const view = render(
      <SchedulePickerSheet
        offline={false}
        onSelectTime={onSelectTime}
        onClose={jest.fn()}
        onNotify={onNotify}
        deps={scheduleDeps(Date.UTC(2027, 0, 2, 12, 0, 0))}
      />,
    );

    fireEvent.changeText(view.getByTestId("schedule-custom-date"), "2027-01-03");
    fireEvent.changeText(view.getByTestId("schedule-custom-time"), "99:99");
    fireEvent.press(view.getByTestId("schedule-custom-submit"));
    expect(onSelectTime).not.toHaveBeenCalled();
    expect(view.getByText(/Enter a valid date/)).toBeTruthy();

    fireEvent.changeText(view.getByTestId("schedule-custom-date"), "2026-01-01");
    fireEvent.changeText(view.getByTestId("schedule-custom-time"), "09:00");
    fireEvent.press(view.getByTestId("schedule-custom-submit"));
    expect(onNotify).toHaveBeenCalledWith("error", "Please choose a time in the future.");
  });
});

describe("ScheduledSendPromptSheet", () => {
  it("prioritizes tappedId and guards against double-tap on Send now", async () => {
    let resolveSend: (() => void) | undefined;
    const onSendNow = jest.fn(
      () =>
        new Promise<{ readonly changed: boolean; readonly status: "sending" }>((resolve) => {
          resolveSend = () => resolve({ changed: true, status: "sending" });
        }),
    );

    const secondItem: SendLaterItem = {
      ...sampleDueItem,
      id: "sched-2",
      subject: "Tapped message",
    };

    const view = render(
      <ScheduledSendPromptSheet
        items={[sampleDueItem, secondItem]}
        tappedId="sched-2"
        dismissedIds={[]}
        computer={{ key: "comp-1", label: "Work Mac" }}
        eligibleAccountIds={new Set(["acct-1"])}
        loading={false}
        offline={false}
        onSendNow={onSendNow}
        onHandOff={jest.fn(async () => ({ kind: "checking" as const }))}
        onReschedule={jest.fn(async () => ({ changed: true }))}
        onCancel={jest.fn(async () => ({ changed: true, cancelled: true }))}
        onDismiss={jest.fn()}
        onNotify={jest.fn()}
        deps={scheduleDeps()}
      />,
    );

    expect(view.getByText("Tapped message")).toBeTruthy();

    const sendBtn = view.getByTestId("scheduled-send-now");
    fireEvent.press(sendBtn);
    fireEvent.press(sendBtn);
    expect(onSendNow).toHaveBeenCalledTimes(1);

    await act(async () => {
      resolveSend?.();
    });
  });
});

describe("ScheduleHandoffScreen", () => {
  it("shows eligibility retry, empty state, and requires confirmation before copying to draft", async () => {
    const onRetryEligibility = jest.fn();
    const emptyView = render(
      <ScheduleHandoffScreen
        items={[]}
        computer={{ key: "comp-1", label: "Work Mac" }}
        eligibleAccountIds={new Set()}
        eligibilityError="Could not check paired computer accounts."
        loading={false}
        offline={false}
        onRetryEligibility={onRetryEligibility}
        onHandOff={jest.fn(async () => ({ kind: "checking" as const }))}
        onTakeBack={jest.fn(async () => ({ kind: "released" as const }))}
        onRescheduleOnComputer={jest.fn(async () => true)}
        onCancelOnComputer={jest.fn(async () => ({ kind: "dropped" as const }))}
        onDropHandoff={jest.fn(async () => undefined)}
        onCopyToDraft={jest.fn(async () => "copied" as const)}
        onNotify={jest.fn()}
        deps={scheduleDeps()}
      />,
    );

    expect(emptyView.getByText("No scheduled handoffs")).toBeTruthy();
    fireEvent.press(emptyView.getByText("Retry check"));
    expect(onRetryEligibility).toHaveBeenCalledTimes(1);

    const onCopyToDraft = jest.fn(async () => "copied" as const);
    const onNotify = jest.fn();
    const handedItem: SendLaterItem = {
      ...sampleDueItem,
      id: "handed-1",
      status: "handed_off",
      handoff_host: "comp-1",
      handoff_label: "Work Mac",
    };

    const handedView = render(
      <ScheduleHandoffScreen
        items={[handedItem]}
        computer={{ key: "comp-1", label: "Work Mac" }}
        eligibleAccountIds={new Set(["acct-1"])}
        loading={false}
        offline={false}
        onHandOff={jest.fn(async () => ({ kind: "checking" as const }))}
        onTakeBack={jest.fn(async () => ({ kind: "released" as const }))}
        onRescheduleOnComputer={jest.fn(async () => true)}
        onCancelOnComputer={jest.fn(async () => ({ kind: "dropped" as const }))}
        onDropHandoff={jest.fn(async () => undefined)}
        onCopyToDraft={onCopyToDraft}
        onNotify={onNotify}
        deps={scheduleDeps()}
      />,
    );

    fireEvent.press(handedView.getByTestId("handoff-copy-handed-1"));
    expect(onCopyToDraft).not.toHaveBeenCalled();
    expect(handedView.getByTestId("handoff-copy-confirm")).toBeTruthy();

    fireEvent.press(handedView.getByTestId("confirm-copy-draft"));
    await waitFor(() => expect(onCopyToDraft).toHaveBeenCalledWith("handed-1"));
    expect(onNotify).toHaveBeenCalledWith("success", "Copied to a local draft.");
  });
});
