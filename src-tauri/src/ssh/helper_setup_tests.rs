use super::*;
use crate::ssh::runtime::{RemoteEnvironment, RemoteExecutor, RemotePlatform};

fn sample_posix_env(home: &str) -> RemoteEnvironment {
    RemoteEnvironment {
        os: None,
        platform: RemotePlatform::Posix,
        executor: RemoteExecutor::Sh,
        version: "Linux 6.1".to_string(),
        home: home.to_string(),
        temp: "/tmp".to_string(),
        git: true,
    }
}

#[test]
fn ssh_helper_setup_location_serde_round_trip() {
    let location = HelperLocation {
        executable: "/home/testuser/.ferryx/bin/ferryx-remote-helper".into(),
        root: "/home/testuser/.ferryx/helper/qa-host".into(),
    };
    let json = serde_json::to_string(&location).expect("serialize");
    let back: HelperLocation = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(location, back);
    assert!(json.contains("\"executable\":"));
    assert!(json.contains("\"root\":"));
}

#[test]
fn hygiene_drain_sends_its_scripts_on_stdin_not_in_the_command_line() {
    // Live maho-win 2026-12-16: the Windows survey as an `-EncodedCommand` argument was longer
    // than cmd.exe accepts ("The command line is too long"), so no Windows host was ever drained.
    let script = "x".repeat(64 * 1024);
    for executor in [
        RemoteExecutor::Sh,
        RemoteExecutor::Powershell,
        RemoteExecutor::Pwsh,
    ] {
        let (command, input) = drain_invocation(executor, script.clone());
        assert!(command.len() < 2048, "{command}");
        assert_eq!(input, script.as_bytes());
    }
}

#[tokio::test]
async fn hygiene_drain_runs_the_action_only_for_a_complete_survey_with_work() {
    let digest = "0123456789abcdef0123456789abcdef";
    let empty_reply = br#"{"ok":true,"data":[]}"#;
    let mut frame = (empty_reply.len() as u32).to_be_bytes().to_vec();
    frame.extend_from_slice(empty_reply);
    let hex: String = frame.iter().map(|b| format!("{b:02x}")).collect();
    let survey = format!(
        "FERRYX_DRAIN_PROC\t77\t/h/.ferryx/versions/2026.1.1/bin/ferryx-remote-helper daemon --root /h/.ferryx/r/2026.1.1/{digest}\n\
         FERRYX_DRAIN_ROOT\t2026.1.1\t{digest}\t77\tok:{hex}\nFERRYX_DRAIN_END\n"
    );
    let env = sample_posix_env("/h");

    let mut scripts = Vec::new();
    let outcome = drain_idle_helpers_with(&env, |_, script, _| {
        scripts.push(script);
        let reply = if scripts.len() == 1 {
            survey.clone().into_bytes()
        } else {
            b"FERRYX_DRAIN_STOPPED\t77\tretire\nFERRYX_DRAIN_END\n".to_vec()
        };
        async move { Ok(reply) }
    })
    .await
    .expect("drain");
    assert_eq!(scripts.len(), 2);
    assert!(scripts[0].contains("fx='/h'/.ferryx"));
    assert!(scripts[1].contains(&format!("fx_retire 77 \"$fx/r/2026.1.1/{digest}\"")));
    assert_eq!(
        outcome.stopped,
        vec![(
            77,
            crate::ssh::helper_runtime::hygiene::drain::StopPath::Retire
        )]
    );

    let mut calls = 0;
    let error = drain_idle_helpers_with(&env, |_, _, _| {
        calls += 1;
        async move { Ok(b"FERRYX_DRAIN_ROOT\t2026.1.1\tabc\t-\t-\n".to_vec()) }
    })
    .await
    .expect_err("a cut-short survey must not act");
    assert_eq!(calls, 1);
    assert_eq!(
        error.code,
        IpcErrorCode::Custom(SSH_HELPER_DRAIN_FAILED.into())
    );
}
