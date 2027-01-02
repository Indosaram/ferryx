use std::collections::BTreeMap;
use std::sync::atomic::AtomicU64;

use ferryx_agent_control_proto::LaunchMcpServer;

use super::*;
use crate::daemon::protocol::{AgentProviderSession, AgentProviderSessionKey};
use crate::terminal::launch_startup::AgentCapabilityEntry;

const DAY_MS: u64 = 24 * 60 * 60 * 1000;

/// A worker's profile: a role conversation resumes only through the hub (see
/// [`a_role_conversation_resumes_only_with_the_hubs_guard`]).
fn profile() -> LaunchProfile {
    LaunchProfile {
        role: LaunchRole::Worker,
        instructions_file: None,
        mcp_servers: vec![LaunchMcpServer {
            name: "core".into(),
            command: "core-mcp".into(),
            args: vec!["--token=argument-secret".into()],
            env: BTreeMap::from([("CORE_TOKEN".into(), "server-secret".into())]),
        }],
        permission: None,
        env: BTreeMap::from([("MODE".into(), "env-secret".into())]),
        hub_env: Default::default(),
        vault: true,
    }
}

fn record() -> AgentLaunchCapabilityRecord {
    AgentLaunchCapabilityRecord {
        per_launch_mcp: AgentCapabilityEntry {
            supported: true,
            argv: vec!["--mcp-config".into()],
        },
        ..Default::default()
    }
}

fn resume(agent: &str, profile: Option<LaunchProfile>) -> TerminalStartup {
    TerminalStartup::AgentResume {
        agent_type: agent.into(),
        provider_session: AgentProviderSession {
            launcher: None,
            key: AgentProviderSessionKey::SessionId,
            id: "conversation-1".into(),
            transcript_path: None,
        },
        profile,
    }
}

fn store(dir: &tempfile::TempDir) -> LaunchProfileStore {
    LaunchProfileStore::beside(&dir.path().join("remote_sessions.json"))
}

fn launch(store: &LaunchProfileStore) -> PreparedLaunch {
    store
        .prepare("claude", profile(), Some(&record()))
        .expect("launch")
}

fn looked_up(store: &LaunchProfileStore, agent: &str) -> Option<LaunchProfile> {
    store.effective(Some(&resume(agent, None))).expect("lookup")
}

#[test]
fn a_resume_gets_the_same_profile_and_argv_after_the_session_ended() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = store(&dir);
    let first = launch(&store);
    let launch_flag = first.args[0].clone();
    let stored = first.commit(None).expect("commit");
    store
        .bind(&stored.record, "claude", "conversation-1")
        .expect("bind");
    store.end(&stored.record, None);

    let resumed = looked_up(&store, "claude").expect("stored profile");

    assert_eq!(resumed, profile());
    let again = store
        .prepare("claude", resumed, Some(&record()))
        .expect("resume");
    assert_eq!(again.args[0], launch_flag);
    assert_eq!(again.args.len(), 2);
}

#[test]
fn a_role_conversation_resumes_only_with_the_hubs_guard() {
    for role in [LaunchRole::Supervisor, LaunchRole::Channel, LaunchRole::Job] {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(&dir);
        let started = LaunchProfile { role, ..profile() };
        let stored = store
            .prepare("claude", started.clone(), Some(&record()))
            .expect("launch")
            .commit(None)
            .expect("commit");
        store
            .bind(&stored.record, "claude", "conversation-1")
            .expect("bind");
        store.end(&stored.record, None);

        // The owner's app, a phone or a restored layout: no profile, so no guard and no memory.
        let refusal = store
            .effective(Some(&resume("claude", None)))
            .expect_err("never resumed unguarded");
        assert_eq!(
            refusal.code,
            IpcErrorCode::Custom(LAUNCH_PROFILE_HUB_ONLY.into()),
            "{role:?}"
        );
        // The same profile without the hub's variables is refused just the same.
        assert!(store
            .effective(Some(&resume("claude", Some(started.clone()))))
            .is_err());

        // The hub's resume brings its new guard and the pane's own memory.
        let hub_env = ferryx_agent_control_proto::HubPaneEnv {
            path_prefix: Some("/hub/command-guards".into()),
            guard_run: Some("pane-0123abcd".into()),
            memory_home: Some("/hub/agent-memory/sessions/0123".into()),
            ..Default::default()
        };
        let resumed = store
            .effective(Some(&resume(
                "claude",
                Some(LaunchProfile {
                    hub_env: hub_env.clone(),
                    ..started.clone()
                }),
            )))
            .expect("the hub resumes it")
            .expect("its profile");
        assert_eq!(resumed.hub_env, hub_env);
        assert_eq!(resumed.role, role);
    }
}

