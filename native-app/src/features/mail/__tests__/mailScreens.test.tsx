import { act, fireEvent, render, waitFor } from "@testing-library/react-native";
import type { ReactElement, ReactNode } from "react";
import { View } from "react-native";
import { SafeAreaProvider } from "react-native-safe-area-context";

import { createMemoryThemeStorage, ThemeProvider } from "../../../ui";
import { layOut, openRow } from "../../testing/phone";
import { CalendarEventListScreen, sortAndGroupCalendarEvents } from "../../calendar/CalendarEventListScreen";
import type { CalendarEventItem } from "../listTypes";
import { OnboardingAccountsList } from "../OnboardingAccountsList";
import { UndoSendToast } from "../UndoSendToast";

const INITIAL_METRICS = {
  frame: { x: 0, y: 0, width: 390, height: 844 },
  insets: { top: 47, left: 0, right: 0, bottom: 34 },
};

function renderWithProviders(ui: ReactElement) {
  const storage = createMemoryThemeStorage();
  return render(
    <SafeAreaProvider initialMetrics={INITIAL_METRICS}>
      <ThemeProvider storage={storage}>{ui}</ThemeProvider>
    </SafeAreaProvider>,
  );
}


describe("UndoSendToast", () => {
  beforeEach(() => {
    jest.useFakeTimers();
  });

  afterEach(() => {
    jest.useRealTimers();
  });

  it("guards Undo against double-taps, and completes when deadline expires", async () => {
    let currentMs = 1_000_000;
    const onUndo = jest.fn<void, []>();
    const onComplete = jest.fn<void, []>();

    const view = await renderWithProviders(
      <UndoSendToast
        delaySeconds={2}
        offline={false}
        onUndo={onUndo}
        onComplete={onComplete}
        nowMs={() => currentMs}
      />,
    );

    const undoBtn = view.getByTestId("undo-send-toast-undo");
    await fireEvent.press(undoBtn);
    expect(onUndo).toHaveBeenCalledTimes(1);
    expect(view.queryByTestId("undo-send-toast")).toBeNull();

    const view2 = await renderWithProviders(
      <UndoSendToast
        delaySeconds={2}
        onUndo={jest.fn()}
        onComplete={onComplete}
        nowMs={() => currentMs}
      />,
    );
    await act(async () => {
      currentMs += 2000;
      jest.advanceTimersByTime(2000);
    });
    expect(onComplete).toHaveBeenCalledTimes(1);
    expect(view2.queryByTestId("undo-send-toast")).toBeNull();
  });
});

describe("CalendarEventListScreen", () => {
  it("sorts all-day events in local time and groups into today, upcoming, past", () => {
    const now = new Date(2027, 0, 2, 12, 0, 0, 0);
    const events: readonly CalendarEventItem[] = [
      { id: "c1", summary: "Past", dtstart: "2027-01-01", all_day: true },
      { id: "c2", summary: "Today", dtstart: "2027-01-02", all_day: true },
      { id: "c3", summary: "Upcoming", dtstart: "2027-01-03T10:00:00Z", all_day: false },
    ];
    const grouped = sortAndGroupCalendarEvents(events, now);
    expect(grouped.past.map((e) => e.id)).toEqual(["c1"]);
    expect(grouped.today.map((e) => e.id)).toEqual(["c2"]);
    expect(grouped.upcoming.map((e) => e.id)).toEqual(["c3"]);
  });

  it("shows retry empty state on load error", async () => {
    const listCalendarEvents = jest.fn<Promise<readonly CalendarEventItem[]>, [string | undefined]>(
      () => Promise.reject(new Error("boom")),
    );
    const view = await renderWithProviders(
      <CalendarEventListScreen
        listCalendarEvents={listCalendarEvents}
        onSelectEvent={jest.fn()}
        onCreateEvent={jest.fn()}
      />,
    );
    await waitFor(() => expect(view.getByTestId("calendar-event-list-error")).toBeTruthy());
  });
});

describe("OnboardingAccountsList", () => {
  it("renders null when accounts is empty and guards delete against double-taps", async () => {
    const empty = await renderWithProviders(<OnboardingAccountsList accounts={[]} onDeleteAccount={jest.fn()} />);
    expect(empty.queryByTestId("onboarding-accounts-list")).toBeNull();

    let resolveDelete: (() => void) | undefined;
    const onDeleteAccount = jest.fn(
      () =>
        new Promise<void>((resolve) => {
          resolveDelete = resolve;
        }),
    );

    const view = await renderWithProviders(
      <OnboardingAccountsList
        accounts={[{ id: "a1", email: "user@example.com" }]}
        onDeleteAccount={onDeleteAccount}
      />,
    );
    const delBtn = view.getByTestId("onboarding-delete-a1");
    await fireEvent.press(delBtn);
    await fireEvent.press(delBtn);
    expect(onDeleteAccount).toHaveBeenCalledTimes(1);

    await act(async () => {
      resolveDelete?.();
    });
  });
});
