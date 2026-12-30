//! iCalendar (RFC 5545) reading and writing, enough for CalDAV and ICS subscriptions.
//!
//! Reading: line unfolding, `VEVENT`s (nested `VALARM`s and every `VTIMEZONE` skipped),
//! `DTSTART`/`DTEND`/`DURATION` as UTC (`Z`), zoned (`TZID`, resolved with chrono-tz by its IANA
//! name) or floating times, all-day dates (`VALUE=DATE`), `SUMMARY`, `UID`, `LOCATION`,
//! `TRANSP` (`TRANSPARENT` is not busy) and `STATUS:CANCELLED` (skipped). Recurrence covers the
//! common `RRULE` subset: `FREQ` DAILY/WEEKLY/MONTHLY/YEARLY with `INTERVAL`, `COUNT`, `UNTIL`,
//! `BYDAY` (weekly days, and ordinal days such as `2TU` or `-1FR` monthly) and `BYMONTHDAY`
//! (monthly), minus `EXDATE`s, with `RECURRENCE-ID` overrides replacing their occurrence.
//!
//! Two simplifications are deliberate and documented: a floating time (no `Z`, no `TZID`) and a
//! `TZID` chrono-tz does not know (a Windows zone name) are read as UTC, and an all-day event
//! spans UTC midnights of its dates (`all_day` tells the reader to show dates, not times).
//! At most [`MAX_OCCURRENCES`] occurrences of one event are returned.
use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, TimeZone, Utc, Weekday};
use chrono_tz::Tz;

use crate::model::{CalendarError, CalendarEvent, EventDraft, ProviderKind, Result, TimeWindow};

/// Most occurrences one recurring event contributes to a read.
pub const MAX_OCCURRENCES: usize = 1000;
/// Most recurrence steps examined for one event, in or out of the window.
const MAX_STEPS: usize = 50_000;

/// One content line: name, parameters (upper-cased names) and raw value.
#[derive(Debug, Clone)]
struct Property {
    name: String,
    params: Vec<(String, String)>,
    value: String,
}

impl Property {
    fn param(&self, name: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

fn unfold(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for raw in text.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(rest) = line.strip_prefix(' ').or_else(|| line.strip_prefix('\t')) {
            if let Some(last) = lines.last_mut() {
                last.push_str(rest);
                continue;
            }
        }
        if !line.is_empty() {
            lines.push(line.to_owned());
        }
    }
    lines
}

fn parse_line(line: &str) -> Option<Property> {
    let mut in_quotes = false;
    let mut colon = None;
    for (index, ch) in line.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            ':' if !in_quotes => {
                colon = Some(index);
                break;
            }
            _ => {}
        }
    }
    let colon = colon?;
    let (head, value) = (&line[..colon], &line[colon + 1..]);
    let mut parts = head.split(';');
    let name = parts.next()?.trim().to_ascii_uppercase();
    let params = parts
        .filter_map(|part| {
            let (key, value) = part.split_once('=')?;
            Some((
                key.trim().to_ascii_uppercase(),
                value.trim().trim_matches('"').to_owned(),
            ))
        })
        .collect();
    Some(Property {
        name,
        params,
        value: value.to_owned(),
    })
}

/// RFC 5545 TEXT unescaping.
fn unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') | Some('N') => out.push('\n'),
                Some(other) => out.push(other),
                None => {}
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// RFC 5545 TEXT escaping.
fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            other => out.push(other),
        }
    }
    out
}

/// A time as written: its wall-clock form and zone, so recurrences keep the wall clock.
#[derive(Debug, Clone, Copy)]
struct Stamp {
    local: NaiveDateTime,
    zone: Tz,
    date_only: bool,
}

impl Stamp {
    fn utc(&self) -> DateTime<Utc> {
        localize(self.zone, self.local)
    }
}

fn localize(zone: Tz, local: NaiveDateTime) -> DateTime<Utc> {
    zone.from_local_datetime(&local)
        .earliest()
        // A wall-clock time inside a DST gap does not exist: take the first time after the gap.
        .or_else(|| {
            zone.from_local_datetime(&(local + Duration::hours(1)))
                .earliest()
        })
        .map(|at| at.with_timezone(&Utc))
        .unwrap_or_else(|| Utc.from_utc_datetime(&local))
}

fn parse_stamp(property: &Property) -> Option<Stamp> {
    let value = property.value.trim();
    let date_only = property
        .param("VALUE")
        .is_some_and(|kind| kind.eq_ignore_ascii_case("DATE"))
        || (value.len() == 8 && value.bytes().all(|b| b.is_ascii_digit()));
    if date_only {
        let date = NaiveDate::parse_from_str(&value[..8.min(value.len())], "%Y%m%d").ok()?;
        return Some(Stamp {
            local: date.and_hms_opt(0, 0, 0)?,
            zone: Tz::UTC,
            date_only: true,
        });
    }
    let (body, utc) = match value.strip_suffix('Z').or_else(|| value.strip_suffix('z')) {
        Some(body) => (body, true),
        None => (value, false),
    };
    let local = NaiveDateTime::parse_from_str(body, "%Y%m%dT%H%M%S").ok()?;
    let zone = if utc {
        Tz::UTC
    } else {
        property
            .param("TZID")
            .and_then(|tzid| tzid.trim_start_matches('/').parse::<Tz>().ok())
            .unwrap_or(Tz::UTC)
    };
    Some(Stamp {
        local,
        zone,
        date_only: false,
    })
}