#[test]
fn a_hub_guarded_worker_conversation_never_resumes_unguarded() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = store(&dir);
    let hub_env = ferryx_agent_control_proto::HubPaneEnv {
        path_prefix: Some("/hub/command-guards".into()),
        guard_run: Some("worker-guard-1".into()),
        ..Default::default()
    };
    let started = LaunchProfile {
        role: LaunchRole::Worker,
        hub_env: hub_env.clone(),
        ..profile()
    };
    let stored = store
        .prepare("claude", started, Some(&record()))
        .expect("launch")
        .commit(None)
        .expect("commit");
    store
        .bind(&stored.record, "claude", "worker-conv-1")
        .expect("bind");
    store.end(&stored.record, None);

    // Continuity or any non-hub caller resuming without a fresh guard is refused.
    let refusal = store
        .effective(Some(&resume("claude", None)))
        .expect_err("guarded worker never resumes unguarded");
    assert_eq!(
        refusal.code,
        IpcErrorCode::Custom(LAUNCH_PROFILE_HUB_ONLY.into())
    );

    // A hub resume bringing a fresh guard is accepted.
    let resumed = store
        .effective(Some(&resume(
            "claude",
            Some(LaunchProfile {
                role: LaunchRole::Worker,
                hub_env: hub_env.clone(),
                ..profile()
            }),
        )))
        .expect("hub resumes guarded worker")
        .expect("its profile");
    assert_eq!(resumed.hub_env, hub_env);
}

#[test]
fn profile_values_reach_the_pane_only_through_private_files() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = store(&dir);
    let prepared = launch(&store);
    assert!(!prepared.env.contains_key("MODE"));
    assert!(!prepared
        .env
        .values()
        .any(|value| value.contains("env-secret")));
    let file = PathBuf::from(prepared.env.get("MODE_FILE").expect("a file for MODE"));
    assert_eq!(std::fs::read_to_string(&file).expect("value"), "env-secret");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&file)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0, "only the owner may read it");
    }
}

#[test]
fn a_resume_never_takes_another_profile_and_never_resumes_read_only() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = store(&dir);
    let stored = launch(&store).commit(None).expect("commit");
    store
        .bind(&stored.record, "claude", "conversation-1")
        .expect("bind");
    // The same profile again is fine; any other, a vault turned back on included, is refused.
    assert_eq!(
        store
            .effective(Some(&resume("claude", Some(profile()))))
            .expect("same profile"),
        Some(profile())
    );
    let mut other = profile();
    other.vault = false;
    assert!(store
        .effective(Some(&resume("claude", Some(other))))
        .is_err());

    let read_only = LaunchProfile {
        mcp_servers: Vec::new(),
        permission: Some(LaunchPermission::ReadOnly),
        ..profile()
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let store = self::store(&dir);
    let can_read_only = AgentLaunchCapabilityRecord {
        read_only: AgentCapabilityEntry {
            supported: true,
            argv: vec!["--permission-mode".into(), "plan".into()],
        },
        ..record()
    };
    let stored = store
        .prepare("claude", read_only, Some(&can_read_only))
        .expect("read-only launch")
        .commit(None)
        .expect("commit");
    store
        .bind(&stored.record, "claude", "conversation-1")
        .expect("bind");
    assert!(store.effective(Some(&resume("claude", None))).is_err());
    // Read-only with MCP tools is refused before anything is written.
    let with_tools = LaunchProfile {
        permission: Some(LaunchPermission::ReadOnly),
        ..profile()
    };
    assert!(store
        .prepare("claude", with_tools, Some(&can_read_only))
        .is_err());
}

