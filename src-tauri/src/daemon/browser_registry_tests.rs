use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use ferryx_browser::browser::sync::hlc::HlcStamp;
use ferryx_browser::browser::sync::model::{
    SharedBrowserState, SharedSyncBatch, SharedTabRecord, SharedTabSection, DEFAULT_PROFILE_ID,
    DEFAULT_SPACE_ID, PRIVATE_PROFILE_ID, SHARED_TOMBSTONE_TTL_MS,
};
use ferryx_browser::browser::sync::shared_merge::ProjectedBrowserView;
use tokio::sync::broadcast;

use super::*;
use crate::daemon::protocol::{
    AppSeenState, BrowserRegistryOp, BrowserRegistryPageState, BrowserRegistryTabSection,
    DaemonRemoteEvent, ImportFolderInput, ImportProfileInput, ImportSpaceInput, ImportTabInput,
    InstanceOwner, InstanceState, OptionalPatch, TabInstance, BROWSER_REGISTRY_PRIVATE_TAB_CODE,
    BROWSER_REGISTRY_PROTECTED_RECORD_CODE, BROWSER_REGISTRY_TAB_CLOSED_CODE,
    BROWSER_REGISTRY_UNSAFE_URL_CODE, DAEMON_EVENT_BROWSER_REGISTRY_CHANGED,
};

fn test_service(
    data_dir: &Path,
    device_id: Option<&str>,
) -> (
    BrowserRegistryService,
    broadcast::Receiver<DaemonRemoteEvent>,
) {
    let (tx, rx) = broadcast::channel::<DaemonRemoteEvent>(64);
    let svc = BrowserRegistryService::with_broadcast(
        data_dir.to_path_buf(),
        device_id.map(str::to_string),
        tx,
    );
    (svc, rx)
}

fn decode_projected(snapshot: &BrowserRegistrySnapshot) -> ProjectedBrowserView {
    let val = snapshot
        .projected
        .clone()
        .expect("snapshot should include projected view");
    serde_json::from_value(val).expect("projected view should deserialize")
}

fn decode_raw_state(snapshot: &BrowserRegistrySnapshot) -> SharedBrowserState {
    let val = snapshot
        .raw_state
        .clone()
        .expect("snapshot should include rawState");
    serde_json::from_value(val).expect("rawState should deserialize")
}

#[tokio::test]
async fn round_trip_profiles_spaces_folders_and_tabs_with_since_and_events() {
    let dir = tempfile::tempdir().unwrap();
    let (svc, mut events) = test_service(dir.path(), Some("dev-a"));

    // Initial get returns revision 0 and default projected profile + space.
    let initial = svc.get(None).await.unwrap();
    assert_eq!(initial.revision, 0);
    assert!(!initial.unchanged);
    assert_eq!(initial.app_seen, AppSeenState::None);
    let proj0 = decode_projected(&initial);
    assert_eq!(proj0.profiles.len(), 1);
    assert_eq!(proj0.profiles[0].profile_id, DEFAULT_PROFILE_ID);
    assert_eq!(proj0.spaces.len(), 1);
    assert_eq!(proj0.spaces[0].space_id, DEFAULT_SPACE_ID);

    // `since == Some(0)` returns unchanged without payload.
    let unchanged = svc.get(Some(0)).await.unwrap();
    assert_eq!(unchanged.revision, 0);
    assert!(unchanged.unchanged);
    assert!(unchanged.projected.is_none());
    assert!(unchanged.raw_state.is_none());

    // Empty apply is a no-op and emits no event.
    let noop = svc.apply_at(Vec::new(), Some(0), 1_000).await.unwrap();
    assert_eq!(noop.revision, 0);
    assert_eq!(noop.applied_count, 0);
    assert!(!noop.rebased);
    assert!(events.try_recv().is_err());

    // Create profile, space, folder, and tab in one atomic apply.
    let res1 = svc
        .apply_at(
            vec![
                BrowserRegistryOp::CreateProfile {
                    profile_id: Some("prof-work".into()),
                    name: "Work".into(),
                    color: Some("#112233".into()),
                    icon: Some("briefcase".into()),
                    rank: None,
                },
                BrowserRegistryOp::CreateSpace {
                    space_id: Some("space-work".into()),
                    name: "Engineering".into(),
                    color: "#224466".into(),
                    icon: Some("code".into()),
                    profile_id: Some("prof-work".into()),
                    rank: None,
                },
                BrowserRegistryOp::CreateFolder {
                    folder_id: Some("folder-docs".into()),
                    space_id: "space-work".into(),
                    name: "Docs".into(),
                    parent_id: None,
                    rank: None,
                },
                BrowserRegistryOp::OpenTab {
                    tab_id: Some("tab-1".into()),
                    space_id: Some("space-work".into()),
                    profile_id: Some("prof-work".into()),
                    section: BrowserRegistryTabSection::Pinned,
                    folder_id: Some("folder-docs".into()),
                    rank: None,
                    url: "https://example.com/start".into(),
                    title: "Start".into(),
                    favicon_url: Some("https://example.com/favicon.ico".into()),
                    engine_hint: Some("chromium".into()),
                    origin_machine_id: None,
                    origin_workspace_key: Some("ws-1".into()),
                    page_state: None,
                    is_private: false,
                },
            ],
            Some(0),
            1_000,
        )
        .await
        .unwrap();
    assert_eq!(res1.revision, 1);
    assert!(!res1.rebased);
    assert_eq!(res1.applied_count, 4);
    assert_eq!(
        res1.created_ids,
        vec!["prof-work", "space-work", "folder-docs", "tab-1"]
    );
    let ev1 = events.try_recv().expect("browserRegistryChanged event");
    assert_eq!(ev1.event, DAEMON_EVENT_BROWSER_REGISTRY_CHANGED);
    assert_eq!(ev1.payload["revision"], 1);

    // Rename profile, space, folder; move + navigate + update page state on tab-1.
    let res2 = svc
        .apply_at(
            vec![
                BrowserRegistryOp::RenameProfile {
                    profile_id: "prof-work".into(),
                    name: Some("Work Renamed".into()),
                    color: OptionalPatch::Clear,
                    icon: OptionalPatch::Keep,
                    rank: None,
                },
                BrowserRegistryOp::RenameSpace {
                    space_id: "space-work".into(),
                    name: Some("Platform".into()),
                    color: None,
                    icon: OptionalPatch::Set("terminal".into()),
                    profile_id: None,
                    rank: None,
                },
                BrowserRegistryOp::RenameFolder {
                    folder_id: "folder-docs".into(),
                    name: Some("Runbooks".into()),
                    space_id: None,
                    parent_id: OptionalPatch::Keep,
                    rank: None,
                },
                BrowserRegistryOp::MoveTab {
                    tab_id: "tab-1".into(),
                    space_id: None,
                    profile_id: None,
                    section: Some(BrowserRegistryTabSection::Favorite),
                    folder_id: OptionalPatch::Clear,
                    rank: None,
                },
                BrowserRegistryOp::NavigateTab {
                    tab_id: "tab-1".into(),
                    url: "https://example.com/next".into(),
                    title: Some("Next Page".into()),
                    favicon_url: OptionalPatch::Keep,
                    page_state: OptionalPatch::Keep,
                    engine_hint: OptionalPatch::Keep,
                },
                BrowserRegistryOp::UpdateTabPageState {
                    tab_id: "tab-1".into(),
                    page_state: Some(BrowserRegistryPageState {
                        scroll_x: 0.0,
                        scroll_y: 420.0,
                        zoom: 1.25,
                        for_url: "https://example.com/next".into(),
                        extra: BTreeMap::new(),
                    }),
                },
            ],
            Some(1),
            2_000,
        )
        .await
        .unwrap();
    assert_eq!(res2.revision, 2);
    assert!(!res2.rebased);
    let ev2 = events.try_recv().expect("rev 2 event");
    assert_eq!(ev2.payload["revision"], 2);

    let proj2 = decode_projected(&res2.snapshot);
    let prof = proj2
        .profiles
        .iter()
        .find(|p| p.profile_id == "prof-work")
        .unwrap();
    assert_eq!(prof.name, "Work Renamed");
    assert_eq!(prof.color, None);
    assert_eq!(prof.icon.as_deref(), Some("briefcase"));

    let space = proj2
        .spaces
        .iter()
        .find(|s| s.space_id == "space-work")
        .unwrap();
    assert_eq!(space.name, "Platform");
    assert_eq!(space.icon.as_deref(), Some("terminal"));

    let folder = proj2
        .folders
        .iter()
        .find(|f| f.folder_id == "folder-docs")
        .unwrap();
    assert_eq!(folder.name, "Runbooks");

    let tab = proj2.tabs.iter().find(|t| t.tab_id == "tab-1").unwrap();
    assert_eq!(tab.section, SharedTabSection::Favorite);
    assert_eq!(tab.folder_id, None);
    assert_eq!(tab.url, "https://example.com/next");
    assert_eq!(tab.title, "Next Page");
    assert_eq!(tab.page_state.as_ref().map(|p| p.scroll_y), Some(420.0));
    assert_eq!(tab.page_state.as_ref().map(|p| p.zoom), Some(1.25));

    // Protected default space and default profile cannot be deleted (and emit no event).
    let err_space = svc
        .apply_at(
            vec![BrowserRegistryOp::DeleteSpace {
                space_id: DEFAULT_SPACE_ID.into(),
            }],
            Some(2),
            3_000,
        )
        .await
        .unwrap_err();
    assert_eq!(err_space.code(), BROWSER_REGISTRY_PROTECTED_RECORD_CODE);
    let err_profile = svc
        .apply_at(
            vec![BrowserRegistryOp::DeleteProfile {
                profile_id: DEFAULT_PROFILE_ID.into(),
            }],
            Some(2),
            3_000,
        )
        .await
        .unwrap_err();
    assert_eq!(err_profile.code(), BROWSER_REGISTRY_PROTECTED_RECORD_CODE);
    assert!(events.try_recv().is_err());

    // Delete folder, space, profile, and close tab.
    let res3 = svc
        .apply_at(
            vec![
                BrowserRegistryOp::CloseTab {
                    tab_id: "tab-1".into(),
                },
                BrowserRegistryOp::DeleteFolder {
                    folder_id: "folder-docs".into(),
                },
                BrowserRegistryOp::DeleteSpace {
                    space_id: "space-work".into(),
                },
                BrowserRegistryOp::DeleteProfile {
                    profile_id: "prof-work".into(),
                },
            ],
            Some(2),
            4_000,
        )
        .await
        .unwrap();
    assert_eq!(res3.revision, 3);
    let ev3 = events.try_recv().expect("rev 3 event");
    assert_eq!(ev3.payload["revision"], 3);

    let proj3 = decode_projected(&res3.snapshot);
    assert!(proj3.tabs.is_empty());
    assert!(proj3.folders.is_empty());
    assert_eq!(proj3.spaces.len(), 1);
    assert_eq!(proj3.spaces[0].space_id, DEFAULT_SPACE_ID);
    assert_eq!(proj3.profiles.len(), 1);
    assert_eq!(proj3.profiles[0].profile_id, DEFAULT_PROFILE_ID);

    // Get with older `since: Some(1)` returns full updated snapshot at rev 3.
    let caught_up = svc.get(Some(1)).await.unwrap();
    assert_eq!(caught_up.revision, 3);
    assert!(!caught_up.unchanged);
    assert!(caught_up.projected.is_some());
}

