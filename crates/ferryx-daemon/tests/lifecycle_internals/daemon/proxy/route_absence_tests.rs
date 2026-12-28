use super::*;

#[test]
fn local_pty_without_remote_metadata_keeps_legacy_route() {
    let peer = LegacyPeer::new(PathBuf::from("unused-no-socket"), vec!["local".into()]);
    let request = DaemonRequest::RemoteSessionDetails {
        session_id: "local".into(),
    };
    for legacy_direct_ssh in [false, true] {
        let response = DaemonResponse::RemoteSessionDetailsOk {
            details: None,
            legacy_direct_ssh,
            paired: None,
        };
        assert!(!peer.forget_explicitly_missing_session(&request, &response));
        assert!(peer.contains_session("local"));
    }
}

#[test]
fn only_explicit_query_absence_removes_legacy_route() {
    for request in [
        DaemonRequest::RemoteSessionDetails {
            session_id: "gone".into(),
        },
        DaemonRequest::DescribeSession {
            session_id: "gone".into(),
        },
    ] {
        let peer = LegacyPeer::new(
            PathBuf::from("unused-no-socket"),
            vec!["gone".into(), "live".into()],
        );
        for code in [None, Some("INTERNAL_ERROR"), Some("REMOTE_UNAVAILABLE")] {
            let response = DaemonResponse::Error {
                message: "Session not found".into(),
                code: code.map(str::to_owned),
                details: None,
            };
            assert!(!peer.forget_explicitly_missing_session(&request, &response));
            assert!(peer.contains_session("gone"));
        }
        let absent = DaemonResponse::Error {
            message: "Gone".into(),
            code: Some("SESSION_NOT_FOUND".into()),
            details: None,
        };
        let write = DaemonRequest::Write {
            session_id: "gone".into(),
            data: vec![],
            expected_conversation_id: None,
        };
        assert!(!peer.forget_explicitly_missing_session(&write, &absent));
        assert!(peer.contains_session("gone"));
        assert!(peer.forget_explicitly_missing_session(&request, &absent));
        assert!(!peer.contains_session("gone"));
        assert!(peer.contains_session("live"));
    }
}
