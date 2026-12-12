import { useEffect, useState, useMemo } from "react";
import { useTranslation } from "react-i18next";
import { fromZonedTime, formatInTimeZone } from "date-fns-tz";
import { parseAllDayDate } from "../../utils/calendarDate";
import { TimezoneConverter } from "./TimezoneConverter";
import { SchedulingAssistant } from "./SchedulingAssistant";
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
  DialogDescription,
  DialogFooter,
} from "../ui/dialog";
import { Button } from "../ui/Button";
import { Input } from "../ui/Input";
import { Textarea } from "../ui/Textarea";
import { Switch } from "../ui/Switch";
import { useToast } from "../ui/Toast";
import { Check, RefreshCw, X, TriangleAlert } from "lucide-react";
import { inkOn } from "../../account_display";
import * as api from "../../api";
import type { CalendarEvent, CreateCalendarEventRequest, UpdateCalendarEventRequest } from "../../types";
import { ContactAutocomplete } from "../compose/ContactAutocomplete";

interface CreateEventDialogProps {
  isOpen: boolean;
  onClose: () => void;
  accountId: string;
  editEvent?: CalendarEvent | null;
  onEventSaved: (event: CalendarEvent) => void;
  initialSummary?: string;
}

// Wall-clock time in the event's own zone; submit re-reads it with fromZonedTime(…, timeZone).
function toDateTimeLocal(iso: string, timeZone: string): string {
  return formatInTimeZone(new Date(iso), timeZone, "yyyy-MM-dd'T'HH:mm");
}