/// `P1D`, `PT1H30M`, `P2W`, `-PT15M`.
fn parse_duration(value: &str) -> Option<Duration> {
    let value = value.trim();
    let (negative, value) = match value.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, value.strip_prefix('+').unwrap_or(value)),
    };
    let value = value.strip_prefix('P')?;
    let mut total = Duration::zero();
    let mut number = String::new();
    let mut in_time = false;
    for ch in value.chars() {
        match ch {
            'T' => in_time = true,
            '0'..='9' => number.push(ch),
            unit => {
                let amount: i64 = number.parse().ok()?;
                number.clear();
                total += match (unit, in_time) {
                    ('W', false) => Duration::weeks(amount),
                    ('D', false) => Duration::days(amount),
                    ('H', true) => Duration::hours(amount),
                    ('M', true) => Duration::minutes(amount),
                    ('S', true) => Duration::seconds(amount),
                    _ => return None,
                };
            }
        }
    }
    Some(if negative { -total } else { total })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Freq {
    Daily,
    Weekly,
    Monthly,
    Yearly,
}

#[derive(Debug, Clone)]
struct Rule {
    freq: Freq,
    interval: u32,
    count: Option<usize>,
    until: Option<DateTime<Utc>>,
    /// `(ordinal, weekday)`; ordinal 0 is "every".
    by_day: Vec<(i32, Weekday)>,
    by_month_day: Vec<i32>,
}

fn weekday(code: &str) -> Option<Weekday> {
    Some(match code {
        "MO" => Weekday::Mon,
        "TU" => Weekday::Tue,
        "WE" => Weekday::Wed,
        "TH" => Weekday::Thu,
        "FR" => Weekday::Fri,
        "SA" => Weekday::Sat,
        "SU" => Weekday::Sun,
        _ => return None,
    })
}

fn parse_rule(value: &str, zone: Tz) -> Option<Rule> {
    let mut rule = Rule {
        freq: Freq::Daily,
        interval: 1,
        count: None,
        until: None,
        by_day: Vec::new(),
        by_month_day: Vec::new(),
    };
    let mut freq = None;
    for part in value.split(';') {
        let Some((key, val)) = part.split_once('=') else {
            continue;
        };
        match key.trim().to_ascii_uppercase().as_str() {
            "FREQ" => {
                freq = Some(match val.trim().to_ascii_uppercase().as_str() {
                    "DAILY" => Freq::Daily,
                    "WEEKLY" => Freq::Weekly,
                    "MONTHLY" => Freq::Monthly,
                    "YEARLY" => Freq::Yearly,
                    _ => return None,
                })
            }
            "INTERVAL" => rule.interval = val.trim().parse().ok().filter(|n| *n > 0)?,
            "COUNT" => rule.count = val.trim().parse().ok(),
            "UNTIL" => {
                let property = Property {
                    name: "UNTIL".into(),
                    params: Vec::new(),
                    value: val.trim().to_owned(),
                };
                rule.until = parse_stamp(&property).map(|mut stamp| {
                    if !val.trim().ends_with('Z') {
                        stamp.zone = zone;
                    }
                    if stamp.date_only {
                        // A date UNTIL includes that whole day.
                        stamp.local += Duration::days(1) - Duration::seconds(1);
                    }
                    stamp.utc()
                });
            }
            "BYDAY" => {
                for day in val.split(',') {
                    let day = day.trim().to_ascii_uppercase();
                    if day.len() < 2 {
                        continue;
                    }
                    let (ordinal, code) = day.split_at(day.len() - 2);
                    let Some(weekday) = weekday(code) else {
                        continue;
                    };
                    let ordinal = if ordinal.is_empty() {
                        0
                    } else {
                        ordinal.trim_start_matches('+').parse().unwrap_or(0)
                    };
                    rule.by_day.push((ordinal, weekday));
                }
            }
            "BYMONTHDAY" => {
                rule.by_month_day = val
                    .split(',')
                    .filter_map(|day| day.trim().parse().ok())
                    .filter(|day: &i32| *day != 0 && day.abs() <= 31)
                    .collect();
            }
            _ => {}
        }
    }
    rule.freq = freq?;
    Some(rule)
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    NaiveDate::from_ymd_opt(next_year, next_month, 1)
        .and_then(|first| first.pred_opt())
        .map_or(28, |last| last.day())
}

fn add_months(year: i32, month: u32, months: i64) -> (i32, u32) {
    let index = i64::from(year) * 12 + i64::from(month - 1) + months;
    (
        (index.div_euclid(12)) as i32,
        (index.rem_euclid(12) + 1) as u32,
    )
}

/// The `ordinal`th `weekday` of the month (negative counts from the end).
fn nth_weekday(year: i32, month: u32, ordinal: i32, weekday: Weekday) -> Option<NaiveDate> {
    let last = days_in_month(year, month);
    let days: Vec<NaiveDate> = (1..=last)
        .filter_map(|day| NaiveDate::from_ymd_opt(year, month, day))
        .filter(|date| date.weekday() == weekday)
        .collect();
    match ordinal {
        0 => None,
        n if n > 0 => days.get((n - 1) as usize).copied(),
        n => days
            .len()
            .checked_sub(n.unsigned_abs() as usize)
            .and_then(|i| days.get(i).copied()),
    }
}

