use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Value};

use super::*;
use crate::browser::sync::hlc::MAX_CLOCK_DRIFT_MS;
use crate::browser::sync::model::{
    SyncCollection, BOOKMARKS, FOLDERS, HISTORY, KEYS, PROFILES, SETTINGS, SHARED_TABS, SPACES,
    TABS,
};
use crate::browser::sync::rank::{rank_after, rank_before, rank_between, rank_between_opt};
use crate::browser::sync::state::SyncState;

const DEV_A: &str = "device-a";
const DEV_B: &str = "device-b";
const DEV_C: &str = "device-c";
const DAY_MS: i64 = 86_400_000;
const YEAR_MS: i64 = 365 * DAY_MS;

/// Deterministic SplitMix64 PRNG for reproducible property tests across all platforms.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn usize(&mut self, bound: usize) -> usize {
        if bound == 0 {
            0
        } else {
            usize::try_from(self.next_u64() % u64::try_from(bound).unwrap_or(1)).unwrap_or(0)
        }
    }

    fn shuffle<T>(&mut self, slice: &mut [T]) {
        for i in (1..slice.len()).rev() {
            let j = self.usize(i + 1);
            slice.swap(i, j);
        }
    }
}

fn new_tab_input(
    tab_id: &str,
    space_id: &str,
    section: SharedTabSection,
    rank: &str,
    url: &str,
    title: &str,
) -> NewSharedTab {
    NewSharedTab {
        tab_id: tab_id.to_string(),
        space_id: space_id.to_string(),
        profile_id: DEFAULT_PROFILE_ID.to_string(),
        section,
        folder_id: None,
        rank: rank.to_string(),
        url: url.to_string(),
        title: title.to_string(),
        favicon_url: Some("https://example.com/favicon.ico".to_string()),
        engine_hint: Some("chromium".to_string()),
        origin_machine_id: "machine-1".to_string(),
        origin_workspace_key: Some("ws-main".to_string()),
        page_state: None,
    }
}

fn sample_tab(tab_id: &str, url: &str, stamp: HlcStamp) -> SharedTabRecord {
    SharedTabRecord {
        tab_id: tab_id.to_string(),
        space_id: DEFAULT_SPACE_ID.to_string(),
        profile_id: DEFAULT_PROFILE_ID.to_string(),
        section: SharedTabSection::Today,
        folder_id: None,
        rank: rank_initial(),
        url: url.to_string(),
        title: "Example".to_string(),
        favicon_url: None,
        engine_hint: Some("system".to_string()),
        origin_machine_id: "machine-1".to_string(),
        origin_workspace_key: None,
        created_at: stamp.wall_ms,
        placement_stamp: stamp.clone(),
        content_stamp: stamp,
        closed_stamp: None,
        page_state: None,
        extra: BTreeMap::new(),
    }
}

#[test]
fn sync_collection_covers_all_legacy_and_shared_collections() {
    let expected = [
        (SyncCollection::Bookmarks, BOOKMARKS, false),
        (SyncCollection::History, HISTORY, false),
        (SyncCollection::Tabs, TABS, false),
        (SyncCollection::Settings, SETTINGS, false),
        (SyncCollection::Keys, KEYS, false),
        (SyncCollection::Profiles, PROFILES, true),
        (SyncCollection::Spaces, SPACES, true),
        (SyncCollection::Folders, FOLDERS, true),
        (SyncCollection::SharedTabs, SHARED_TABS, true),
    ];
    assert_eq!(SyncCollection::ALL.len(), expected.len());
    assert_eq!(SyncCollection::ALL_NAMES.len(), expected.len());
    for (variant, name, shared) in expected {
        assert_eq!(variant.as_str(), name);
        assert_eq!(variant.to_string(), name);
        assert_eq!(SyncCollection::parse(name), Some(variant));
        assert_eq!(name.parse::<SyncCollection>().unwrap(), variant);
        assert_eq!(variant.is_shared_browser(), shared);
        let encoded = serde_json::to_string(&variant).unwrap();
        assert_eq!(encoded, format!("\"{name}\""));
        let decoded: SyncCollection = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, variant);
    }
    assert_eq!(SyncCollection::parse("unknown"), None);
}

#[test]
fn move_on_a_and_navigate_on_b_converge_to_both_placement_and_content() {
    let mut clock_a = HlcClock::new(DEV_A);
    let mut clock_b = HlcClock::new(DEV_B);
    let mut state_a = SharedBrowserState::default();

    create_space(
        &mut state_a,
        &mut clock_a,
        1_000,
        "space-work",
        "Work",
        "#FF6C6C",
        Some("Briefcase".into()),
        DEFAULT_PROFILE_ID,
        rank_after(&rank_initial()).unwrap(),
    )
    .unwrap();
    let initial = create_tab(
        &mut state_a,
        &mut clock_a,
        1_000,
        new_tab_input(
            "tab-1",
            DEFAULT_SPACE_ID,
            SharedTabSection::Today,
            &rank_initial(),
            "https://start.example/",
            "Start",
        ),
    )
    .unwrap();

    // Both replicas start from the same base state.
    let mut state_b = state_a.clone();
    clock_b.receive(&initial.placement_stamp, 1_000);

    // Concurrently: A moves the tab to Work/Pinned at t=2000; B navigates at t=5000 (higher wall).
    let moved_a = move_tab(
        &mut state_a,
        &mut clock_a,
        2_000,
        "tab-1",
        "space-work",
        DEFAULT_PROFILE_ID,
        SharedTabSection::Pinned,
        None,
        rank_before(&rank_initial()).unwrap(),
    )
    .unwrap();
    assert_eq!(moved_a.content_stamp, initial.content_stamp);

    let nav_b = navigate_tab(
        &mut state_b,
        &mut clock_b,
        5_000,
        "tab-1",
        "https://docs.example/guide",
        "Guide",
        Some("https://docs.example/icon.png".into()),
        Some(TabPageState {
            scroll_x: 0.0,
            scroll_y: 420.5,
            zoom: 1.25,
            for_url: "https://docs.example/guide".into(),
            extra: BTreeMap::new(),
        }),
    )
    .unwrap();
    assert_eq!(nav_b.placement_stamp, initial.placement_stamp);

    let (merged_ab, _) = merge_shared_states(&state_a, &state_b);
    let (merged_ba, _) = merge_shared_states(&state_b, &state_a);
    assert_eq!(merged_ab, merged_ba);

    let tab = merged_ab.tabs.get("tab-1").unwrap();
    // A's placement survived even though B's content edit had a later timestamp.
    assert_eq!(tab.space_id, "space-work");
    assert_eq!(tab.section, SharedTabSection::Pinned);
    assert_eq!(tab.rank, moved_a.rank);
    assert_eq!(tab.placement_stamp, moved_a.placement_stamp);
    // B's navigation and pageState survived too.
    assert_eq!(tab.url, "https://docs.example/guide");
    assert_eq!(tab.title, "Guide");
    assert_eq!(
        tab.favicon_url.as_deref(),
        Some("https://docs.example/icon.png")
    );
    assert_eq!(tab.page_state.as_ref().unwrap().scroll_y, 420.5);
    assert_eq!(tab.content_stamp, nav_b.content_stamp);
}

