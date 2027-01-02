import { act, fireEvent, render, waitFor } from "@testing-library/react-native";
import type { ReactElement, ReactNode } from "react";
import { View } from "react-native";
import { SafeAreaProvider } from "react-native-safe-area-context";

import { createMemoryThemeStorage, ThemeProvider } from "../../../ui";
import { layOut, openRow } from "../../testing/phone";
import { CalendarEventListScreen, sortAndGroupCalendarEvents } from "../../calendar/CalendarEventListScreen";
import type { CalendarEventItem, MailSummary } from "../listTypes";
import { OnboardingAccountsList } from "../OnboardingAccountsList";
import { buildSearchSuggestions, getSearchWordContext, SearchScreen, validateDateRange } from "../SearchScreen";
import { collectUniqueSenders, groupSmartInboxEmails, SmartInboxScreen } from "../SmartInboxScreen";
import { computeSnoozeDate, parseCustomSnoozeDate, SnoozePickerSheet } from "../SnoozePickerSheet";
import { SwipeableRow } from "../SwipeableRow";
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

const SAMPLE_EMAILS: readonly MailSummary[] = [
  {
    id: "e1",
    sender: { email: "alice@example.com", name: "Alice" },
    subject: "Pinned message",
    receivedAtLabel: "10:00",
    is_unread: true,
    is_pinned: true,
    smart_category: "promotion",
  },
  {
    id: "e2",
    sender: { email: "bob@example.com", name: "Bob" },
    subject: "Priority note",
    receivedAtLabel: "09:30",
    is_unread: false,
    smart_category: "unknown_cat",
  },
  {
    id: "e3",
    sender: { email: "news1@example.com", name: "Daily" },
    subject: "Newsletter 1",
    receivedAtLabel: "Yesterday",
    is_unread: true,
    smart_category: "newsletter",
  },
  {
    id: "e4",
    sender: { email: "news1@example.com", name: "Daily" },
    subject: "Newsletter 2",
    receivedAtLabel: "Yesterday",
    is_unread: false,
    smart_category: "newsletter",
  },
  {
    id: "e5",
    sender: { email: "news2@example.com", name: "Weekly" },
    subject: "Newsletter 3",
    receivedAtLabel: "Yesterday",
    is_unread: false,
    smart_category: "newsletter",
  },
  {
    id: "e6",
    sender: { email: "news3@example.com", name: "Digest" },
    subject: "Newsletter 4",
    receivedAtLabel: "Yesterday",
    is_unread: false,
    smart_category: "newsletter",
  },
  {
    id: "e7",
    sender: { email: "news4@example.com", name: "Extra" },
    subject: "Newsletter 5",
    receivedAtLabel: "Yesterday",
    is_unread: false,
    smart_category: "newsletter",
  },
];

