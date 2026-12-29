use std::collections::BTreeMap;
use std::sync::atomic::AtomicU64;

use ferryx_agent_control_proto::LaunchMcpServer;

use super::*;
use crate::daemon::protocol::{AgentProviderSession, AgentProviderSessionKey};
use crate::terminal::launch_startup::AgentCapabilityEntry;

const DAY_MS: u64 = 24 * 60 * 60 * 1000;

fn profile() -> LaunchProfile {
    LaunchProfile {
        role: LaunchRole::Supervisor,
        instructions_file: None,
        mcp_servers: vec![LaunchMcpServer {
            name: "core".into(),
            command: "core-mcp".into(),
            args: vec!["--token=argument-secret".into()],
            env: BTreeMap::from([("CORE_TOKEN".into(), "server-secret".into())]),
        }],
        permission: None,
        env: BTreeMap::from([("MODE".into(), "env-secret".into())]),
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