#[test]
fn close_on_a_and_navigate_or_move_on_b_converge_to_closed_and_reopen_uses_new_id() {
    let mut clock_a = HlcClock::new(DEV_A);
    let mut clock_b = HlcClock::new(DEV_B);
    let mut state_a = SharedBrowserState::default();

    create_tab(
        &mut state_a,
        &mut clock_a,
        1_000,
        new_tab_input(
            "tab-1",
            DEFAULT_SPACE_ID,
            SharedTabSection::Today,
            &rank_initial(),
            "https://one.example/",
            "One",
        ),
    )
    .unwrap();
    let mut state_b = state_a.clone();

    // A closes tab-1 at t=2000.
    let closed_a = close_tab(&mut state_a, &mut clock_a, 2_000, "tab-1").unwrap();
    assert!(closed_a.is_closed());
    // Closed tabs cannot be locally moved or navigated.
    assert_eq!(
        navigate_tab(
            &mut state_a,
            &mut clock_a,
            2_100,
            "tab-1",
            "https://resurrect.example/",
            "Nope",
            None,
            None,
        ),
        Err(SharedMutationError::AlreadyClosed)
    );
    assert_eq!(
        move_tab(
            &mut state_a,
            &mut clock_a,
            2_100,
            "tab-1",
            DEFAULT_SPACE_ID,
            DEFAULT_PROFILE_ID,
            SharedTabSection::Pinned,
            None,
            &rank_initial(),
        ),
        Err(SharedMutationError::AlreadyClosed)
    );

    // B concurrently navigates and moves tab-1 at MUCH later timestamps (t=900_000).
    navigate_tab(
        &mut state_b,
        &mut clock_b,
        900_000,
        "tab-1",
        "https://two.example/",
        "Two",
        None,
        None,
    )
    .unwrap();
    move_tab(
        &mut state_b,
        &mut clock_b,
        950_000,
        "tab-1",
        DEFAULT_SPACE_ID,
        DEFAULT_PROFILE_ID,
        SharedTabSection::Favorite,
        None,
        rank_after(&rank_initial()).unwrap(),
    )
    .unwrap();

    let (merged_ab, _) = merge_shared_states(&state_a, &state_b);
    let (merged_ba, _) = merge_shared_states(&state_b, &state_a);
    assert_eq!(merged_ab, merged_ba);
    assert!(
        merged_ab.tabs["tab-1"].is_closed(),
        "close tombstone must beat later content and placement stamps"
    );
    assert!(
        project_shared_browser(&merged_ab).tabs.is_empty(),
        "closed tab must not appear in the projected sidebar"
    );

    // Reopening makes a brand-new tabId which appears live.
    let mut reopened = merged_ab;
    create_tab(
        &mut reopened,
        &mut clock_b,
        960_000,
        new_tab_input(
            "tab-2",
            DEFAULT_SPACE_ID,
            SharedTabSection::Today,
            &rank_initial(),
            "https://two.example/",
            "Two",
        ),
    )
    .unwrap();
    let view = project_shared_browser(&reopened);
    assert_eq!(view.tabs.len(), 1);
    assert_eq!(view.tabs[0].tab_id, "tab-2");
}

#[test]
fn clock_skew_over_one_year_ahead_cannot_freeze_local_edits_and_receive_caps_at_24h() {
    let now = 1_700_000_000_000i64;
    let skewed_now = now + 2 * YEAR_MS;

    let mut evil_clock = HlcClock::new("device-evil");
    let mut good_clock = HlcClock::new("device-good");
    let mut evil_state = SharedBrowserState::default();

    // Evil device with clock +2 years ahead creates tab-1 and tab-2 (normal stamp on tab-2).
    let evil_tab = create_tab(
        &mut evil_state,
        &mut evil_clock,
        skewed_now,
        new_tab_input(
            "tab-skewed",
            DEFAULT_SPACE_ID,
            SharedTabSection::Today,
            &rank_initial(),
            "https://skewed.example/",
            "Skewed",
        ),
    )
    .unwrap();
    assert_eq!(evil_tab.content_stamp.wall_ms, skewed_now);

    // Good device receives the skewed tab at physical time `now`.
    let mut good_state = SharedBrowserState::default();
    let batch = SharedSyncBatch {
        tabs: vec![evil_tab.clone()],
        ..SharedSyncBatch::default()
    };
    let stats = merge_shared_batch(&mut good_state, Some(&mut good_clock), &batch, now);
    assert_eq!(stats.applied_tabs, 1);
    assert_eq!(stats.skipped(), 0);
    // Received stamp moves local clock at most to now + 24h.
    assert_eq!(good_clock.wall_ms, now + MAX_CLOCK_DRIFT_MS);
    assert_eq!(good_clock.counter, 0);

    // Repeated skewed receives never push the local clock past now + 24h.
    good_clock.receive(&HlcStamp::new(skewed_now + 5_000, 99, "device-evil"), now);
    assert!(good_clock.wall_ms <= now + MAX_CLOCK_DRIFT_MS);

    // Editing an UNRELATED tab uses the bounded local clock (not +2 years).
    let normal_tab = create_tab(
        &mut good_state,
        &mut good_clock,
        now,
        new_tab_input(
            "tab-normal",
            DEFAULT_SPACE_ID,
            SharedTabSection::Today,
            &rank_after(&rank_initial()).unwrap(),
            "https://normal.example/",
            "Normal",
        ),
    )
    .unwrap();
    assert!(normal_tab.content_stamp.wall_ms <= now + MAX_CLOCK_DRIFT_MS);

    // Editing the skewed tab itself stamps strictly above the +2-year register stamp,
    // so the skewed peer cannot freeze the tab!
    let updated_by_good = navigate_tab(
        &mut good_state,
        &mut good_clock,
        now,
        "tab-skewed",
        "https://recovered.example/",
        "Recovered",
        None,
        None,
    )
    .unwrap();
    assert!(
        updated_by_good.content_stamp > evil_tab.content_stamp,
        "local edit must beat a +2 year skewed stamp"
    );
    assert!(
        good_clock.wall_ms <= now + MAX_CLOCK_DRIFT_MS,
        "beating a skewed register must not poison this device's persisted clock past now+24h"
    );

    // Syncing back to the evil device converges to good's edit.
    let (merged_back, _) = merge_shared_states(&evil_state, &good_state);
    assert_eq!(
        merged_back.tabs["tab-skewed"].url,
        "https://recovered.example/"
    );

    // HLC persistence in SyncState survives reopen and `forget_server`.
    let dir = tempfile::tempdir().unwrap();
    let path = SyncState::default_path(dir.path());
    {
        let sync_state = SyncState::open(&path).unwrap();
        sync_state.set_hlc_clock(&good_clock).unwrap();
        sync_state.forget_server().unwrap();
    }
    let reopened = SyncState::open(&path).unwrap();
    assert_eq!(reopened.hlc_clock("device-good").unwrap(), good_clock);
}