describe("SmartInboxScreen", () => {
  it("groups pinned above category, defaults unknown to personal, and hides empty sections", () => {
    const groups = groupSmartInboxEmails(SAMPLE_EMAILS);
    expect(groups.map((g) => g.key)).toEqual(["pinned", "personal", "newsletter"]);
    expect(groups[0]?.emails.map((e) => e.id)).toEqual(["e1"]);
    expect(groups[1]?.emails.map((e) => e.id)).toEqual(["e2"]);
  });

  it("caps unique sender avatars at 3", () => {
    const newsletters = SAMPLE_EMAILS.filter((e) => e.smart_category === "newsletter");
    const unique = collectUniqueSenders(newsletters, 3);
    expect(unique.map((s) => s.email)).toEqual([
      "news1@example.com",
      "news2@example.com",
      "news3@example.com",
    ]);
  });

  it("renders loading, error, empty, and offline states", async () => {
    const onPressEmail = jest.fn<void, [MailSummary]>();
    const onRetry = jest.fn<void, []>();

    const loadingView = await renderWithProviders(
      <SmartInboxScreen emails={[]} loading onPressEmail={onPressEmail} onRetry={onRetry} />,
    );
    expect(loadingView.getByTestId("smart-inbox-screen-loading")).toBeTruthy();

    const errorView = await renderWithProviders(
      <SmartInboxScreen emails={[]} loading={false} error="Network failed" onPressEmail={onPressEmail} onRetry={onRetry} />,
    );
    expect(errorView.getByTestId("smart-inbox-screen-error")).toBeTruthy();

    const emptyView = await renderWithProviders(
      <SmartInboxScreen emails={[]} loading={false} offline onPressEmail={onPressEmail} />,
    );
    expect(emptyView.getByTestId("smart-inbox-screen-offline")).toBeTruthy();
    expect(emptyView.getByText("Inbox is clear")).toBeTruthy();
  });

  it("hides Done on pinned and guards Done against double-taps", async () => {
    let resolveArchive: (() => void) | undefined;
    const onArchiveSection = jest.fn<Promise<void>, [string, readonly string[]]>(
      () =>
        new Promise<void>((resolve) => {
          resolveArchive = resolve;
        }),
    );

    const view = await renderWithProviders(
      <SmartInboxScreen
        emails={SAMPLE_EMAILS}
        loading={false}
        onPressEmail={jest.fn()}
        onArchiveSection={onArchiveSection}
      />,
    );

    await layOut("smart-inbox-screen");
    expect(view.queryByTestId("smart-section-done-pinned")).toBeNull();
    expect(view.getByTestId("smart-section-pinned")).toBeTruthy();
    await openRow("smart-section-done-personal");
    await openRow("smart-section-done-personal");
    expect(onArchiveSection).toHaveBeenCalledTimes(1);
    expect(onArchiveSection).toHaveBeenCalledWith("personal", ["e2"]);

    await act(async () => {
      resolveArchive?.();
    });
  });

  it("starts newsletter collapsed with avatars and toggles expanded state", async () => {
    const onCollapsedChange = jest.fn();
    const view = await renderWithProviders(
      <SmartInboxScreen
        emails={SAMPLE_EMAILS}
        loading={false}
        onPressEmail={jest.fn()}
        onCollapsedChange={onCollapsedChange}
      />,
    );

    await layOut("smart-inbox-screen");
    const toggle = () => view.getByTestId("smart-section-toggle-newsletter");
    expect(toggle()).toBeCollapsed();
    expect(view.getByTestId("smart-section-avatars-newsletter", { includeHiddenElements: true })).toBeTruthy();

    await openRow("smart-section-toggle-newsletter");
    expect(toggle()).toBeExpanded();
    expect(view.queryByTestId("smart-section-avatars-newsletter", { includeHiddenElements: true })).toBeNull();
    expect(onCollapsedChange).toHaveBeenCalledWith({ newsletter: false, promotion: true });
  });
});

describe("SwipeableRow", () => {
  it("renders children directly when disabled or without handlers", async () => {
    const child: ReactNode = <></>;
    const view = await renderWithProviders(<SwipeableRow testID="swipe-row" disabled>{child}</SwipeableRow>);
    expect(view.queryByTestId("swipe-row")).toBeNull();
  });

  it("exposes accessibility actions for swipeLeft and swipeRight with delete and unread defaults", async () => {
    const onLeft = jest.fn();
    const onRight = jest.fn();
    const view = await renderWithProviders(
      <SwipeableRow
        testID="swipe-row"
        leftAction="delete"
        rightAction="unread"
        onSwipeLeft={onLeft}
        onSwipeRight={onRight}
      >
        <></>
      </SwipeableRow>,
    );
    const node = view.getByTestId("swipe-row");
    expect(node.props.accessibilityActions).toEqual([
      { name: "swipeLeft", label: "Delete" },
      { name: "swipeRight", label: "Mark unread" },
    ]);
    await fireEvent(node, "accessibilityAction", { nativeEvent: { actionName: "swipeLeft" } });
    await fireEvent(node, "accessibilityAction", { nativeEvent: { actionName: "swipeRight" } });
    expect(onLeft).toHaveBeenCalledTimes(1);
    expect(onRight).toHaveBeenCalledTimes(1);
  });

  it("attaches accessibility actions to an element child but falls back to the container for a Fragment", async () => {
    const onLeft = jest.fn();
    const view = await renderWithProviders(
      <SwipeableRow testID="swipe-row-el" onSwipeLeft={onLeft}>
        <View testID="swipe-child" />
      </SwipeableRow>,
    );
    expect(view.getByTestId("swipe-row-el").props.accessibilityActions).toBeUndefined();
    const child = view.getByTestId("swipe-child");
    expect(child.props.accessibilityActions).toEqual([{ name: "swipeLeft", label: "Archive" }]);
    await fireEvent(child, "accessibilityAction", { nativeEvent: { actionName: "swipeLeft" } });
    expect(onLeft).toHaveBeenCalledTimes(1);

    const onFragLeft = jest.fn();
    const fragView = await renderWithProviders(
      <SwipeableRow testID="swipe-row-frag" onSwipeLeft={onFragLeft}>
        <>
          <View testID="frag-child" />
        </>
      </SwipeableRow>,
    );
    const container = fragView.getByTestId("swipe-row-frag");
    expect(container.props.accessibilityActions).toEqual([{ name: "swipeLeft", label: "Archive" }]);
    await fireEvent(container, "accessibilityAction", { nativeEvent: { actionName: "swipeLeft" } });
    expect(onFragLeft).toHaveBeenCalledTimes(1);
  });
});

