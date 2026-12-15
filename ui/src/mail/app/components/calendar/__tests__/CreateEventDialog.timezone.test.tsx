import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import { describe, it, expect, vi, beforeEach, afterAll } from "vitest";
import { CreateEventDialog } from "../CreateEventDialog";
import { TestProviders } from "../../../test/mocks";
import * as api from "../../../api";

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string) => {
      if (key === "calendar.createEvent") return "Create Event";
      if (key === "calendar.details") return "Details";
      if (key === "calendar.dialog.timeZone") return "Event Time Zone";
      return key;
    },
  }),
}));

vi.mock("../../../api", () => ({
  createCalendarEvent: vi.fn(),
  updateCalendarEvent: vi.fn(),
  listAccountCalendars: vi.fn().mockResolvedValue([]),
  listCalendarCategories: vi.fn().mockResolvedValue([]),
  checkEventConflict: vi.fn().mockResolvedValue([]),
  googleCalendarFreeBusy: vi.fn(),
  getAppSetting: vi.fn().mockResolvedValue("10"),
}));

describe("CreateEventDialog - Timezone handling (DEFECT-04 and DEFECT-05)", () => {
  const originalTz = process.env.TZ;

  beforeEach(() => {
    vi.clearAllMocks();
    process.env.TZ = "America/New_York";
  });

  afterAll(() => {
    process.env.TZ = originalTz;
  });

  it("DEFECT-04: Find a time searches from the entered start and reads working hours in the event's zone", async () => {
    vi.useFakeTimers({ toFake: ["Date"] });
    vi.setSystemTime(new Date("2026-09-01T12:00:00Z"));
    vi.mocked(api.getAppSetting).mockImplementation(async (key: string) =>
      key === "calendar.default_reminder_minutes" ? "10" : null,
    );
    // Colleague is busy 09:00-10:00 London time (BST, UTC+1) on 2026-09-08.
    vi.mocked(api.googleCalendarFreeBusy).mockResolvedValue({
      calendars: {
        "colleague@example.com": {
          busy: [{ start: "2026-09-08T08:00:00Z", end: "2026-09-08T09:00:00Z" }],
        },
      },
    } as any);

    try {
      render(
        <CreateEventDialog
          isOpen
          onClose={vi.fn()}
          accountId="acc-1"
          onEventSaved={vi.fn()}
        />,
        { wrapper: TestProviders },
      );

      fireEvent.change(screen.getByLabelText(/Event Time Zone/i), { target: { value: "Europe/London" } });
      fireEvent.change(document.querySelectorAll('input[type="datetime-local"]')[0], {
        target: { value: "2026-09-08T09:00" },
      });

      const attendeeInput = screen.getByPlaceholderText("calendar.fields.attendeesPlaceholder");
      fireEvent.change(attendeeInput, { target: { value: "colleague@example.com" } });
      fireEvent.keyDown(attendeeInput, { key: "Enter" });

      // The single scheduler: no separate "Find a time" tab or hour table remains.
      expect(screen.queryByRole("table")).toBeNull();
      fireEvent.click(await screen.findByRole("button", { name: "calendar.scheduling.open" }));
      fireEvent.click(screen.getByRole("button", { name: "common.search" }));

      await waitFor(() => {
        expect(api.googleCalendarFreeBusy).toHaveBeenCalledWith(
          "acc-1",
          ["colleague@example.com"],
          "2026-09-08T08:00:00.000Z",
          "2026-09-15T08:00:00.000Z",
        );
      });

      // Device zone is New York; the first free slot must be 10:00-11:00 London time.
      const firstSlot = await screen.findByRole("button", { name: /10:00 – 11:00/ });
      expect(firstSlot).toBeInTheDocument();
    } finally {
      vi.useRealTimers();
    }
  });

  it("DEFECT-05: handleSubmit converts datetime-local using selected timeZone before toISOString", async () => {
    vi.mocked(api.createCalendarEvent).mockResolvedValue({
      id: "evt-new",
      account_id: "acc-1",
      summary: "London Sync",
      dtstart: "2026-09-08T14:00:00.000Z",
    } as any);

    render(
      <CreateEventDialog
        isOpen
        onClose={vi.fn()}
        accountId="acc-1"
        onEventSaved={vi.fn()}
      />,
      { wrapper: TestProviders },
    );

    fireEvent.change(screen.getByLabelText("calendar.fields.summary"), { target: { value: "London Sync" } });
    fireEvent.change(document.querySelectorAll('input[type="datetime-local"]')[0], { target: { value: "2026-09-08T15:00" } });
    fireEvent.change(document.querySelectorAll('input[type="datetime-local"]')[1], { target: { value: "2026-09-08T16:00" } });

    // Select Europe/London time zone
    const tzSelect = screen.getByLabelText(/Event Time Zone/i);
    fireEvent.change(tzSelect, { target: { value: "Europe/London" } });

    fireEvent.click(screen.getByRole("button", { name: "Create Event" }));

    await waitFor(() => {
      expect(api.createCalendarEvent).toHaveBeenCalledWith(
        expect.objectContaining({
          account_id: "acc-1",
          summary: "London Sync",
          // In Europe/London on Sept 8 (BST, UTC+1), 15:00 BST is 14:00 UTC.
          // Without fix, it serializes using local client timezone (e.g. 19:00:00.000Z in EDT).
          dtstart: "2026-09-08T14:00:00.000Z",
          dtend: "2026-09-08T15:00:00.000Z",
          time_zone: "Europe/London",
        }),
      );
    });
  });
});