#[test]
fn fractional_index_ordering_bisection_ties_and_no_sibling_renumbering() {
    let mut ranks = vec![rank_initial()];

    // 200 sequential appends strictly increase and stay valid.
    for _ in 0..200 {
        let next = rank_after(ranks.last().unwrap()).unwrap();
        assert!(is_valid_rank(&next));
        assert!(ranks.last().unwrap() < &next);
        ranks.push(next);
    }

    // 200 sequential prepends strictly decrease and stay valid.
    for _ in 0..200 {
        let prev = rank_before(ranks.first().unwrap()).unwrap();
        assert!(is_valid_rank(&prev));
        assert!(&prev < ranks.first().unwrap());
        ranks.insert(0, prev);
    }

    // 200 repeated bisections in the exact same tight gap always preserve strict order.
    let mut left = "V".to_string();
    let right = "W".to_string();
    for _ in 0..200 {
        let mid = rank_between(&left, &right).unwrap();
        assert!(is_valid_rank(&mid));
        assert!(left < mid && mid < right, "{left} < {mid} < {right}");
        left = mid;
    }

    // Tight prefix gaps (`V` vs `V1`, `V` vs `V01`, `V` vs `V02`, `0z` vs `1`).
    for (a, b) in [
        ("V", "V1"),
        ("V", "V01"),
        ("V", "V02"),
        ("01", "1"),
        ("0z", "1"),
        ("Vz", "W"),
        ("V0V", "V1"),
    ] {
        let mid = rank_between(a, b).unwrap();
        assert!(is_valid_rank(&mid));
        assert!(a < mid.as_str() && mid.as_str() < b, "{a} < {mid} < {b}");
    }

    // `rank_between_opt` handles all 4 option combinations.
    assert_eq!(rank_between_opt(None, None).unwrap(), rank_initial());
    assert!(rank_between_opt(None, Some("V")).unwrap() < "V".to_string());
    assert!(rank_between_opt(Some("V"), None).unwrap() > "V".to_string());
    let mid = rank_between_opt(Some("A"), Some("C")).unwrap();
    assert!("A" < mid.as_str() && mid.as_str() < "C");

    // Invalid inputs and out-of-order/equal bounds are rejected cleanly.
    assert_eq!(rank_before(""), Err(RankError::InvalidRank));
    assert_eq!(rank_before("V0"), Err(RankError::InvalidRank));
    assert_eq!(rank_after("bad!rank"), Err(RankError::InvalidRank));
    assert_eq!(rank_between("W", "V"), Err(RankError::OutOfOrder));
    assert_eq!(rank_between("V", "V"), Err(RankError::OutOfOrder));

    // Equal ranks break ties deterministically by tabId, and moving never renumbers siblings.
    let mut clock = HlcClock::new(DEV_A);
    let mut state = SharedBrowserState::default();
    let t_b = create_tab(
        &mut state,
        &mut clock,
        1_000,
        new_tab_input(
            "tab-b",
            DEFAULT_SPACE_ID,
            SharedTabSection::Pinned,
            "V",
            "https://b.example/",
            "B",
        ),
    )
    .unwrap();
    let t_a = create_tab(
        &mut state,
        &mut clock,
        1_001,
        new_tab_input(
            "tab-a",
            DEFAULT_SPACE_ID,
            SharedTabSection::Pinned,
            "V",
            "https://a.example/",
            "A",
        ),
    )
    .unwrap();
    let t_c = create_tab(
        &mut state,
        &mut clock,
        1_002,
        new_tab_input(
            "tab-c",
            DEFAULT_SPACE_ID,
            SharedTabSection::Pinned,
            "X",
            "https://c.example/",
            "C",
        ),
    )
    .unwrap();
    let view = project_shared_browser(&state);
    let ids: Vec<&str> = view.tabs.iter().map(|t| t.tab_id.as_str()).collect();
    assert_eq!(ids, vec!["tab-a", "tab-b", "tab-c"]);

    // Move `tab-c` before `tab-a`: only `tab-c` changes; `tab-a` and `tab-b` keep exact ranks & stamps.
    let new_rank = rank_before(&t_a.rank).unwrap();
    move_tab(
        &mut state,
        &mut clock,
        1_010,
        "tab-c",
        DEFAULT_SPACE_ID,
        DEFAULT_PROFILE_ID,
        SharedTabSection::Pinned,
        None,
        &new_rank,
    )
    .unwrap();
    assert_eq!(state.tabs["tab-a"].rank, t_a.rank);
    assert_eq!(state.tabs["tab-a"].placement_stamp, t_a.placement_stamp);
    assert_eq!(state.tabs["tab-b"].rank, t_b.rank);
    assert_eq!(state.tabs["tab-b"].placement_stamp, t_b.placement_stamp);
    assert_ne!(state.tabs["tab-c"].placement_stamp, t_c.placement_stamp);

    let view_after = project_shared_browser(&state);
    let ids_after: Vec<&str> = view_after.tabs.iter().map(|t| t.tab_id.as_str()).collect();
    assert_eq!(ids_after, vec!["tab-c", "tab-a", "tab-b"]);
}

#[test]
fn max_favorites_12_overflows_to_pinned_on_read_without_mutating_stamps() {
    let mut clock_a = HlcClock::new(DEV_A);
    let mut clock_b = HlcClock::new(DEV_B);
    let mut state_a = SharedBrowserState::default();
    let mut state_b = SharedBrowserState::default();

    create_space(
        &mut state_a,
        &mut clock_a,
        1_000,
        "space-2",
        "Work",
        "#11AA88",
        None,
        DEFAULT_PROFILE_ID,
        rank_after(&rank_initial()).unwrap(),
    )
    .unwrap();

    // Generate 15 favorites across two spaces (8 on A, 7 on B concurrently, with an intentional
    // rank tie to confirm deterministic tabId tie-breaking).
    let mut rank = rank_initial();
    for i in 0..8 {
        create_tab(
            &mut state_a,
            &mut clock_a,
            1_000 + i,
            new_tab_input(
                &format!("fav-{i:02}"),
                if i % 2 == 0 {
                    DEFAULT_SPACE_ID
                } else {
                    "space-2"
                },
                SharedTabSection::Favorite,
                &rank,
                &format!("https://fav{i}.example/"),
                &format!("Fav {i}"),
            ),
        )
        .unwrap();
        rank = rank_after(&rank).unwrap();
    }
    for i in 8..15 {
        create_tab(
            &mut state_b,
            &mut clock_b,
            2_000 + i,
            new_tab_input(
                &format!("fav-{i:02}"),
                DEFAULT_SPACE_ID,
                SharedTabSection::Favorite,
                &rank,
                &format!("https://fav{i}.example/"),
                &format!("Fav {i}"),
            ),
        )
        .unwrap();
        rank = rank_after(&rank).unwrap();
    }

    let (merged, _) = merge_shared_states(&state_a, &state_b);
    let snapshot_before_read = merged.clone();

    let view = project_shared_browser(&merged);
    // Projection is read-only: raw state and stamps are completely untouched.
    assert_eq!(merged, snapshot_before_read);
    assert!(
        merged
            .tabs
            .values()
            .all(|tab| tab.section == SharedTabSection::Favorite),
        "raw records must not be rewritten by favorites overflow repair"
    );

    let projected_favs: Vec<&str> = view
        .tabs
        .iter()
        .filter(|tab| tab.section == SharedTabSection::Favorite)
        .map(|tab| tab.tab_id.as_str())
        .collect();
    let projected_overflow: Vec<&str> = view
        .tabs
        .iter()
        .filter(|tab| tab.section == SharedTabSection::Pinned)
        .map(|tab| tab.tab_id.as_str())
        .collect();

    assert_eq!(projected_favs.len(), MAX_FAVORITES);
    assert_eq!(projected_overflow, vec!["fav-12", "fav-13", "fav-14"]);
    for overflowed in view
        .tabs
        .iter()
        .filter(|tab| tab.section == SharedTabSection::Pinned)
    {
        assert_eq!(overflowed.folder_id, None);
        assert_eq!(
            overflowed.placement_stamp,
            merged.tabs[&overflowed.tab_id].placement_stamp
        );
    }
}