#[test]
fn an_alias_or_command_name_reads_the_record_of_its_agent() {
    for (written, read) in [
        ("maho", "mhc"),
        ("mhc", "maho"),
        ("omo", "mhc"),
        ("pi", "senpi"),
        ("senpi", "pi"),
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(&dir);
        let stored = launch(&store).commit(None).expect("commit");
        store
            .bind(&stored.record, written, "conversation-1")
            .expect("bind");

        assert_eq!(
            looked_up(&store, read),
            Some(profile()),
            "{written} then {read}"
        );
    }
}

#[test]
fn secret_files_are_private_and_removed_when_the_session_ends() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = store(&dir);
    let prepared = launch(&store);
    let mcp = PathBuf::from(&prepared.args[1]);
    assert!(std::fs::read_to_string(&mcp)
        .expect("mcp config")
        .contains("server-secret"));
    assert!(!prepared.args.iter().any(|arg| arg.contains("secret")));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode =
            |path: &Path| std::fs::metadata(path).expect("mode").permissions().mode() & 0o777;
        assert_eq!(mode(&mcp), 0o600);
        let session = mcp.parent().expect("session dir");
        let sessions = session.parent().expect("sessions dir");
        assert_eq!(mode(session), 0o700);
        assert_eq!(mode(sessions), 0o700);
        assert_eq!(mode(sessions.parent().expect("root")), 0o700);
    }
    let stored = prepared.commit(None).expect("commit");
    let metadata = serde_json::to_string(&stored).expect("metadata");
    assert!(!metadata.contains("secret"), "{metadata}");
    let logged = format!("{:?}", profile());
    assert!(!logged.contains("secret"), "{logged}");

    store.end(&stored.record, None);

    assert!(!mcp.parent().expect("session dir").exists());
}

#[test]
fn the_sweep_removes_only_sessions_whose_marked_process_is_gone() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = store(&dir);
    let prepared = launch(&store);
    let session = store.session_dir(&prepared.record);
    // A crash: nothing removes the files of a spawn that never committed.
    std::mem::forget(prepared);

    store.sweep();
    assert!(
        session.exists(),
        "a spawn in progress in a live daemon stays"
    );

    store
        .write(
            &session.join("process.json"),
            &(std::process::id(), Some(0_u64)),
        )
        .expect("a marker of an earlier process with this pid");
    store.sweep();
    assert!(!session.exists());
}

#[test]
fn a_marker_that_cannot_be_written_refuses_the_launch() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = store(&dir);
    std::fs::create_dir_all(&store.root).expect("root");
    std::fs::write(store.root.join("sessions"), b"not a directory").expect("blocker");

    let refused = store.prepare("claude", profile(), Some(&record()));

    assert!(refused.is_err());
}

#[test]
fn unused_records_become_redacted_tombstones_that_refuse_resume() {
    let dir = tempfile::tempdir().expect("tempdir");
    let now = Arc::new(AtomicU64::new(DAY_MS));
    let clock = Arc::clone(&now);
    let store = store(&dir).with_clock(Arc::new(move || clock.load(Ordering::SeqCst)));
    let stored = launch(&store).commit(None).expect("commit");
    store
        .bind(&stored.record, "claude", "conversation-1")
        .expect("bind");

    // A running pane keeps its record however old it is.
    now.store(100 * DAY_MS, Ordering::SeqCst);
    store.retire_unused();
    assert_eq!(looked_up(&store, "claude"), Some(profile()));

    // Its end counts as a use.
    store.end(&stored.record, None);
    now.store(129 * DAY_MS, Ordering::SeqCst);
    store.retire_unused();
    assert_eq!(looked_up(&store, "claude"), Some(profile()));

    now.store(130 * DAY_MS, Ordering::SeqCst);
    store.retire_unused();

    let refusal = store
        .effective(Some(&resume("claude", None)))
        .expect_err("an expired profile is never dropped");
    assert_eq!(
        refusal.code,
        IpcErrorCode::Custom(LAUNCH_PROFILE_EXPIRED.into())
    );
    let file = store
        .conversations()
        .join(conversation_file("claude", "conversation-1"));
    let text = std::fs::read_to_string(file).expect("tombstone");
    assert!(!text.contains("secret"), "{text}");
}

