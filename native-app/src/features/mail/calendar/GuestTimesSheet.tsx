import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { StyleSheet, View } from "react-native";

import { Button, ErrorNote, Loading, Row, RowGroup, Sheet, space, Text, TextField } from "../../../ui";
import { mailError, useMailStore, type Wire } from "../data";
import type { MailParams } from "../lists/params";
import { useNotices } from "../reader/Notices";
import { editWords as say } from "./editWords";
import {
  COMMON_ZONES,
  findAvailableSlots,
  formatInZone,
  formatSlotRange,
  type FreeBusyItem,
  isoToZonedDateTime,
  parseClockMinutes,
  zonedToIso,
} from "./form";

type SlotHandler = (start: string, end: string) => void;
const handlers = new Map<string, SlotHandler>();
let nextToken = 0;

/** Registers a one-shot callback so the sheet can return wall-clock times without functions in route params. */
export function registerGuestTimes(onPick: SlotHandler): { token: string; dispose: () => void } {
  const token = `gt-${++nextToken}`;
  handlers.set(token, onPick);
  return { token, dispose: () => void handlers.delete(token) };
}

const FREE_BUSY_TTL_MS = 5 * 60_000;
const FREE_BUSY_CACHE_MAX = 32;
const freeBusyCache = new Map<string, { timestamp: number; data: Wire.GoogleCalendarFreeBusyResponse }>();

export function clearFreeBusyCache(): void {
  freeBusyCache.clear();
}

function getCachedFreeBusy(key: string, now: number): Wire.GoogleCalendarFreeBusyResponse | null {
  const entry = freeBusyCache.get(key);
  if (!entry) return null;
  if (now - entry.timestamp >= FREE_BUSY_TTL_MS) {
    freeBusyCache.delete(key);
    return null;
  }
  freeBusyCache.delete(key);
  freeBusyCache.set(key, entry);
  return entry.data;
}

function setCachedFreeBusy(key: string, data: Wire.GoogleCalendarFreeBusyResponse, now: number): void {
  if (freeBusyCache.has(key)) {
    freeBusyCache.delete(key);
  } else if (freeBusyCache.size >= FREE_BUSY_CACHE_MAX) {
    const oldest = freeBusyCache.keys().next().value;
    if (oldest !== undefined) freeBusyCache.delete(oldest);
  }
  freeBusyCache.set(key, { timestamp: now, data });
}

const isRateLimited = (error: unknown): boolean => {
  const { code, details } = mailError(error);
  return code === "MAIL_RATE_LIMITED" || details.kind === "rate_limit";
};

function availableTimeZones(): readonly string[] {
  try {
    const supported = (Intl as { supportedValuesOf?: (key: string) => string[] }).supportedValuesOf;
    if (typeof supported === "function") return supported("timeZone");
  } catch {
    // Fall back to the built-in zone list when Intl.supportedValuesOf is unavailable.
  }
  return COMMON_ZONES;
}

type Props = NativeStackScreenProps<MailParams, "MailEventGuestTimes">;