#[test]
fn read_only_repairs_handle_deleted_space_folder_profile_cycles_and_protected_defaults() {
    let mut clock = HlcClock::new(DEV_A);
    let mut state = SharedBrowserState::default();

    // Built-in defaults exist on read even on an empty state.
    let empty_view = project_shared_browser(&state);
    assert_eq!(empty_view.profiles.len(), 1);
    assert_eq!(empty_view.profiles[0].profile_id, DEFAULT_PROFILE_ID);
    assert_eq!(empty_view.spaces.len(), 1);
    assert_eq!(empty_view.spaces[0].space_id, DEFAULT_SPACE_ID);

    // Local delete of `"default"` profile or `"space-default"` is refused.
    assert_eq!(
        delete_profile(&mut state, &mut clock, 1_000, DEFAULT_PROFILE_ID),
        Err(SharedMutationError::ProtectedRecord(DEFAULT_PROFILE_ID))
    );
    assert_eq!(
        delete_space(&mut state, &mut clock, 1_000, DEFAULT_SPACE_ID),
        Err(SharedMutationError::ProtectedRecord(DEFAULT_SPACE_ID))
    );

    // Remote tombstones attempting to delete `"default"` or `"space-default"` are skipped & counted.
    let bad_batch = SharedSyncBatch {
        profiles: vec![SharedProfileRecord {
            profile_id: DEFAULT_PROFILE_ID.into(),
            name: "Default".into(),
            color: None,
            icon: None,
            rank: String::new(),
            created_at: 1,
            updated_stamp: HlcStamp::new(10, 0, DEV_B),
            deleted_stamp: Some(HlcStamp::new(20, 0, DEV_B)),
            extra: BTreeMap::new(),
        }],
        spaces: vec![SharedSpaceRecord {
            space_id: DEFAULT_SPACE_ID.into(),
            name: "Personal".into(),
            color: "#6C8CFF".into(),
            icon: None,
            profile_id: DEFAULT_PROFILE_ID.into(),
            rank: rank_initial(),
            created_at: 1,
            updated_stamp: HlcStamp::new(10, 0, DEV_B),
            deleted_stamp: Some(HlcStamp::new(20, 0, DEV_B)),
            extra: BTreeMap::new(),
        }],
        ..SharedSyncBatch::default()
    };
    let reject_stats = merge_shared_batch(&mut state, Some(&mut clock), &bad_batch, 1_000);
    assert_eq!(reject_stats.skipped_protected_delete, 2);
    assert_eq!(reject_stats.applied(), 0);

    // Create profile "work", space "space-alpha" (ranked before space-default), space "space-gone",
    // and default space.
    create_profile(
        &mut state,
        &mut clock,
        2_000,
        "work",
        "Work",
        None,
        None,
        rank_initial(),
    )
    .unwrap();
    create_space(
        &mut state,
        &mut clock,
        2_001,
        "space-alpha",
        "Alpha",
        "#22CC88",
        None,
        "work",
        rank_before(&rank_initial()).unwrap(),
    )
    .unwrap();
    create_space(
        &mut state,
        &mut clock,
        2_002,
        "space-gone",
        "Gone",
        "#CC2222",
        None,
        "work",
        rank_after(&rank_initial()).unwrap(),
    )
    .unwrap();

    // Folders:
    // - `f-deleted`: will be deleted
    // - `f-cyc-a` <-> `f-cyc-b`: 2-cycle (both must read top-level)
    // - `f-tail` -> `f-cyc-a`: tail into cycle (must keep parent `f-cyc-a`)
    // - `f-missing-parent` -> `"nonexistent"` (must read top-level)
    // - `f-self` -> `f-self` (self-cycle, must read top-level)
    create_folder(
        &mut state,
        &mut clock,
        2_010,
        "f-deleted",
        "space-alpha",
        "Deleted Folder",
        None,
        "A",
    )
    .unwrap();
    create_folder(
        &mut state,
        &mut clock,
        2_011,
        "f-cyc-a",
        "space-alpha",
        "Cycle A",
        Some("f-cyc-b".into()),
        "B",
    )
    .unwrap();
    create_folder(
        &mut state,
        &mut clock,
        2_012,
        "f-cyc-b",
        "space-alpha",
        "Cycle B",
        Some("f-cyc-a".into()),
        "C",
    )
    .unwrap();
    create_folder(
        &mut state,
        &mut clock,
        2_013,
        "f-tail",
        "space-alpha",
        "Tail",
        Some("f-cyc-a".into()),
        "D",
    )
    .unwrap();
    create_folder(
        &mut state,
        &mut clock,
        2_014,
        "f-missing-parent",
        "space-alpha",
        "Orphan",
        Some("missing-folder".into()),
        "E",
    )
    .unwrap();
    create_folder(
        &mut state,
        &mut clock,
        2_015,
        "f-self",
        "space-alpha",
        "Self",
        Some("f-self".into()),
        "F",
    )
    .unwrap();

    // Tabs:
    // - `tab-in-gone-space`: lives in `space-gone` (profile `"work"`)
    // - `tab-in-deleted-folder`: pinned inside `f-deleted` in `space-alpha`
    let mut tab_gone_input = new_tab_input(
        "tab-in-gone-space",
        "space-gone",
        SharedTabSection::Today,
        "A",
        "https://gone.example/",
        "In Gone Space",
    );
    tab_gone_input.profile_id = "work".into();
    create_tab(&mut state, &mut clock, 2_020, tab_gone_input).unwrap();

    let mut tab_folder_input = new_tab_input(
        "tab-in-deleted-folder",
        "space-alpha",
        SharedTabSection::Pinned,
        "B",
        "https://folder.example/",
        "In Deleted Folder",
    );
    tab_folder_input.folder_id = Some("f-deleted".into());
    create_tab(&mut state, &mut clock, 2_021, tab_folder_input).unwrap();

    // Delete `work` profile, `space-gone`, and `f-deleted`.
    delete_profile(&mut state, &mut clock, 3_000, "work").unwrap();
    delete_space(&mut state, &mut clock, 3_001, "space-gone").unwrap();
    delete_folder(&mut state, &mut clock, 3_002, "f-deleted").unwrap();

    let raw_before = state.clone();
    let view = project_shared_browser(&state);
    // Repairs never mutate raw records.
    assert_eq!(state, raw_before);

    // `space-alpha` is first remaining space by rank, and its deleted profile reads as `default`.
    assert_eq!(view.spaces[0].space_id, "space-alpha");
    assert_eq!(view.spaces[0].profile_id, DEFAULT_PROFILE_ID);
    assert!(view.spaces.iter().any(|s| s.space_id == DEFAULT_SPACE_ID));
    assert!(!view.spaces.iter().any(|s| s.space_id == "space-gone"));

    // Folder cycle & missing parent repairs:
    let folder_parent = |id: &str| {
        view.folders
            .iter()
            .find(|f| f.folder_id == id)
            .unwrap()
            .parent_id
            .clone()
    };
    assert_eq!(folder_parent("f-cyc-a"), None);
    assert_eq!(folder_parent("f-cyc-b"), None);
    assert_eq!(folder_parent("f-tail"), Some("f-cyc-a".to_string()));
    assert_eq!(folder_parent("f-missing-parent"), None);
    assert_eq!(folder_parent("f-self"), None);
    assert!(!view.folders.iter().any(|f| f.folder_id == "f-deleted"));

    // Tab in deleted space moves to first remaining space (`space-alpha`) and deleted profile -> `default`.
    let tab_gone = view
        .tabs
        .iter()
        .find(|t| t.tab_id == "tab-in-gone-space")
        .unwrap();
    assert_eq!(tab_gone.space_id, "space-alpha");
    assert_eq!(tab_gone.profile_id, DEFAULT_PROFILE_ID);

    // Tab in deleted folder clears `folder_id` on read.
    let tab_folder = view
        .tabs
        .iter()
        .find(|t| t.tab_id == "tab-in-deleted-folder")
        .unwrap();
    assert_eq!(tab_folder.folder_id, None);
}