function toDateLocal(iso: string): string {
  const d = parseAllDayDate(iso);
  const pad = (n: number) => n.toString().padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}`;
}

import type { CalendarCategory, GoogleCalendarEntry } from "../../types";

/** Event colors, each with a name: the swatch says which one it is and whether it is chosen. */
const EVENT_COLOR_SWATCHES: readonly { value: string; labelKey: string }[] = [
  { value: "", labelKey: "calendar.dialog.colorDefault" },
  { value: "#ef4444", labelKey: "calendar.dialog.colorRed" },
  { value: "#f59e0b", labelKey: "calendar.dialog.colorAmber" },
  { value: "#10b981", labelKey: "calendar.dialog.colorGreen" },
  { value: "#3b82f6", labelKey: "calendar.dialog.colorBlue" },
  { value: "#8b5cf6", labelKey: "calendar.dialog.colorViolet" },
];

export function CreateEventDialog({ isOpen, onClose, accountId, editEvent, onEventSaved, initialSummary }: CreateEventDialogProps) {
  const { t } = useTranslation();
  const { toast } = useToast();
  const [loading, setLoading] = useState(false);

  const [summary, setSummary] = useState("");
  const [description, setDescription] = useState("");
  const [dtstart, setDtstart] = useState("");
  const [dtend, setDtend] = useState("");
  const [location, setLocation] = useState("");
  const [allDay, setAllDay] = useState(false);
  const [addMeet, setAddMeet] = useState(false);
  const [attendees, setAttendees] = useState("");
  const [color, setColor] = useState("");

  // Writable google calendars & selected calendar
  const [calendars, setCalendars] = useState<GoogleCalendarEntry[]>([]);
  const [selectedCalendarId, setSelectedCalendarId] = useState("");

  // Categories list & selected category
  const [categories, setCategories] = useState<CalendarCategory[]>([]);
  const [selectedCategory, setSelectedCategory] = useState("");

  // Travel time & Event type
  const [travelTime, setTravelTime] = useState<number>(0);
  const [eventType, setEventType] = useState<string>("default");
  const [timeZone, setTimeZone] = useState(Intl.DateTimeFormat().resolvedOptions().timeZone);

  // Conflict warning states
  const [conflicts, setConflicts] = useState<CalendarEvent[]>([]);

  // Reminders states
  interface ReminderOverride {
    method: "popup";
    minutes: number;
  }
  const [remindersList, setRemindersList] = useState<ReminderOverride[]>([]);
  const [newReminderVal, setNewReminderVal] = useState(10);
  const [newReminderUnit, setNewReminderUnit] = useState<"min" | "hour" | "day">("min");

  // Scheduling Assistant States
  const [activeTab, setActiveTab] = useState<"details" | "findTime">("details");
  const [freeBusyData, setFreeBusyData] = useState<any>(null);
  const [queryingFreeBusy, setQueryingFreeBusy] = useState(false);

  useEffect(() => {
    if (isOpen && accountId) {
      // Fetch calendars
      api.listAccountCalendars(accountId)
        .then((list) => {
          setCalendars(list);
          if (editEvent) {
            setSelectedCalendarId(editEvent.google_calendar_id || "");
          } else {
            const primary = list.find(c => c.is_primary);
            setSelectedCalendarId(primary ? primary.calendar_id : (list[0]?.calendar_id || ""));
          }
        })
        .catch(console.error);

      // Fetch categories
      api.listCalendarCategories(accountId)
        .then(setCategories)
        .catch(console.error);
    }
  }, [isOpen, accountId, editEvent]);

  useEffect(() => {
    if (editEvent) {
      setSummary(editEvent.summary);
      setDescription(editEvent.description ?? "");
      const eventTz = editEvent.start_tz || Intl.DateTimeFormat().resolvedOptions().timeZone;
      setDtstart(editEvent.all_day ? toDateLocal(editEvent.dtstart) : toDateTimeLocal(editEvent.dtstart, eventTz));
      setDtend(editEvent.dtend ? (editEvent.all_day ? toDateLocal(editEvent.dtend) : toDateTimeLocal(editEvent.dtend, eventTz)) : "");
      setLocation(editEvent.location ?? "");
      setAllDay(editEvent.all_day);
      setAddMeet(false);
      
      if (editEvent.attendees_json) {
        try {
          const parsed = JSON.parse(editEvent.attendees_json) as any[];
          setAttendees(parsed.map(p => p.email).filter(Boolean).join(", "));
        } catch {
          setAttendees("");
        }
      } else {
        setAttendees("");
      }
      setColor(editEvent.color ?? "");
      setSelectedCategory(editEvent.category ?? "");
      setTravelTime(editEvent.travel_time_minutes ?? 0);
      setEventType(editEvent.event_type || "default");
      setTimeZone(editEvent.start_tz || Intl.DateTimeFormat().resolvedOptions().timeZone);

      if (editEvent.reminders_json) {
        try {
          const parsed = JSON.parse(editEvent.reminders_json);
          if (parsed && Array.isArray(parsed.overrides)) {
            setRemindersList(parsed.overrides);
          } else {
            setRemindersList([]);
          }
        } catch {
          setRemindersList([]);
        }
      } else {
        setRemindersList([]);
      }
    } else {
      setSummary(initialSummary || "");
      setDescription("");
      setDtstart("");
      setDtend("");
      setLocation("");
      setAllDay(false);
      setAddMeet(false);
      setAttendees("");
      setColor("");
      setSelectedCategory("");
      setTravelTime(0);
      setEventType("default");
      setTimeZone(Intl.DateTimeFormat().resolvedOptions().timeZone);

      // Load default reminder minutes from settings
      api.getAppSetting("calendar.default_reminder_minutes")
        .then((val) => {
          if (!editEvent && isOpen) {
            const mins = val ? Number(val) : 10;
            setRemindersList([{ method: "popup", minutes: mins }]);
          }
        })
        .catch(() => {
          if (!editEvent && isOpen) {
            setRemindersList([{ method: "popup", minutes: 10 }]);
          }
        });
    }
    setActiveTab("details");
    setFreeBusyData(null);
    setConflicts([]);
  }, [editEvent, isOpen, initialSummary]);

  // Query conflicts in background
  useEffect(() => {
    if (!isOpen || !dtstart || !dtend || allDay) {
      setConflicts([]);
      return;
    }

    const delayDebounce = setTimeout(() => {
      try {
        const startIso = fromZonedTime(dtstart, timeZone).toISOString();
        const endIso = fromZonedTime(dtend, timeZone).toISOString();
        api.checkEventConflict(accountId, startIso, endIso, editEvent?.id || undefined)
          .then(setConflicts)
          .catch(console.error);
      } catch (e) {
        // invalid date parse ignores
      }
    }, 400);

    return () => clearTimeout(delayDebounce);
  }, [dtstart, dtend, allDay, accountId, editEvent, isOpen, timeZone]);

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!summary.trim() || !dtstart) return;

    try {
      setLoading(true);
      const startIso = allDay ? new Date(dtstart).toISOString() : fromZonedTime(dtstart, timeZone).toISOString();
      const endIso = dtend ? (allDay ? new Date(dtend).toISOString() : fromZonedTime(dtend, timeZone).toISOString()) : undefined;
      const parseAttendeesList = (str: string) => {
        return str.split(",").map(e => {
          const trimmed = e.trim();
          const match = trimmed.match(/<(.+?)>/);
          return match ? match[1].trim() : trimmed;
        }).filter(Boolean);
      };
      const attendeesList = parseAttendeesList(attendees);
      const remindersPayload = {
        useDefault: false,
        overrides: remindersList,
      };

      let saved: CalendarEvent;
      if (editEvent) {
        const scope = (editEvent as CalendarEvent & { _edit_scope?: "single" | "all" })._edit_scope;
        const request: UpdateCalendarEventRequest = {
          event_id: editEvent.id,
          summary: summary.trim(),
          description: description.trim() || undefined,
          dtstart: startIso,
          dtend: endIso,
          location: location.trim() || undefined,
          all_day: allDay,
          attendees: attendeesList,
          color: color || undefined,
          time_zone: allDay ? undefined : timeZone,
          edit_scope: scope,
          target_calendar_id: selectedCalendarId || undefined,
          category: selectedCategory || undefined,
          travel_time_minutes: travelTime || undefined,
          event_type: eventType !== "default" ? eventType : undefined,
          reminders: remindersPayload,
        };
        saved = await api.updateCalendarEvent(request);
      } else {
        const request: CreateCalendarEventRequest = {
          account_id: accountId,
          summary: summary.trim(),
          description: description.trim() || undefined,
          dtstart: startIso,
          dtend: endIso,
          location: location.trim() || undefined,
          all_day: allDay,
          add_meet: addMeet,
          attendees: attendeesList,
          color: color || undefined,
          time_zone: allDay ? undefined : timeZone,
          calendar_id: selectedCalendarId || undefined,
          category: selectedCategory || undefined,
          travel_time_minutes: travelTime || undefined,
          event_type: eventType !== "default" ? eventType : undefined,
          reminders: remindersPayload,
        };
        saved = await api.createCalendarEvent(request);
      }
      toast("success", t(editEvent ? "calendar.eventUpdated" : "calendar.eventCreated"));
      
      // Dispatch event to force refresh on main calendar grid
      window.dispatchEvent(new CustomEvent("calendar-events-changed", { detail: accountId }));
      
      onEventSaved(saved);
      onClose();
    } catch (err) {
      toast("error", err instanceof Error ? err.message : t("common.error"));
    } finally {
      setLoading(false);
    }
  };

  const handleFetchFreeBusy = async () => {
    if (!accountId || !dtstart) {
      toast("warning", t("calendar.selectStartToFindTime") || "Please enter a start date first");
      return;
    }
    const parseAttendeesList = (str: string) => {
      return str.split(",").map(e => {
        const trimmed = e.trim();
        const match = trimmed.match(/<(.+?)>/);
        return match ? match[1].trim() : trimmed;
      }).filter(Boolean);
    };
    const emailsList = parseAttendeesList(attendees);
    if (emailsList.length === 0) {
      toast("warning", t("calendar.enterAttendeesToFindTime") || "Enter attendees to check availability");
      return;
    }

    setQueryingFreeBusy(true);
    try {
      const dateOnly = dtstart.split("T")[0] || new Date().toISOString().split("T")[0];
      // Query the selected day in the event's zone, matching the local-hour slots.
      const timeMin = fromZonedTime(`${dateOnly}T00:00:00`, timeZone).toISOString();
      const timeMax = fromZonedTime(`${dateOnly}T23:59:59`, timeZone).toISOString();
      const data = await api.googleCalendarFreeBusy(accountId, emailsList, timeMin, timeMax);
      setFreeBusyData(data);
      setActiveTab("findTime");
    } catch (err) {
      toast("error", err instanceof Error ? err.message : String(err));
    } finally {
      setQueryingFreeBusy(false);
    }
  };

  const handleSelectTimeSlot = (hour: number) => {
    const dateOnly = dtstart.split("T")[0] || new Date().toISOString().split("T")[0];
    const pad = (n: number) => n.toString().padStart(2, "0");
    setDtstart(`${dateOnly}T${pad(hour)}:00`);
    setDtend(`${dateOnly}T${pad(hour + 1)}:00`);
    setActiveTab("details");
  };

  const inputType = allDay ? "date" : "datetime-local";

  const busySlotsMap = useMemo(() => {
    if (!freeBusyData || !freeBusyData.calendars) return {};
    const map: Record<string, Array<{ start: Date; end: Date }>> = {};
    for (const [email, calData] of Object.entries(freeBusyData.calendars)) {
      const busyList = (calData as any).busy || [];
      map[email] = busyList.map((b: any) => ({
        start: new Date(b.start),
        end: new Date(b.end),
      }));
    }
    return map;
  }, [freeBusyData]);

  const workingHours = [9, 10, 11, 12, 13, 14, 15, 16, 17, 18];

  const checkSlotBusy = (email: string, hour: number) => {
    const list = busySlotsMap[email] || [];
    const dateOnly = dtstart.split("T")[0] || new Date().toISOString().split("T")[0];
    const slotStart = new Date(`${dateOnly}T${String(hour).padStart(2, "0")}:00:00`);
    const slotEnd = new Date(`${dateOnly}T${String(hour + 1).padStart(2, "0")}:00:00`);

    return list.some(b => b.start < slotEnd && b.end > slotStart);
  };

  return (
    <Dialog open={isOpen} onOpenChange={(open) => { if (!open) onClose(); }}>
      <DialogContent className="max-w-xl">
        <DialogHeader>
          <DialogTitle>{t(editEvent ? "calendar.editEvent" : "calendar.createEvent")}</DialogTitle>
          <DialogDescription>{t(editEvent ? "calendar.editEventDescription" : "calendar.createEventDescription")}</DialogDescription>
        </DialogHeader>

        {/* Tab selector */}
        {!editEvent && (
          <div className="flex border-b border-border/60 pb-1 mb-2">
            <button
              type="button"
              onClick={() => setActiveTab("details")}
              className={`px-3 py-1 text-xs font-semibold border-b-2 transition-colors pointer-coarse:min-h-11 ${
                activeTab === "details" ? "border-primary text-foreground" : "border-transparent text-muted-foreground hover:text-foreground"
              }`}
            >
              {t("calendar.details") || "Details"}
            </button>
            <button
              type="button"
              onClick={handleFetchFreeBusy}
              disabled={queryingFreeBusy}
              className={`px-3 py-1 text-xs font-semibold border-b-2 transition-colors pointer-coarse:min-h-11 flex items-center gap-1 ${
                activeTab === "findTime" ? "border-primary text-foreground" : "border-transparent text-muted-foreground hover:text-foreground"
              }`}
            >
              {queryingFreeBusy ? (
                <RefreshCw size={12} className="animate-spin" />
              ) : null}
              {t("calendar.findTime") || "Find a Time"}
            </button>
          </div>
        )}

        {activeTab === "details" ? (
          <form onSubmit={handleSubmit} className="space-y-4">
            {conflicts.length > 0 && (
              <div className="rounded-lg bg-status-warning-container border border-status-warning-border/30 p-3 text-xs text-status-warning-on dark:text-status-warning-on space-y-1">
                <p className="font-semibold flex items-center gap-1"><TriangleAlert size={13} aria-hidden="true" /> {t("calendar.dialog.conflictTitle")}</p>
                <p>{t("calendar.dialog.conflictBody", { count: conflicts.length })}</p>
                <ul className="list-disc list-inside">
                  {conflicts.map(c => (
                    <li key={c.id} className="truncate">
                      <strong>{c.summary}</strong> ({formatInTimeZone(new Date(c.dtstart), timeZone, "HH:mm")}{c.dtend ? ` - ${formatInTimeZone(new Date(c.dtend), timeZone, "HH:mm")}` : ""})
                    </li>
                  ))}
                </ul>
              </div>
            )}

            <Input
              label={t("calendar.fields.summary")}
              value={summary}
              onChange={setSummary}
              placeholder={t("calendar.fields.summaryPlaceholder")}
              required
            />

            <Textarea
              label={t("calendar.fields.description")}
              value={description}
              onChange={setDescription}
              placeholder={t("calendar.fields.descriptionPlaceholder")}
              rows={2}
            />

            {calendars.length > 0 && (
              <div className="flex flex-col gap-1.5">
                <label htmlFor="event-calendar" className="text-sm font-medium text-foreground">{t("calendar.dialog.calendar")}</label>
                <select
                  id="event-calendar"
                  value={selectedCalendarId}
                  onChange={(e) => setSelectedCalendarId(e.target.value)}
                  className="flex h-9 w-full rounded-md border border-input bg-transparent px-3 py-1 text-sm shadow-sm focus:outline-none focus:ring-1 focus:ring-ring"
                >
                  {calendars.map(cal => (
                    <option key={cal.id} value={cal.calendar_id} className="bg-popover text-popover-foreground">
                      {cal.summary} {cal.access_role && `(${cal.access_role})`}
                    </option>
                  ))}
                </select>
              </div>
            )}

            <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
              <div className="flex flex-col gap-1.5">
                <label className="text-sm font-medium text-foreground">{t("calendar.fields.startDate")}</label>
                <input
                  type={inputType}
                  value={dtstart}
                  onChange={(e) => setDtstart(e.target.value)}
                  required
                  className="flex h-9 w-full rounded-md border border-input bg-transparent px-3 py-1 text-sm shadow-sm transition-colors placeholder:text-muted-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                />
              </div>
              <div className="flex flex-col gap-1.5">
                <label className="text-sm font-medium text-foreground">{t("calendar.fields.endDate")}</label>
                <input
                  type={inputType}
                  value={dtend}
                  onChange={(e) => setDtend(e.target.value)}
                  className="flex h-9 w-full rounded-md border border-input bg-transparent px-3 py-1 text-sm shadow-sm transition-colors placeholder:text-muted-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                />
              </div>
            </div>

            <div className="grid grid-cols-2 gap-3">
              <div className="flex flex-col gap-1.5">
                <label htmlFor="event-category" className="text-sm font-medium text-foreground">{t("calendar.dialog.category")}</label>
                <select
                  id="event-category"
                  value={selectedCategory}
                  onChange={(e) => setSelectedCategory(e.target.value)}
                  className="flex h-9 w-full rounded-md border border-input bg-transparent px-3 py-1 text-sm shadow-sm focus:outline-none focus:ring-1 focus:ring-ring"
                >
                  <option value="" className="bg-popover text-popover-foreground">{t("calendar.dialog.none")}</option>
                  {categories.map(cat => (
                    <option key={cat.id} value={cat.name} className="bg-popover text-popover-foreground">
                      {cat.name}
                    </option>
                  ))}
                </select>
              </div>
              <div className="flex flex-col gap-1.5">
                <label htmlFor="event-travel-time" className="text-sm font-medium text-foreground">{t("calendar.dialog.travelTime")}</label>
                <select
                  id="event-travel-time"
                  value={travelTime}
                  onChange={(e) => setTravelTime(Number(e.target.value))}
                  className="flex h-9 w-full rounded-md border border-input bg-transparent px-3 py-1 text-sm shadow-sm focus:outline-none focus:ring-1 focus:ring-ring"
                >
                  <option value={0} className="bg-popover text-popover-foreground">{t("calendar.dialog.none")}</option>
                  <option value={15} className="bg-popover text-popover-foreground">{t("calendar.dialog.minutesShort", { count: 15 })}</option>
                  <option value={30} className="bg-popover text-popover-foreground">{t("calendar.dialog.minutesShort", { count: 30 })}</option>
                  <option value={45} className="bg-popover text-popover-foreground">{t("calendar.dialog.minutesShort", { count: 45 })}</option>
                  <option value={60} className="bg-popover text-popover-foreground">{t("calendar.dialog.minutesShort", { count: 60 })}</option>
                </select>
              </div>
            </div>

            <div className="flex flex-col gap-1.5">
              <label htmlFor="event-type" className="text-sm font-medium text-foreground">{t("calendar.dialog.eventType")}</label>
              <select
                id="event-type"
                value={eventType}
                onChange={(e) => setEventType(e.target.value)}
                className="flex h-9 w-full rounded-md border border-input bg-transparent px-3 py-1 text-sm shadow-sm focus:outline-none focus:ring-1 focus:ring-ring"
              >
                <option value="default" className="bg-popover text-popover-foreground">{t("calendar.dialog.typeDefault")}</option>
                <option value="outOfOffice" className="bg-popover text-popover-foreground">{t("calendar.dialog.typeOoo")}</option>
                <option value="focusTime" className="bg-popover text-popover-foreground">{t("calendar.dialog.typeFocus")}</option>
              </select>
            </div>

            {!allDay && (
              <div className="flex flex-col gap-1.5">
                <label htmlFor="event-timezone" className="text-sm font-medium text-foreground">{t("calendar.dialog.timeZone")}</label>
                <select
                  id="event-timezone"
                  value={timeZone}
                  onChange={(e) => setTimeZone(e.target.value)}
                  className="flex h-9 w-full rounded-md border border-input bg-transparent px-3 py-1 text-sm shadow-sm focus:outline-none focus:ring-1 focus:ring-ring"
                >
                  <option value={Intl.DateTimeFormat().resolvedOptions().timeZone} className="bg-popover text-popover-foreground">
                    Local ({Intl.DateTimeFormat().resolvedOptions().timeZone})
                  </option>
                  <option value="UTC" className="bg-popover text-popover-foreground">UTC</option>
                  <option value="America/New_York" className="bg-popover text-popover-foreground">{t("calendar.tz.newYork")}</option>
                  <option value="Europe/London" className="bg-popover text-popover-foreground">{t("calendar.tz.london")}</option>
                  <option value="Asia/Tokyo" className="bg-popover text-popover-foreground">{t("calendar.tz.tokyo")}</option>
                  <option value="Asia/Seoul" className="bg-popover text-popover-foreground">{t("calendar.tz.seoul")}</option>
                </select>
              </div>
            )}

            {!allDay && dtstart && (
              <TimezoneConverter dtstart={dtstart} dtend={dtend} sourceTimeZone={timeZone} />
            )}

            <Input
              label={t("calendar.fields.location")}
              value={location}
              onChange={setLocation}
              placeholder={t("calendar.fields.locationPlaceholder")}
            />

            <div className="space-y-1">
              <label className="text-sm font-medium text-foreground">
                {t("calendar.fields.attendees") || "Attendees"}
              </label>
              <ContactAutocomplete
                accountId={accountId}
                value={attendees}
                onChange={setAttendees}
                placeholder="e.g. boss@company.com, client@example.com"
              />
            </div>

            {!allDay && dtstart && attendees.trim() && (
              <SchedulingAssistant
                accountId={accountId}
                attendees={attendees.split(",").map(e => {
                  const trimmed = e.trim();
                  const match = trimmed.match(/<(.+?)>/);
                  return match ? match[1].trim() : trimmed;
                }).filter(Boolean)}
                durationMinutes={
                  dtend
                    ? Math.max(15, Math.round((new Date(dtend).getTime() - new Date(dtstart).getTime()) / 60000))
                    : 60
                }
                onPickSlot={(startIso, endIso) => {
                  setDtstart(toDateTimeLocal(startIso, timeZone));
                  setDtend(toDateTimeLocal(endIso, timeZone));
                }}
              />
            )}

            <div className="space-y-2">
              <label className="text-sm font-medium text-foreground">{t("calendar.dialog.reminders")}</label>
              <div className="flex flex-wrap gap-2">
                {remindersList.map((rem, idx) => {
                  let label = t("calendar.dialog.reminderMinutes", { count: rem.minutes });
                  if (rem.minutes % 1440 === 0) {
                    label = t("calendar.dialog.reminderDays", { count: rem.minutes / 1440 });
                  } else if (rem.minutes % 60 === 0) {
                    label = t("calendar.dialog.reminderHours", { count: rem.minutes / 60 });
                  }
                  return (
                    <div key={idx} className="flex items-center gap-1 bg-secondary text-secondary-foreground rounded-full px-2.5 py-0.5 text-xs border border-border pointer-coarse:min-h-11 pointer-coarse:pr-0">
                      <span>{label}</span>
                      <button
                        type="button"
                        onClick={() => setRemindersList(prev => prev.filter((_, i) => i !== idx))}
                        aria-label={t("calendar.removeReminder", { label })}
                        className="hover:text-destructive text-muted-foreground transition-colors pointer-coarse:flex pointer-coarse:h-11 pointer-coarse:w-11 pointer-coarse:items-center pointer-coarse:justify-center"
                      >
                        <X size={10} />
                      </button>
                    </div>
                  );
                })}
              </div>
              <div className="flex items-center gap-2 mt-1">
                <input
                  type="number"
                  min="1"
                  value={newReminderVal}
                  onChange={(e) => setNewReminderVal(Number(e.target.value))}
                  className="w-16 h-8 rounded border border-input bg-transparent px-2 text-xs focus:outline-none"
                />
                <select
                  value={newReminderUnit}
                  onChange={(e) => setNewReminderUnit(e.target.value as "min" | "hour" | "day")}
                  className="h-8 rounded border border-input bg-transparent px-2 text-xs focus:outline-none focus:ring-1 focus:ring-ring"
                >
                  <option value="min" className="bg-popover text-popover-foreground">{t("calendar.dialog.unitMinutes")}</option>
                  <option value="hour" className="bg-popover text-popover-foreground">{t("calendar.dialog.unitHours")}</option>
                  <option value="day" className="bg-popover text-popover-foreground">{t("calendar.dialog.unitDays")}</option>
                </select>
                <Button
                  type="button"
                  size="sm"
                  variant="outline"
                  className="h-8 text-xs"
                  onClick={() => {
                    let mins = newReminderVal;
                    if (newReminderUnit === "hour") mins *= 60;
                    else if (newReminderUnit === "day") mins *= 1440;
                    setRemindersList(prev => [...prev, { method: "popup", minutes: mins }]);
                  }}
                >
                  {t("calendar.dialog.addReminder")}
                </Button>
              </div>
            </div>

            <div className="flex items-center justify-between">
              <label className="text-sm font-medium text-foreground">{t("calendar.fields.allDay")}</label>
              <Switch checked={allDay} onCheckedChange={setAllDay} />
            </div>

            {!editEvent && (
              <div className="flex items-center justify-between">
                <label className="text-sm font-medium text-foreground">{t("calendar.fields.addMeet") || "Add Google Meet"}</label>
                <Switch checked={addMeet} onCheckedChange={setAddMeet} />
              </div>
            )}

            <div className="space-y-1.5">
              <span id="create-event-color-label" className="text-sm font-medium text-foreground">{t("calendar.fields.color") || "Event Color"}</span>
              <div className="flex items-center gap-2" role="radiogroup" aria-labelledby="create-event-color-label">
                {EVENT_COLOR_SWATCHES.map(({ value: c, labelKey }) => (
                  <button
                    key={c}
                    type="button"
                    role="radio"
                    aria-checked={color === c}
                    aria-label={t(labelKey)}
                    onClick={() => setColor(c)}
                    className={`mail-pressable h-7 w-7 pointer-coarse:h-11 pointer-coarse:w-11 rounded-full border ${
                      color === c ? "ring-2 ring-primary ring-offset-2 ring-offset-background border-transparent" : "border-border hover:scale-110"
                    }`}
                    style={{ backgroundColor: c || "var(--primary)" }}
                    title={t(labelKey)}
                  >
                    {color === c && <Check size={14} aria-hidden="true" className="mx-auto" style={{ color: c ? inkOn(c) : "var(--primary-foreground)" }} />}
                  </button>
                ))}
              </div>
            </div>

            <DialogFooter>
              <Button type="button" variant="outline" onClick={onClose}>
                {t("common.cancel")}
              </Button>
              <Button type="submit" loading={loading} disabled={!summary.trim() || !dtstart}>
                {t(editEvent ? "common.save" : "calendar.createEvent")}
              </Button>
            </DialogFooter>
          </form>
        ) : !attendees.trim() ? (
          <div className="py-8 text-center space-y-3">
            <p className="text-xs text-muted-foreground">
              {t("calendar.dialog.needAttendees")}
            </p>
            <Button type="button" variant="outline" size="sm" onClick={() => setActiveTab("details")}>
              {t("calendar.dialog.goToDetails")}
            </Button>
          </div>
        ) : (
          <div className="space-y-4 py-2">
            <p className="text-xs text-muted-foreground mb-2">
              {t("calendar.schedulingHelp") || "Working hours (09:00 - 18:00) availability. Click an hour to select it."}
            </p>
            <div className="border border-border rounded-lg overflow-hidden max-h-72 overflow-y-auto">
              <table className="w-full text-xs text-left">
                <thead>
                  <tr className="bg-muted border-b border-border">
                    <th className="p-2 font-medium">{t("calendar.dialog.time")}</th>
                    {Object.keys(busySlotsMap).map(email => (
                      <th key={email} className="p-2 font-medium truncate max-w-[120px]" title={email}>
                        {email.split("@")[0]}
                      </th>
                    ))}
                  </tr>
                </thead>
                <tbody>
                  {workingHours.map(hour => (
                    <tr
                      key={hour}
                      onClick={() => handleSelectTimeSlot(hour)}
                      className="border-b border-border/40 hover:bg-surface-hover cursor-pointer transition-colors"
                    >
                      <td className="p-2 font-medium whitespace-nowrap">
                        {String(hour).padStart(2, "0")}:00 - {String(hour + 1).padStart(2, "0")}:00
                      </td>
                      {Object.keys(busySlotsMap).map(email => {
                        const isBusy = checkSlotBusy(email, hour);
                        return (
                          <td key={email} className="p-2">
                            <div className={`w-full py-1 text-center font-bold rounded ${
                              isBusy ? "bg-destructive/10 text-destructive" : "bg-status-success-container text-status-success-on"
                            }`}>
                              {isBusy ? t("calendar.dialog.busy") : t("calendar.dialog.free")}
                            </div>
                          </td>
                        );
                      })}
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
            <DialogFooter>
              <Button type="button" variant="outline" onClick={() => setActiveTab("details")}>
                {t("common.back")}
              </Button>
            </DialogFooter>
          </div>
        )}
      </DialogContent>
    </Dialog>
  );
}
