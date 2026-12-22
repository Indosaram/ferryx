//! Application badge domain logic and native Dock tile updates.
//!
//! Exposes typed badge count synchronization for the macOS Dock tile, and
//! records the Windows taskbar overlay count without claiming it was drawn.
//! On non-macOS platforms, operations return a structured unsupported outcome
//! without failing. Never accepts arbitrary user-controlled strings over IPC.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// Structured result of an application badge count update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetBadgeCountResult {
    pub supported: bool,
    pub count: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub badge_label: Option<String>,
}

impl SetBadgeCountResult {
    pub fn macos(count: u32, badge_label: Option<String>) -> Self {
        Self {
            supported: true,
            count,
            badge_label,
        }
    }

    /// Windows taskbar overlay badge outcome.
    ///
    /// The taskbar overlay icon is drawn by the shell COM interface
    /// `ITaskbarList3::SetOverlayIcon`. That interface lives behind the
    /// `windows-sys` `Win32_UI_Shell` feature, which this crate does not enable,
    /// so nothing can be drawn from here today. This constructor therefore stays
    /// honest rather than optimistic: it records the count and the label the
    /// taskbar would show, and reports `supported: false` instead of a success
    /// that never reached the shell.
    ///
    /// TODO(windows-badge): enable `Win32_UI_Shell` in the `windows-sys` feature
    /// list in `src-tauri/Cargo.toml`, then create the taskbar instance with
    /// `CoCreateInstance(CLSID_TaskbarList, IID_ITaskbarList3)` against the main
    /// window `HWND`, build the overlay `HICON` from `badge_label` (passing
    /// `None` to clear the overlay), call
    /// `ITaskbarList3::SetOverlayIcon(hwnd, icon, description)`, and only then
    /// flip `supported` to `true`.
    pub fn windows(count: u32, badge_label: Option<String>) -> Self {
        Self {
            supported: false,
            count,
            badge_label,
        }
    }

    pub fn unsupported(count: u32) -> Self {
        Self {
            supported: false,
            count,
            badge_label: None,
        }
    }
}

/// Format an unread count into an application badge label.
///
/// Returns `Some(decimal_string)` when count > 0, and `None` when count == 0.
pub fn format_badge_label(count: u32) -> Option<String> {
    if count == 0 {
        None
    } else {
        Some(count.to_string())
    }
}

/// What the backend did with one window's badge write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadgeWriteDecision {
    /// The write is the count the Dock and tray show.
    Shown,
    /// A newer count from a window the badge does not show now: kept for when it does.
    Recorded,
    /// From an earlier page or a closed window, or not newer than the last write; dropped.
    Stale,
}

/// Where a write stands among one window's writes. Ordered by page first: a page takes its
/// generation from a counter in web storage, above every earlier page's, so neither the wall
/// clock nor the order invokes arrive in decides which page is newer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct BadgeStamp {
    pub page_generation: u64,
    pub client_seq: u64,
}

#[derive(Debug)]
struct WindowCount {
    stamp: BadgeStamp,
    /// `None` once the window closed; the stamp stays for a window reopened under this label.
    count: Option<u32>,
}

/// Chooses the one count the Dock and tray show across every app window.
///
/// Each window sends its count with its [`BadgeStamp`], so a write is dropped unless it is
/// newer than that window's last one; the IPC transport may deliver writes in any order. The
/// badge leader is the focused app window; with none focused it is the primary window, or,
/// once the leader closed, the last focused window still open. It is decided here from native
/// window events rather than by each window, so two windows can never both lead. The shown
/// count is the leader's newest count; while the leader has reported none, the primary's, then
/// that of the most recently focused window, then of any open window, and 0 when no window has
/// one. One apply runs at a time (`begin_apply` / `finish_apply`), a target that changes during
/// an apply is applied after it, and a failed apply is retried at the next window event or
/// write. Checked by specs/BadgeConsistency.tla.
#[derive(Debug)]
pub struct BadgeWriteOrder {
    primary: String,
    latest: HashMap<String, WindowCount>,
    closed: HashSet<String>,
    focused: Option<String>,
    /// Open windows that have been focused, the most recent last.
    focus_history: Vec<String>,
    /// The leader while nothing is focused, after the previous one closed.
    heir: Option<String>,
    wanted: Option<u32>,
    wanted_gen: u64,
    applied_gen: u64,
    applying: bool,
    /// An apply should start once the running one ends.
    due: bool,
}