#[test]
fn unsafe_urls_and_private_records_are_skipped_and_counted_and_unknown_fields_survive() {
    let mut state = SharedBrowserState::default();
    let mut clock = HlcClock::new(DEV_A);
    let stamp = HlcStamp::new(5_000, 0, DEV_B);

    // Local helpers refuse javascript:, file://, and private profiles.
    assert_eq!(
        create_tab(
            &mut state,
            &mut clock,
            5_000,
            new_tab_input(
                "local-js",
                DEFAULT_SPACE_ID,
                SharedTabSection::Today,
                "V",
                "javascript:alert(1)",
                "Bad",
            ),
        ),
        Err(SharedMutationError::UnsafeUrl)
    );
    assert_eq!(
        create_tab(
            &mut state,
            &mut clock,
            5_000,
            new_tab_input(
                "local-file",
                DEFAULT_SPACE_ID,
                SharedTabSection::Today,
                "V",
                "file:///etc/passwd",
                "Local File",
            ),
        ),
        Err(SharedMutationError::UnsafeUrl)
    );
    let mut priv_input = new_tab_input(
        "local-priv",
        DEFAULT_SPACE_ID,
        SharedTabSection::Today,
        "V",
        "https://secret.example/",
        "Secret",
    );
    priv_input.profile_id = PRIVATE_PROFILE_ID.into();
    assert_eq!(
        create_tab(&mut state, &mut clock, 5_000, priv_input),
        Err(SharedMutationError::PrivateNotSyncable)
    );

    // Remote batch with unsafe URLs (`javascript:`, `file://`, unsafe favicon, unsafe pageState),
    // private tab/profile/space, AND a valid tab carrying unknown future JSON fields.
    let js_tab = sample_tab("bad-js", "javascript:alert(1)", stamp.clone());
    let file_tab = sample_tab("bad-file", "file:///Users/alice/secret.html", stamp.clone());
    let mut bad_fav_tab = sample_tab("bad-fav", "https://ok.example/", stamp.clone());
    bad_fav_tab.favicon_url = Some("javascript:evil()".into());
    let mut bad_ps_tab = sample_tab("bad-ps", "https://ok.example/", stamp.clone());
    bad_ps_tab.page_state = Some(TabPageState {
        scroll_x: 0.0,
        scroll_y: 10.0,
        zoom: 1.0,
        for_url: "file:///tmp/x.html".into(),
        extra: BTreeMap::new(),
    });
    let mut priv_tab = sample_tab("priv-tab", "https://private.example/", stamp.clone());
    priv_tab.profile_id = PRIVATE_PROFILE_ID.into();

    let future_tab_json = json!({
        "tabId": "tab-future",
        "spaceId": DEFAULT_SPACE_ID,
        "profileId": DEFAULT_PROFILE_ID,
        "section": "pinned",
        "rank": "V",
        "url": "https://future.example/app",
        "title": "Future Tab",
        "originMachineId": "machine-2",
        "createdAt": 5000,
        "placementStamp": { "wallMs": 5000, "counter": 1, "deviceId": DEV_B },
        "contentStamp": { "wallMs": 5000, "counter": 1, "deviceId": DEV_B },
        "pageState": {
            "scrollX": 12.0,
            "scrollY": 345.0,
            "zoom": 1.1,
            "forUrl": "https://future.example/app",
            "futureAnchor": "section-3"
        },
        "futureFlag": true,
        "futureNested": { "b": 2, "a": [1, "x"] }
    });
    let future_tab: SharedTabRecord = serde_json::from_value(future_tab_json).unwrap();
    assert_eq!(future_tab.extra.get("futureFlag"), Some(&json!(true)));
    assert_eq!(
        future_tab
            .page_state
            .as_ref()
            .unwrap()
            .extra
            .get("futureAnchor"),
        Some(&json!("section-3"))
    );

    let future_space_json = json!({
        "spaceId": "space-future",
        "name": "Future Space",
        "color": "#3366FF",
        "profileId": DEFAULT_PROFILE_ID,
        "rank": "W",
        "createdAt": 5000,
        "updatedStamp": { "wallMs": 5000, "counter": 2, "deviceId": DEV_B },
        "futureTheme": "aurora"
    });
    let future_space: SharedSpaceRecord = serde_json::from_value(future_space_json).unwrap();

    let batch = SharedSyncBatch {
        profiles: vec![SharedProfileRecord {
            profile_id: PRIVATE_PROFILE_ID.into(),
            name: "Private".into(),
            color: None,
            icon: None,
            rank: String::new(),
            created_at: 5_000,
            updated_stamp: stamp.clone(),
            deleted_stamp: None,
            extra: BTreeMap::new(),
        }],
        spaces: vec![
            SharedSpaceRecord {
                space_id: "space-priv".into(),
                name: "Secret".into(),
                color: "#000".into(),
                icon: None,
                profile_id: PRIVATE_PROFILE_ID.into(),
                rank: "V".into(),
                created_at: 5_000,
                updated_stamp: stamp,
                deleted_stamp: None,
                extra: BTreeMap::new(),
            },
            future_space,
        ],
        folders: Vec::new(),
        tabs: vec![
            js_tab,
            file_tab,
            bad_fav_tab,
            bad_ps_tab,
            priv_tab,
            future_tab,
        ],
    };

    let stats = merge_shared_batch(&mut state, Some(&mut clock), &batch, 5_000);
    assert_eq!(stats.skipped_unsafe_url, 4);
    assert_eq!(stats.skipped_private, 3);
    assert_eq!(stats.skipped(), 7);
    assert_eq!(stats.applied_spaces, 1);
    assert_eq!(stats.applied_tabs, 1);
    assert!(state.tabs.contains_key("tab-future"));
    assert!(!state.tabs.contains_key("bad-js"));
    assert!(!state.tabs.contains_key("bad-file"));
    assert!(!state.tabs.contains_key("priv-tab"));

    // Local move + JSON round-trip preserves unknown fields on both the tab and its pageState.
    move_tab(
        &mut state,
        &mut clock,
        6_000,
        "tab-future",
        "space-future",
        DEFAULT_PROFILE_ID,
        SharedTabSection::Pinned,
        None,
        rank_after("V").unwrap(),
    )
    .unwrap();
    let round_tripped: Value = serde_json::to_value(&state.tabs["tab-future"]).unwrap();
    assert_eq!(round_tripped["futureFlag"], json!(true));
    assert_eq!(
        round_tripped["futureNested"],
        json!({ "b": 2, "a": [1, "x"] })
    );
    assert_eq!(
        round_tripped["pageState"]["futureAnchor"],
        json!("section-3")
    );

    let space_round_trip: Value = serde_json::to_value(&state.spaces["space-future"]).unwrap();
    assert_eq!(space_round_trip["futureTheme"], json!("aurora"));
}

