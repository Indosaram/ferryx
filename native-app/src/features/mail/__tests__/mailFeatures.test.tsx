import { act, fireEvent, render, screen, waitFor } from "@testing-library/react-native";
import { type ReactElement, type ReactNode, useRef } from "react";
import * as ReactNative from "react-native";
import { SafeAreaProvider } from "react-native-safe-area-context";

import { createMemoryThemeStorage, ThemeProvider } from "../../../ui";
import { AgentSendDelayScreen } from "../AgentSendDelayScreen";
import { AttachmentsSheet } from "../AttachmentsSheet";
import { estimateBase64Bytes, formatBytes, isDangerousAttachment, parseAgentSendDelay } from "../attachmentSafety";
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

const TEST_METRICS = {
  frame: { x: 0, y: 0, width: 390, height: 844 },
  insets: { top: 0, left: 0, right: 0, bottom: 0 },
};

function TestProviders({ children }: { readonly children: ReactNode }) {
  const storageRef = useRef(createMemoryThemeStorage());
  return (
    <SafeAreaProvider initialMetrics={TEST_METRICS}>
      <ThemeProvider storage={storageRef.current}>{children}</ThemeProvider>
    </SafeAreaProvider>
  );
}

const renderWithProviders = (ui: ReactElement) => render(ui, { wrapper: TestProviders });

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
  it("renders loading, empty, error, offline, and largest-text states", async () => {
    const dimSpy = jest.spyOn(ReactNative, "useWindowDimensions").mockReturnValue({
      width: 390,
      height: 844,
      scale: 3,
      fontScale: 2.0,
    });

    try {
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

      const loadingView = await renderWithProviders(
        <AttachmentsSheet {...commonProps} loading={true} error={null} />,
      );
      expect(loadingView.getByLabelText("Loading attachments")).toBeTruthy();
      expect(loadingView.getByText(/Offline/)).toBeTruthy();

      const emptyErrorView = await renderWithProviders(
        <AttachmentsSheet {...commonProps} loading={false} error="Could not load attachments." />,
      );
      expect(emptyErrorView.getByText("Could not load attachments.")).toBeTruthy();
      expect(emptyErrorView.getByText("No attachments")).toBeTruthy();
    } finally {
      dimSpy.mockRestore();
    }
  });

  it("requires confirmation before opening a dangerous attachment", async () => {
    const onOpenAttachment = jest.fn();
    const dangerousItem: ComposeAttachment = {
      id: "att-danger-1",
      filename: "payload.html",
      mime_type: "text/html; charset=utf-8",
      uri: "file:///tmp/payload.html",
      size: 14,
    };

    const view = await renderWithProviders(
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

    await fireEvent.press(view.getByTestId("attachment-row-0"));
    expect(onOpenAttachment).not.toHaveBeenCalled();
    expect(view.getByTestId("dangerous-attachment-confirm")).toBeTruthy();

    await fireEvent.press(view.getByTestId("confirm-open-dangerous"));
    await waitFor(() => expect(onOpenAttachment).toHaveBeenCalledWith(dangerousItem));
  });

  it("keeps valid files when another file in the same batch has an empty uri", async () => {
    const onAddAttachments = jest.fn<void, [readonly ComposeAttachment[]]>();
    const onNotify = jest.fn();

    const view = await renderWithProviders(
      <AttachmentsSheet
        isOpen={true}
        attachments={[]}
        loading={false}
        offline={false}
        onPickFiles={jest.fn(async () => [
          { name: "good.txt", size: 4, mimeType: "text/plain", uri: "file:///tmp/good.txt" },
          { name: "bad.txt", size: 4, mimeType: "text/plain", uri: "" },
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

    await fireEvent.press(view.getByText("Add files"));
    await waitFor(() => expect(onAddAttachments).toHaveBeenCalledTimes(1));
    const added = onAddAttachments.mock.calls[0]?.[0] ?? [];
    expect(added).toHaveLength(1);
    expect(added[0]).toMatchObject({
      filename: "good.txt",
      mime_type: "text/plain",
      uri: "file:///tmp/good.txt",
      size: 4,
    });
    expect(added[0]?.id.length).toBeGreaterThan(0);
    expect(onNotify).toHaveBeenCalledWith("error", "Could not read one attachment.");
  });

  it("assigns unique stable ids to picked files and sums file sizes directly", async () => {
    const onAddAttachments = jest.fn<void, [readonly ComposeAttachment[]]>();
    const existing: readonly ComposeAttachment[] = [
      {
        id: "att-1",
        filename: "report.pdf",
        mime_type: "application/pdf",
        uri: "file:///tmp/report-1.pdf",
        size: 1024,
      },
      {
        id: "att-2",
        filename: "report.pdf",
        mime_type: "application/pdf",
        uri: "file:///tmp/report-2.pdf",
        size: 2048,
      },
    ];

    await renderWithProviders(
      <AttachmentsSheet
        isOpen={true}
        attachments={existing}
        loading={false}
        offline={false}
        onPickFiles={jest.fn(async () => [
          { name: "a.txt", size: 10, mimeType: "text/plain", uri: "file:///tmp/a1.txt" },
          { name: "a.txt", size: 20, mimeType: "text/plain", uri: "file:///tmp/a2.txt" },
        ])}
        onAddAttachments={onAddAttachments}
        onRemoveAttachment={jest.fn()}
        onClearAttachments={jest.fn()}
        onOpenAttachment={jest.fn()}
        onClose={jest.fn()}
        onNotify={jest.fn()}
        deps={attachmentDeps()}
      />,
    );

    const expectedTotal = formatBytes(3072);
    expect(screen.getByText(new RegExp(`2/10 files .* ${expectedTotal.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}`))).toBeTruthy();

    await fireEvent.press(screen.getByTestId("add-attachments"));
    await waitFor(() => expect(onAddAttachments).toHaveBeenCalledTimes(1));
    const added = onAddAttachments.mock.calls[0]?.[0] ?? [];
    expect(added).toHaveLength(2);
    expect(added[0]?.id).not.toBe(added[1]?.id);
  });
});

describe("UndoSendToast", () => {
  beforeEach(() => {
    jest.useFakeTimers();
  });

  afterEach(() => {
    jest.useRealTimers();
  });

  it("prevents double-tap from invoking onUndo twice", async () => {
    const onUndo = jest.fn();
    const onComplete = jest.fn();
    const view = await renderWithProviders(
      <UndoSendToast
        delaySeconds={5}
        offline={false}
        onUndo={onUndo}
        onComplete={onComplete}
        deps={baseDeps()}
      />,
    );

    const btn = view.getByTestId("undo-send-button");
    await fireEvent.press(btn);
    await fireEvent.press(btn);

    expect(onUndo).toHaveBeenCalledTimes(1);
    expect(onComplete).not.toHaveBeenCalled();
  });

  it("completes based on wall-clock deadline and handles delaySeconds <= 0", async () => {
    const onCompleteImmediate = jest.fn();
    await renderWithProviders(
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
    await renderWithProviders(
      <UndoSendToast
        delaySeconds={3}
        offline={true}
        onUndo={jest.fn()}
        onComplete={onComplete}
        deps={{ ...baseDeps(), now: () => clock }}
      />,
    );

    clock += 3100;
    await act(async () => {
      jest.advanceTimersByTime(300);
    });
    expect(onComplete).toHaveBeenCalledTimes(1);
  });
});

describe("AgentSendDelayScreen", () => {
  it("reverts selection and shows ErrorNote when save fails", async () => {
    const onSaveDelay = jest.fn(async () => ({ ok: false, error: "Save failed." }));
    const view = await renderWithProviders(
      <AgentSendDelayScreen
        storedValue="30"
        loading={false}
        offline={false}
        onSaveDelay={onSaveDelay}
        deps={baseDeps()}
      />,
    );

    await fireEvent.press(view.getByTestId("delay-option-60"));
    await waitFor(() => expect(view.getByText("Save failed.")).toBeTruthy());
    expect(view.getByTestId("delay-option-30").props.accessibilityState).toMatchObject({
      checked: true,
    });
  });

  it("disables options while offline and shows loading state", async () => {
    const loadingView = await renderWithProviders(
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
    const offlineView = await renderWithProviders(
      <AgentSendDelayScreen
        storedValue="30"
        loading={false}
        offline={true}
        onSaveDelay={onSaveDelay}
        deps={baseDeps()}
      />,
    );
    await fireEvent.press(offlineView.getByTestId("delay-option-10"));
    expect(onSaveDelay).not.toHaveBeenCalled();
  });
});

describe("SchedulePickerSheet", () => {
  it("rejects malformed time without throwing RangeError and blocks past times", async () => {
    const onSelectTime = jest.fn();
    const onNotify = jest.fn();
    const view = await renderWithProviders(
      <SchedulePickerSheet
        offline={false}
        onSelectTime={onSelectTime}
        onClose={jest.fn()}
        onNotify={onNotify}
        deps={scheduleDeps(Date.UTC(2027, 0, 2, 12, 0, 0))}
      />,
    );

    await fireEvent.changeText(view.getByTestId("schedule-custom-date"), "2027-01-03");
    await fireEvent.changeText(view.getByTestId("schedule-custom-time"), "99:99");
    await fireEvent.press(view.getByTestId("schedule-custom-submit"));
    expect(onSelectTime).not.toHaveBeenCalled();
    expect(view.getByText(/Enter a valid date/)).toBeTruthy();

    await fireEvent.changeText(view.getByTestId("schedule-custom-date"), "2026-01-01");
    await fireEvent.changeText(view.getByTestId("schedule-custom-time"), "09:00");
    await fireEvent.press(view.getByTestId("schedule-custom-submit"));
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

    const view = await renderWithProviders(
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
    await fireEvent.press(sendBtn);
    await fireEvent.press(sendBtn);
    expect(onSendNow).toHaveBeenCalledTimes(1);

    await act(async () => {
      resolveSend?.();
    });
  });
});

describe("ScheduleHandoffScreen", () => {
  it("shows eligibility retry, empty state, and requires confirmation before copying to draft", async () => {
    const onRetryEligibility = jest.fn();
    const emptyView = await renderWithProviders(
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
    await fireEvent.press(emptyView.getByText("Retry check"));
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

    const handedView = await renderWithProviders(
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

    await fireEvent.press(handedView.getByTestId("handoff-copy-handed-1"));
    expect(onCopyToDraft).not.toHaveBeenCalled();
    expect(handedView.getByTestId("handoff-copy-confirm")).toBeTruthy();

    await fireEvent.press(handedView.getByTestId("confirm-copy-draft"));
    await waitFor(() => expect(onCopyToDraft).toHaveBeenCalledWith("handed-1"));
    expect(onNotify).toHaveBeenCalledWith("success", "Copied to a local draft.");
  });
});