describe("SearchScreen", () => {
  it("extracts multi-word in: tokens and regular words safely", () => {
    expect(getSearchWordContext("from:alice in:Sent Mail", 23)).toEqual({
      prefix: "from:alice ",
      currentWord: "in:Sent Mail",
      rest: "",
    });
    expect(getSearchWordContext("invoice status", 7)).toEqual({
      prefix: "",
      currentWord: "invoice",
      rest: " status",
    });
  });

  it("lists up to 5 recent searches then 8 operators on empty query", () => {
    const recents = ["a", "b", "c", "d", "e", "f"];
    const suggestions = buildSearchSuggestions("", 0, recents, [], []);
    expect(suggestions.filter((s) => s.kind === "recent")).toHaveLength(5);
    expect(suggestions.filter((s) => s.kind === "operator")).toHaveLength(8);
  });

  it("supports folder names with spaces for in: and caps at 6", () => {
    const folders = ["Sent Mail", "Sent Archive", "Inbox", "Sent 1", "Sent 2", "Sent 3", "Sent 4", "Sent 5"];
    const suggestions = buildSearchSuggestions("in:Sent M", 9, [], [], folders);
    expect(suggestions).toHaveLength(1);
    expect(suggestions[0]?.insertText).toBe('in:"Sent Mail"');
  });

  it("validates dateFrom <= dateTo", () => {
    expect(validateDateRange("2027-02-01", "2027-01-01")).toBe("Start date must be on or before end date.");
    expect(validateDateRange("2027-01-01", "2027-01-31")).toBeNull();
  });

  it("keeps suggestions open when selecting an operator and shows offline status", async () => {
    const onQueryChange = jest.fn<void, [string]>();
    const view = await renderWithProviders(
      <SearchScreen
        query=""
        onQueryChange={onQueryChange}
        onSubmitSearch={jest.fn()}
        filters={{}}
        onFiltersChange={jest.fn()}
        recentSearches={["invoice"]}
        contacts={["alice@example.com"]}
        folderNames={["Sent Mail"]}
        results={[]}
        loading={false}
        offline
        onPressResult={jest.fn()}
      />,
    );

    expect(view.getByTestId("mail-search-screen-offline")).toBeTruthy();
    await fireEvent(view.getByTestId("search-query-input"), "focus");
    await fireEvent.press(view.getByTestId("search-suggestion-op:from:"));
    expect(onQueryChange).toHaveBeenCalledWith("from:");
  });
});

describe("SnoozePickerSheet", () => {
  it("computes next Saturday (+7 days when already Saturday) for thisWeekend", () => {
    const saturday = new Date(2027, 0, 2, 12, 0, 0, 0);
    const target = computeSnoozeDate("thisWeekend", saturday);
    expect(target.getFullYear()).toBe(2027);
    expect(target.getMonth()).toBe(0);
    expect(target.getDate()).toBe(9);
    expect(target.getHours()).toBe(9);
  });

  it("rejects empty or invalid custom time without throwing", () => {
    expect(parseCustomSnoozeDate("2027-01-10", "")).toBeNull();
    expect(parseCustomSnoozeDate("2027-02-30", "09:00")).toBeNull();
  });

  it("blocks past custom times and prevents double-tap submission", async () => {
    const onSnooze = jest.fn<Promise<void>, [string]>(() => Promise.resolve());
    const onClose = jest.fn<void, []>();
    const fixedNow = () => new Date(2027, 0, 2, 12, 0, 0, 0);

    const view = await renderWithProviders(
      <SnoozePickerSheet visible onClose={onClose} onSnooze={onSnooze} now={fixedNow} />,
    );

    await fireEvent.changeText(view.getByTestId("snooze-custom-date"), "2027-01-01");
    await fireEvent.press(view.getByTestId("snooze-custom-submit"));
    expect(onSnooze).not.toHaveBeenCalled();
    expect(view.getByText("Pick a future date and time.")).toBeTruthy();

    await fireEvent.press(view.getByTestId("snooze-quick-tomorrowMorning"));
    await waitFor(() => expect(onSnooze).toHaveBeenCalledTimes(1));
    expect(onClose).toHaveBeenCalledTimes(1);
  });
});

describe("UndoSendToast", () => {
  beforeEach(() => {
    jest.useFakeTimers();
  });

  afterEach(() => {
    jest.useRealTimers();
  });

  it("guards Undo against double-taps, accepts optional deps, and completes when deadline expires", async () => {
    let currentMs = 1_000_000;
    const onUndo = jest.fn<void, []>();
    const onComplete = jest.fn<void, []>();

    const view = await renderWithProviders(
      <UndoSendToast
        delaySeconds={2}
        offline={false}
        deps={{}}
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
