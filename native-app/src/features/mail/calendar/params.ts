export type CalendarParams = {
  MailCalendar: undefined;
  MailCalendars: undefined;
  MailEvent: { id: string };
  /** Times are given as the wall clock shows them. A new event begins at `start`, a point in time. */
  MailEventEdit: { id: string; scope?: "single" | "all" } | { start: string };
  /** `token` names who gets the answer. */
  MailEventDateTime: { token: string; title: string; value: string; allDay: boolean; min?: string; allowClear?: boolean };
  MailEventGuestTimes: { token: string; guests: string[]; start: string; end: string; timeZone: string; accountId: string };
};