#[test]
fn tombstone_ttl_180_days_and_stale_offline_reconciliation() {
    let base_time = 1_700_000_000_000i64;
    let mut clock_a = HlcClock::new(DEV_A);
    let mut clock_b = HlcClock::new(DEV_B);
    let mut state_a = SharedBrowserState::default();

    // Shared baseline synced at `base_time`:
    // - `tab-expired-remote`: will be closed by B 190 days ago and pruned on server
    // - `tab-still-live`: stays live on server, untouched by A
    // - `tab-edited-offline`: untouched on server, navigated by A while offline
    create_tab(
        &mut state_a,
        &mut clock_a,
        base_time - 10_000,
        new_tab_input(
            "tab-expired-remote",
            DEFAULT_SPACE_ID,
            SharedTabSection::Today,
            "A",
            "https://old.example/",
            "Old",
        ),
    )
    .unwrap();
    create_tab(
        &mut state_a,
        &mut clock_a,
        base_time - 9_000,
        new_tab_input(
            "tab-still-live",
            DEFAULT_SPACE_ID,
            SharedTabSection::Today,
            "B",
            "https://live.example/",
            "Live",
        ),
    )
    .unwrap();
    create_tab(
        &mut state_a,
        &mut clock_a,
        base_time - 8_000,
        new_tab_input(
            "tab-edited-offline",
            DEFAULT_SPACE_ID,
            SharedTabSection::Today,
            "C",
            "https://edit.example/v1",
            "Edit v1",
        ),
    )
    .unwrap();
    let mut server_state = state_a.clone();

    // Exact 180-day boundary checks for tombstone TTL and offline threshold.
    assert!(!needs_full_pull_after_offline(
        None,
        base_time + 200 * DAY_MS
    ));
    assert!(!needs_full_pull_after_offline(
        Some(base_time),
        base_time + SHARED_TOMBSTONE_TTL_MS
    ));
    assert!(needs_full_pull_after_offline(
        Some(base_time),
        base_time + SHARED_TOMBSTONE_TTL_MS + 1
    ));

    // Device B closes `tab-expired-remote` 10 days after sync; also closes `tab-recent-close`
    // 170 days later (still within 180d TTL at return time).
    close_tab(
        &mut server_state,
        &mut clock_b,
        base_time + 10 * DAY_MS,
        "tab-expired-remote",
    )
    .unwrap();
    create_tab(
        &mut server_state,
        &mut clock_b,
        base_time + 150 * DAY_MS,
        new_tab_input(
            "tab-recent-close",
            DEFAULT_SPACE_ID,
            SharedTabSection::Today,
            "D",
            "https://recent.example/",
            "Recent",
        ),
    )
    .unwrap();
    close_tab(
        &mut server_state,
        &mut clock_b,
        base_time + 170 * DAY_MS,
        "tab-recent-close",
    )
    .unwrap();

    let return_time = base_time + 200 * DAY_MS;
    // At `return_time`, `tab-expired-remote` is 190d old (> 180d) -> pruned; `tab-recent-close`
    // is 30d old (<= 180d) -> kept!
    let pruned = prune_expired_tombstones(&mut server_state, return_time);
    assert_eq!(pruned, 1);
    assert!(!server_state.tabs.contains_key("tab-expired-remote"));
    assert!(server_state.tabs["tab-recent-close"].is_closed());

    // While offline, Device A navigates `tab-edited-offline` and creates `tab-new-offline`,
    // without touching `tab-expired-remote` or `tab-still-live`.
    navigate_tab(
        &mut state_a,
        &mut clock_a,
        base_time + 195 * DAY_MS,
        "tab-edited-offline",
        "https://edit.example/v2",
        "Edit v2",
        None,
        None,
    )
    .unwrap();
    create_tab(
        &mut state_a,
        &mut clock_a,
        base_time + 196 * DAY_MS,
        new_tab_input(
            "tab-new-offline",
            DEFAULT_SPACE_ID,
            SharedTabSection::Today,
            "E",
            "https://new.example/",
            "New Offline",
        ),
    )
    .unwrap();

    assert!(needs_full_pull_after_offline(Some(base_time), return_time));
    let (reconciled, outbound, _stats) =
        reconcile_after_stale_offline_pull(&state_a, &server_state, DEV_A, base_time);

    // Expired remote delete is NOT resurrected!
    assert!(!reconciled.tabs.contains_key("tab-expired-remote"));
    // Unedited live tab stays via full pull, and is NOT redundantly sent in outbound.
    assert!(reconciled.tabs.contains_key("tab-still-live"));
    // Local edits made since `base_time` survive and are the ONLY outbound tabs.
    assert_eq!(
        reconciled.tabs["tab-edited-offline"].url,
        "https://edit.example/v2"
    );
    assert!(reconciled.tabs.contains_key("tab-new-offline"));

    let mut sent_ids: Vec<&str> = outbound.tabs.iter().map(|t| t.tab_id.as_str()).collect();
    sent_ids.sort_unstable();
    assert_eq!(sent_ids, vec!["tab-edited-offline", "tab-new-offline"]);
}