#[test]
fn an_unreadable_record_refuses_the_resume() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = store(&dir);
    std::fs::create_dir_all(store.conversations()).expect("conversations");
    std::fs::write(
        store
            .conversations()
            .join(conversation_file("claude", "conversation-1")),
        b"{",
    )
    .expect("corrupt record");

    assert!(store.effective(Some(&resume("claude", None))).is_err());
}

#[test]
fn an_agent_without_a_record_is_refused_and_leaves_no_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = store(&dir);

    let refusal = store.prepare("claude", profile(), None).map(|_| ());

    assert_eq!(
        refusal.expect_err("refused").code,
        IpcErrorCode::Custom(AGENT_LAUNCH_UNSUPPORTED.into())
    );
    assert!(!store.root.exists());
}

#[test]
fn an_abandoned_launch_removes_its_files_and_channel_panes_get_no_vault() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = store(&dir);
    let mut channel = profile();
    channel.role = LaunchRole::Channel;
    let prepared = store
        .prepare("claude", channel, Some(&record()))
        .expect("launch");
    let mcp = PathBuf::from(&prepared.args[1]);
    assert!(!prepared.vault_allowed());

    drop(prepared);

    assert!(!mcp.exists());
}

#[test]
fn stored_startups_and_old_json_carry_no_secret_and_no_new_key() {
    let redacted = redacted_startup(Some(resume("claude", Some(profile())))).expect("startup");
    assert!(!serde_json::to_string(&redacted)
        .expect("json")
        .contains("secret"));
    let old = serde_json::json!({
        "kind": "agentLaunch",
        "command": "claude",
        "args": [],
    });
    let decoded: TerminalStartup = serde_json::from_value(old.clone()).expect("old startup");
    assert_eq!(requested_profile(Some(&decoded)), None);
    assert_eq!(serde_json::to_value(&decoded).expect("json"), old);
}

#[test]
fn leftover_temporary_files_are_removed_once_stale() {
    let dir = tempfile::tempdir().expect("tempdir");
    let now = Arc::new(AtomicU64::new(system_clock()));
    let clock = Arc::clone(&now);
    let store = store(&dir).with_clock(Arc::new(move || clock.load(Ordering::SeqCst)));
    std::fs::create_dir_all(store.conversations()).expect("conversations");
    let leftover = store.conversations().join("record.tmp.0f");
    std::fs::write(&leftover, b"server-secret").expect("leftover");

    store.retire_unused();
    assert!(leftover.exists(), "a writer may still be using it");

    now.fetch_add(10 * 60 * 1000, Ordering::SeqCst);
    store.retire_unused();
    assert!(!leftover.exists());
}

#[test]
fn a_barred_pane_stays_barred_for_another_store_until_its_process_is_gone() {
    let dir = tempfile::tempdir().expect("tempdir");
    let first = store(&dir);
    first.bar("pane", std::process::id()).expect("bar");

    // A successor daemon reads the same directory.
    let successor = store(&dir);
    assert!(successor.is_barred("pane"));
    assert_eq!(successor.barred_pids().expect("pids"), [std::process::id()]);
    successor.sweep();
    assert!(successor.is_barred("pane"));

    successor
        .write(
            &successor.barred_file("pane"),
            &(std::process::id(), Some(0_u64)),
        )
        .expect("an earlier process with this pid");
    successor.sweep();
    assert!(!successor.is_barred("pane"));
}