#[tokio::test]
async fn stale_base_revision_rebases_concurrent_move_navigate_and_deleted_space() {
    let dir = tempfile::tempdir().unwrap();
    let (svc, mut events) = test_service(dir.path(), Some("dev-rebase"));

    // Setup at revision 1: space-a + tab-1.
    let r1 = svc
        .apply_at(
            vec![
                BrowserRegistryOp::CreateSpace {
                    space_id: Some("space-a".into()),
                    name: "Work".into(),
                    color: "#335577".into(),
                    icon: None,
                    profile_id: None,
                    rank: None,
                },
                BrowserRegistryOp::OpenTab {
                    tab_id: Some("tab-1".into()),
                    space_id: Some(DEFAULT_SPACE_ID.into()),
                    profile_id: None,
                    section: BrowserRegistryTabSection::Today,
                    folder_id: None,
                    rank: None,
                    url: "https://example.com/initial".into(),
                    title: "Initial".into(),
                    favicon_url: None,
                    engine_hint: None,
                    origin_machine_id: None,
                    origin_workspace_key: None,
                    page_state: None,
                    is_private: false,
                },
            ],
            Some(0),
            1_000,
        )
        .await
        .unwrap();
    assert_eq!(r1.revision, 1);
    let _ = events.try_recv();

    // Client A moves tab-1 to space-a + Pinned based on rev 1 -> commits rev 2.
    let r2 = svc
        .apply_at(
            vec![BrowserRegistryOp::MoveTab {
                tab_id: "tab-1".into(),
                space_id: Some("space-a".into()),
                profile_id: None,
                section: Some(BrowserRegistryTabSection::Pinned),
                folder_id: OptionalPatch::Keep,
                rank: None,
            }],
            Some(1),
            1_100,
        )
        .await
        .unwrap();
    assert_eq!(r2.revision, 2);
    assert!(!r2.rebased);
    let _ = events.try_recv();

    // Client B navigates tab-1 with stale baseRevision = 1 -> rebased onto rev 2 -> rev 3.
    let r3 = svc
        .apply_at(
            vec![BrowserRegistryOp::NavigateTab {
                tab_id: "tab-1".into(),
                url: "https://example.com/rebased".into(),
                title: Some("Rebased".into()),
                favicon_url: OptionalPatch::Keep,
                page_state: OptionalPatch::Keep,
                engine_hint: OptionalPatch::Keep,
            }],
            Some(1),
            1_200,
        )
        .await
        .unwrap();
    assert_eq!(r3.revision, 3);
    assert!(r3.rebased);
    let ev3 = events.try_recv().expect("rev 3 changed event");
    assert_eq!(ev3.payload["revision"], 3);

    // Both Client A's placement AND Client B's content survived!
    let proj3 = decode_projected(&r3.snapshot);
    let tab1 = proj3.tabs.iter().find(|t| t.tab_id == "tab-1").unwrap();
    assert_eq!(tab1.space_id, "space-a");
    assert_eq!(tab1.section, SharedTabSection::Pinned);
    assert_eq!(tab1.url, "https://example.com/rebased");
    assert_eq!(tab1.title, "Rebased");

    // Now delete space-a at rev 4, then Client C opens a tab targeting space-a with stale baseRevision = 3.
    let r4 = svc
        .apply_at(
            vec![BrowserRegistryOp::DeleteSpace {
                space_id: "space-a".into(),
            }],
            Some(3),
            1_300,
        )
        .await
        .unwrap();
    assert_eq!(r4.revision, 4);
    let _ = events.try_recv();

    let r5 = svc
        .apply_at(
            vec![BrowserRegistryOp::OpenTab {
                tab_id: Some("tab-2".into()),
                space_id: Some("space-a".into()),
                profile_id: None,
                section: BrowserRegistryTabSection::Today,
                folder_id: None,
                rank: None,
                url: "https://example.com/fallback".into(),
                title: "Fallback".into(),
                favicon_url: None,
                engine_hint: None,
                origin_machine_id: None,
                origin_workspace_key: None,
                page_state: None,
                is_private: false,
            }],
            Some(3),
            1_400,
        )
        .await
        .unwrap();
    assert_eq!(r5.revision, 5);
    assert!(r5.rebased);
    let proj5 = decode_projected(&r5.snapshot);
    let tab2 = proj5.tabs.iter().find(|t| t.tab_id == "tab-2").unwrap();
    assert_eq!(
        tab2.space_id, DEFAULT_SPACE_ID,
        "stale open targeting deleted space must rebase to first remaining live space"
    );
}

