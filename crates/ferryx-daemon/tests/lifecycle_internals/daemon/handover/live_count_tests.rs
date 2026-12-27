use super::*;
use crate::daemon::protocol::{LiveSessionInfo, LiveSessionKind};
use crate::ssh::bridge::RemotePid;
use crate::terminal::remote::RemoteConnectionState;
use crate::terminal::{local_live_info, remote_live_info};

/// Q12: an exited local PTY (reader finished) and a disconnected or reconnecting ssh/paired
/// entry never count as live; open local readers and connected remotes do.
#[test]
fn exited_and_disconnected_entries_are_not_counted_live() {
    let sessions = vec![
        local_live_info("open".into(), Some(1), None, false),
        local_live_info("exited".into(), Some(2), None, true),
        remote_live_info(
            "ssh-up".into(),
            RemoteConnectionState::Connected,
            Some(RemotePid(3)),
        ),
        remote_live_info(
            "ssh-down".into(),
            RemoteConnectionState::Disconnected,
            Some(RemotePid(4)),
        ),
        remote_live_info(
            "ssh-retry".into(),
            RemoteConnectionState::Reconnecting,
            None,
        ),
        LiveSessionInfo::remote(
            LiveSessionKind::Paired,
            "paired-up".into(),
            None,
            true,
            true,
        ),
        LiveSessionInfo::remote(
            LiveSessionKind::Paired,
            "paired-down".into(),
            None,
            true,
            false,
        ),
    ];
    assert_eq!(count_live(&sessions), (1, 1, 1));
}

#[test]
fn an_empty_service_has_no_live_sessions() {
    assert_eq!(
        live_session_counts(&Arc::new(TerminalService::default())),
        (0, 0, 0)
    );
}
