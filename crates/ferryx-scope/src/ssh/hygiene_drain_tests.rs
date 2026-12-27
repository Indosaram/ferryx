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
const BUSY_REPLY: &str = r#"{"data":[{"target":{"data":[]},"pid":4242,"exited":false}],"ok":true}"#;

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
        ppid: None,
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
    // A reply longer than the survey reads (16 and 20 sessions on a live Mac) is occupied, not
    // a helper that did not answer.
    let mut long = 5000u32.to_be_bytes().to_vec();
    long.resize(4096, b'x');
    assert_eq!(parse_listing(&hex(&long)), Listing::Oversized);
    let survey = parse_survey(
        format!("FERRYX_DRAIN_PROC\t7\t/h/.ferryx/versions/{TAG}/bin/ferryx-remote-helper daemon --root /h/.ferryx/r/{TAG}/{D_BUSY}\nFERRYX_DRAIN_ROOT\t{TAG}\t{D_BUSY}\t7\tbig\nFERRYX_DRAIN_END\n")
            .as_bytes(),
    )
    .unwrap();
    assert_eq!(survey.roots[0].listing, Listing::Oversized);
    assert_eq!(
        plan(&survey, Platform::Posix).kept,
        vec![(id(TAG, D_BUSY), OCCUPIED)]
    );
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
            ppid: None,
            args: format!(
                "/home/u/.ferryx/versions/{TAG}/bin/ferryx-remote-helper bridge --mux --root /home/u/.ferryx/r/{TAG}/{D_EMPTY}"
            ),
        }],
        versions: vec![TAG.into()],
    };
    let plan = plan(&survey, Platform::Posix);
    assert!(plan.retire.is_empty());
    assert!(plan.reap_bridges.is_empty());
    assert!(plan.remove.is_empty());
    assert_eq!(plan.kept, vec![(id(TAG, D_EMPTY), UNPUBLISHED)]);
    assert!(plan.versions.is_empty());
}

#[test]
fn hygiene_drain_reaps_orphaned_and_dangling_bridges_but_keeps_occupied_ones() {
    let survey = Survey {
        roots: vec![
            root(TAG, D_EMPTY, Some(10), Listing::Sessions(0)),
            root(TAG, D_BUSY, Some(11), Listing::Sessions(1)),
            root(OLD, D_DEAD, Some(99), Listing::NotQueried),
        ],
        processes: vec![
            helper(10, TAG, D_EMPTY),
            helper(11, TAG, D_BUSY),
            // Dangling bridge pointing to an empty root whose daemon is being retired.
            HelperProcess {
                pid: 41,
                ppid: Some(900),
                args: format!(
                    "/home/u/.ferryx/versions/{TAG}/bin/ferryx-remote-helper bridge --mux --root /home/u/.ferryx/r/{TAG}/{D_EMPTY}"
                ),
            },
            // Bridge pointing to an occupied root: must NEVER be reaped even if ppid == 1.
            HelperProcess {
                pid: 42,
                ppid: Some(1),
                args: format!(
                    "/home/u/.ferryx/versions/{TAG}/bin/ferryx-remote-helper bridge --mux --root /home/u/.ferryx/r/{TAG}/{D_BUSY}"
                ),
            },
            // Orphaned POSIX bridge (ppid == 1) pointing to a dead root.
            HelperProcess {
                pid: 43,
                ppid: Some(1),
                args: format!(
                    "/home/u/.ferryx/versions/{OLD}/bin/ferryx-remote-helper bridge --mux --root /home/u/.ferryx/r/{OLD}/{D_DEAD}"
                ),
            },
            // Orphaned POSIX bridge (ppid == 1) whose root directory is already gone.
            HelperProcess {
                pid: 44,
                ppid: Some(1),
                args: format!(
                    "/home/u/.ferryx/versions/{OLD}/bin/ferryx-remote-helper bridge --mux --root /home/u/.ferryx/r/{OLD}/deadbeef"
                ),
            },
        ],
        versions: vec![TAG.into(), OLD.into()],
    };
    let drain = plan(&survey, Platform::Posix);
    assert_eq!(drain.retire, vec![(10, vec![id(TAG, D_EMPTY)])]);
    assert_eq!(drain.remove, vec![id(OLD, D_DEAD)]);
    assert_eq!(
        drain.reap_bridges,
        vec![
            BridgeReap {
                pid: 41,
                root: id(TAG, D_EMPTY),
                on_retiring_root: true,
                require_orphan_ppid: false,
            },
            BridgeReap {
                pid: 43,
                root: id(OLD, D_DEAD),
                on_retiring_root: false,
                require_orphan_ppid: false,
            },
            BridgeReap {
                pid: 44,
                root: id(OLD, "deadbeef"),
                on_retiring_root: false,
                require_orphan_ppid: true,
            },
        ]
    );
    assert_eq!(drain.kept, vec![(id(TAG, D_BUSY), OCCUPIED)]);
    // OLD has no kept roots and all its orphaned bridges are planned to be reaped.
    assert_eq!(drain.versions, vec![OLD.to_string()]);
}