#[test]
fn an_inherited_bar_needs_no_capability_record_and_survives_resume() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = store(&dir);
    let prepared = store
        .prepare("claude", vault_off(), None)
        .expect("nothing to translate");
    assert!(prepared.args.is_empty());
    let stored = prepared.commit(None).expect("commit");
    store
        .bind(&stored.record, "claude", "conversation-1")
        .expect("bind");
    store.end(&stored.record, None);

    assert_eq!(looked_up(&store, "claude"), Some(vault_off()));
}

/// A handover keeps every record of a pane - its launch profile, its vault bar, its queued
/// messages and its typed turns - in the data directory the successor opens, written before the
/// handover begins. So a handover that dies at any point after these writes loses none of them,
/// and one that dies before them aborts with the old daemon still holding everything: there is
/// no half-moved state to roll back.
#[test]
fn a_handover_that_fails_midway_leaves_every_pane_record_for_the_successor() {
    use ferryx_agent_control::send_queue::SendQueueStore;
    use ferryx_agent_control::turn_result::{TurnRecord, TurnResultStore};
    use ferryx_agent_control::{ScheduledSendPayload, SendMode};
    use ferryx_remote_core::companion_state::CompanionStateStore;

    let dir = tempfile::tempdir().expect("tempdir");
    let queue_path = dir.path().join("team-machine-state.v1.json");
    let turns_path = dir.path().join("turn-results.v1.json");

    // The old daemon's pane: a profiled conversation, barred from the vault, with one message
    // queued and one typed.
    let old = store(&dir);
    let stored = launch(&old).commit(None).expect("commit");
    old.bind(&stored.record, "claude", "conversation-1")
        .expect("bind");
    old.bar("pane", std::process::id()).expect("bar");
    let queue = SendQueueStore::new(std::sync::Arc::new(
        CompanionStateStore::open(queue_path.clone()).expect("queue state"),
    ));
    queue
        .enqueue(
            &ScheduledSendPayload {
                request_id: "r-queued".into(),
                session_id: "pane".into(),
                text: "after this turn".into(),
                mode: SendMode::AfterTurn,
                expected_conversation_id: None,
                receipt: false,
            },
            None,
            0,
            1,
        )
        .expect("queued");
    let mut turns = TurnResultStore::open(turns_path.clone()).expect("turn store");
    turns
        .record(TurnRecord {
            request_id: "r-typed".into(),
            session_id: "pane".into(),
            agent: "claude".into(),
            text: "go".into(),
            recorded_by: "old-run".into(),
            typed: None,
            settled: None,
            alias: None,
            published: false,
            created_at_ms: 1,
        })
        .expect("turn recorded");
    // The handover dies here: the old daemon's handles go away with no further step.
    drop((old, queue, turns));

    let successor = store(&dir);
    assert!(successor.is_barred("pane"));
    assert_eq!(looked_up(&successor, "claude"), Some(profile()));
    let queue = SendQueueStore::new(std::sync::Arc::new(
        CompanionStateStore::open(queue_path).expect("queue state"),
    ));
    assert!(queue.get("r-queued").expect("read").is_some());
    let turns = TurnResultStore::open(turns_path).expect("turn store");
    assert_eq!(
        turns
            .get("r-typed")
            .map(|record| record.session_id.as_str()),
        Some("pane")
    );
}