#[tokio::test]
async fn closed_tab_rejects_all_mutations_with_tab_closed_and_rolls_back_atomically() {
    let dir = tempfile::tempdir().unwrap();
    let (svc, mut events) = test_service(dir.path(), Some("dev-closed"));

    svc.apply_at(
        vec![BrowserRegistryOp::OpenTab {
            tab_id: Some("tab-x".into()),
            space_id: None,
            profile_id: None,
            section: BrowserRegistryTabSection::Today,
            folder_id: None,
            rank: None,
            url: "https://example.com/x".into(),
            title: "X".into(),
            favicon_url: None,
            engine_hint: None,
            origin_machine_id: None,
            origin_workspace_key: None,
            page_state: None,
            is_private: false,
        }],
        Some(0),
        1_000,
    )
    .await
    .unwrap();
    let _ = events.try_recv();

    // Attach a desktop instance, then close the tab -> instance is cleaned up too.
    svc.upsert_instance(TabInstance {
        tab_id: "tab-x".into(),
        browser_id: "b-x".into(),
        owner: InstanceOwner::Desktop,
        state: InstanceState::Live,
        is_agent_tab: false,
        profile_id: Some(DEFAULT_PROFILE_ID.into()),
        url: None,
        title: None,
        updated_at: 1_050,
    })
    .await
    .unwrap();
    let _ = events.try_recv();

    let closed = svc
        .apply_at(
            vec![BrowserRegistryOp::CloseTab {
                tab_id: "tab-x".into(),
            }],
            Some(2),
            1_100,
        )
        .await
        .unwrap();
    assert_eq!(closed.revision, 3);
    assert!(closed.snapshot.instances.is_empty());
    let _ = events.try_recv();

    // Every subsequent op targeting tab-x must fail with TAB_CLOSED, even with stale baseRevision.
    let failing_ops = vec![
        BrowserRegistryOp::MoveTab {
            tab_id: "tab-x".into(),
            space_id: None,
            profile_id: None,
            section: Some(BrowserRegistryTabSection::Pinned),
            folder_id: OptionalPatch::Keep,
            rank: None,
        },
        BrowserRegistryOp::NavigateTab {
            tab_id: "tab-x".into(),
            url: "https://example.com/y".into(),
            title: None,
            favicon_url: OptionalPatch::Keep,
            page_state: OptionalPatch::Keep,
            engine_hint: OptionalPatch::Keep,
        },
        BrowserRegistryOp::UpdateTabPageState {
            tab_id: "tab-x".into(),
            page_state: None,
        },
        BrowserRegistryOp::CloseTab {
            tab_id: "tab-x".into(),
        },
        BrowserRegistryOp::OpenTab {
            tab_id: Some("tab-x".into()),
            space_id: None,
            profile_id: None,
            section: BrowserRegistryTabSection::Today,
            folder_id: None,
            rank: None,
            url: "https://example.com/reopen".into(),
            title: "Reopen".into(),
            favicon_url: None,
            engine_hint: None,
            origin_machine_id: None,
            origin_workspace_key: None,
            page_state: None,
            is_private: false,
        },
    ];

    for op in failing_ops {
        // Pair each failing op with a valid space creation to verify full batch rollback.
        let err = svc
            .apply_at(
                vec![
                    BrowserRegistryOp::CreateSpace {
                        space_id: Some("should-rollback".into()),
                        name: "Rollback".into(),
                        color: "#000000".into(),
                        icon: None,
                        profile_id: None,
                        rank: None,
                    },
                    op,
                ],
                Some(1),
                1_200,
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), BROWSER_REGISTRY_TAB_CLOSED_CODE);
        assert!(events.try_recv().is_err(), "rejected op must emit no event");
    }

    let snap = svc.get(None).await.unwrap();
    assert_eq!(snap.revision, 3);
    assert!(
        !decode_raw_state(&snap).spaces.contains_key("should-rollback"),
        "failed batch must roll back cleanly"
    );
}