#[test]
fn hygiene_drain_parse_survey_reads_both_legacy_and_ppid_proc_lines() {
    let report = format!(
        "FERRYX_DRAIN_PROC\t10\t/x/ferryx-remote-helper daemon --root /h/.ferryx/r/{TAG}/{D_EMPTY}\n\
         FERRYX_DRAIN_PROC\t11\t1\t/x/ferryx-remote-helper bridge --mux --root /h/.ferryx/r/{OLD}/{D_DEAD}\n\
         FERRYX_DRAIN_END\n"
    );
    let survey = parse_survey(report.as_bytes()).unwrap();
    assert_eq!(survey.processes.len(), 2);
    assert_eq!(survey.processes[0].pid, 10);
    assert_eq!(survey.processes[0].ppid, None);
    assert_eq!(survey.processes[1].pid, 11);
    assert_eq!(survey.processes[1].ppid, Some(1));
    assert!(survey.processes[1].args.contains("bridge --mux"));
}

#[test]
fn hygiene_drain_windows_markers_match_case_insensitively() {
    let survey = Survey {
        roots: vec![root(TAG, D_EMPTY, None, Listing::NotQueried)],
        processes: vec![HelperProcess {
            pid: 30,
            ppid: None,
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
fn hygiene_drain_windows_retires_a_helper_whose_arguments_are_quoted() {
    // Live maho-win 2026-12-16: Win32_Process reports every argument quoted, so a helper whose
    // `daemon` word was matched bare was never seen as a daemon and never drained.
    let survey = Survey {
        roots: vec![root(TAG, D_EMPTY, Some(30), Listing::Sessions(0))],
        processes: vec![HelperProcess {
            pid: 30,
            ppid: None,
            args: format!(
                r#""C:\Users\u\.ferryx\versions\{TAG}\bin\ferryx-remote-helper.exe" "daemon" "--root" "\\?\C:\Users\u\.ferryx\r\{TAG}\{D_EMPTY}" "--host-id" "h""#
            ),
        }],
        versions: vec![TAG.into()],
    };
    let plan = plan(&survey, Platform::Windows);
    assert_eq!(plan.retire, vec![(30, vec![id(TAG, D_EMPTY)])]);
    assert_eq!(plan.versions, vec![TAG.to_string()]);
    assert!(
        survey_script(Platform::Windows, "'C:\\Users\\u'").contains(r#"'(^|\s)"?daemon"?(\s|$)'"#)
    );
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
        b"FERRYX_DRAIN_STOPPED\t10\tretire\nFERRYX_DRAIN_STOPPED\t11\tsigterm\nFERRYX_DRAIN_STOPPED\t12\nFERRYX_DRAIN_REMOVED\t/h/.ferryx/r/a/b\n\
          FERRYX_DRAIN_VERSION_REMOVED\t2026.0.9\nFERRYX_DRAIN_KEPT\t/h/.ferryx/r/a/c\tits helper is live\n\
          noise\nFERRYX_DRAIN_END\n",
    );
    assert_eq!(
        outcome.stopped,
        vec![(10, StopPath::Retire), (11, StopPath::Sigterm)]
    );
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
        reap_bridges: vec![
            BridgeReap {
                pid: 54,
                root: id(TAG, D_EMPTY),
                on_retiring_root: true,
                require_orphan_ppid: false,
            },
            BridgeReap {
                pid: 55,
                root: id(OLD, D_DEAD),
                on_retiring_root: false,
                require_orphan_ppid: false,
            },
        ],
        remove: vec![id(OLD, D_DEAD)],
        versions: vec![OLD.into()],
        kept: vec![(id(TAG, D_BUSY), OCCUPIED)],
    };
    let posix = action_script(&plan, Platform::Posix, "'/home/u'");
    assert!(posix.contains(&format!(
        "fx_retire 10 \"$fx/r/{TAG}/{D_EMPTY}\" '/\\.ferryx/r/2026\\.1\\.1/{D_EMPTY}([^A-Za-z0-9._-]|$)'"
    )));
    assert!(posix.contains("fx_retire_bridges=\"54\""));
    assert!(!posix.contains("fx_reap_bridge_root 54 "));
    assert!(posix.contains(&format!(
        "fx_reap_bridge_root 55 \"$fx/r/{OLD}/{D_DEAD}\" '/\\.ferryx/r/2026\\.0\\.9/{D_DEAD}([^A-Za-z0-9._-]|$)' 0"
    )));
    assert!(posix.contains(&format!("fx_remove_root \"$fx/r/{OLD}/{D_DEAD}\"")));
    assert!(posix.contains("fx_remove_version 2026.0.9 '/\\.ferryx/versions/2026\\.0\\.9/'"));
    assert!(!posix.contains(D_BUSY));
    let windows = action_script(&plan, Platform::Windows, "'C:\\Users\\Jane Doe'");
    assert!(windows.contains(&format!(
        "FxRetire 10 @((Join-Path $fx 'r\\{TAG}\\{D_EMPTY}'), '\\\\\\.ferryx\\\\r\\\\2026\\.1\\.1\\\\{D_EMPTY}(?![A-Za-z0-9._-])')"
    )));
    assert!(windows.contains("$fxRetireBridges = @(54)"));
    assert!(!windows.contains("FxReapBridgeRoot 54 "));
    assert!(windows.contains(&format!(
        "FxReapBridgeRoot 55 (Join-Path $fx 'r\\{OLD}\\{D_DEAD}') '\\\\\\.ferryx\\\\r\\\\2026\\.0\\.9\\\\{D_DEAD}(?![A-Za-z0-9._-])'"
    )));
    assert!(windows.contains("[IO.Path]::Combine($r, 'endpoint.json')"));
    assert!(windows.contains("$r = $root -replace '^\\\\\\\\\\?\\\\', ''"));
    assert!(windows.contains(&format!(
        "FxRemoveRoot (Join-Path $fx 'r\\{OLD}\\{D_DEAD}') '"
    )));
    assert!(!windows.contains(D_BUSY));
}

#[test]
fn hygiene_drain_scripts_refuse_links_and_stop_through_retire() {
    // The Perl client travels inside a single-quoted shell word.
    assert!(!RETIRE_CLIENT.contains('\''));
    let plan = DrainPlan {
        retire: vec![(10, vec![id(TAG, D_EMPTY)])],
        reap_bridges: Vec::new(),
        remove: vec![id(OLD, D_DEAD)],
        versions: vec![OLD.into()],
        kept: Vec::new(),
    };
    let posix = action_script(&plan, Platform::Posix, "'/home/u'");
    assert!(posix.contains("fx_jailed r "));
    assert!(posix.contains("fx_jailed versions "));
    assert!(posix.contains("perl -e '"));
    let windows = action_script(&plan, Platform::Windows, "'C:\\Users\\u'");
    assert!(windows.contains("FxJailed 'r'"));
    assert!(windows.contains("FxJailed 'versions'"));
    assert!(windows.contains("FxDeleteTree $root"));
    assert!(windows.contains("FxDeleteTree $vt"));
    assert!(!windows.contains(", $true)"));
    assert!(!windows.contains("Remove-Item"));
    assert!(survey_script(Platform::Windows, "'C:\\Users\\u'").contains("if (FxLinked $root)"));
    assert!(survey_script(Platform::Posix, "'/home/u'").contains("[ -L \"$root\" ]"));
}

/// Runs the real scripts with `/bin/sh` against fake helpers in a temp home, on Linux and macOS.
/// Each fake daemon is Perl started through a link named `ferryx-remote-helper`, so `ps` sees a
/// helper, and it answers `retire` on its own socket the way the real helper does. An empty root
/// is stopped through `retire` and removed; one whose helper predates `retire` is stopped by SIGTERM;
/// one whose helper took a session between the last `pty.list` and `retire` keeps its root and
/// process. An occupied root, a failing `pty.list` and a hanging one (cut by the watchdog) stay
/// with their processes; a bridge client named as the published pid is never signalled; a dead
/// root and its unused versions tree go; symlinked tag, digest and versions dirs are never
/// followed; and a stale plan is refused by the host-side re-check.
#[cfg(unix)]
#[test]
fn hygiene_drain_scripts_drain_empty_root_and_keep_occupied_and_failed_roots() {
    use std::io::BufRead as _;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::time::Duration;

    const D_LEGACY: &str = "00000000000000000000000000000006";
    const D_RACE: &str = "00000000000000000000000000000007";
    const D_HANG: &str = "00000000000000000000000000000008";
    const D_LINK: &str = "00000000000000000000000000000009";
    const LINKED_TAG: &str = "2026.0.1";
    const LINKED_VERSION: &str = "2026.0.2";

    /// The versions tree's `bridge --stdio`: answers the root's canned `pty.list` reply.
    const FAKE_BRIDGE: &str = r#"#!/bin/sh
[ "$1" = bridge ] || exit 2
cat > /dev/null
if [ -e "$4/fake-hang" ]; then exec sleep 60; fi
if [ -e "$4/fake-fail" ]; then echo 'REMOTE_UNAVAILABLE: fake' >&2; exit 1; fi
cat "$4/fake-reply"
"#;

    /// `daemon --root R`: publishes `R/endpoint.json` and serves `retire` on `R/helper.sock`,
    /// reporting `R/fake-sessions` live sessions and exiting once it has none. `R/fake-no-retire`
    /// makes it a helper older than `retire`. Anything else is a mux bridge client that only waits.
    const FAKE_HELPER: &str = r##"use strict; use Socket;
my $root = $ARGV[-1]; $| = 1;
if ($ARGV[0] ne "daemon") { print "up\n"; sleep 1 while 1; }
my $sock = "$root/helper.sock"; unlink $sock;
socket(my $l, PF_UNIX, SOCK_STREAM, 0) or die "socket: $!";
bind($l, pack_sockaddr_un($sock)) or die "bind: $!"; chmod 0600, $sock; listen($l, 8) or die "listen: $!";
open(my $e, ">", "$root/endpoint.json") or die "endpoint: $!";
print $e "{\"address\":\"$sock\",\"token\":\"fake-token\",\"pid\":$$}"; close $e;
print "up\n";
while (accept(my $c, $l)) {
  my $in = ""; while (length $in < 4) { sysread($c, $in, 4 - length $in, length $in) or last; }
  next if length $in < 4;
  my $len = unpack("N", $in);
  while (length $in < 4 + $len) { sysread($c, $in, 4 + $len - length $in, length $in) or last; }
  my $body = substr($in, 4);
  my $live = 0; if (open(my $f, "<", "$root/fake-sessions")) { $live = <$f>; chomp $live; close $f; }
  my $reply = "{\"ok\":false,\"error\":\"PROTOCOL_ERROR: unknown op\"}";
  if ($body !~ /"token":"fake-token"/) { $reply = "{\"ok\":false,\"error\":\"FORBIDDEN\"}"; }
  elsif ($body =~ /"op":"retire"/ && !-e "$root/fake-no-retire") {
    $reply = "{\"ok\":true,\"data\":{\"retiring\":true,\"liveSessions\":$live}}";
  }
  syswrite($c, pack("N", length $reply) . $reply); close $c;
  if ($reply =~ /"retiring":true/ && $live == 0) { unlink $sock; exit 0; }
}
"##;

    /// The fakes are this test's own children: a pid stays theirs until the drop reaps it, so
    /// the cleanup never signals a pid some other process may have been given.
    struct Helpers(Vec<Child>);
    impl Drop for Helpers {
        fn drop(&mut self) {
            for child in &mut self.0 {
                if matches!(child.try_wait(), Ok(None)) {
                    let _ = child.kill();
                }
                let _ = child.wait();
            }
        }
    }

    fn spawn(command: &mut Command) -> Child {
        command.spawn().expect("spawn")
    }

    /// Alive and not a zombie (a stopped fake stays an unreaped child until the drop).
    fn running(pid: u32) -> bool {
        let output = spawn(
            Command::new("ps")
                .args(["-p", &pid.to_string(), "-o", "stat="])
                .stdout(Stdio::piped()),
        )
        .wait_with_output()
        .expect("run ps");
        let stat = String::from_utf8_lossy(&output.stdout).trim().to_string();
        !stat.is_empty() && !stat.starts_with('Z')
    }

    fn sh(script: &str) -> Vec<u8> {
        let output = spawn(
            Command::new("/bin/sh")
                .arg("-c")
                .arg(script)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        )
        .wait_with_output()
        .expect("run sh");
        assert!(
            output.status.success(),
            "script failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    /// Starts a fake and returns once it reports it is up.
    fn spawn_helper(
        helpers: &mut Helpers,
        link: &Path,
        script: &Path,
        args: &[&str],
        root: &Path,
    ) -> u32 {
        let mut child = spawn(
            Command::new(link)
                .arg(script)
                .args(args)
                .arg("--root")
                .arg(root)
                .stdin(Stdio::null())
                .stdout(Stdio::piped()),
        );
        let stdout = child.stdout.take().unwrap();
        let pid = child.id();
        helpers.0.push(child);
        let (up, started) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let _ = std::io::BufReader::new(stdout).read_line(&mut line);
            let _ = up.send(line);
        });
        let line = started
            .recv_timeout(Duration::from_secs(10))
            .expect("fake helper did not start");
        assert_eq!(line, "up\n", "fake helper did not start");
        pid
    }

    // Under /tmp, so socket paths stay inside macOS's 104-byte limit; canonical, as the
    // helper publishes a canonical socket path.
    let home = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
    let home_path = home.path().canonicalize().unwrap();
    let fx = home_path.join(".ferryx");
    let bin = fx.join("versions").join(TAG).join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(fx.join("versions").join(OLD).join("bin")).unwrap();
    let bridge = bin.join("ferryx-remote-helper");
    std::fs::write(&bridge, FAKE_BRIDGE).unwrap();
    std::fs::set_permissions(&bridge, std::fs::Permissions::from_mode(0o755)).unwrap();
    let fakes = home_path.join("fakes");
    std::fs::create_dir_all(&fakes).unwrap();
    let script = fakes.join("helper.pl");
    std::fs::write(&script, FAKE_HELPER).unwrap();
    let perl = String::from_utf8(sh("command -v perl")).unwrap();
    let link = fakes.join("ferryx-remote-helper");
    std::os::unix::fs::symlink(perl.trim(), &link).unwrap();

    let make_root = |tag: &str, digest: &str| -> PathBuf {
        let root = fx.join("r").join(tag).join(digest);
        std::fs::create_dir_all(&root).unwrap();
        root
    };
    let with = |root: &PathBuf, name: &str, contents: &[u8]| {
        std::fs::write(root.join(name), contents).unwrap();
    };
    let empty = make_root(TAG, D_EMPTY);
    with(&empty, "fake-reply", &frame(EMPTY_REPLY));
    let busy = make_root(TAG, D_BUSY);
    with(&busy, "fake-reply", &frame(BUSY_REPLY));
    let failing = make_root(TAG, D_FAIL);
    with(&failing, "fake-fail", b"");
    let client = make_root(TAG, D_CLIENT);
    with(&client, "fake-reply", &frame(EMPTY_REPLY));
    let legacy = make_root(TAG, D_LEGACY);
    with(&legacy, "fake-reply", &frame(EMPTY_REPLY));
    with(&legacy, "fake-no-retire", b"");
    let race = make_root(TAG, D_RACE);
    with(&race, "fake-reply", &frame(EMPTY_REPLY));
    with(&race, "fake-sessions", b"1\n");
    let hang = make_root(TAG, D_HANG);
    with(&hang, "fake-hang", b"");
    let dead = make_root(OLD, D_DEAD);
    let mut reaped = spawn(&mut Command::new("true"));
    let dead_pid = reaped.id();
    reaped.wait().unwrap();
    with(
        &dead,
        "endpoint.json",
        format!("{{\"pid\":{dead_pid}}}").as_bytes(),
    );

    // Links out of the jail: a tag dir, a digest dir and a versions dir, each to a tree outside.
    let outside = home_path.join("outside");
    for dir in [
        "tag/".to_string() + D_LINK,
        "digest".into(),
        "version".into(),
    ] {
        std::fs::create_dir_all(outside.join(&dir)).unwrap();
        std::fs::write(outside.join(&dir).join("keep"), b"keep").unwrap();
    }
    std::os::unix::fs::symlink(outside.join("tag"), fx.join("r").join(LINKED_TAG)).unwrap();
    std::os::unix::fs::symlink(outside.join("digest"), fx.join("r").join(TAG).join(D_LINK))
        .unwrap();
    std::os::unix::fs::symlink(
        outside.join("version"),
        fx.join("versions").join(LINKED_VERSION),
    )
    .unwrap();

    let mut helpers = Helpers(Vec::new());
    let mut daemon = |root: &Path| spawn_helper(&mut helpers, &link, &script, &["daemon"], root);
    let empty_pid = daemon(&empty);
    let busy_pid = daemon(&busy);
    let failing_pid = daemon(&failing);
    let legacy_pid = daemon(&legacy);
    let race_pid = daemon(&race);
    let hang_pid = daemon(&hang);
    // Dangling bridge on an empty retiring root (must be reaped once its daemon exits) and a
    // bridge on the racing root (must survive because its daemon still serves a live session).
    let dangling_bridge_pid =
        spawn_helper(&mut helpers, &link, &script, &["bridge", "--mux"], &empty);
    let race_bridge_pid = spawn_helper(&mut helpers, &link, &script, &["bridge", "--mux"], &race);
    // A mux bridge client whose pid the root's endpoint names: never a helper to stop.
    let client_pid = spawn_helper(&mut helpers, &link, &script, &["bridge", "--mux"], &client);
    with(
        &client,
        "endpoint.json",
        format!(
            "{{\"address\":\"{}/helper.sock\",\"pid\":{client_pid}}}",
            client.display()
        )
        .as_bytes(),
    );

    let quoted_home = format!("'{}'", home_path.display());
    let survey = parse_survey(&sh(&survey_script(Platform::Posix, &quoted_home))).unwrap();
    assert!(
        !survey
            .roots
            .iter()
            .any(|root| root.id.tag == LINKED_TAG || root.id.digest == D_LINK),
        "{survey:?}"
    );
    assert!(
        !survey.versions.contains(&LINKED_VERSION.to_string()),
        "{survey:?}"
    );
    let hang_listing = &survey
        .roots
        .iter()
        .find(|root| root.id == id(TAG, D_HANG))
        .expect("hanging root surveyed")
        .listing;
    assert!(
        matches!(hang_listing, Listing::Failed(error) if error.starts_with("bridge exited")),
        "{hang_listing:?}"
    );
    let drain = plan(&survey, Platform::Posix);
    let mut retire = drain.retire.clone();
    retire.sort_by_key(|(pid, _)| *pid);
    let mut expected = vec![
        (empty_pid, vec![id(TAG, D_EMPTY)]),
        (legacy_pid, vec![id(TAG, D_LEGACY)]),
        (race_pid, vec![id(TAG, D_RACE)]),
    ];
    expected.sort_by_key(|(pid, _)| *pid);
    assert_eq!(retire, expected);
    let mut reap_bridges: Vec<u32> = drain.reap_bridges.iter().map(|b| b.pid).collect();
    reap_bridges.sort();
    let mut expected_bridges = vec![dangling_bridge_pid, race_bridge_pid];
    expected_bridges.sort();
    assert_eq!(reap_bridges, expected_bridges);
    assert_eq!(drain.remove, vec![id(OLD, D_DEAD)]);
    assert!(drain.kept.contains(&(id(TAG, D_BUSY), OCCUPIED)));
    assert!(drain.kept.contains(&(id(TAG, D_FAIL), LIST_FAILED)));
    assert!(drain.kept.contains(&(id(TAG, D_HANG), LIST_FAILED)));
    assert!(drain.kept.contains(&(id(TAG, D_CLIENT), UNPUBLISHED)));
    assert_eq!(drain.versions, vec![OLD.to_string()]);

    // A stale plan that names the occupied, failing, hanging helper and the bridge client: the
    // host re-checks and keeps them all.
    let stale = DrainPlan {
        retire: vec![
            (busy_pid, vec![id(TAG, D_BUSY)]),
            (failing_pid, vec![id(TAG, D_FAIL)]),
            (hang_pid, vec![id(TAG, D_HANG)]),
            (client_pid, vec![id(TAG, D_CLIENT)]),
        ],
        ..DrainPlan::default()
    };
    let refused = parse_outcome(&sh(&action_script(&stale, Platform::Posix, &quoted_home)));
    assert!(refused.stopped.is_empty(), "{refused:?}");
    assert!(refused.removed_roots.is_empty(), "{refused:?}");
    assert_eq!(refused.kept.len(), 4, "{refused:?}");

    // A forged plan that names every linked dir: nothing is followed or deleted.
    let forged = DrainPlan {
        remove: vec![id(LINKED_TAG, D_LINK), id(TAG, D_LINK)],
        versions: vec![LINKED_VERSION.into()],
        ..DrainPlan::default()
    };
    let jailed = parse_outcome(&sh(&action_script(&forged, Platform::Posix, &quoted_home)));
    assert!(jailed.removed_roots.is_empty(), "{jailed:?}");
    assert!(jailed.removed_versions.is_empty(), "{jailed:?}");
    for what in [
        format!("{}/r/{LINKED_TAG}/{D_LINK}", fx.display()),
        format!("{}/r/{TAG}/{D_LINK}", fx.display()),
        format!("{}/versions/{LINKED_VERSION}", fx.display()),
    ] {
        assert!(
            jailed.kept.contains(&(what, NOT_JAILED.to_string())),
            "{jailed:?}"
        );
    }

    let outcome = parse_outcome(&sh(&action_script(&drain, Platform::Posix, &quoted_home)));
    let mut stopped = outcome.stopped.clone();
    stopped.sort();
    let mut expected = vec![
        (empty_pid, StopPath::Retire),
        (legacy_pid, StopPath::Sigterm),
        (dangling_bridge_pid, StopPath::Sigterm),
    ];
    expected.sort();
    assert_eq!(stopped, expected, "{outcome:?}");
    let mut removed = outcome.removed_roots.clone();
    removed.sort();
    let mut expected: Vec<String> = [&empty, &legacy, &dead]
        .iter()
        .map(|root| root.display().to_string())
        .collect();
    expected.sort();
    assert_eq!(removed, expected, "{outcome:?}");
    assert_eq!(outcome.removed_versions, vec![OLD.to_string()]);
    assert!(
        outcome.kept.contains(&(
            race.display().to_string(),
            "its helper is retiring and still serves 1 session(s)".to_string()
        )),
        "{outcome:?}"
    );

    assert!(!running(empty_pid));
    assert!(!running(legacy_pid));
    assert!(!running(dangling_bridge_pid));
    assert!(!empty.exists());
    assert!(!legacy.exists());
    assert!(!dead.exists());
    assert!(!fx.join("versions").join(OLD).exists());
    assert!(!fx.join("r").join(OLD).exists());
    for pid in [
        race_pid,
        race_bridge_pid,
        busy_pid,
        failing_pid,
        hang_pid,
        client_pid,
    ] {
        assert!(running(pid), "{pid} must still run");
    }
    for root in [&race, &busy, &failing, &hang, &client] {
        assert!(root.join("endpoint.json").is_file(), "{}", root.display());
    }
    for dir in [
        "tag/".to_string() + D_LINK,
        "digest".into(),
        "version".into(),
    ] {
        assert!(outside.join(&dir).join("keep").is_file(), "{dir}");
    }
    assert!(bridge.is_file());
}
