import { createNativeStackNavigator } from "@react-navigation/native-stack";

import { useSheetOptions } from "../../../ui";
import { opened } from "../accounts/opened";
import type { MailParams } from "../lists/params";
import { CalendarScreen } from "./CalendarScreen";
import { CalendarsSheet } from "./CalendarsSheet";
import { DateTimeSheet } from "./DateTimeSheet";
import { EventEditScreen } from "./EventEditScreen";
import { EventScreen } from "./EventScreen";
import { eventWords } from "./eventWords";
import { editWords } from "./editWords";
import { GuestTimesSheet } from "./GuestTimesSheet";
import { calendarWords } from "./words";

const Stack = createNativeStackNavigator<MailParams>();
const Calendar = opened(CalendarScreen);
const Calendars = opened(CalendarsSheet);
const Event = opened(EventScreen);
const EventEdit = opened(EventEditScreen);
const EventDateTime = opened(DateTimeSheet);
const EventGuestTimes = opened(GuestTimesSheet);

/** The calendar and its events. */
export function useCalendarScreens() {
  const sheet = useSheetOptions();
  return (
    <>
      <Stack.Screen name="MailCalendar" component={Calendar} options={{ title: calendarWords.title }} />
      <Stack.Screen name="MailCalendars" component={Calendars} options={sheet()} />
      <Stack.Screen name="MailEvent" component={Event} options={{ title: eventWords.title }} />
      <Stack.Screen name="MailEventEdit" component={EventEdit} options={{ title: editWords.newTitle }} />
      <Stack.Screen name="MailEventDateTime" component={EventDateTime} options={sheet()} />
      <Stack.Screen name="MailEventGuestTimes" component={EventGuestTimes} options={sheet()} />
    </>
  );
}