#[tokio::test]
async fn private_tabs_unsafe_urls_and_cookies_are_never_stored() {
    let dir = tempfile::tempdir().unwrap();
    let (svc, mut events) = test_service(dir.path(), Some("dev-priv"));

    // 1. is_private = true rejected.
    let err = svc
        .apply(
            vec![BrowserRegistryOp::OpenTab {
                tab_id: Some("priv-1".into()),
                space_id: None,
                profile_id: None,
                section: BrowserRegistryTabSection::Today,
                folder_id: None,
                rank: None,
                url: "https://secret.example".into(),
                title: "Secret".into(),
                favicon_url: None,
                engine_hint: None,
                origin_machine_id: None,
                origin_workspace_key: None,
                page_state: None,
                is_private: true,
            }],
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), BROWSER_REGISTRY_PRIVATE_TAB_CODE);

    // 2. profile_id = "private" rejected on OpenTab, CreateProfile, CreateSpace, UpsertInstance, SetProfileDir.
    for op in [
        BrowserRegistryOp::OpenTab {
            tab_id: Some("priv-2".into()),
            space_id: None,
            profile_id: Some(PRIVATE_PROFILE_ID.into()),
            section: BrowserRegistryTabSection::Today,
            folder_id: None,
            rank: None,
            url: "https://example.com".into(),
            title: "Priv".into(),
            favicon_url: None,
            engine_hint: None,
            origin_machine_id: None,
            origin_workspace_key: None,
            page_state: None,
            is_private: false,
        },
        BrowserRegistryOp::CreateProfile {
            profile_id: Some("PRIVATE".into()),
            name: "Private".into(),
            color: None,
            icon: None,
            rank: None,
        },
        BrowserRegistryOp::CreateSpace {
            space_id: Some("space-priv".into()),
            name: "Priv Space".into(),
            color: "#111111".into(),
            icon: None,
            profile_id: Some(PRIVATE_PROFILE_ID.into()),
            rank: None,
        },
        BrowserRegistryOp::UpsertInstance {
            tab_id: "priv-inst".into(),
            browser_id: "b-priv".into(),
            owner: InstanceOwner::Desktop,
            state: InstanceState::Live,
            is_agent_tab: false,
            profile_id: Some(PRIVATE_PROFILE_ID.into()),
            url: Some("https://secret.example".into()),
            title: None,
        },
        BrowserRegistryOp::SetProfileDir {
            profile_id: PRIVATE_PROFILE_ID.into(),
            dir_id: "dir-priv".into(),
        },
    ] {
        let err = svc.apply(vec![op], None).await.unwrap_err();
        assert_eq!(err.code(), BROWSER_REGISTRY_PRIVATE_TAB_CODE);
    }

    // 3. Unsafe URLs (file://, javascript:, data:) rejected on OpenTab.
    for bad_url in [
        "file:///etc/passwd",
        "javascript:alert(1)",
        "data:text/html,<h1>hi</h1>",
    ] {
        let err = svc
            .apply(
                vec![BrowserRegistryOp::OpenTab {
                    tab_id: None,
                    space_id: None,
                    profile_id: None,
                    section: BrowserRegistryTabSection::Today,
                    folder_id: None,
                    rank: None,
                    url: bad_url.into(),
                    title: "Bad".into(),
                    favicon_url: None,
                    engine_hint: None,
                    origin_machine_id: None,
                    origin_workspace_key: None,
                    page_state: None,
                    is_private: false,
                }],
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), BROWSER_REGISTRY_UNSAFE_URL_CODE);
    }

    assert!(events.try_recv().is_err());
    assert_eq!(svc.revision().await.unwrap(), 0);

    // 4. Verify SQLite schema has zero cookie tables or columns.
    svc.close_for_handover().await;
    let conn = rusqlite::Connection::open(svc.db_path()).unwrap();
    let mut stmt = conn
        .prepare("SELECT name, sql FROM sqlite_master WHERE type = 'table'")
        .unwrap();
    let tables: Vec<(String, String)> = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(!tables.is_empty());
    for (name, sql) in tables {
        assert!(
            !name.to_ascii_lowercase().contains("cookie"),
            "registry.sqlite must never have a cookie table: {name}"
        );
        assert!(
            !sql.to_ascii_lowercase().contains("cookie"),
            "registry.sqlite must never have a cookie column: {sql}"
        );
    }
}

#[tokio::test]
async fn agent_tab_lives_in_agents_group_until_keep_agent_tab_promotes_it() {
    let dir = tempfile::tempdir().unwrap();
    let (svc, mut events) = test_service(dir.path(), Some("dev-agent"));

    // Agent opens a headless browser tab -> stored only in `instances` with is_agent_tab = true.
    let res1 = svc
        .apply_at(
            vec![BrowserRegistryOp::UpsertInstance {
                tab_id: "agent-tab-1".into(),
                browser_id: "headless-b1".into(),
                owner: InstanceOwner::Headless,
                state: InstanceState::Live,
                is_agent_tab: true,
                profile_id: Some(DEFAULT_PROFILE_ID.into()),
                url: Some("https://docs.rs/rusqlite".into()),
                title: Some("rusqlite docs".into()),
            }],
            Some(0),
            1_000,
        )
        .await
        .unwrap();
    assert_eq!(res1.revision, 1);
    let _ = events.try_recv();

    // Verify it appears in instances and agent_tabs ("Agents" group), NOT in shared_tabs!
    assert_eq!(res1.snapshot.instances.len(), 1);
    assert_eq!(res1.snapshot.agent_tabs.len(), 1);
    assert_eq!(res1.snapshot.agent_tabs[0].tab_id, "agent-tab-1");
    assert_eq!(res1.snapshot.agent_tabs[0].owner, InstanceOwner::Headless);
    assert!(decode_raw_state(&res1.snapshot).tabs.is_empty());
    assert!(decode_projected(&res1.snapshot).tabs.is_empty());
    assert_eq!(svc.list_agent_tabs().await.unwrap().len(), 1);

    // Owner keeps the agent tab -> promoted into shared_tabs, removed from agent_tabs,
    // while keeping its live headless instance bound to the tab.
    let res2 = svc
        .apply_at(
            vec![BrowserRegistryOp::KeepAgentTab {
                tab_id: "agent-tab-1".into(),
                new_tab_id: None,
                space_id: Some(DEFAULT_SPACE_ID.into()),
                profile_id: None,
                section: BrowserRegistryTabSection::Today,
                folder_id: None,
                rank: None,
                origin_machine_id: None,
                origin_workspace_key: Some("ws-agent".into()),
            }],
            Some(1),
            2_000,
        )
        .await
        .unwrap();
    assert_eq!(res2.revision, 2);
    assert_eq!(res2.created_ids, vec!["agent-tab-1"]);
    let ev2 = events.try_recv().expect("keep promotion event");
    assert_eq!(ev2.payload["revision"], 2);

    assert!(res2.snapshot.agent_tabs.is_empty());
    assert_eq!(res2.snapshot.instances.len(), 1);
    assert!(!res2.snapshot.instances[0].is_agent_tab);
    assert_eq!(res2.snapshot.instances[0].browser_id, "headless-b1");

    let proj2 = decode_projected(&res2.snapshot);
    assert_eq!(proj2.tabs.len(), 1);
    assert_eq!(proj2.tabs[0].tab_id, "agent-tab-1");
    assert_eq!(proj2.tabs[0].url, "https://docs.rs/rusqlite");
    assert_eq!(proj2.tabs[0].title, "rusqlite docs");
}