impl BadgeWriteOrder {
    pub fn new(primary: &str) -> Self {
        Self {
            primary: primary.to_owned(),
            latest: HashMap::new(),
            closed: HashSet::new(),
            focused: None,
            focus_history: Vec::new(),
            heir: None,
            wanted: None,
            wanted_gen: 0,
            applied_gen: 0,
            applying: false,
            due: false,
        }
    }

    pub fn leader(&self) -> &str {
        self.focused
            .as_deref()
            .or(self.heir.as_deref())
            .unwrap_or(&self.primary)
    }

    /// The window whose count is shown, with that count.
    fn shown(&self) -> Option<(&str, u32)> {
        let counted = |label: &str| {
            let (label, window) = self.latest.get_key_value(label)?;
            Some((label.as_str(), window.count?))
        };
        [self.leader(), self.primary.as_str()]
            .into_iter()
            .chain(self.focus_history.iter().rev().map(String::as_str))
            .find_map(counted)
            .or_else(|| {
                self.latest
                    .iter()
                    .filter_map(|(label, window)| Some((label.as_str(), window.count?)))
                    .min()
            })
    }

    /// Points the badge at the shown count, and marks an apply due while the Dock does not
    /// have it.
    fn retarget(&mut self) {
        let count = match self.shown() {
            Some((_, count)) => Some(count),
            None => self.wanted.map(|_| 0),
        };
        if self.wanted != count {
            self.wanted = count;
            self.wanted_gen += 1;
        }
        self.due |= self.applied_gen != self.wanted_gen;
    }

    /// One write from `label`, dropped unless newer than that window's last one.
    pub fn write(&mut self, label: &str, stamp: BadgeStamp, count: u32) -> BadgeWriteDecision {
        if self.closed.contains(label)
            || self
                .latest
                .get(label)
                .is_some_and(|last| stamp <= last.stamp)
        {
            return BadgeWriteDecision::Stale;
        }
        let count = Some(count);
        self.latest
            .insert(label.to_owned(), WindowCount { stamp, count });
        self.retarget();
        if self.shown().is_some_and(|(shown, _)| shown == label) {
            BadgeWriteDecision::Shown
        } else {
            BadgeWriteDecision::Recorded
        }
    }

    /// An app window gained or lost native focus.
    pub fn focus(&mut self, label: &str, focused: bool) {
        if focused {
            self.focused = Some(label.to_owned());
            self.heir = None;
            self.focus_history.retain(|seen| seen != label);
            self.focus_history.push(label.to_owned());
        } else if self.focused.as_deref() == Some(label) {
            self.focused = None;
        }
        self.retarget();
    }

    /// An app window's webview started loading a page, so a window closed under this label is
    /// open again.
    pub fn open(&mut self, label: &str) {
        self.closed.remove(label);
    }

    /// An app window closed: its count no longer shows and its late writes are dropped. If it
    /// led, or was the last focused, the last focused window still open leads.
    pub fn close(&mut self, label: &str) {
        // A blur may arrive before the close, so the last focused window counts as leading.
        let led =
            self.leader() == label || self.focus_history.last().is_some_and(|last| last == label);
        self.closed.insert(label.to_owned());
        if let Some(window) = self.latest.get_mut(label) {
            window.count = None;
        }
        self.focus_history.retain(|seen| seen != label);
        if self.focused.as_deref() == Some(label) {
            self.focused = None;
        }
        if led {
            self.heir = self.focus_history.last().cloned();
        }
        self.retarget();
    }

    /// The next count to apply, if one is due and no apply is running.
    pub fn begin_apply(&mut self) -> Option<(u64, u32)> {
        if self.applying || !self.due || self.applied_gen == self.wanted_gen {
            return None;
        }
        let count = self.wanted?;
        self.applying = true;
        self.due = false;
        Some((self.wanted_gen, count))
    }