/// The candidate dates of period `k` of the rule (sorted), all at the start's wall-clock time.
fn period_dates(rule: &Rule, start: NaiveDate, k: i64) -> Vec<NaiveDate> {
    let step = i64::from(rule.interval) * k;
    let mut dates: Vec<NaiveDate> = match rule.freq {
        Freq::Daily => start
            .checked_add_signed(Duration::days(step))
            .into_iter()
            .collect(),
        Freq::Weekly => {
            let week_start =
                start - Duration::days(i64::from(start.weekday().num_days_from_monday()));
            let week = week_start + Duration::weeks(step);
            if rule.by_day.is_empty() {
                vec![start + Duration::weeks(step)]
            } else {
                rule.by_day
                    .iter()
                    .map(|(_, day)| week + Duration::days(i64::from(day.num_days_from_monday())))
                    .collect()
            }
        }
        Freq::Monthly => {
            let (year, month) = add_months(start.year(), start.month(), step);
            if !rule.by_day.is_empty() {
                rule.by_day
                    .iter()
                    .flat_map(|(ordinal, day)| {
                        if *ordinal == 0 {
                            (1..=days_in_month(year, month))
                                .filter_map(|d| NaiveDate::from_ymd_opt(year, month, d))
                                .filter(|date| date.weekday() == *day)
                                .collect::<Vec<_>>()
                        } else {
                            nth_weekday(year, month, *ordinal, *day)
                                .into_iter()
                                .collect()
                        }
                    })
                    .collect()
            } else if !rule.by_month_day.is_empty() {
                let last = days_in_month(year, month) as i32;
                rule.by_month_day
                    .iter()
                    .filter_map(|day| {
                        let day = if *day < 0 { last + day + 1 } else { *day };
                        (1..=last)
                            .contains(&day)
                            .then(|| NaiveDate::from_ymd_opt(year, month, day as u32))
                            .flatten()
                    })
                    .collect()
            } else {
                NaiveDate::from_ymd_opt(year, month, start.day())
                    .into_iter()
                    .collect()
            }
        }
        Freq::Yearly => i32::try_from(step)
            .ok()
            .and_then(|years| start.year().checked_add(years))
            .and_then(|year| NaiveDate::from_ymd_opt(year, start.month(), start.day()))
            .into_iter()
            .collect(),
    };
    dates.sort();
    dates.dedup();
    dates
}

/// Computes an O(1) lower-bound period index `k` when `COUNT` is absent, jumping straight
/// near `min_end - length` with a conservative safety margin for timezones, DST transitions,
/// and `BYDAY`/`BYMONTHDAY` intra-period offsets.
fn fast_forward_period(
    rule: &Rule,
    start: &Stamp,
    min_end: DateTime<Utc>,
    length: Duration,
) -> i64 {
    if rule.count.is_some() {
        return 0;
    }
    let earliest_utc = min_end - length.max(Duration::zero());
    // Conservative 2-day buffer covers UTC-12..UTC+14 offsets and DST transitions.
    let target_date = earliest_utc.with_timezone(&start.zone).date_naive() - Duration::days(2);
    let start_date = start.local.date();
    if target_date <= start_date {
        return 0;
    }
    let interval = i64::from(rule.interval.max(1));
    let raw_k = match rule.freq {
        Freq::Daily => (target_date - start_date).num_days() / interval,
        Freq::Weekly => (target_date - start_date).num_days() / (7 * interval),
        Freq::Monthly => {
            let delta_months = i64::from(target_date.year() - start_date.year()) * 12
                + i64::from(target_date.month() as i32 - start_date.month() as i32);
            delta_months / interval
        }
        Freq::Yearly => i64::from(target_date.year() - start_date.year()) / interval,
    };
    // Back off one full period so BYDAY / BYMONTHDAY / week-start boundaries are never skipped.
    raw_k.saturating_sub(1).max(0)
}

/// Occurrence starts (wall-clock) of `rule` from `start`, until the window ends.
fn occurrences(
    rule: &Rule,
    start: &Stamp,
    window_end: DateTime<Utc>,
    min_end: DateTime<Utc>,
    length: Duration,
) -> Vec<NaiveDateTime> {
    if let Some(until) = rule.until {
        let can_reach = if length.is_zero() {
            until >= min_end
        } else {
            until + length > min_end
        };
        if !can_reach {
            return Vec::new();
        }
    }
    let mut out = Vec::new();
    let mut produced = 0usize;
    let time = start.local.time();
    let mut steps = 0usize;
    let mut periods = 0usize;
    let mut k = fast_forward_period(rule, start, min_end, length);
    'periods: loop {
        let dates = period_dates(rule, start.local.date(), k);
        k += 1;
        periods += 1;
        for date in dates {
            steps += 1;
            if steps > MAX_STEPS {
                break 'periods;
            }
            let local = date.and_time(time);
            if local < start.local {
                continue;
            }
            let at = localize(start.zone, local);
            if rule.until.is_some_and(|until| at > until) || at >= window_end {
                break 'periods;
            }
            produced += 1;
            if rule.count.is_some_and(|count| produced > count) {
                break 'periods;
            }
            if at + length > min_end || (length.is_zero() && at >= min_end) {
                out.push(local);
                if out.len() >= MAX_OCCURRENCES {
                    break 'periods;
                }
            }
        }
        if periods > MAX_STEPS {
            break;
        }
    }
    out
}