#[tokio::test]
async fn profile_dirs_app_seen_and_idempotent_import_snapshot_persist() {
    let dir = tempfile::tempdir().unwrap();
    let (svc, mut events) = test_service(dir.path(), Some("dev-local"));

    assert_eq!(svc.app_seen().await.unwrap(), AppSeenState::None);
    assert_eq!(svc.profile_dir_for("work").await.unwrap(), None);

    svc.set_profile_dir("work", "profile-dir-uuid-1")
        .await
        .unwrap();
    let _ = events.try_recv();
    svc.set_app_seen(AppSeenState::Old).await.unwrap();
    let _ = events.try_recv();
    svc.set_app_seen(AppSeenState::Aware).await.unwrap();
    let _ = events.try_recv();

    assert_eq!(
        svc.profile_dir_for("work").await.unwrap().as_deref(),
        Some("profile-dir-uuid-1")
    );
    assert_eq!(svc.app_seen().await.unwrap(), AppSeenState::Aware);

    // One-time idempotent ImportSnapshot skips private/unsafe tabs and deduplicates on replay.
    let import_op = BrowserRegistryOp::ImportSnapshot {
        import_key: "legacy-localstorage-v1".into(),
        profiles: vec![
            ImportProfileInput {
                profile_id: "work".into(),
                name: "Work".into(),
                color: None,
                icon: None,
                rank: None,
            },
            ImportProfileInput {
                profile_id: PRIVATE_PROFILE_ID.into(),
                name: "Private".into(),
                color: None,
                icon: None,
                rank: None,
            },
        ],
        spaces: vec![ImportSpaceInput {
            space_id: "space-imported".into(),
            name: "Imported".into(),
            color: "#336699".into(),
            icon: None,
            profile_id: Some("work".into()),
            rank: None,
        }],
        folders: vec![ImportFolderInput {
            folder_id: "folder-imported".into(),
            space_id: "space-imported".into(),
            name: "Saved".into(),
            parent_id: None,
            rank: None,
        }],
        tabs: vec![
            ImportTabInput {
                tab_id: Some("tab-good".into()),
                space_id: Some("space-imported".into()),
                profile_id: Some("work".into()),
                section: BrowserRegistryTabSection::Pinned,
                folder_id: Some("folder-imported".into()),
                rank: None,
                url: "https://ferryx.app".into(),
                title: "Ferryx".into(),
                favicon_url: None,
                engine_hint: None,
                origin_machine_id: None,
                origin_workspace_key: None,
                page_state: None,
                is_private: false,
            },
            ImportTabInput {
                tab_id: Some("tab-priv".into()),
                space_id: Some("space-imported".into()),
                profile_id: Some("work".into()),
                section: BrowserRegistryTabSection::Today,
                folder_id: None,
                rank: None,
                url: "https://secret.example".into(),
                title: "Secret".into(),
                favicon_url: None,
                engine_hint: None,
                origin_machine_id: None,
                origin_workspace_key: None,
                page_state: None,
                is_private: true,
            },
            ImportTabInput {
                tab_id: Some("tab-file".into()),
                space_id: Some("space-imported".into()),
                profile_id: Some("work".into()),
                section: BrowserRegistryTabSection::Today,
                folder_id: None,
                rank: None,
                url: "file:///tmp/local.html".into(),
                title: "Local".into(),
                favicon_url: None,
                engine_hint: None,
                origin_machine_id: None,
                origin_workspace_key: None,
                page_state: None,
                is_private: false,
            },
        ],
        profile_dirs: BTreeMap::from([
            ("default".into(), "dir-default".into()),
            (PRIVATE_PROFILE_ID.into(), "dir-private-ignored".into()),
        ]),
        app_seen: Some(AppSeenState::Aware),
    };

    let first_import = svc
        .apply_at(vec![import_op.clone()], None, 5_000)
        .await
        .unwrap();
    let rev_after_first = first_import.revision;
    let proj = decode_projected(&first_import.snapshot);
    assert_eq!(proj.tabs.len(), 1);
    assert_eq!(proj.tabs[0].tab_id, "tab-good");
    assert!(!first_import
        .snapshot
        .profile_dirs
        .contains_key(PRIVATE_PROFILE_ID));
    assert_eq!(
        first_import
            .snapshot
            .profile_dirs
            .get("default")
            .map(String::as_str),
        Some("dir-default")
    );
    let _ = events.try_recv();

    // Replay with the same import_key is an idempotent no-op.
    let second_import = svc.apply_at(vec![import_op], None, 6_000).await.unwrap();
    assert_eq!(second_import.revision, rev_after_first);
    assert_eq!(second_import.applied_count, 0);
    assert!(events.try_recv().is_err());

    // Close and reopen: device-only state persists cleanly.
    svc.close_for_handover().await;
    let (svc2, _events2) = test_service(dir.path(), None);
    let reopened = svc2.get(None).await.unwrap();
    assert_eq!(reopened.revision, rev_after_first);
    assert_eq!(reopened.app_seen, AppSeenState::Aware);
    assert_eq!(
        reopened.profile_dirs.get("work").map(String::as_str),
        Some("profile-dir-uuid-1")
    );
    assert_eq!(
        reopened.profile_dirs.get("default").map(String::as_str),
        Some("dir-default")
    );
}

#[tokio::test]
async fn handover_lock_blocks_successor_until_predecessor_releases_and_preserves_state() {
    let dir = tempfile::tempdir().unwrap();
    let (pred, _pred_events) = test_service(dir.path(), Some("dev-handover"));

    // Predecessor opens and mutates registry.
    pred.open_for_serving(false).await.unwrap();
    assert!(pred.is_open());
    assert!(pred.is_available());

    let applied = pred
        .apply_at(
            vec![
                BrowserRegistryOp::OpenTab {
                    tab_id: Some("tab-survive".into()),
                    space_id: None,
                    profile_id: None,
                    section: BrowserRegistryTabSection::Pinned,
                    folder_id: None,
                    rank: None,
                    url: "https://example.com/survive".into(),
                    title: "Survive".into(),
                    favicon_url: None,
                    engine_hint: None,
                    origin_machine_id: None,
                    origin_workspace_key: None,
                    page_state: None,
                    is_private: false,
                },
                BrowserRegistryOp::SetProfileDir {
                    profile_id: DEFAULT_PROFILE_ID.into(),
                    dir_id: "dir-main".into(),
                },
                BrowserRegistryOp::SetAppSeen {
                    state: AppSeenState::Aware,
                },
            ],
            Some(0),
            10_000,
        )
        .await
        .unwrap();
    assert_eq!(applied.revision, 1);

    // Successor cannot open while predecessor holds `registry.lock`.
    let (succ_refused, _) = test_service(dir.path(), None);
    let err_now = succ_refused.try_open_now().await.unwrap_err();
    assert_eq!(err_now, BrowserRegistryError::LockHeld);
    assert!(!succ_refused.is_available());

    let err_short = succ_refused
        .open_with_wait(Duration::from_millis(60))
        .await
        .unwrap_err();
    assert_eq!(err_short, BrowserRegistryError::LockHeld);

    // Concurrent handover: successor awaits lock release while predecessor closes for handover.
    let (succ_raw, _) = test_service(dir.path(), None);
    let succ = Arc::new(succ_raw);
    let pred = Arc::new(pred);
    let barrier = Arc::new(tokio::sync::Barrier::new(2));

    let succ_task = {
        let succ = Arc::clone(&succ);
        let barrier = Arc::clone(&barrier);
        tokio::spawn(async move {
            barrier.wait().await;
            succ.open_with_wait(Duration::from_secs(5)).await
        })
    };
    let pred_task = {
        let pred = Arc::clone(&pred);
        let barrier = Arc::clone(&barrier);
        tokio::spawn(async move {
            barrier.wait().await;
            pred.close_for_handover().await;
        })
    };

    pred_task.await.unwrap();
    succ_task.await.unwrap().expect("successor acquires lock after predecessor closes");

    // Predecessor is now closed and unavailable; successor owns the exact same revision & state.
    assert!(!pred.is_available());
    assert!(!pred.is_open());
    assert_eq!(
        pred.get(None).await.unwrap_err().code(),
        BROWSER_REGISTRY_UNAVAILABLE_CODE
    );

    assert!(succ.is_available());
    assert!(succ.is_open());
    let snap = succ.get(None).await.unwrap();
    assert_eq!(snap.revision, 1);
    assert_eq!(snap.app_seen, AppSeenState::Aware);
    assert_eq!(
        snap.profile_dirs.get(DEFAULT_PROFILE_ID).map(String::as_str),
        Some("dir-main")
    );
    let proj = decode_projected(&snap);
    assert_eq!(proj.tabs.len(), 1);
    assert_eq!(proj.tabs[0].tab_id, "tab-survive");
    assert_eq!(succ.device_id().await.unwrap(), "dev-handover");

    // After successor closes, predecessor can reopen on abort path.
    succ.close_for_handover().await;
    pred.reopen_after_abort().await.unwrap();
    assert!(pred.is_available());
    assert!(pred.is_open());
    assert_eq!(pred.revision().await.unwrap(), 1);
}

