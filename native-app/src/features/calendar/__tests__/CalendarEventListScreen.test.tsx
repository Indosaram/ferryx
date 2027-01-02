import { fireEvent, waitFor } from "@testing-library/react-native";
import { render } from "../../testing/render";

import { createMemoryThemeStorage, ThemeProvider } from "../../../ui";
import type { CalendarEventItem } from "../../mail/listTypes";
import { CalendarEventListScreen } from "../CalendarEventListScreen";

const EVENT_A: CalendarEventItem = {
  id: "ev-a",
  summary: "Account A Standup",
  dtstart: "2027-01-15T10:00:00.000Z",
  dtend: "2027-01-15T11:00:00.000Z",
  all_day: false,
};

const NOW = () => new Date(2027, 0, 15, 9, 0, 0);

describe("CalendarEventListScreen", () => {
  it("clears stale events on account switch and shows error with retry when load fails", async () => {
    const storage = createMemoryThemeStorage();
    const listCalendarEvents = jest
      .fn<Promise<readonly CalendarEventItem[]>, [string | undefined]>()
      .mockResolvedValueOnce([EVENT_A])
      .mockRejectedValueOnce(new Error("network failed"));

    const { getByTestId, queryByText, rerender } = await render(
      <ThemeProvider storage={storage}>
        <CalendarEventListScreen
          accountId="acc-a"
          listCalendarEvents={listCalendarEvents}
          onSelectEvent={jest.fn()}
          onCreateEvent={jest.fn()}
          now={NOW}
        />
      </ThemeProvider>,
    );

    await waitFor(() => {
      expect(listCalendarEvents).toHaveBeenCalledWith("acc-a");
    });

    await rerender(
      <ThemeProvider storage={storage}>
        <CalendarEventListScreen
          accountId="acc-b"
          listCalendarEvents={listCalendarEvents}
          onSelectEvent={jest.fn()}
          onCreateEvent={jest.fn()}
          now={NOW}
        />
      </ThemeProvider>,
    );

    await waitFor(() => {
      expect(getByTestId("calendar-event-list-error")).toBeTruthy();
    });
    expect(queryByText("Account A Standup")).toBeNull();
  });

  it("shows inline retry error in header when refresh fails with existing events", async () => {
    const storage = createMemoryThemeStorage();
    let listener: ((detailAccountId?: string) => void) | undefined;
    const listCalendarEvents = jest
      .fn<Promise<readonly CalendarEventItem[]>, [string | undefined]>()
      .mockResolvedValueOnce([EVENT_A])
      .mockRejectedValueOnce(new Error("refresh failed"));

    const { getByText } = await render(
      <ThemeProvider storage={storage}>
        <CalendarEventListScreen
          accountId="acc-a"
          listCalendarEvents={listCalendarEvents}
          subscribeEventsChanged={(cb) => {
            listener = cb;
            return () => undefined;
          }}
          onSelectEvent={jest.fn()}
          onCreateEvent={jest.fn()}
          now={NOW}
        />
      </ThemeProvider>,
    );

    await waitFor(() => {
      expect(listCalendarEvents).toHaveBeenCalledTimes(1);
    });

    listener?.("acc-a");

    await waitFor(() => {
      expect(getByText("Couldn't load calendar events.")).toBeTruthy();
    });
    expect(getByText("Retry")).toBeTruthy();
  });

  it("hides empty-state Create event action while offline", async () => {
    const storage = createMemoryThemeStorage();
    const onCreateEvent = jest.fn();
    const listCalendarEvents = jest.fn(async () => [] as readonly CalendarEventItem[]);

    const { getAllByText } = await render(
      <ThemeProvider storage={storage}>
        <CalendarEventListScreen
          accountId="acc-a"
          offline
          listCalendarEvents={listCalendarEvents}
          onSelectEvent={jest.fn()}
          onCreateEvent={onCreateEvent}
          now={NOW}
        />
      </ThemeProvider>,
    );

    await waitFor(() => {
      expect(listCalendarEvents).toHaveBeenCalledTimes(1);
    });

    const buttons = getAllByText("Create event");
    expect(buttons).toHaveLength(1);
    await fireEvent.press(buttons[0]!);
    expect(onCreateEvent).not.toHaveBeenCalled();
  });
});