#[test]
fn randomized_three_replica_convergence_across_shuffled_orders_and_clock_skew() {
    let devices = [DEV_A, DEV_B, DEV_C];
    // Give the three devices wildly different clock offsets: normal, +2 years, -30 days.
    let offsets = [0i64, 2 * YEAR_MS, -30 * DAY_MS];

    for seed in 1u64..=16 {
        let mut rng = Rng::new(seed.wrapping_mul(0x517c_c1b7_2722_0a95));
        let mut clocks = [
            HlcClock::new(devices[0]),
            HlcClock::new(devices[1]),
            HlcClock::new(devices[2]),
        ];
        let mut author_states = [
            SharedBrowserState::default(),
            SharedBrowserState::default(),
            SharedBrowserState::default(),
        ];

        let mut profile_pool: Vec<SharedProfileRecord> = Vec::new();
        let mut space_pool: Vec<SharedSpaceRecord> = Vec::new();
        let mut folder_pool: Vec<SharedFolderRecord> = Vec::new();
        let mut tab_pool: Vec<SharedTabRecord> = Vec::new();

        let base_now = 1_700_000_000_000i64;
        let ranks = ["5", "A", "G", "M", "V", "b", "k", "t"];
        let space_ids = [DEFAULT_SPACE_ID, "space-1", "space-2", "space-3"];
        let profile_ids = [DEFAULT_PROFILE_ID, "prof-1", "prof-2"];
        let folder_ids = ["fold-1", "fold-2", "fold-3", "fold-4"];
        let tab_ids: Vec<String> = (0..18).map(|i| format!("tab-{i:02}")).collect();

        for step in 0..80i64 {
            let d = rng.usize(3);
            let now = base_now + step * 1_000 + offsets[d];
            let op = rng.usize(10);

            match op {
                0 => {
                    // Create or update a profile.
                    let pid = profile_ids[1 + rng.usize(profile_ids.len() - 1)];
                    let rank = ranks[rng.usize(ranks.len())];
                    let res = if author_states[d].profiles.contains_key(pid) {
                        update_profile(
                            &mut author_states[d],
                            &mut clocks[d],
                            now,
                            pid,
                            format!("Profile-{step}"),
                            Some("#334455".into()),
                            None,
                            rank,
                        )
                    } else {
                        create_profile(
                            &mut author_states[d],
                            &mut clocks[d],
                            now,
                            pid,
                            format!("Profile-{step}"),
                            Some("#334455".into()),
                            None,
                            rank,
                        )
                    };
                    if let Ok(mut rec) = res {
                        if step % 7 == 0 {
                            rec.extra.insert("tag".into(), json!(format!("p-{step}")));
                            author_states[d]
                                .profiles
                                .insert(rec.profile_id.clone(), rec.clone());
                        }
                        profile_pool.push(rec);
                    }
                }
                1 => {
                    // Delete a non-default profile.
                    let pid = profile_ids[1 + rng.usize(profile_ids.len() - 1)];
                    if let Ok(rec) = delete_profile(&mut author_states[d], &mut clocks[d], now, pid)
                    {
                        profile_pool.push(rec);
                    }
                }
                2 => {
                    // Create or update a space.
                    let sid = space_ids[rng.usize(space_ids.len())];
                    let pid = profile_ids[rng.usize(profile_ids.len())];
                    let rank = ranks[rng.usize(ranks.len())];
                    let res = if author_states[d].spaces.contains_key(sid) {
                        update_space(
                            &mut author_states[d],
                            &mut clocks[d],
                            now,
                            sid,
                            format!("Space-{step}"),
                            "#6C8CFF",
                            None,
                            pid,
                            rank,
                        )
                    } else {
                        create_space(
                            &mut author_states[d],
                            &mut clocks[d],
                            now,
                            sid,
                            format!("Space-{step}"),
                            "#6C8CFF",
                            None,
                            pid,
                            rank,
                        )
                    };
                    if let Ok(rec) = res {
                        space_pool.push(rec);
                    }
                }
                3 => {
                    // Delete a non-default space.
                    let sid = space_ids[1 + rng.usize(space_ids.len() - 1)];
                    if let Ok(rec) = delete_space(&mut author_states[d], &mut clocks[d], now, sid) {
                        space_pool.push(rec);
                    }
                }
                4 => {
                    // Create or update a folder (including potential concurrent parent cycles!).
                    let fid = folder_ids[rng.usize(folder_ids.len())];
                    let sid = space_ids[rng.usize(space_ids.len())];
                    let parent = if rng.usize(2) == 0 {
                        Some(folder_ids[rng.usize(folder_ids.len())].to_string())
                    } else {
                        None
                    };
                    let rank = ranks[rng.usize(ranks.len())];
                    let res = if author_states[d].folders.contains_key(fid) {
                        update_folder(
                            &mut author_states[d],
                            &mut clocks[d],
                            now,
                            fid,
                            sid,
                            format!("Folder-{step}"),
                            parent,
                            rank,
                        )
                    } else {
                        create_folder(
                            &mut author_states[d],
                            &mut clocks[d],
                            now,
                            fid,
                            sid,
                            format!("Folder-{step}"),
                            parent,
                            rank,
                        )
                    };
                    if let Ok(rec) = res {
                        folder_pool.push(rec);
                    }
                }
                5 => {
                    // Delete a folder.
                    let fid = folder_ids[rng.usize(folder_ids.len())];
                    if let Ok(rec) = delete_folder(&mut author_states[d], &mut clocks[d], now, fid)
                    {
                        folder_pool.push(rec);
                    }
                }
                6 => {
                    // Create a tab (or move if already exists).
                    let tid = &tab_ids[rng.usize(tab_ids.len())];
                    let sid = space_ids[rng.usize(space_ids.len())];
                    let section = match rng.usize(3) {
                        0 => SharedTabSection::Favorite,
                        1 => SharedTabSection::Pinned,
                        _ => SharedTabSection::Today,
                    };
                    let rank = ranks[rng.usize(ranks.len())];
                    let mut input = new_tab_input(
                        tid,
                        sid,
                        section,
                        rank,
                        &format!("https://site-{step}.example/p/{d}"),
                        &format!("Title {step}"),
                    );
                    input.profile_id = profile_ids[rng.usize(profile_ids.len())].to_string();
                    if section == SharedTabSection::Pinned && rng.usize(2) == 0 {
                        input.folder_id = Some(folder_ids[rng.usize(folder_ids.len())].to_string());
                    }
                    if let Ok(mut rec) =
                        create_tab(&mut author_states[d], &mut clocks[d], now, input)
                    {
                        if step % 5 == 0 {
                            rec.extra
                                .insert("v2Meta".into(), json!({ "n": step, "d": d }));
                            author_states[d]
                                .tabs
                                .insert(rec.tab_id.clone(), rec.clone());
                        }
                        tab_pool.push(rec);
                    }
                }
                7 => {
                    // Move an existing tab.
                    let tid = &tab_ids[rng.usize(tab_ids.len())];
                    let sid = space_ids[rng.usize(space_ids.len())];
                    let pid = profile_ids[rng.usize(profile_ids.len())];
                    let section = match rng.usize(3) {
                        0 => SharedTabSection::Favorite,
                        1 => SharedTabSection::Pinned,
                        _ => SharedTabSection::Today,
                    };
                    let fid = if section == SharedTabSection::Pinned && rng.usize(2) == 0 {
                        Some(folder_ids[rng.usize(folder_ids.len())].to_string())
                    } else {
                        None
                    };
                    let rank = ranks[rng.usize(ranks.len())];
                    if let Ok(rec) = move_tab(
                        &mut author_states[d],
                        &mut clocks[d],
                        now,
                        tid,
                        sid,
                        pid,
                        section,
                        fid,
                        rank,
                    ) {
                        tab_pool.push(rec);
                    }
                }
                8 => {
                    // Navigate an existing tab.
                    let tid = &tab_ids[rng.usize(tab_ids.len())];
                    let url = format!("https://nav-{step}.example/{d}");
                    let ps = if step % 3 == 0 {
                        Some(TabPageState {
                            scroll_x: 0.0,
                            scroll_y: (step as f64) * 10.0,
                            zoom: 1.0,
                            for_url: url.clone(),
                            extra: BTreeMap::new(),
                        })
                    } else {
                        None
                    };
                    if let Ok(rec) = navigate_tab(
                        &mut author_states[d],
                        &mut clocks[d],
                        now,
                        tid,
                        url,
                        format!("Nav {step}"),
                        None,
                        ps,
                    ) {
                        tab_pool.push(rec);
                    }
                }
                _ => {
                    // Close an existing tab.
                    let tid = &tab_ids[rng.usize(tab_ids.len())];
                    if let Ok(rec) = close_tab(&mut author_states[d], &mut clocks[d], now, tid) {
                        tab_pool.push(rec);
                    }
                }
            }

            // Periodically gossip a subset from another device to simulate partial sync interleaving.
            if step % 9 == 0 {
                let other = (d + 1) % 3;
                let partial = SharedSyncBatch {
                    profiles: author_states[other].profiles.values().cloned().collect(),
                    spaces: author_states[other].spaces.values().cloned().collect(),
                    folders: author_states[other].folders.values().cloned().collect(),
                    tabs: author_states[other].tabs.values().cloned().collect(),
                };
                merge_shared_batch(&mut author_states[d], Some(&mut clocks[d]), &partial, now);
            }
        }

        // Apply the exact same operation pool in 3 independent shuffled orders (with duplicates)
        // on 3 fresh replicas and verify bit-for-bit convergence.
        let mut replicas = [
            SharedBrowserState::default(),
            SharedBrowserState::default(),
            SharedBrowserState::default(),
        ];
        for (idx, replica) in replicas.iter_mut().enumerate() {
            let mut shuffler = Rng::new(
                seed.wrapping_mul(97)
                    .wrapping_add((idx as u64 + 1).wrapping_mul(1_000_003)),
            );
            let mut profiles = profile_pool.clone();
            let mut spaces = space_pool.clone();
            let mut folders = folder_pool.clone();
            let mut tabs = tab_pool.clone();
            // Duplicate a prefix to exercise idempotence alongside out-of-order delivery.
            if let Some(first) = tabs.first().cloned() {
                tabs.push(first);
            }
            shuffler.shuffle(&mut profiles);
            shuffler.shuffle(&mut spaces);
            shuffler.shuffle(&mut folders);
            shuffler.shuffle(&mut tabs);

            let batch = SharedSyncBatch {
                profiles,
                spaces,
                folders,
                tabs,
            };
            let stats = merge_shared_batch(replica, None, &batch, base_now);
            assert_eq!(stats.skipped(), 0, "seed {seed} replica {idx} had skips");
        }

        assert_eq!(replicas[0], replicas[1], "seed {seed}: r0 != r1");
        assert_eq!(replicas[1], replicas[2], "seed {seed}: r1 != r2");

        let json_0 = serde_json::to_string(&replicas[0]).unwrap();
        let json_1 = serde_json::to_string(&replicas[1]).unwrap();
        let json_2 = serde_json::to_string(&replicas[2]).unwrap();
        assert_eq!(json_0, json_1, "seed {seed}: JSON r0 != r1");
        assert_eq!(json_1, json_2, "seed {seed}: JSON r1 != r2");

        let view_0 = project_shared_browser(&replicas[0]);
        let view_1 = project_shared_browser(&replicas[1]);
        let view_2 = project_shared_browser(&replicas[2]);
        assert_eq!(view_0, view_1, "seed {seed}: projected view r0 != r1");
        assert_eq!(view_1, view_2, "seed {seed}: projected view r1 != r2");

        // Invariants on the converged projected view:
        assert!(view_0
            .profiles
            .iter()
            .any(|p| p.profile_id == DEFAULT_PROFILE_ID));
        assert!(view_0.spaces.iter().any(|s| s.space_id == DEFAULT_SPACE_ID));
        let fav_count = view_0
            .tabs
            .iter()
            .filter(|t| t.section == SharedTabSection::Favorite)
            .count();
        assert!(fav_count <= MAX_FAVORITES, "seed {seed}: favs={fav_count}");
        // Every projected folder parent chain must be strictly acyclic.
        let parent_map: BTreeMap<&str, Option<&str>> = view_0
            .folders
            .iter()
            .map(|f| (f.folder_id.as_str(), f.parent_id.as_deref()))
            .collect();
        for start in parent_map.keys() {
            let mut seen = BTreeSet::new();
            let mut cur = Some(*start);
            while let Some(id) = cur {
                assert!(
                    seen.insert(id),
                    "seed {seed}: cycle detected in projected folders at {id}"
                );
                cur = parent_map.get(id).copied().flatten();
            }
        }
    }
}