export function GuestTimesSheet({ navigation, route: { params } }: Props) {
  const { source } = useMailStore();
  const notices = useNotices();
  const { token, guests, start, end, timeZone, accountId } = params;

  const mountedRef = useRef(true);
  const querySeqRef = useRef(0);
  const zonesSeqRef = useRef(0);
  const lastClickRef = useRef(0);
  const retryTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  const [querying, setQuerying] = useState(false);
  const [searched, setSearched] = useState(false);
  const [queryFailed, setQueryFailed] = useState(false);
  const [suggestions, setSuggestions] = useState<readonly { startMs: number; endMs: number }[]>([]);
  const [warnings, setWarnings] = useState<readonly string[]>([]);

  const [zones, setZones] = useState<readonly string[]>([]);
  const [zonesLoading, setZonesLoading] = useState(true);
  const [zonesLoadFailed, setZonesLoadFailed] = useState(false);
  const [savingZones, setSavingZones] = useState(false);
  const [pickingZone, setPickingZone] = useState(false);
  const [searchTerm, setSearchTerm] = useState("");

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      if (retryTimerRef.current) clearTimeout(retryTimerRef.current);
    };
  }, []);

  const allZones = useMemo(availableTimeZones, []);
  const startIso = useMemo(() => (start ? zonedToIso(start, timeZone) : null), [start, timeZone]);
  const endIso = useMemo(() => (end ? zonedToIso(end, timeZone) : null), [end, timeZone]);

  const durationMinutes = useMemo(() => {
    if (!startIso || !endIso) return 60;
    return Math.max(15, Math.round((Date.parse(endIso) - Date.parse(startIso)) / 60_000));
  }, [startIso, endIso]);

  const startDate = useMemo(() => (startIso ? new Date(startIso) : new Date()), [startIso]);
  const endDate = useMemo(
    () => (endIso ? new Date(endIso) : new Date(startDate.getTime() + 60 * 60_000)),
    [endIso, startDate],
  );

  const loadZones = useCallback(async () => {
    const seq = ++zonesSeqRef.current;
    setZonesLoading(true);
    setZonesLoadFailed(false);
    try {
      const raw = await source.call("GetAppSetting", "calendar.preview_zones");
      if (!mountedRef.current || seq !== zonesSeqRef.current) return;
      if (raw) {
        try {
          const parsed: unknown = JSON.parse(raw);
          if (Array.isArray(parsed)) {
            setZones(parsed.filter((z): z is string => typeof z === "string").slice(0, 3));
          }
        } catch {
          setZones([]);
        }
      }
    } catch {
      if (mountedRef.current && seq === zonesSeqRef.current) setZonesLoadFailed(true);
    } finally {
      if (mountedRef.current && seq === zonesSeqRef.current) setZonesLoading(false);
    }
  }, [source]);

  useEffect(() => {
    void loadZones();
  }, [loadZones]);

  async function saveZones(next: readonly string[]) {
    if (savingZones) return;
    const previous = zones;
    setZones(next);
    setSavingZones(true);
    try {
      await source.call("SetAppSetting", "calendar.preview_zones", JSON.stringify(next));
    } catch {
      if (!mountedRef.current) return;
      setZones(previous);
      notices.fail(say.guestTimes.zonesSaveFailed);
    } finally {
      if (mountedRef.current) setSavingZones(false);
    }
  }

  function addZone(zone: string) {
    if (savingZones || zones.includes(zone) || zones.length >= 3) return;
    setPickingZone(false);
    setSearchTerm("");
    void saveZones([...zones, zone]);
  }

  function removeZone(zone: string) {
    if (savingZones) return;
    void saveZones(zones.filter((existing) => existing !== zone));
  }

  function wait(ms: number): Promise<void> {
    return new Promise((resolve) => {
      if (retryTimerRef.current) clearTimeout(retryTimerRef.current);
      retryTimerRef.current = setTimeout(() => {
        retryTimerRef.current = null;
        resolve();
      }, ms);
    });
  }

  async function runQuery() {
    if (querying || guests.length === 0) return;
    const now = Date.now();
    if (now - lastClickRef.current < 500) return;
    lastClickRef.current = now;

    const seq = ++querySeqRef.current;
    const isLatest = () => mountedRef.current && seq === querySeqRef.current;
    setQuerying(true);
    setQueryFailed(false);
    setWarnings([]);

    try {
      let workStartMin = 9 * 60;
      let workEndMin = 18 * 60;
      let hideWeekends = false;
      try {
        const [startSetting, endSetting, hideSetting] = await Promise.all([
          source.call("GetAppSetting", "calendar.working_hours_start"),
          source.call("GetAppSetting", "calendar.working_hours_end"),
          source.call("GetAppSetting", "calendar.hide_weekends"),
        ]);
        workStartMin = parseClockMinutes(startSetting, 9);
        workEndMin = parseClockMinutes(endSetting, 18);
        hideWeekends = hideSetting === "true";
      } catch {
        // Default working hours and weekends remain in effect when settings cannot be read.
      }
      if (!isLatest()) return;

      const stepMinutes = Math.min(15, durationMinutes);
      const stepMs = stepMinutes * 60_000;
      const earliest = Date.now() + 30 * 60_000;
      const requested = startIso ? Date.parse(startIso) : Number.NaN;
      const fromMs = Number.isFinite(requested) ? Math.max(requested, earliest) : earliest;
      const timeMinMs = Math.ceil(fromMs / stepMs) * stepMs;
      const timeMaxMs = timeMinMs + 7 * 24 * 60 * 60_000;
      const timeMinIso = new Date(timeMinMs).toISOString();
      const timeMaxIso = new Date(timeMaxMs).toISOString();

      const cacheKey = `${accountId}|${[...guests].sort().join(",")}|${timeMinIso}|${timeMaxIso}`;
      let raw = getCachedFreeBusy(cacheKey, Date.now());
      if (!raw) {
        let delay = 1000;
        for (let attempt = 0; ; attempt++) {
          try {
            raw = await source.call("GoogleCalendarFreeBusy", {
              account_id: accountId,
              emails: guests,
              time_min: timeMinIso,
              time_max: timeMaxIso,
            });
            break;
          } catch (error) {
            if (!isLatest()) return;
            if (isRateLimited(error) && attempt < 3) {
              notices.say(say.guestTimes.rateLimited);
              await wait(delay);
              if (!isLatest()) return;
              delay *= 2;
              continue;
            }
            throw error;
          }
        }
        setCachedFreeBusy(cacheKey, raw, Date.now());
      }
      if (!isLatest()) return;

      const warningEmails: string[] = [];
      const allBusy: FreeBusyItem[] = [];
      for (const [email, cal] of Object.entries(raw.calendars ?? {})) {
        if (cal.errors && cal.errors.length > 0) warningEmails.push(email);
        if (cal.busy) allBusy.push(...cal.busy);
      }

      const found = findAvailableSlots({
        timeMinMs,
        timeMaxMs,
        durationMs: durationMinutes * 60_000,
        stepMs,
        timeZone,
        workStartMin,
        workEndMin,
        hideWeekends,
        busy: allBusy,
        maxResults: 10,
      });

      setWarnings(warningEmails);
      setSuggestions(found);
      setSearched(true);
      if (found.length === 0) notices.say(say.guestTimes.noSlots);
    } catch {
      if (!isLatest()) return;
      setQueryFailed(true);
      notices.fail(say.guestTimes.queryFailed);
    } finally {
      if (isLatest()) setQuerying(false);
    }
  }

  function pickSlot(startMs: number, endMs: number) {
    const nextStart = isoToZonedDateTime(new Date(startMs).toISOString(), timeZone);
    const nextEnd = isoToZonedDateTime(new Date(endMs).toISOString(), timeZone);
    const handler = handlers.get(token);
    handlers.delete(token);
    handler?.(nextStart, nextEnd);
    navigation.goBack();
  }

  const filteredZones = useMemo(() => {
    const q = searchTerm.trim().toLowerCase();
    return allZones
      .filter((z) => z !== timeZone && !zones.includes(z))
      .filter((z) => !q || z.toLowerCase().includes(q))
      .slice(0, 10);
  }, [allZones, timeZone, zones, searchTerm]);

  return (
    <Sheet title={say.guestTimes.title} onClose={() => navigation.goBack()}>
      <View testID="guest-times-sheet" style={styles.body}>
        <View style={styles.controls}>
          {guests.length === 0 ? (
            <Text variant="secondary" color="textSecondary">
              {say.guestTimes.noGuests}
            </Text>
          ) : (
            <>
              <Text variant="secondary" color="textSecondary">
                {say.guestTimes.hint(guests.length, durationMinutes)}
              </Text>
              <Button
                testID="guest-times-search"
                kind="primary"
                icon="search"
                wide
                label={say.guestTimes.search}
                busy={querying}
                disabled={querying}
                onPress={() => void runQuery()}
              />
            </>
          )}
        </View>

        {warnings.length > 0 ? <ErrorNote message={say.guestTimes.cannotCheck(warnings.join(", "))} /> : null}
        {queryFailed ? (
          <ErrorNote message={say.guestTimes.queryFailed} action={{ label: say.retry, onPress: () => void runQuery() }} />
        ) : null}
        {searched && !queryFailed && suggestions.length === 0 ? (
          <Text variant="secondary" color="textSecondary" style={styles.note}>
            {say.guestTimes.noSlots}
          </Text>
        ) : null}
        {suggestions.length > 0 ? (
          <RowGroup title={say.guestTimes.freeSection}>
            {suggestions.map(({ startMs, endMs }) => (
              <Row
                key={startMs}
                testID={`guest-slot-${startMs}`}
                icon="clock"
                title={formatSlotRange(startMs, endMs, timeZone)}
                onPress={() => pickSlot(startMs, endMs)}
              />
            ))}
          </RowGroup>
        ) : null}

        {zonesLoading ? <Loading inline label={say.guestTimes.zonesSection} /> : null}
        {zonesLoadFailed ? (
          <ErrorNote message={say.guestTimes.zonesLoadFailed} action={{ label: say.retry, onPress: () => void loadZones() }} />
        ) : null}
        {!zonesLoading && !zonesLoadFailed ? (
          <RowGroup title={say.guestTimes.zonesSection} footer={zones.length >= 3 ? say.guestTimes.zonesLimit : undefined}>
            {zones.length === 0 ? (
              <Text variant="secondary" color="textSecondary" style={styles.note}>
                {say.guestTimes.zonesEmpty}
              </Text>
            ) : (
              zones.map((z) => (
                <Row
                  key={z}
                  testID={`preview-zone-${z}`}
                  icon="globe"
                  title={z}
                  detail={`${formatInZone(startDate, z)} - ${formatInZone(endDate, z)}${!end ? ` ${say.guestTimes.defaultDuration}` : ""}`}
                  disabled={savingZones}
                  choices={[{ label: say.guestTimes.removeZone, icon: "delete", destructive: true, onSelect: () => removeZone(z) }]}
                />
              ))
            )}
          </RowGroup>
        ) : null}

        {!zonesLoading && !zonesLoadFailed && zones.length < 3 ? (
          pickingZone ? (
            <View style={styles.picker}>
              <TextField
                testID="zone-search"
                label={say.guestTimes.searchZone}
                placeholder={say.guestTimes.searchPlaceholder}
                value={searchTerm}
                onChangeText={setSearchTerm}
                autoFocus
                autoCapitalize="none"
                autoCorrect={false}
              />
              {filteredZones.length === 0 ? (
                <Text variant="secondary" color="textSecondary" style={styles.note}>
                  {say.guestTimes.noZoneMatch}
                </Text>
              ) : (
                <RowGroup>
                  {filteredZones.map((z) => (
                    <Row key={z} testID={`zone-option-${z}`} icon="globe" title={z} disabled={savingZones} onPress={() => addZone(z)} />
                  ))}
                </RowGroup>
              )}
            </View>
          ) : (
            <View style={styles.controls}>
              <Button
                testID="add-zone-open"
                kind="secondary"
                icon="add"
                wide
                label={say.guestTimes.searchZone}
                disabled={savingZones}
                onPress={() => setPickingZone(true)}
              />
            </View>
          )
        ) : null}
      </View>
    </Sheet>
  );
}

const styles = StyleSheet.create({
  body: { gap: space.m, paddingBottom: space.l },
  controls: { gap: space.s, paddingHorizontal: space.l },
  note: { paddingHorizontal: space.l, paddingVertical: space.s },
  picker: { gap: space.s },
});
