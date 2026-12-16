use super::drain::*;

const TAG: &str = "2026.1.1";
const OLD: &str = "2026.0.9";
const D_EMPTY: &str = "00000000000000000000000000000001";
const D_BUSY: &str = "00000000000000000000000000000002";
const D_FAIL: &str = "00000000000000000000000000000003";
const D_DEAD: &str = "00000000000000000000000000000004";
const D_CLIENT: &str = "00000000000000000000000000000005";

fn id(tag: &str, digest: &str) -> RootId {
    RootId {
        tag: tag.to_string(),
        digest: digest.to_string(),
    }
}

fn frame(json: &str) -> Vec<u8> {
    let mut bytes = (json.len() as u32).to_be_bytes().to_vec();
    bytes.extend_from_slice(json.as_bytes());
    bytes
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

const EMPTY_REPLY: &str = r#"{"ok":true,"data":[]}"#;
/// One session whose fields hold a nested empty `"data":[]`: still occupied.
const BUSY_REPLY: &str =
    r#"{"data":[{"target":{"data":[]},"pid":4242,"exited":false}],"ok":true}"#;

fn root(tag: &str, digest: &str, pid: Option<u32>, listing: Listing) -> RootFacts {
    RootFacts {
        id: id(tag, digest),
        endpoint_pid: pid,
        listing,
    }
}

fn helper(pid: u32, tag: &str, digest: &str) -> HelperProcess {
    HelperProcess {
        pid,
        args: format!(
            "/home/u/.ferryx/versions/{tag}/bin/ferryx-remote-helper daemon --root /home/u/.ferryx/r/{tag}/{digest} --host-id h"
        ),
    }
}

#[test]
fn hygiene_drain_parse_listing_reads_empty_occupied_and_errors() {
    assert_eq!(
        parse_listing(&hex(&frame(EMPTY_REPLY))),
        Listing::Sessions(0)
    );
    assert_eq!(
        parse_listing(&hex(&frame(BUSY_REPLY))),
        Listing::Sessions(1)
    );
    assert_eq!(
        parse_listing(&hex(&frame(r#"{"ok":false,"error":"FORBIDDEN"}"#))),
        Listing::Failed("FORBIDDEN".into())
    );
    let truncated = frame(BUSY_REPLY);
    assert!(matches!(
        parse_listing(&hex(&truncated[..truncated.len() - 3])),
        Listing::Failed(_)
    ));
    assert!(matches!(parse_listing(""), Listing::Failed(_)));
    assert!(matches!(parse_listing("zz"), Listing::Failed(_)));
    assert!(matches!(
        parse_listing(&hex(&frame(r#"{"ok":true,"data":{}}"#))),
        Listing::Failed(_)
    ));
}

#[test]
fn hygiene_drain_retires_empty_root_and_its_unused_version() {
    let survey = Survey {
        roots: vec![root(TAG, D_EMPTY, Some(10), Listing::Sessions(0))],
        processes: vec![helper(10, TAG, D_EMPTY)],
        versions: vec![TAG.into()],
    };
    let plan = plan(&survey, Platform::Posix);
    assert_eq!(plan.retire, vec![(10, vec![id(TAG, D_EMPTY)])]);
    assert!(plan.remove.is_empty());
    assert!(plan.kept.is_empty());
    assert_eq!(plan.versions, vec![TAG.to_string()]);
}

#[test]
fn hygiene_drain_keeps_occupied_root_and_its_version() {
    let survey = Survey {
        roots: vec![root(TAG, D_BUSY, Some(11), Listing::Sessions(1))],
        processes: vec![helper(11, TAG, D_BUSY)],
        versions: vec![TAG.into()],
    };
    let plan = plan(&survey, Platform::Posix);
    assert!(!plan.has_work());
    assert_eq!(plan.kept, vec![(id(TAG, D_BUSY), OCCUPIED)]);
}

#[test]
fn hygiene_drain_keeps_root_whose_pty_list_failed_or_was_not_asked() {
    let survey = Survey {
        roots: vec![
            root(
                TAG,
                D_FAIL,
                Some(12),
                Listing::Failed("bridge exited 1".into()),
            ),
            root(TAG, D_EMPTY, Some(13), Listing::NotQueried),
        ],
        processes: vec![helper(12, TAG, D_FAIL), helper(13, TAG, D_EMPTY)],
        versions: vec![TAG.into()],
    };
    let plan = plan(&survey, Platform::Posix);
    assert!(!plan.has_work());
    assert_eq!(
        plan.kept,
        vec![
            (id(TAG, D_FAIL), LIST_FAILED),
            (id(TAG, D_EMPTY), LIST_FAILED)
        ]
    );
}

#[test]
fn hygiene_drain_never_stops_a_helper_that_also_serves_an_occupied_root() {
    // After an in-place upgrade one process serves the old root and the new one.
    let mut upgraded = helper(14, TAG, D_EMPTY);
    upgraded.args.push_str(&format!(
        " --resume-state /home/u/.ferryx/r/{OLD}/{D_BUSY}/resume.json"
    ));
    let survey = Survey {
        roots: vec![
            root(TAG, D_EMPTY, Some(14), Listing::Sessions(0)),
            root(OLD, D_BUSY, Some(14), Listing::Failed("timed out".into())),
        ],
        processes: vec![upgraded],
        versions: vec![TAG.into(), OLD.into()],
    };
    let plan = plan(&survey, Platform::Posix);
    assert!(plan.retire.is_empty());
    assert!(plan.remove.is_empty());
    assert_eq!(
        plan.kept,
        vec![(id(TAG, D_EMPTY), SHARED), (id(OLD, D_BUSY), LIST_FAILED)]
    );
    assert!(plan.versions.is_empty());
}

#[test]
fn hygiene_drain_removes_dead_root_but_not_one_a_helper_runs_from() {
    // D_DEAD's published pid is gone; a sibling with a longer digest must not shield it, and a
    // helper whose command line names D_EMPTY keeps that root even without an endpoint.
    let longer = format!("{D_DEAD}ff");
    let survey = Survey {
        roots: vec![
            root(OLD, D_DEAD, Some(99), Listing::NotQueried),
            root(TAG, D_EMPTY, None, Listing::NotQueried),
        ],
        processes: vec![helper(20, OLD, &longer), helper(21, TAG, D_EMPTY)],
        versions: vec![OLD.into(), TAG.into()],
    };
    let plan = plan(&survey, Platform::Posix);
    assert_eq!(plan.remove, vec![id(OLD, D_DEAD)]);
    assert_eq!(plan.kept, vec![(id(TAG, D_EMPTY), UNPUBLISHED)]);
    // Both versions trees still run a live helper.
    assert!(plan.versions.is_empty());
}

#[test]
fn hygiene_drain_never_retires_a_bridge_client_named_as_the_published_pid() {
    // A reused pid, or a stale endpoint, can name a `bridge` client of the helper: same binary
    // and name, but it belongs to another desktop's connection.
    let survey = Survey {
        roots: vec![root(TAG, D_EMPTY, Some(40), Listing::Sessions(0))],
        processes: vec![HelperProcess {
            pid: 40,
            args: format!(
                "/home/u/.ferryx/versions/{TAG}/bin/ferryx-remote-helper bridge --mux --root /home/u/.ferryx/r/{TAG}/{D_EMPTY}"
            ),
        }],
        versions: vec![TAG.into()],
    };
    let plan = plan(&survey, Platform::Posix);
    assert!(plan.retire.is_empty());
    assert!(plan.remove.is_empty());
    assert_eq!(plan.kept, vec![(id(TAG, D_EMPTY), UNPUBLISHED)]);
    assert!(plan.versions.is_empty());
}

#[test]
fn hygiene_drain_windows_markers_match_case_insensitively() {
    let survey = Survey {
        roots: vec![root(TAG, D_EMPTY, None, Listing::NotQueried)],
        processes: vec![HelperProcess {
            pid: 30,
            args: format!(
                r"C:\Users\U\.FERRYX\versions\{TAG}\bin\ferryx-remote-helper.exe daemon --root C:\Users\U\.Ferryx\R\{TAG}\{D_EMPTY}"
            ),
        }],
        versions: vec![TAG.into()],
    };
    let plan = plan(&survey, Platform::Windows);
    assert_eq!(plan.kept, vec![(id(TAG, D_EMPTY), UNPUBLISHED)]);
    assert!(plan.versions.is_empty());
}

#[test]
fn hygiene_drain_survey_requires_end_marker_and_skips_unsafe_names() {
    let listing = hex(&frame(EMPTY_REPLY));
    let report = format!(
        "FERRYX_DRAIN_PROC\t10\t/x/ferryx-remote-helper daemon --root /h/.ferryx/r/{TAG}/{D_EMPTY}\n\
         FERRYX_DRAIN_VERSION\t{TAG}\n\
         FERRYX_DRAIN_VERSION\t..\n\
         FERRYX_DRAIN_ROOT\t{TAG}\t{D_EMPTY}\t10\tok:{listing}\n\
         FERRYX_DRAIN_ROOT\t..\t{D_BUSY}\t-\t-\n\
         FERRYX_DRAIN_ROOT\t{TAG}\t{D_FAIL}\t12\terr:bridge exited 1\n\
         FERRYX_DRAIN_ROOT\t{OLD}\t{D_DEAD}\t-\t-\n"
    );
    assert!(parse_survey(report.as_bytes()).is_err());
    let survey = parse_survey(format!("{report}FERRYX_DRAIN_END\n").as_bytes()).unwrap();
    assert_eq!(survey.processes.len(), 1);
    assert_eq!(survey.processes[0].pid, 10);
    assert_eq!(survey.versions, vec![TAG.to_string()]);
    assert_eq!(
        survey.roots,
        vec![
            root(TAG, D_EMPTY, Some(10), Listing::Sessions(0)),
            root(
                TAG,
                D_FAIL,
                Some(12),
                Listing::Failed("bridge exited 1".into())
            ),
            root(OLD, D_DEAD, None, Listing::NotQueried),
        ]
    );
}

#[test]
fn hygiene_drain_parse_outcome_reads_every_marker() {
    let outcome = parse_outcome(
        b"FERRYX_DRAIN_STOPPED\t10\nFERRYX_DRAIN_REMOVED\t/h/.ferryx/r/a/b\n\
          FERRYX_DRAIN_VERSION_REMOVED\t2026.0.9\nFERRYX_DRAIN_KEPT\t/h/.ferryx/r/a/c\tits helper is live\n\
          noise\nFERRYX_DRAIN_END\n",
    );
    assert_eq!(outcome.stopped, vec![10]);
    assert_eq!(outcome.removed_roots, vec!["/h/.ferryx/r/a/b".to_string()]);
    assert_eq!(outcome.removed_versions, vec!["2026.0.9".to_string()]);
    assert_eq!(
        outcome.kept,
        vec![(
            "/h/.ferryx/r/a/c".to_string(),
            "its helper is live".to_string()
        )]
    );
}

#[test]
fn hygiene_drain_action_scripts_name_only_planned_targets() {
    let plan = DrainPlan {
        retire: vec![(10, vec![id(TAG, D_EMPTY)])],
        remove: vec![id(OLD, D_DEAD)],
        versions: vec![OLD.into()],
        kept: vec![(id(TAG, D_BUSY), OCCUPIED)],
    };
    let posix = action_script(&plan, Platform::Posix, "'/home/u'");
    assert!(posix.contains(&format!(
        "fx_retire 10 \"$fx/r/{TAG}/{D_EMPTY}\" '/\\.ferryx/r/2026\\.1\\.1/{D_EMPTY}([^A-Za-z0-9._-]|$)'"
    )));
    assert!(posix.contains(&format!("fx_remove_root \"$fx/r/{OLD}/{D_DEAD}\"")));
    assert!(posix.contains("fx_remove_version 2026.0.9 '/\\.ferryx/versions/2026\\.0\\.9/'"));
    assert!(!posix.contains(D_BUSY));
    let windows = action_script(&plan, Platform::Windows, "'C:\\Users\\u'");
    assert!(windows.contains(&format!(
        "FxRetire 10 @((Join-Path $fx 'r\\{TAG}\\{D_EMPTY}'), '\\\\\\.ferryx\\\\r\\\\2026\\.1\\.1\\\\{D_EMPTY}(?![A-Za-z0-9._-])')"
    )));
    assert!(windows.contains(&format!(
        "FxRemoveRoot (Join-Path $fx 'r\\{OLD}\\{D_DEAD}') '"
    )));
    assert!(!windows.contains(D_BUSY));
}

/// Runs the real scripts with `/bin/sh` against fake helpers in a temp home: an empty root is
/// stopped and removed, an occupied root and one whose `pty.list` fails stay with their
/// processes alive, a dead root and its unused versions tree go, and a stale plan that names
/// the occupied or failing helper is refused by the host-side re-check.
#[cfg(target_os = "linux")]
#[test]
fn hygiene_drain_scripts_drain_empty_root_and_keep_occupied_and_failed_roots() {
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    const FAKE_HELPER: &str = r#"#!/bin/sh
case "$1" in
  daemon)
    if [ -p "$3/ready" ]; then echo up > "$3/ready"; fi
    while :; do sleep 1; done ;;
  bridge)
    if [ "$2" = --mux ]; then
      if [ -p "$4/ready" ]; then echo up > "$4/ready"; fi
      while :; do sleep 1; done
    fi
    cat > /dev/null
    if [ -e "$4/fake-fail" ]; then echo 'REMOTE_UNAVAILABLE: fake' >&2; exit 1; fi
    cat "$4/fake-reply" ;;
esac
"#;

    struct Helpers(Vec<u32>);
    impl Drop for Helpers {
        fn drop(&mut self) {
            for pid in &self.0 {
                unsafe {
                    libc::kill(*pid as i32, libc::SIGKILL);
                }
            }
        }
    }

    fn running(pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| {
                let state = stat.rsplit_once(')')?.1.trim_start().chars().next()?;
                Some(state != 'Z' && state != 'X')
            })
            .unwrap_or(false)
    }

    fn sh(script: &str) -> Vec<u8> {
        let output = Command::new("/bin/sh")
            .arg("-c")
            .arg(script)
            .output()
            .expect("run sh");
        assert!(
            output.status.success(),
            "script failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    // Starts the fake detached (reparented away from the test) and returns once it runs.
    fn spawn_helper(fake: &Path, root: &Path, mode: &str) -> u32 {
        let output = Command::new("/bin/sh")
            .arg("-c")
            .arg(
                "mkfifo \"$1/ready\" || exit 1; \"$0\" $2 --root \"$1\" </dev/null >/dev/null 2>&1 & \
                 echo $!; timeout 10 sh -c 'read _ < \"$0\"' \"$1/ready\" || exit 1; rm -f \"$1/ready\"",
            )
            .arg(fake)
            .arg(root)
            .arg(mode)
            .output()
            .expect("spawn fake helper");
        assert!(output.status.success(), "fake helper did not start");
        let pid: u32 = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .expect("fake helper pid");
        std::fs::write(
            root.join("endpoint.json"),
            format!(
                "{{\"address\":\"{}/helper.sock\",\"pid\":{pid}}}",
                root.display()
            ),
        )
        .unwrap();
        pid
    }

    let home = tempfile::tempdir().unwrap();
    let fx = home.path().join(".ferryx");
    let bin = fx.join("versions").join(TAG).join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(fx.join("versions").join(OLD).join("bin")).unwrap();
    let fake = bin.join("ferryx-remote-helper");
    std::fs::write(&fake, FAKE_HELPER).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let make_root = |tag: &str, digest: &str| -> PathBuf {
        let root = fx.join("r").join(tag).join(digest);
        std::fs::create_dir_all(&root).unwrap();
        root
    };
    let empty = make_root(TAG, D_EMPTY);
    std::fs::write(empty.join("fake-reply"), frame(EMPTY_REPLY)).unwrap();
    let busy = make_root(TAG, D_BUSY);
    std::fs::write(busy.join("fake-reply"), frame(BUSY_REPLY)).unwrap();
    let failing = make_root(TAG, D_FAIL);
    std::fs::write(failing.join("fake-fail"), b"").unwrap();
    let dead = make_root(OLD, D_DEAD);
    let mut reaped = Command::new("true").spawn().unwrap();
    let dead_pid = reaped.id();
    reaped.wait().unwrap();
    std::fs::write(
        dead.join("endpoint.json"),
        format!("{{\"pid\":{dead_pid}}}"),
    )
    .unwrap();

    let client = make_root(TAG, D_CLIENT);
    std::fs::write(client.join("fake-reply"), frame(EMPTY_REPLY)).unwrap();

    let mut helpers = Helpers(Vec::new());
    let empty_pid = spawn_helper(&fake, &empty, "daemon");
    helpers.0.push(empty_pid);
    let busy_pid = spawn_helper(&fake, &busy, "daemon");
    helpers.0.push(busy_pid);
    let failing_pid = spawn_helper(&fake, &failing, "daemon");
    helpers.0.push(failing_pid);
    // A mux bridge client whose pid the root's endpoint names: never a helper to stop.
    let client_pid = spawn_helper(&fake, &client, "bridge --mux");
    helpers.0.push(client_pid);

    let quoted_home = format!("'{}'", home.path().display());
    let survey = parse_survey(&sh(&survey_script(Platform::Posix, &quoted_home))).unwrap();
    let drain = plan(&survey, Platform::Posix);
    assert_eq!(drain.retire, vec![(empty_pid, vec![id(TAG, D_EMPTY)])]);
    assert_eq!(drain.remove, vec![id(OLD, D_DEAD)]);
    assert!(drain.kept.contains(&(id(TAG, D_BUSY), OCCUPIED)));
    assert!(drain.kept.contains(&(id(TAG, D_FAIL), LIST_FAILED)));
    assert!(drain.kept.contains(&(id(TAG, D_CLIENT), LIST_FAILED)));
    assert_eq!(drain.versions, vec![OLD.to_string()]);

    // A stale plan that names the occupied and the failing helper: the host re-checks
    // `pty.list` and keeps both.
    let stale = DrainPlan {
        retire: vec![
            (busy_pid, vec![id(TAG, D_BUSY)]),
            (failing_pid, vec![id(TAG, D_FAIL)]),
            (client_pid, vec![id(TAG, D_CLIENT)]),
        ],
        ..DrainPlan::default()
    };
    let refused = parse_outcome(&sh(&action_script(&stale, Platform::Posix, &quoted_home)));
    assert!(refused.stopped.is_empty(), "{refused:?}");
    assert!(refused.removed_roots.is_empty(), "{refused:?}");
    assert_eq!(refused.kept.len(), 3, "{refused:?}");

    let outcome = parse_outcome(&sh(&action_script(&drain, Platform::Posix, &quoted_home)));
    assert_eq!(outcome.stopped, vec![empty_pid], "{outcome:?}");
    assert_eq!(
        outcome.removed_roots,
        vec![empty.display().to_string(), dead.display().to_string()]
    );
    assert_eq!(outcome.removed_versions, vec![OLD.to_string()]);

    assert!(!running(empty_pid));
    assert!(!empty.exists());
    assert!(!dead.exists());
    assert!(!fx.join("versions").join(OLD).exists());
    assert!(!fx.join("r").join(OLD).exists());
    assert!(running(busy_pid));
    assert!(running(failing_pid));
    assert!(running(client_pid));
    assert!(client.join("endpoint.json").is_file());
    assert!(busy.join("endpoint.json").is_file());
    assert!(failing.join("endpoint.json").is_file());
    assert!(fake.is_file());
}