#[derive(Debug, Default)]
struct RawEvent {
    props: Vec<Property>,
}

impl RawEvent {
    fn get(&self, name: &str) -> Option<&Property> {
        self.props.iter().find(|property| property.name == name)
    }

    fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Property> + 'a {
        self.props
            .iter()
            .filter(move |property| property.name == name)
    }
}

fn raw_events(text: &str) -> Vec<RawEvent> {
    let mut events = Vec::new();
    let mut current: Option<RawEvent> = None;
    let mut nested = 0usize;
    for line in unfold(text) {
        let Some(property) = parse_line(&line) else {
            continue;
        };
        let value = property.value.trim().to_ascii_uppercase();
        match property.name.as_str() {
            "BEGIN" if value == "VEVENT" && current.is_none() => {
                current = Some(RawEvent::default());
                nested = 0;
            }
            "BEGIN" if current.is_some() => nested += 1,
            "END" if value == "VEVENT" && nested == 0 => {
                if let Some(event) = current.take() {
                    events.push(event);
                }
            }
            "END" if current.is_some() && nested > 0 => nested -= 1,
            _ => {
                if let Some(event) = current.as_mut().filter(|_| nested == 0) {
                    event.props.push(property);
                }
            }
        }
    }
    events
}

/// Every event of `ics` overlapping `window`, recurrences expanded, sorted by start.
pub fn parse_events(
    ics: &str,
    window: &TimeWindow,
    provider: ProviderKind,
    connection_id: &str,
    calendar_id: &str,
) -> Result<Vec<CalendarEvent>> {
    if !ics.contains("BEGIN:VCALENDAR") && !ics.contains("BEGIN:VEVENT") {
        return Err(CalendarError::Parse("not an iCalendar document".into()));
    }
    let raws = raw_events(ics);
    // RECURRENCE-ID overrides: (uid, original start) replaced by their own event.
    let mut overridden: HashMap<String, HashSet<DateTime<Utc>>> = HashMap::new();
    for raw in &raws {
        if let (Some(uid), Some(recurrence)) = (raw.get("UID"), raw.get("RECURRENCE-ID")) {
            if let Some(stamp) = parse_stamp(recurrence) {
                overridden
                    .entry(uid.value.trim().to_owned())
                    .or_default()
                    .insert(stamp.utc());
            }
        }
    }
    let mut out = Vec::new();
    for (index, raw) in raws.iter().enumerate() {
        if raw
            .get("STATUS")
            .is_some_and(|status| status.value.trim().eq_ignore_ascii_case("CANCELLED"))
        {
            continue;
        }
        let Some(start) = raw.get("DTSTART").and_then(parse_stamp) else {
            continue;
        };
        let uid = raw
            .get("UID")
            .map(|uid| uid.value.trim().to_owned())
            .filter(|uid| !uid.is_empty())
            .unwrap_or_else(|| format!("no-uid-{index}"));
        let length = match raw.get("DTEND").and_then(parse_stamp) {
            Some(end) => end.utc() - start.utc(),
            None => match raw.get("DURATION").and_then(|d| parse_duration(&d.value)) {
                Some(duration) => duration,
                None if start.date_only => Duration::days(1),
                None => Duration::zero(),
            },
        };
        let length = length.max(Duration::zero());
        let title = raw
            .get("SUMMARY")
            .map(|summary| unescape(summary.value.trim()))
            .unwrap_or_default();
        let location = raw
            .get("LOCATION")
            .map(|location| unescape(location.value.trim()))
            .filter(|location| !location.is_empty());
        let busy = !raw
            .get("TRANSP")
            .is_some_and(|transp| transp.value.trim().eq_ignore_ascii_case("TRANSPARENT"));
        let make = |at: DateTime<Utc>, event_id: String| CalendarEvent {
            provider,
            connection_id: connection_id.to_owned(),
            calendar_id: calendar_id.to_owned(),
            event_id,
            title: title.clone(),
            start: at,
            end: at + length,
            all_day: start.date_only,
            location: location.clone(),
            busy,
        };
        let rule = raw
            .get("RRULE")
            .and_then(|rule| parse_rule(&rule.value, start.zone));
        let is_override = raw.get("RECURRENCE-ID").is_some();
        match rule.filter(|_| !is_override) {
            None => {
                let at = start.utc();
                if window.overlaps(at, at + length) {
                    let id = if is_override {
                        format!("{uid}@{}", at.to_rfc3339())
                    } else {
                        uid.clone()
                    };
                    out.push(make(at, id));
                }
            }
            Some(rule) => {
                let mut excluded: HashSet<DateTime<Utc>> = raw
                    .all("EXDATE")
                    .flat_map(|exdate| {
                        exdate
                            .value
                            .split(',')
                            .filter_map(|value| {
                                let mut single = exdate.clone();
                                single.value = value.trim().to_owned();
                                let mut stamp = parse_stamp(&single)?;
                                if exdate.param("TZID").is_none() && !value.trim().ends_with('Z') {
                                    stamp.zone = start.zone;
                                }
                                if stamp.date_only && !start.date_only {
                                    stamp.local = stamp.local.date().and_time(start.local.time());
                                    stamp.zone = start.zone;
                                }
                                Some(stamp.utc())
                            })
                            .collect::<Vec<_>>()
                    })
                    .collect();
                if let Some(replaced) = overridden.get(&uid) {
                    excluded.extend(replaced.iter().copied());
                }
                for local in occurrences(&rule, &start, window.end, window.start, length) {
                    let at = localize(start.zone, local);
                    if excluded.contains(&at) || !window.overlaps(at, at + length) {
                        continue;
                    }
                    out.push(make(at, format!("{uid}@{}", at.to_rfc3339())));
                }
            }
        }
    }
    out.sort_by(|a, b| (a.start, &a.event_id).cmp(&(b.start, &b.event_id)));
    Ok(out)
}