    /// Ends the running apply. A failed one does not count as applied; it is due again only
    /// if a write or window event arrived while it ran, so failure alone never loops.
    pub fn finish_apply(&mut self, gen: u64, applied: bool) {
        self.applying = false;
        if applied {
            self.applied_gen = gen;
        }
    }

    /// Releases the apply slot when a pump exits early, leaving the count due.
    pub fn cancel_apply(&mut self) {
        self.applying = false;
        self.due = true;
    }

    pub fn wanted_gen(&self) -> u64 {
        self.wanted_gen
    }

    pub fn applied_gen(&self) -> u64 {
        self.applied_gen
    }

    pub fn is_applying(&self) -> bool {
        self.applying
    }
}

#[cfg(target_os = "macos")]
pub mod macos_impl {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSApplication;
    use objc2_foundation::NSString;

    /// Apply badge label to macOS dock tile.
    ///
    /// Must be invoked on the macOS main thread where `MainThreadMarker` can be acquired.
    pub fn apply_dock_badge_label(label: Option<&str>) -> Result<(), String> {
        let label_ns = label.map(NSString::from_str);

        let res = objc2::exception::catch(std::panic::AssertUnwindSafe(|| {
            let Some(mtm) = MainThreadMarker::new() else {
                return Err("must be called on the macOS main thread".to_string());
            };
            let app = NSApplication::sharedApplication(mtm);
            let dock_tile = app.dockTile();
            dock_tile.setBadgeLabel(label_ns.as_deref());
            Ok(())
        }));

        match res {
            Ok(inner) => inner,
            Err(_) => Err("objc exception raised while setting Dock badge".to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn format_badge_label_when_count_is_positive_returns_decimal_string() {
        // Given: positive counts
        // When: formatting the badge label
        // Then: exact decimal string is returned
        assert_eq!(format_badge_label(1), Some("1".to_string()));
        assert_eq!(format_badge_label(42), Some("42".to_string()));
        assert_eq!(format_badge_label(999), Some("999".to_string()));
        assert_eq!(format_badge_label(10_000), Some("10000".to_string()));
    }

    #[test]
    fn format_badge_label_when_count_is_zero_returns_none() {
        // Given: count = 0
        // When: formatting the badge label
        // Then: None is returned to clear the badge
        assert_eq!(format_badge_label(0), None);
    }

    #[test]
    fn windows_badge_records_count_and_label_without_claiming_support() {
        // Given: an unread count on Windows
        // When: building the Windows taskbar overlay outcome
        let recorded = SetBadgeCountResult::windows(4, format_badge_label(4));

        // Then: the count and label are recorded for the pending shell call,
        // and support is not claimed because no overlay icon was drawn
        assert!(!recorded.supported);
        assert_eq!(recorded.count, 4);
        assert_eq!(recorded.badge_label.as_deref(), Some("4"));
        assert_eq!(
            serde_json::to_value(&recorded).expect("serialize"),
            json!({
                "supported": false,
                "count": 4,
                "badgeLabel": "4"
            })
        );

        // Given: the full u32 range and a cleared count
        // When: building the Windows taskbar overlay outcome
        let widest = SetBadgeCountResult::windows(u32::MAX, format_badge_label(u32::MAX));
        let cleared = SetBadgeCountResult::windows(0, format_badge_label(0));

        // Then: the recorded label is never truncated, and zero clears it
        assert_eq!(widest.badge_label.as_deref(), Some("4294967295"));
        assert!(!widest.supported);
        assert_eq!(cleared.count, 0);
        assert_eq!(cleared.badge_label, None);
        assert!(!cleared.supported);
    }

    #[test]
    fn badge_constructor_selection_tracks_the_host_platform() {
        // Given: the unread count the IPC command receives
        let count = 3;
        let label = format_badge_label(count);

        // When: selecting the constructor for this host
        #[cfg(target_os = "macos")]
        let selected = SetBadgeCountResult::macos(count, label.clone());
        #[cfg(not(target_os = "macos"))]
        let selected = SetBadgeCountResult::windows(count, label.clone());

        // Then: only macOS claims a native badge; every other host records
        // the count while reporting the structured unsupported outcome
        #[cfg(target_os = "macos")]
        assert!(selected.supported);
        #[cfg(not(target_os = "macos"))]
        assert!(!selected.supported);
        assert_eq!(selected.count, count);
        assert_eq!(selected.badge_label, label);

        // And: the generic unsupported constructor never carries a label
        assert!(SetBadgeCountResult::unsupported(count)
            .badge_label
            .is_none());
    }

    #[test]
    fn set_badge_count_result_constructors() {
        // Given: macOS result
        let macos_res = SetBadgeCountResult::macos(5, Some("5".into()));
        assert!(macos_res.supported);
        assert_eq!(macos_res.count, 5);
        assert_eq!(macos_res.badge_label.as_deref(), Some("5"));

        // Given: unsupported platform result
        let unsupp_res = SetBadgeCountResult::unsupported(5);
        assert!(!unsupp_res.supported);
        assert_eq!(unsupp_res.count, 5);
        assert!(unsupp_res.badge_label.is_none());
    }

    #[test]
    fn set_badge_count_result_serializes_with_camel_case() {
        // Given: positive count result
        let result = SetBadgeCountResult::macos(3, Some("3".into()));

        // When: serializing to JSON
        let value = serde_json::to_value(&result).expect("serialize");

        // Then: camelCase properties with badgeLabel present
        assert_eq!(
            value,
            json!({
                "supported": true,
                "count": 3,
                "badgeLabel": "3"
            })
        );
    }

    #[test]
    fn set_badge_count_result_cleared_omits_none_badge_label() {
        // Given: cleared count result
        let result = SetBadgeCountResult::macos(0, None);

        // When: serializing to JSON
        let value = serde_json::to_value(&result).expect("serialize");

        // Then: badgeLabel is omitted
        assert_eq!(
            value,
            json!({
                "supported": true,
                "count": 0
            })
        );
    }

    #[test]
    fn set_badge_count_result_unsupported_serializes_cleanly() {
        // Given: unsupported platform result
        let result = SetBadgeCountResult::unsupported(12);

        // When: serializing to JSON
        let value = serde_json::to_value(&result).expect("serialize");

        // Then: supported is false and badgeLabel is omitted
        assert_eq!(
            value,
            json!({
                "supported": false,
                "count": 12
            })
        );
    }

    #[test]
    fn set_badge_count_result_deserializes_from_json() {
        // Given: JSON payloads
        let payload_with_badge = json!({
            "supported": true,
            "count": 9,
            "badgeLabel": "9"
        });
        let payload_without_badge = json!({
            "supported": false,
            "count": 9
        });

        // When: deserializing
        let res1: SetBadgeCountResult =
            serde_json::from_value(payload_with_badge).expect("deserialize");
        let res2: SetBadgeCountResult =
            serde_json::from_value(payload_without_badge).expect("deserialize");

        // Then: typed values match
        assert_eq!(res1, SetBadgeCountResult::macos(9, Some("9".into())));
        assert_eq!(res2, SetBadgeCountResult::unsupported(9));
    }

    fn stamp(page_generation: u64, client_seq: u64) -> BadgeStamp {
        BadgeStamp {
            page_generation,
            client_seq,
        }
    }

    /// Applies every due count; `dock` ends with the last one applied.
    fn drain(order: &mut BadgeWriteOrder, dock: &mut u32) {
        while let Some((gen, count)) = order.begin_apply() {
            *dock = count;
            order.finish_apply(gen, true);
        }
    }

    #[test]
    fn late_old_page_write_never_beats_the_reloaded_page() {
        // Given: a page that had sent far up its sequence, then a reload
        let (mut order, mut dock) = (BadgeWriteOrder::new("main"), 0);
        order.write("main", stamp(1, 1_000), 1);

        // When: the new page writes and the old page's write arrives late
        order.open("main");
        order.write("main", stamp(2, 1), 2);
        let late = order.write("main", stamp(1, 1_001), 9);
        let newest = order.write("main", stamp(2, 2), 3);
        drain(&mut order, &mut dock);

        // Then: the old page is dropped and the new page keeps writing
        assert_eq!(late, BadgeWriteDecision::Stale);
        assert_eq!(newest, BadgeWriteDecision::Shown);
        assert_eq!(dock, 3);
    }

    #[test]
    fn page_load_reported_after_the_new_pages_write_changes_nothing() {
        let (mut order, mut dock) = (BadgeWriteOrder::new("main"), 0);
        order.write("main", stamp(1, 7), 1);
        order.write("main", stamp(2, 1), 2);

        order.open("main");
        let late = order.write("main", stamp(1, 8), 1);
        drain(&mut order, &mut dock);

        assert_eq!(late, BadgeWriteDecision::Stale);
        assert_eq!(dock, 2);
    }

    #[test]
    fn closing_the_leader_falls_back_to_the_last_focused_window_then_primary() {
        // Given: ws-b then ws-a were focused, ws-a leads
        let (mut order, mut dock) = (BadgeWriteOrder::new("main"), 0);
        for (seq, label, count) in [(1, "main", 1), (2, "ws-a", 2), (3, "ws-b", 3)] {
            order.write(label, stamp(seq, 1), count);
        }
        order.focus("ws-b", true);
        order.focus("ws-a", true);
        drain(&mut order, &mut dock);

        // When: the leader closes, the app going to the background first
        order.focus("ws-a", false);
        order.close("ws-a");
        drain(&mut order, &mut dock);

        // Then: the last focused survivor's count, then the primary's
        assert_eq!(dock, 3);
        order.close("ws-b");
        drain(&mut order, &mut dock);
        assert_eq!(dock, 1);
    }

    #[test]
    fn closing_every_counted_window_clears_and_late_writes_stay_out() {
        let (mut order, mut dock) = (BadgeWriteOrder::new("main"), 0);
        order.focus("ws-a", true);
        order.write("ws-a", stamp(1, 1), 4);
        drain(&mut order, &mut dock);

        order.close("ws-a");
        let late = order.write("ws-a", stamp(1, 2), 4);
        drain(&mut order, &mut dock);

        assert_eq!(late, BadgeWriteDecision::Stale);
        assert_eq!(dock, 0);
    }

    #[test]
    fn surviving_window_is_shown_after_the_primary_closed() {
        let (mut order, mut dock) = (BadgeWriteOrder::new("main"), 0);
        order.write("main", stamp(1, 1), 2);
        order.close("main");
        order.write("ws-a", stamp(2, 1), 5);
        drain(&mut order, &mut dock);
        assert_eq!(dock, 5);

        // And: a primary window opened again writes from its new page
        order.open("main");
        order.write("main", stamp(3, 1), 6);
        drain(&mut order, &mut dock);
        assert_eq!(dock, 6);
    }

    #[test]
    fn primary_is_preferred_over_other_windows_when_the_leader_has_no_count() {
        let (mut order, mut dock) = (BadgeWriteOrder::new("main"), 0);
        order.focus("ws-a", true);
        order.write("ws-a", stamp(1, 1), 2);
        order.write("main", stamp(2, 1), 1);
        order.focus("ws-new", true);
        drain(&mut order, &mut dock);
        assert_eq!(dock, 1);
    }

    #[test]
    fn failed_apply_is_retried_by_the_next_event_and_never_by_itself() {
        let mut order = BadgeWriteOrder::new("main");
        order.write("main", stamp(1, 1), 3);
        let (gen, _) = order.begin_apply().expect("first apply");
        order.finish_apply(gen, false);

        // Then: the failure alone starts nothing
        assert_eq!(order.begin_apply(), None);

        // When/Then: an identical write, a focus change and a close each retry it
        order.write("main", stamp(1, 2), 3);
        assert_eq!(order.begin_apply(), Some((gen, 3)));
        order.finish_apply(gen, false);
        order.focus("main", true);
        assert_eq!(order.begin_apply(), Some((gen, 3)));
        order.finish_apply(gen, false);
        order.close("ws-a");
        assert_eq!(order.begin_apply(), Some((gen, 3)));

        // And: a write arriving while that apply fails retries it once
        order.write("main", stamp(1, 3), 3);
        order.finish_apply(gen, false);
        assert_eq!(order.begin_apply(), Some((gen, 3)));
        order.finish_apply(gen, true);
        assert_eq!(order.begin_apply(), None);
    }
}