/// Review round 4, M3: a daemon that takes over (handover, restart) still finds a process that
/// left a vault-off pane in that pane's job. The record names the job; the successor's boot sweep
/// opens it by that name while some handle keeps it (here the predecessor's, as during a
/// handover). On 4f796d862 the successor knew no job and the process was outside every pane.
#[cfg(windows)]
#[test]
fn a_successor_finds_a_vault_off_panes_job_by_its_recorded_name() {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW};

    let dir = tempfile::tempdir().unwrap();
    let store = store(&dir);
    // The pane's process, placed by "the predecessor" in a named job it keeps open.
    let mut pane = std::process::Command::new("cmd.exe")
        .args(["/c", "ping -n 60 127.0.0.1 >NUL"])
        .spawn()
        .unwrap();
    let name = format!("Local\\ferryx-pane-test-{}", uuid::Uuid::new_v4().simple());
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: null attributes, a NUL-terminated name that outlives the call.
    let job = unsafe { CreateJobObjectW(std::ptr::null(), wide.as_ptr()) };
    assert!(!job.is_null());
    // SAFETY: a fresh job handle owned here.
    let predecessor = unsafe { OwnedHandle::from_raw_handle(job) };
    // SAFETY: both handles are valid; the child keeps its process handle open.
    let assigned =
        unsafe { AssignProcessToJobObject(predecessor.as_raw_handle(), pane.as_raw_handle()) };
    assert_ne!(assigned, 0);
    let pid = pane.id();
    let record = store.barred_file("vault-off-pane");
    store
        .write_bytes(&record.with_extension("job"), name.as_bytes())
        .unwrap();
    store
        .write(
            &record,
            &(pid, ferryx_foundation::util::process_start_time(pid)),
        )
        .unwrap();

    store.sweep();

    use crate::daemon::supervisor_peer::ProcTable as _;
    let table = crate::daemon::supervisor_peer_win::sys::SystemWinProcs::snapshot().unwrap();
    let peer = crate::daemon::supervisor_peer::PeerProcess {
        pid,
        start: table.info(pid).expect("the pane process is readable").start,
    };
    let membership = table.pane_job_of(peer);
    let _ = pane.kill();
    let _ = pane.wait();
    assert_eq!(
        membership,
        Ok(crate::daemon::supervisor_peer_win::sys::JobMembership::Pane(pid))
    );
    drop(predecessor);
}

/// sps n1: a daemon that dies with no successor running, after a vault-off pane's child exited,
/// was the last holder of the pane's job, so the job's name was gone for the daemon started
/// after it and a process that left the pane was outside every known job. Every process of a
/// known job now holds a handle to it, so the name resolves while any of them runs. On
/// 44433dd01 only the pane child held one, and the name was gone here.
#[cfg(windows)]
#[test]
fn a_panes_job_name_outlives_its_child_and_a_crashed_daemon() {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW};

    let dir = tempfile::tempdir().unwrap();
    let store = store(&dir);
    // A process that left the pane: in the pane's job, not the pane child.
    let mut leaver = std::process::Command::new("cmd.exe")
        .args(["/c", "ping -n 60 127.0.0.1 >NUL"])
        .spawn()
        .unwrap();
    let name = format!("Local\\ferryx-pane-test-{}", uuid::Uuid::new_v4().simple());
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: null attributes, a NUL-terminated name that outlives the call.
    let job = unsafe { CreateJobObjectW(std::ptr::null(), wide.as_ptr()) };
    assert!(!job.is_null());
    // SAFETY: a fresh job handle owned here.
    let creator = unsafe { OwnedHandle::from_raw_handle(job) };
    // SAFETY: both handles are valid; the child keeps its process handle open.
    let assigned =
        unsafe { AssignProcessToJobObject(creator.as_raw_handle(), leaver.as_raw_handle()) };
    assert_ne!(assigned, 0);
    // The pane child has exited: its recorded pid names no live process.
    let record = store.barred_file("vault-off-pane");
    store
        .write_bytes(&record.with_extension("job"), name.as_bytes())
        .unwrap();
    store.write(&record, &(u32::MAX - 1, Some(1u64))).unwrap();

    store.sweep();
    // The daemon dies: every handle it held is closed.
    crate::daemon::supervisor_peer_win::sys::forget_job(&name);
    drop(creator);

    let resolves = crate::daemon::supervisor_peer_win::sys::job_resolves(&name);
    let _ = leaver.kill();
    let _ = leaver.wait();
    assert!(resolves, "the job's name is gone with the daemon");
}