#[tokio::test]
async fn merge_remote_batch_changes_since_prune_and_meta_helpers_work() {
    let dir = tempfile::tempdir().unwrap();
    let (svc, mut events) = test_service(dir.path(), Some("dev-local"));

    // Arbitrary sync metadata keys persist cleanly.
    assert_eq!(svc.get_meta("sync_cursor").await.unwrap(), None);
    svc.set_meta("sync_cursor", "42").await.unwrap();
    assert_eq!(
        svc.get_meta("sync_cursor").await.unwrap().as_deref(),
        Some("42")
    );
    svc.delete_meta("sync_cursor").await.unwrap();
    assert_eq!(svc.get_meta("sync_cursor").await.unwrap(), None);

    // Remote batch containing one valid tab and one rejected private tab.
    let remote_tab = SharedTabRecord {
        tab_id: "remote-tab-1".into(),
        space_id: DEFAULT_SPACE_ID.into(),
        profile_id: DEFAULT_PROFILE_ID.into(),
        section: SharedTabSection::Today,
        folder_id: None,
        rank: "V".into(),
        url: "https://remote.example".into(),
        title: "Remote".into(),
        favicon_url: None,
        engine_hint: None,
        origin_machine_id: "dev-remote".into(),
        origin_workspace_key: None,
        created_at: 1_000,
        placement_stamp: HlcStamp::new(1_000, 1, "dev-remote"),
        content_stamp: HlcStamp::new(1_000, 1, "dev-remote"),
        closed_stamp: None,
        page_state: None,
        extra: BTreeMap::new(),
    };
    let mut private_tab = remote_tab.clone();
    private_tab.tab_id = "remote-priv".into();
    private_tab.profile_id = PRIVATE_PROFILE_ID.into();

    let (rev, stats) = svc
        .merge_remote_batch(
            &SharedSyncBatch {
                tabs: vec![remote_tab, private_tab],
                ..Default::default()
            },
            2_000,
        )
        .await
        .unwrap();
    assert_eq!(rev, 1);
    assert_eq!(stats.applied_tabs, 1);
    assert_eq!(stats.skipped_private, 1);
    let ev = events.try_recv().expect("merge event");
    assert_eq!(ev.payload["revision"], 1);

    let (latest_rev, delta) = svc.changes_since(0).await.unwrap();
    assert_eq!(latest_rev, 1);
    assert_eq!(delta.tabs.len(), 1);
    assert_eq!(delta.tabs[0].tab_id, "remote-tab-1");
    let (_, empty_delta) = svc.changes_since(1).await.unwrap();
    assert!(empty_delta.is_empty());

    // Close and prune after 180d + 1ms TTL.
    svc.apply_at(
        vec![BrowserRegistryOp::CloseTab {
            tab_id: "remote-tab-1".into(),
        }],
        Some(1),
        3_000,
    )
    .await
    .unwrap();
    let _ = events.try_recv();

    let (rev_pruned, pruned) = svc
        .prune_expired_tombstones(3_000 + SHARED_TOMBSTONE_TTL_MS + 1)
        .await
        .unwrap();
    assert_eq!(pruned, 1);
    assert_eq!(rev_pruned, 3);
    let (_, raw_after, _) = svc.read_shared_state().await.unwrap();
    assert!(raw_after.tabs.is_empty());

    // Stale offline reconciliation (>180d) drops unedited records missing from full pull.
    let mut remote_full = SharedBrowserState::default();
    let fresh_remote = SharedTabRecord {
        tab_id: "remote-tab-2".into(),
        space_id: DEFAULT_SPACE_ID.into(),
        profile_id: DEFAULT_PROFILE_ID.into(),
        section: SharedTabSection::Today,
        folder_id: None,
        rank: "V".into(),
        url: "https://remote.example/2".into(),
        title: "Remote 2".into(),
        favicon_url: None,
        engine_hint: None,
        origin_machine_id: "dev-remote".into(),
        origin_workspace_key: None,
        created_at: 4_000,
        placement_stamp: HlcStamp::new(4_000, 1, "dev-remote"),
        content_stamp: HlcStamp::new(4_000, 1, "dev-remote"),
        closed_stamp: None,
        page_state: None,
        extra: BTreeMap::new(),
    };
    remote_full
        .tabs
        .insert(fresh_remote.tab_id.clone(), fresh_remote);
    let (rev_reconciled, outbound, recon_stats) = svc
        .reconcile_stale_offline_pull(&remote_full, 1_000, 10_000 + SHARED_TOMBSTONE_TTL_MS)
        .await
        .unwrap();
    assert_eq!(rev_reconciled, 4);
    assert_eq!(recon_stats.applied_tabs, 1);
    assert!(outbound.is_empty());
    let (_, raw_reconciled, _) = svc.read_shared_state().await.unwrap();
    assert!(raw_reconciled.tabs.contains_key("remote-tab-2"));
}