#[test]
fn first_sync_reconciles_profiles_then_spaces_preserves_profile_dirs_and_gates_tab_collapse_on_origin_machine(
) {
    let mut state = SharedBrowserState::default();
    let mut clock_a = HlcClock::new(DEV_A);
    let mut clock_b = HlcClock::new(DEV_B);

    // Remote machine A created profile "Work" (lower UUID) and space "Client" (lower UUID).
    create_profile(
        &mut state,
        &mut clock_a,
        1_000,
        "11111111-1111-5111-8111-111111111111",
        "Work",
        None,
        None,
        "V",
    )
    .unwrap();
    create_space(
        &mut state,
        &mut clock_a,
        1_000,
        "22222222-2222-5222-8222-222222222222",
        "Client",
        "#112233",
        None,
        "11111111-1111-5111-8111-111111111111",
        "V",
    )
    .unwrap();

    // Local machine B created " work " (higher UUID, with a local directory) and " client " (higher UUID).
    create_profile(
        &mut state,
        &mut clock_b,
        2_000,
        "99999999-9999-5999-8999-999999999999",
        "  work  ",
        None,
        None,
        "W",
    )
    .unwrap();
    create_space(
        &mut state,
        &mut clock_b,
        2_000,
        "88888888-8888-5888-8888-888888888888",
        " CLIENT ",
        "#445566",
        None,
        "99999999-9999-5999-8999-999999999999",
        "W",
    )
    .unwrap();
    create_folder(
        &mut state,
        &mut clock_b,
        2_000,
        "folder-b",
        "88888888-8888-5888-8888-888888888888",
        "Specs",
        None,
        "V",
    )
    .unwrap();

    // Two tabs with the SAME url, space (after space merge), section, and SAME originMachineId -> collapse!
    let mut tab_same_1 = new_tab_input(
        "tab-1000",
        "22222222-2222-5222-8222-222222222222",
        SharedTabSection::Today,
        "V",
        "https://docs.example/spec",
        "Spec",
    );
    tab_same_1.profile_id = "11111111-1111-5111-8111-111111111111".into();
    tab_same_1.origin_machine_id = "machine-a".into();
    create_tab(&mut state, &mut clock_a, 1_000, tab_same_1).unwrap();

    let mut tab_same_2 = new_tab_input(
        "tab-2000",
        "88888888-8888-5888-8888-888888888888",
        SharedTabSection::Today,
        "W",
        "https://docs.example/spec",
        "Spec copy",
    );
    tab_same_2.profile_id = "99999999-9999-5999-8999-999999999999".into();
    tab_same_2.origin_machine_id = "machine-a".into();
    create_tab(&mut state, &mut clock_b, 2_000, tab_same_2).unwrap();

    // A third tab with the SAME url, space, section, but DIFFERENT originMachineId -> MUST NOT collapse!
    let mut tab_other_machine = new_tab_input(
        "tab-3000",
        "88888888-8888-5888-8888-888888888888",
        SharedTabSection::Today,
        "X",
        "https://docs.example/spec",
        "Spec on B",
    );
    tab_other_machine.profile_id = "99999999-9999-5999-8999-999999999999".into();
    tab_other_machine.origin_machine_id = "machine-b".into();
    create_tab(&mut state, &mut clock_b, 2_000, tab_other_machine).unwrap();

    let mut local_profile_dirs = BTreeMap::from([(
        "99999999-9999-5999-8999-999999999999".to_string(),
        "work-legacy-dir".to_string(),
    )]);

    let res = reconcile_first_sync(&mut state, &mut local_profile_dirs, &mut clock_b, 3_000);
    assert!(res.changed);
    assert_eq!(
        res.profile_aliases
            .get("99999999-9999-5999-8999-999999999999")
            .map(String::as_str),
        Some("11111111-1111-5111-8111-111111111111")
    );
    assert_eq!(
        res.space_aliases
            .get("88888888-8888-5888-8888-888888888888")
            .map(String::as_str),
        Some("22222222-2222-5222-8222-222222222222")
    );
    // `profileDirs` keeps pointing the winning profileId at THIS machine's old directory.
    assert_eq!(
        local_profile_dirs
            .get("11111111-1111-5111-8111-111111111111")
            .map(String::as_str),
        Some("work-legacy-dir")
    );
    // Duplicate from same originMachineId collapsed to lowest tabId; tab from machine-b survived!
    assert_eq!(
        res.tab_aliases.get("tab-2000").map(String::as_str),
        Some("tab-1000")
    );
    assert!(!res.tab_aliases.contains_key("tab-3000"));

    let projected = project_shared_browser(&state);
    assert!(projected
        .profiles
        .iter()
        .any(|p| p.profile_id == "11111111-1111-5111-8111-111111111111"));
    assert!(!projected
        .profiles
        .iter()
        .any(|p| p.profile_id == "99999999-9999-5999-8999-999999999999"));
    assert_eq!(
        projected
            .folders
            .iter()
            .find(|f| f.folder_id == "folder-b")
            .map(|f| f.space_id.as_str()),
        Some("22222222-2222-5222-8222-222222222222")
    );
    let live_tab_ids: Vec<&str> = projected.tabs.iter().map(|t| t.tab_id.as_str()).collect();
    assert_eq!(live_tab_ids, vec!["tab-1000", "tab-3000"]);
    assert!(projected
        .tabs
        .iter()
        .all(|t| t.profile_id == "11111111-1111-5111-8111-111111111111"));
}

#[test]
fn first_sync_never_merges_two_profiles_with_local_directories_on_same_machine() {
    let mut state = SharedBrowserState::default();
    let mut clock = HlcClock::new(DEV_A);
    create_profile(
        &mut state, &mut clock, 1_000, "p-1", "Work", None, None, "V",
    )
    .unwrap();
    create_profile(
        &mut state, &mut clock, 1_000, "p-2", " work ", None, None, "W",
    )
    .unwrap();

    let mut local_dirs = BTreeMap::from([
        ("p-1".to_string(), "work".to_string()),
        ("p-2".to_string(), "work-2".to_string()),
    ]);

    let res = reconcile_first_sync(&mut state, &mut local_dirs, &mut clock, 2_000);
    assert!(res.changed);
    assert!(res.profile_aliases.is_empty());
    assert_eq!(
        res.disambiguated_profiles.get("p-2").map(String::as_str),
        Some("work 2")
    );
    assert!(!state.profiles["p-1"].is_deleted());
    assert!(!state.profiles["p-2"].is_deleted());
    assert_eq!(state.profiles["p-1"].name, "Work");
    assert_eq!(state.profiles["p-2"].name, "work 2");
    assert_eq!(local_dirs.get("p-1").map(String::as_str), Some("work"));
    assert_eq!(local_dirs.get("p-2").map(String::as_str), Some("work-2"));
}