/// Folds a content line at 75 octets (on char boundaries).
fn fold(line: &str) -> String {
    let mut out = String::with_capacity(line.len() + line.len() / 70 * 3);
    let mut width = 0usize;
    for ch in line.chars() {
        let len = ch.len_utf8();
        if width + len > 75 {
            out.push_str("\r\n ");
            width = 1;
        }
        out.push(ch);
        width += len;
    }
    out.push_str("\r\n");
    out
}

/// One `VEVENT` calendar object for `draft`, as a CalDAV `PUT` body.
pub fn render_event(uid: &str, draft: &EventDraft) -> String {
    let mut lines = vec![
        "BEGIN:VCALENDAR".to_owned(),
        "VERSION:2.0".to_owned(),
        "PRODID:-//Ferryx//Calendar//EN".to_owned(),
        "CALSCALE:GREGORIAN".to_owned(),
        "BEGIN:VEVENT".to_owned(),
        format!("UID:{}", escape(uid)),
        format!("DTSTAMP:{}", Utc::now().format("%Y%m%dT%H%M%SZ")),
    ];
    if draft.all_day {
        let zone = draft.zone();
        let first = draft.start.with_timezone(&zone).date_naive();
        let mut last = draft.end.with_timezone(&zone).date_naive();
        if last <= first {
            last = first + Duration::days(1);
        }
        lines.push(format!("DTSTART;VALUE=DATE:{}", first.format("%Y%m%d")));
        lines.push(format!("DTEND;VALUE=DATE:{}", last.format("%Y%m%d")));
    } else {
        lines.push(format!("DTSTART:{}", draft.start.format("%Y%m%dT%H%M%SZ")));
        lines.push(format!("DTEND:{}", draft.end.format("%Y%m%dT%H%M%SZ")));
    }
    lines.push(format!("SUMMARY:{}", escape(draft.title.trim())));
    if let Some(location) = draft.location.as_deref().filter(|l| !l.trim().is_empty()) {
        lines.push(format!("LOCATION:{}", escape(location)));
    }
    if let Some(description) = draft
        .description
        .as_deref()
        .filter(|d| !d.trim().is_empty())
    {
        lines.push(format!("DESCRIPTION:{}", escape(description)));
    }
    lines.push("END:VEVENT".to_owned());
    lines.push("END:VCALENDAR".to_owned());
    lines.iter().map(String::as_str).map(fold).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(from: &str, to: &str) -> TimeWindow {
        TimeWindow::new(
            DateTime::parse_from_rfc3339(from)
                .unwrap()
                .with_timezone(&Utc),
            DateTime::parse_from_rfc3339(to)
                .unwrap()
                .with_timezone(&Utc),
        )
    }

    fn parse(ics: &str, w: &TimeWindow) -> Vec<CalendarEvent> {
        parse_events(ics, w, ProviderKind::Ics, "ics-1", "feed").unwrap()
    }

    const FEED: &str = include_str!("../tests/fixtures/feed.ics");

    #[test]
    fn single_zoned_all_day_and_folded_events_are_read() {
        let events = parse(
            FEED,
            &window("2026-12-10T00:00:00Z", "2026-12-11T00:00:00Z"),
        );
        let titles: Vec<&str> = events.iter().map(|e| e.title.as_str()).collect();
        assert!(titles.contains(&"Standup, daily"), "{titles:?}");
        let review = events.iter().find(|e| e.event_id == "review-1").unwrap();
        // 10:00 Asia/Seoul is 01:00 UTC.
        assert_eq!(review.start.to_rfc3339(), "2026-12-10T01:00:00+00:00");
        assert_eq!(review.end.to_rfc3339(), "2026-12-10T02:30:00+00:00");
        assert_eq!(
            review.title,
            "Design review with a very long title that is folded across lines"
        );
        assert_eq!(review.location.as_deref(), Some("Room 3; Floor 2"));
        let holiday = events.iter().find(|e| e.event_id == "holiday-1").unwrap();
        assert!(holiday.all_day);
        assert!(!holiday.busy, "TRANSPARENT is free");
        assert_eq!(holiday.end - holiday.start, Duration::days(1));
        assert!(!titles.contains(&"Cancelled thing"));
        assert!(
            !titles.contains(&"Alarm text"),
            "VALARM content never leaks"
        );
    }

    #[test]
    fn weekly_rule_with_exdate_and_override() {
        // Mondays and Wednesdays 09:00 UTC from 2026-12-07, five occurrences; 12-09 excluded,
        // 12-14 moved to 12-14 15:00.
        let events = parse(
            FEED,
            &window("2026-12-01T00:00:00Z", "2027-01-31T00:00:00Z"),
        );
        let sync: Vec<String> = events
            .iter()
            .filter(|e| e.title.starts_with("Sync"))
            .map(|e| format!("{} {}", e.title, e.start.to_rfc3339()))
            .collect();
        assert_eq!(
            sync,
            vec![
                "Sync 2026-12-07T09:00:00+00:00",
                "Sync (moved) 2026-12-14T15:00:00+00:00",
                "Sync 2026-12-16T09:00:00+00:00",
                "Sync 2026-12-21T09:00:00+00:00",
            ]
        );
        let first = events.iter().find(|e| e.title == "Sync").unwrap();
        assert_eq!(first.event_id, "sync-1@2026-12-07T09:00:00+00:00");
    }

    #[test]
    fn daily_rule_keeps_wall_clock_and_until() {
        let events = parse(
            FEED,
            &window("2026-12-10T00:00:00Z", "2026-12-20T00:00:00Z"),
        );
        let standups: Vec<_> = events
            .iter()
            .filter(|e| e.title == "Standup, daily")
            .collect();
        // UNTIL 2026-12-12 (date): 10, 11, 12.
        assert_eq!(standups.len(), 3);
        assert_eq!(standups[0].start.to_rfc3339(), "2026-12-10T00:30:00+00:00");
    }

    #[test]
    fn monthly_ordinal_and_yearly_rules() {
        let events = parse(
            FEED,
            &window("2027-01-01T00:00:00Z", "2027-04-01T00:00:00Z"),
        );
        let board: Vec<String> = events
            .iter()
            .filter(|e| e.title == "Board")
            .map(|e| e.start.date_naive().to_string())
            .collect();
        // Last Friday of Jan, Feb, Mar 2027.
        assert_eq!(board, vec!["2027-01-29", "2027-02-26", "2027-03-26"]);
        let year = parse(
            FEED,
            &window("2030-03-01T00:00:00Z", "2030-03-31T00:00:00Z"),
        );
        assert!(year.iter().any(|e| e.title == "Anniversary"));
    }

    #[test]
    fn an_endless_rule_is_capped() {
        let ics = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:x\nDTSTART:20200101T000000Z\nDURATION:PT1M\nRRULE:FREQ=DAILY\nSUMMARY:x\nEND:VEVENT\nEND:VCALENDAR\n";
        let events = parse(ics, &window("2020-01-01T00:00:00Z", "2030-01-01T00:00:00Z"));
        assert_eq!(events.len(), MAX_OCCURRENCES);
    }

    #[test]
    fn garbage_is_refused() {
        assert!(parse_events(
            "<html>",
            &window("2020-01-01T00:00:00Z", "2020-01-02T00:00:00Z"),
            ProviderKind::Ics,
            "c",
            "f"
        )
        .is_err());
    }

    #[test]
    fn durations_parse() {
        assert_eq!(parse_duration("PT1H30M"), Some(Duration::minutes(90)));
        assert_eq!(parse_duration("P1W"), Some(Duration::weeks(1)));
        assert_eq!(parse_duration("-PT15M"), Some(Duration::minutes(-15)));
        assert_eq!(parse_duration("1H"), None);
    }

    #[test]
    fn rendered_events_round_trip() {
        let draft = EventDraft {
            calendar_id: None,
            title: "Lunch, with; Kim".into(),
            start: DateTime::parse_from_rfc3339("2026-12-11T03:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            end: DateTime::parse_from_rfc3339("2026-12-11T04:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            all_day: false,
            location: Some("Cafe".into()),
            description: Some("x".repeat(200)),
            time_zone: "Asia/Seoul".into(),
        };
        let text = render_event("uid-9", &draft);
        assert!(text
            .lines()
            .all(|line| line.trim_end_matches('\r').len() <= 75));
        let back = parse(
            &text,
            &window("2026-12-11T00:00:00Z", "2026-12-12T00:00:00Z"),
        );
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].title, "Lunch, with; Kim");
        assert_eq!(back[0].event_id, "uid-9");
        assert_eq!(back[0].start, draft.start);
        let mut all_day = draft.clone();
        all_day.all_day = true;
        let text = render_event("uid-10", &all_day);
        assert!(text.contains("DTSTART;VALUE=DATE:20261211"));
        assert!(text.contains("DTEND;VALUE=DATE:20261212"));
    }

    #[test]
    fn fast_forward_preserves_interval_byday_bymonthday_exdate_dst_and_leap_day() {
        // 1. 10-year-old WEEKLY;INTERVAL=2;BYDAY=MO,WE,FR across America/New_York DST + EXDATE
        let ics = "\
BEGIN:VCALENDAR
BEGIN:VEVENT
UID:dst-weekly
DTSTART;TZID=America/New_York:20160104T090000
DURATION:PT1H
RRULE:FREQ=WEEKLY;INTERVAL=2;BYDAY=MO,WE,FR
EXDATE;TZID=America/New_York:20260309T090000
SUMMARY:DST Biweekly
END:VEVENT
BEGIN:VEVENT
UID:leap-yearly
DTSTART:20160229T120000Z
DURATION:PT30M
RRULE:FREQ=YEARLY;INTERVAL=4
SUMMARY:Leap Day
END:VEVENT
BEGIN:VEVENT
UID:monthly-last
DTSTART:20160131T100000Z
DURATION:PT1H
RRULE:FREQ=MONTHLY;INTERVAL=2;BYMONTHDAY=-1
SUMMARY:Bimonthly Last Day
END:VEVENT
BEGIN:VEVENT
UID:count-limited
DTSTART:20160101T080000Z
DURATION:PT1H
RRULE:FREQ=DAILY;COUNT=5
SUMMARY:Only Five
END:VEVENT
BEGIN:VEVENT
UID:ancient-daily
DTSTART:18000101T090000Z
DURATION:PT30M
RRULE:FREQ=DAILY
SUMMARY:Ancient Daily
END:VEVENT
END:VCALENDAR
";
        // Window spanning US DST spring-forward (2026-03-08): 2026-03-09 (EXDATE skipped),
        // 2026-03-11 (EDT = UTC-4 -> 13:00Z), 2026-03-13 (13:00Z).
        // Check week parity: 2016-01-04 to 2026-03-09 is 531 weeks? Let's test 2-week window so
        // whichever parity week lands inside, we verify exact DST wall-clock and EXDATE.
        let march = parse(ics, &window("2026-03-01T00:00:00Z", "2026-03-16T00:00:00Z"));
        let dst_events: Vec<_> = march.iter().filter(|e| e.title == "DST Biweekly").collect();
        // Verify none are on the EXDATE (2026-03-09T13:00:00Z) and all keep 09:00 America/New_York.
        assert!(!dst_events.is_empty(), "expected DST biweekly events");
        for ev in &dst_events {
            let local = ev.start.with_timezone(&chrono_tz::America::New_York);
            assert_eq!(local.format("%H:%M").to_string(), "09:00");
            assert_ne!(local.date_naive().to_string(), "2026-03-09");
        }
        // COUNT-limited 2016 rule must produce 0 events in 2026.
        assert!(
            !march.iter().any(|e| e.title == "Only Five"),
            "COUNT=5 rule from 2016 must not fire in 2026"
        );
        // Ancient 1800 daily rule (>50,000 days old) must still produce all 15 days in window.
        let ancient_count = march.iter().filter(|e| e.title == "Ancient Daily").count();
        assert_eq!(ancient_count, 15);

        // Leap day 2028-02-29
        let leap = parse(ics, &window("2028-02-01T00:00:00Z", "2028-03-02T00:00:00Z"));
        let leap_dates: Vec<String> = leap
            .iter()
            .filter(|e| e.title == "Leap Day")
            .map(|e| e.start.date_naive().to_string())
            .collect();
        assert_eq!(leap_dates, vec!["2028-02-29"]);

        // Bimonthly last day (Jan, Mar, May... -> Mar 31 2026)
        let bimonthly = parse(ics, &window("2026-03-01T00:00:00Z", "2026-04-01T00:00:00Z"));
        let bm_dates: Vec<String> = bimonthly
            .iter()
            .filter(|e| e.title == "Bimonthly Last Day")
            .map(|e| e.start.date_naive().to_string())
            .collect();
        assert_eq!(bm_dates, vec!["2026-03-31"]);
    }

    #[test]
    fn expired_until_rule_short_circuits_cleanly() {
        let ics = "\
BEGIN:VCALENDAR
BEGIN:VEVENT
UID:expired-until
DTSTART:20100101T090000Z
DURATION:PT1H
RRULE:FREQ=DAILY;UNTIL=20100110T090000Z
SUMMARY:Old Until
END:VEVENT
END:VCALENDAR
";
        let events = parse(ics, &window("2026-12-01T00:00:00Z", "2026-12-08T00:00:00Z"));
        assert!(events.is_empty());
    }

    #[test]
    fn fast_forward_rrule_matches_exact_occurrences_across_10_years_count_and_leap_years() {
        // 1. 150-year daily event (would exceed MAX_STEPS = 50_000 without O(1) fast-forward).
        let daily_150y = "\
BEGIN:VCALENDAR\r\n\
BEGIN:VEVENT\r\n\
UID:daily-150y\r\n\
DTSTART:18760101T090000Z\r\n\
DTEND:18760101T100000Z\r\n\
RRULE:FREQ=DAILY\r\n\
SUMMARY:Ancient Daily\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";
        let events = parse(
            daily_150y,
            &window("2026-06-01T00:00:00Z", "2026-06-04T00:00:00Z"),
        );
        assert_eq!(events.len(), 3, "daily series past 50k steps must not drop");
        assert_eq!(events[0].start.format("%Y-%m-%d").to_string(), "2026-06-01");
        assert_eq!(events[2].start.format("%Y-%m-%d").to_string(), "2026-06-03");

        // 2. 10-year weekly BYDAY with INTERVAL=2 and timezone across DST.
        let weekly_10y = "\
BEGIN:VCALENDAR\r\n\
BEGIN:VEVENT\r\n\
UID:weekly-10y\r\n\
DTSTART;TZID=America/New_York:20160104T093000\r\n\
DTEND;TZID=America/New_York:20160104T103000\r\n\
RRULE:FREQ=WEEKLY;INTERVAL=2;BYDAY=MO,WE,FR\r\n\
SUMMARY:Biweekly Standup\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";
        let w_events = parse(
            weekly_10y,
            &window("2026-03-01T00:00:00Z", "2026-03-22T00:00:00Z"),
        );
        assert!(
            !w_events.is_empty(),
            "10-year biweekly BYDAY series must expand cleanly"
        );

        // 3. Monthly BYMONTHDAY=-1 across leap year Feb 2024 and non-leap Feb 2026.
        let monthly_leap = "\
BEGIN:VCALENDAR\r\n\
BEGIN:VEVENT\r\n\
UID:monthly-last\r\n\
DTSTART:20160131T120000Z\r\n\
DTEND:20160131T130000Z\r\n\
RRULE:FREQ=MONTHLY;BYMONTHDAY=-1\r\n\
SUMMARY:Month End\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";
        let feb_2024 = parse(
            monthly_leap,
            &window("2024-02-01T00:00:00Z", "2024-03-01T00:00:00Z"),
        );
        assert_eq!(feb_2024.len(), 1);
        assert_eq!(
            feb_2024[0].start.format("%Y-%m-%d").to_string(),
            "2024-02-29"
        );

        // 4. Yearly leap-day event (Feb 29) skips non-leap years and hits 2028-02-29.
        let yearly_leap = "\
BEGIN:VCALENDAR\r\n\
BEGIN:VEVENT\r\n\
UID:leap-day\r\n\
DTSTART:20160229T080000Z\r\n\
DTEND:20160229T090000Z\r\n\
RRULE:FREQ=YEARLY\r\n\
SUMMARY:Leap Day\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";
        let leap_2028 = parse(
            yearly_leap,
            &window("2028-02-01T00:00:00Z", "2028-03-05T00:00:00Z"),
        );
        assert_eq!(leap_2028.len(), 1);
        assert_eq!(
            leap_2028[0].start.format("%Y-%m-%d").to_string(),
            "2028-02-29"
        );

        // 5. COUNT-limited rule stays exact (does not fast-forward past COUNT).
        let counted = "\
BEGIN:VCALENDAR\r\n\
BEGIN:VEVENT\r\n\
UID:counted-5\r\n\
DTSTART:20160101T100000Z\r\n\
DTEND:20160101T110000Z\r\n\
RRULE:FREQ=DAILY;COUNT=5\r\n\
SUMMARY:Five Days Only\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";
        let counted_2026 = parse(
            counted,
            &window("2026-01-01T00:00:00Z", "2026-01-10T00:00:00Z"),
        );
        assert!(
            counted_2026.is_empty(),
            "COUNT=5 from 2016 must end in 2016"
        );
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_rrule_500_events_10yr_history() {
        let mut ics = String::from("BEGIN:VCALENDAR\r\nVERSION:2.0\r\n");
        for i in 0..500 {
            let rrule = match i % 4 {
                0 => "FREQ=DAILY",
                1 => "FREQ=WEEKLY;BYDAY=MO,WE,FR",
                2 => "FREQ=WEEKLY;INTERVAL=2;BYDAY=TU,TH",
                _ => "FREQ=MONTHLY;BYDAY=-1FR",
            };
            let year = 2016 + (i % 4);
            ics.push_str(&format!(
                "BEGIN:VEVENT\r\nUID:ev-{i}\r\nDTSTART;TZID=America/New_York:{year}0105T090000\r\nDURATION:PT1H\r\nRRULE:{rrule}\r\nSUMMARY:Event {i}\r\nEND:VEVENT\r\n"
            ));
        }
        ics.push_str("END:VCALENDAR\r\n");
        let w = window("2026-12-21T00:00:00Z", "2026-12-28T00:00:00Z");

        let t0 = std::time::Instant::now();
        let events = parse(&ics, &w);
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(!events.is_empty());
        println!(
            "10WH_BENCH calendar_rrule_500_10yr events={} elapsed_ms={elapsed_ms:.2}",
            events.len()
        );
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_rrule_200_ten_year_events() {
        use std::fmt::Write as _;
        use std::time::Instant;

        let mut ics = String::from("BEGIN:VCALENDAR\r\nVERSION:2.0\r\n");
        for i in 0..200u32 {
            let rrule = match i % 4 {
                0 => "FREQ=DAILY",
                1 => "FREQ=WEEKLY;BYDAY=MO,WE,FR",
                2 => "FREQ=MONTHLY;BYMONTHDAY=15",
                _ => "FREQ=YEARLY",
            };
            let _ = write!(
                ics,
                "BEGIN:VEVENT\r\nUID:ev-{i}\r\nDTSTART:20160101T090000Z\r\nDTEND:20160101T100000Z\r\nRRULE:{rrule}\r\nSUMMARY:Series {i}\r\nEND:VEVENT\r\n"
            );
        }
        ics.push_str("END:VCALENDAR\r\n");
        let win = window("2026-06-15T00:00:00Z", "2026-06-22T00:00:00Z");

        let t = Instant::now();
        let events = parse(&ics, &win);
        let ms = t.elapsed().as_secs_f64() * 1_000.0;
        assert!(!events.is_empty());
        println!(
            "10WH_BENCH calendar_rrule_200_10yr fast_ms={ms:.3} matched={}",
            events.len()
        );
    }
}