#[cfg(unix)]
#[tokio::test]
async fn daemon_two_local_clients_concurrent_apply_rebase_tab_closed_and_events() {
    use crate::daemon::client::DaemonClient;
    use crate::daemon::protocol::BROWSER_REGISTRY_CAPABILITY;
    use crate::daemon::server::DaemonServer;
    use ferryx_foundation::ipc_error::IpcErrorCode;
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::Builder::new()
        .prefix("fx-breg")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let data_dir = root.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let socket = root.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();

    let server = Arc::new(DaemonServer::new_with_paths(
        Some(data_dir.join("config.json")),
        Some(data_dir.join("auth.json")),
    ));
    let serving = Arc::clone(&server);
    let accept_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let serving = Arc::clone(&serving);
            tokio::spawn(async move { serving.handle_client(stream).await });
        }
    });

    let client_a = DaemonClient::new_with_socket(socket.clone());
    let client_b = DaemonClient::new_with_socket(socket);

    assert!(client_a
        .supports_capability(BROWSER_REGISTRY_CAPABILITY)
        .await
        .unwrap());

    // Subscribe to daemon remote events before applying ops.
    let mut remote_events = client_a.subscribe_remote_events().await.unwrap();

    // Client A opens tab-1 at rev 1.
    let a1 = client_a
        .browser_registry_apply(
            vec![BrowserRegistryOp::OpenTab {
                tab_id: Some("tab-1".into()),
                space_id: None,
                profile_id: None,
                section: BrowserRegistryTabSection::Today,
                folder_id: None,
                rank: None,
                url: "https://example.com/1".into(),
                title: "One".into(),
                favicon_url: None,
                engine_hint: None,
                origin_machine_id: None,
                origin_workspace_key: None,
                page_state: None,
                is_private: false,
            }],
            Some(0),
        )
        .await
        .unwrap();
    assert_eq!(a1.revision, 1);
    assert!(!a1.rebased);

    // Client B also based on rev 0 opens tab-2 -> rebased onto rev 1 -> rev 2.
    let b1 = client_b
        .browser_registry_apply(
            vec![BrowserRegistryOp::OpenTab {
                tab_id: Some("tab-2".into()),
                space_id: None,
                profile_id: None,
                section: BrowserRegistryTabSection::Today,
                folder_id: None,
                rank: None,
                url: "https://example.com/2".into(),
                title: "Two".into(),
                favicon_url: None,
                engine_hint: None,
                origin_machine_id: None,
                origin_workspace_key: None,
                page_state: None,
                is_private: false,
            }],
            Some(0),
        )
        .await
        .unwrap();
    assert_eq!(b1.revision, 2);
    assert!(b1.rebased);

    // Both clients observe revision 2 with both tabs.
    let snap_a = client_a.browser_registry_get(None).await.unwrap();
    let snap_b = client_b.browser_registry_get(None).await.unwrap();
    assert_eq!(snap_a.revision, 2);
    assert_eq!(snap_b.revision, 2);
    assert_eq!(decode_projected(&snap_a).tabs.len(), 2);
    assert_eq!(decode_projected(&snap_b).tabs.len(), 2);

    // Client A closes tab-1 -> rev 3; Client B tries to navigate tab-1 with stale baseRevision=2 -> TAB_CLOSED!
    let closed = client_a
        .browser_registry_apply(
            vec![BrowserRegistryOp::CloseTab {
                tab_id: "tab-1".into(),
            }],
            Some(2),
        )
        .await
        .unwrap();
    assert_eq!(closed.revision, 3);

    let err = client_b
        .browser_registry_apply(
            vec![BrowserRegistryOp::NavigateTab {
                tab_id: "tab-1".into(),
                url: "https://example.com/too-late".into(),
                title: None,
                favicon_url: OptionalPatch::Keep,
                page_state: OptionalPatch::Keep,
                engine_hint: OptionalPatch::Keep,
            }],
            Some(2),
        )
        .await
        .unwrap_err();
    assert_eq!(
        err.code,
        IpcErrorCode::Custom(BROWSER_REGISTRY_TAB_CLOSED_CODE.to_string())
    );

    // Verify browserRegistryChanged events arrived over SubscribeRemoteEvents with revisions 1, 2, 3.
    let mut seen_revs = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while seen_revs.len() < 3 {
            let ev = remote_events.recv().await.expect("event stream open");
            if ev.event == DAEMON_EVENT_BROWSER_REGISTRY_CHANGED {
                seen_revs.push(ev.payload["revision"].as_u64().unwrap());
            }
        }
    })
    .await
    .expect("browserRegistryChanged events received");
    assert_eq!(seen_revs, vec![1, 2, 3]);

    accept_task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn older_client_and_older_daemon_without_browser_registry_v1_stay_compatible() {
    use crate::daemon::client::DaemonClient;
    use crate::daemon::protocol::{
        DaemonRequest, DaemonResponse, BROWSER_REGISTRY_CAPABILITY, DAEMON_PROTOCOL_VERSION,
        HANDSHAKE_FULL_CAPABILITIES_V1,
    };
    use crate::daemon::server::DaemonServer;
    use ferryx_foundation::ipc_error::IpcErrorCode;
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let root = tempfile::Builder::new()
        .prefix("fx-breg-old")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();

    // 1. An older client that ignores browserRegistryV1 talks to the new DaemonServer cleanly.
    let new_socket = root.path().join("new.sock");
    let new_listener = tokio::net::UnixListener::bind(&new_socket).unwrap();
    let server = Arc::new(DaemonServer::new());
    let serving = Arc::clone(&server);
    let new_task = tokio::spawn(async move {
        if let Ok((stream, _)) = new_listener.accept().await {
            serving.handle_client(stream).await;
        }
    });

    let stream = tokio::net::UnixStream::connect(&new_socket).await.unwrap();
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    write_half
        .write_all(
            format!(
                "{{\"type\":\"handshake\",\"version\":{}}}\n",
                DAEMON_PROTOCOL_VERSION
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let hs: DaemonResponse = serde_json::from_str(line.trim()).unwrap();
    assert!(matches!(
        hs,
        DaemonResponse::HandshakeOk {
            version: DAEMON_PROTOCOL_VERSION,
            ref capabilities,
            ..
        } if capabilities.iter().any(|c| c == BROWSER_REGISTRY_CAPABILITY)
    ));
    write_half.write_all(b"{\"type\":\"ping\"}\n").await.unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap();
    assert!(matches!(
        serde_json::from_str::<DaemonResponse>(line.trim()).unwrap(),
        DaemonResponse::Pong
    ));
    drop(write_half);
    new_task.await.unwrap();

    // 2. New DaemonClient talking to an older daemon without browserRegistryV1 refuses locally
    //    with DaemonUpgradeRequired without ever sending an unrecognized request.
    let old_socket = root.path().join("old.sock");
    let old_listener = tokio::net::UnixListener::bind(&old_socket).unwrap();
    let saw_registry_req = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let saw_flag = Arc::clone(&saw_registry_req);
    let old_task = tokio::spawn(async move {
        if let Ok((stream, _)) = old_listener.accept().await {
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut buf = String::new();
            while reader.read_line(&mut buf).await.unwrap_or(0) > 0 {
                let req: DaemonRequest = serde_json::from_str(buf.trim()).unwrap();
                buf.clear();
                let resp = match req {
                    DaemonRequest::Handshake { .. } => DaemonResponse::HandshakeOk {
                        version: DAEMON_PROTOCOL_VERSION,
                        pid: std::process::id(),
                        epoch: 1,
                        binary_path: None,
                        binary_mtime_ms: None,
                        daemon_version: None,
                        capabilities: vec![HANDSHAKE_FULL_CAPABILITIES_V1.to_string()],
                        admission_time_unix_ms: None,
                    },
                    DaemonRequest::BrowserRegistryGet { .. }
                    | DaemonRequest::BrowserRegistryApply { .. } => {
                        saw_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                        DaemonResponse::Error {
                            message: "Malformed request".into(),
                            code: None,
                            details: None,
                        }
                    }
                    _ => DaemonResponse::Pong,
                };
                let mut out = serde_json::to_string(&resp).unwrap();
                out.push('\n');
                let _ = write_half.write_all(out.as_bytes()).await;
            }
        }
    });

    let client = DaemonClient::new_with_socket(old_socket);
    let get_err = client.browser_registry_get(None).await.unwrap_err();
    assert_eq!(get_err.code, IpcErrorCode::DaemonUpgradeRequired);
    let apply_err = client
        .browser_registry_apply(Vec::new(), None)
        .await
        .unwrap_err();
    assert_eq!(apply_err.code, IpcErrorCode::DaemonUpgradeRequired);
    assert!(
        !saw_registry_req.load(std::sync::atomic::Ordering::SeqCst),
        "client must negotiate browserRegistryV1 before sending requests to an older daemon"
    );
    drop(client);
    old_task.await.unwrap();
}

#[tokio::test]
async fn first_sync_reconciles_once_and_import_numbers_local_duplicate_profile_dirs() {
    use ferryx_browser::browser::sync::model::{SharedProfileRecord, SharedSpaceRecord};

    let dir = tempfile::tempdir().unwrap();
    let (svc, _events) = test_service(dir.path(), Some("dev-local"));

    // Import two local profiles that BOTH have directories and share a case-insensitive name,
    // plus one single-dir profile "Client" and space "Team".
    let imported = svc
        .apply_at(
            vec![BrowserRegistryOp::ImportSnapshot {
                import_key: "first-import".into(),
                profiles: vec![
                    ImportProfileInput {
                        profile_id: "p-local-a".into(),
                        name: "Work".into(),
                        color: None,
                        icon: None,
                        rank: None,
                    },
                    ImportProfileInput {
                        profile_id: "p-local-b".into(),
                        name: "  work ".into(),
                        color: None,
                        icon: None,
                        rank: None,
                    },
                    ImportProfileInput {
                        profile_id: "p-local-z".into(),
                        name: "Client".into(),
                        color: None,
                        icon: None,
                        rank: None,
                    },
                ],
                spaces: vec![ImportSpaceInput {
                    space_id: "s-local-z".into(),
                    name: "Team".into(),
                    color: "#336699".into(),
                    icon: None,
                    profile_id: Some("p-local-z".into()),
                    rank: None,
                }],
                folders: Vec::new(),
                tabs: Vec::new(),
                profile_dirs: BTreeMap::from([
                    ("p-local-a".into(), "work-dir-a".into()),
                    ("p-local-b".into(), "work-dir-b".into()),
                    ("p-local-z".into(), "client-dir".into()),
                ]),
                app_seen: Some(AppSeenState::Aware),
            }],
            None,
            1_000,
        )
        .await
        .unwrap();

    // Local duplicate profile names with directories on this machine are numbered before push.
    let proj_after_import = decode_projected(&imported.snapshot);
    let work_a = proj_after_import
        .profiles
        .iter()
        .find(|p| p.profile_id == "p-local-a")
        .unwrap();
    let work_b = proj_after_import
        .profiles
        .iter()
        .find(|p| p.profile_id == "p-local-b")
        .unwrap();
    assert_eq!(work_a.name, "Work");
    assert_eq!(work_b.name, "work 2");

    // First sync pulls remote "client" (lower UUID) and remote "team" (lower UUID).
    let remote_batch = SharedSyncBatch {
        profiles: vec![SharedProfileRecord {
            profile_id: "p-aaa-remote".into(),
            name: " client ".into(),
            color: None,
            icon: None,
            rank: "V".into(),
            created_at: 500,
            updated_stamp: HlcStamp::new(500, 1, "dev-remote"),
            deleted_stamp: None,
            extra: BTreeMap::new(),
        }],
        spaces: vec![SharedSpaceRecord {
            space_id: "s-aaa-remote".into(),
            name: " TEAM ".into(),
            color: "#112233".into(),
            icon: None,
            profile_id: "p-aaa-remote".into(),
            rank: "V".into(),
            created_at: 500,
            updated_stamp: HlcStamp::new(500, 1, "dev-remote"),
            deleted_stamp: None,
            extra: BTreeMap::new(),
        }],
        folders: Vec::new(),
        tabs: Vec::new(),
    };
    let _ = svc.merge_remote_batch(&remote_batch, 2_000).await.unwrap();

    let snap = svc.get(None).await.unwrap();
    let proj = decode_projected(&snap);
    assert!(proj.profiles.iter().any(|p| p.profile_id == "p-aaa-remote"));
    assert!(!proj.profiles.iter().any(|p| p.profile_id == "p-local-z"));
    // profileDirs keeps pointing the winning profileId at THIS machine's existing directory.
    assert_eq!(
        snap.profile_dirs.get("p-aaa-remote").map(String::as_str),
        Some("client-dir")
    );
    assert!(proj.spaces.iter().any(|s| s.space_id == "s-aaa-remote"));
    assert!(!proj.spaces.iter().any(|s| s.space_id == "s-local-z"));

    // Subsequent sync MUST NOT merge newly created spaces that share a name.
    let second_batch = SharedSyncBatch {
        profiles: Vec::new(),
        spaces: vec![SharedSpaceRecord {
            space_id: "s-later-same-name".into(),
            name: "Team".into(),
            color: "#778899".into(),
            icon: None,
            profile_id: DEFAULT_PROFILE_ID.into(),
            rank: "W".into(),
            created_at: 3_000,
            updated_stamp: HlcStamp::new(3_000, 1, "dev-remote"),
            deleted_stamp: None,
            extra: BTreeMap::new(),
        }],
        folders: Vec::new(),
        tabs: Vec::new(),
    };
    let _ = svc.merge_remote_batch(&second_batch, 3_500).await.unwrap();
    let proj_after_second = decode_projected(&svc.get(None).await.unwrap());
    assert!(proj_after_second
        .spaces
        .iter()
        .any(|s| s.space_id == "s-aaa-remote"));
    assert!(proj_after_second
        .spaces
        .iter()
        .any(|s| s.space_id == "s-later-same-name"));
}
