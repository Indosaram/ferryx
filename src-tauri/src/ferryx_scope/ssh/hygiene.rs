//! Retires the remote helpers that earlier Ferryx releases deployed on SSH hosts.

/// Retires remote helpers that own no session (`remove-ssh-remote-helper` todo 8).
///
/// SSH sessions now run in the target's own Ferryx daemon, so a helper root
/// (`~/.ferryx/r/<tag>/<digest>`) only matters while its helper still owns a PTY. The desktop
/// drives this over SSH in two scripts: [`survey_script`] reports every root, its published
/// helper pid and that helper's `pty.list` reply, plus the live helper processes and the
/// `~/.ferryx/versions/<tag>` trees; [`plan`] decides; [`action_script`] re-checks each decision
/// on the host right before it acts. Every doubt keeps the root: a `pty.list` that errors, times
/// out or is malformed counts as occupied, and a helper that serves any occupied root is never
/// stopped. Already-deployed helpers cannot be changed, so this uses only what they serve:
/// `bridge --stdio` for `pty.list` on Unix and the loopback endpoint on Windows. An empty helper
/// is stopped through its own `retire` op, which refuses new sessions and exits once the last one
/// ends, so a session that slips in after the last `pty.list` survives. `bridge --stdio` does not
/// forward `retire`, so on Unix a small Perl client speaks the helper's socket protocol directly;
/// only a helper that predates `retire`, or a host without Perl, gets SIGTERM, after another empty
/// `pty.list`. Nothing is deleted through a symlink or reparse point, nor outside
/// `~/.ferryx/r` and `~/.ferryx/versions`.
///
/// Remove this module in the release after `remove-ssh-remote-helper`, once no deployed helper
/// can still own a session.
pub mod drain {
    use serde_json::Value;
    use std::collections::HashSet;

    /// Seconds one `pty.list` may take before the root counts as occupied.
    pub const LIST_TIMEOUT_SECS: u64 = 5;
    /// Seconds a helper gets to exit after it was asked to stop.
    pub const STOP_WAIT_SECS: u64 = 10;
    /// Bytes of a `pty.list` reply the survey reports; a longer reply lists sessions anyway.
    const LIST_REPLY_LIMIT: usize = 4096;
    /// Bytes a survey or action may print. A root reports at most its hex-encoded `pty.list`
    /// reply plus its names, and each helper process one line, so this covers 128 occupied roots;
    /// the 16 KiB probe limit is exceeded by two of them.
    pub const OUTPUT_LIMIT: usize = 128 * (2 * LIST_REPLY_LIMIT + 1024);

    /// The only replies the host-side re-check accepts as "no session": the helper's whole
    /// `pty.list` answer with an empty list, in either key order serde_json may emit. The host has
    /// no JSON parser, so anything else - more sessions, a nested `"data":[]`, an error - counts
    /// as occupied. The survey's reply is parsed as JSON by [`parse_listing`].
    const EMPTY_REPLIES: [&str; 2] = [r#"{"data":[],"ok":true}"#, r#"{"ok":true,"data":[]}"#];

    pub const OCCUPIED: &str = "its helper lists sessions";
    pub const LIST_FAILED: &str = "its helper did not answer pty.list";
    pub const UNPUBLISHED: &str = "a helper runs from it without publishing it";
    pub const SHARED: &str = "its helper also serves an occupied root";
    pub const NOT_JAILED: &str = "it is a link or resolves outside ~/.ferryx";

    /// How a helper was stopped.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    pub enum StopPath {
        /// Its own `retire` op: it took no new session and exited with none left.
        Retire,
        /// SIGTERM, when `retire` was unreachable; only ever after another empty `pty.list`.
        Sigterm,
    }

    /// The Unix `retire` client: one framed request on the helper's socket, exactly what the
    /// desktop's own `process::call` sends. `$root` is the canonical root; the endpoint must
    /// name `$root/helper.sock`, a socket of this user that is not a link. Prints the helper's
    /// `liveSessions`; any failure exits non-zero. Only core Perl (`Socket`), and no single
    /// quote, since the script passes it inside one.
    pub(super) const RETIRE_CLIENT: &str = r##"use strict; use Socket; my ($root) = @ARGV;
$SIG{ALRM} = sub { exit 3 }; alarm 5;
open(my $f, "<", "$root/endpoint.json") or exit 4; my $ep = do { local $/; <$f> }; close $f;
my ($addr) = $ep =~ /"address"\s*:\s*"([^"\\]*)"/; my ($tok) = $ep =~ /"token"\s*:\s*"([^"\\]*)"/;
my $sock = "$root/helper.sock";
exit 5 unless defined $addr && defined $tok && $addr eq $sock && !-l $sock && -S $sock && -o $sock;
socket(my $s, PF_UNIX, SOCK_STREAM, 0) or exit 6; connect($s, pack_sockaddr_un($sock)) or exit 6;
my $body = "{\"protocol\":1,\"token\":\"$tok\",\"op\":\"retire\",\"params\":{}}";
my $out = pack("N", length $body) . $body;
while (length $out) { my $n = syswrite($s, $out); exit 7 unless $n; substr($out, 0, $n) = ""; }
my $in = "";
while (length $in < 4) { my $n = sysread($s, $in, 4 - length $in, length $in); exit 7 unless $n; }
my $len = unpack("N", $in); exit 8 if $len > 65536;
while (length $in < 4 + $len) { my $n = sysread($s, $in, 4 + $len - length $in, length $in); exit 7 unless $n; }
my $r = substr($in, 4);
exit 9 unless $r =~ /"ok"\s*:\s*true/ && $r =~ /"retiring"\s*:\s*true/;
exit 9 unless $r =~ /"liveSessions"\s*:\s*(\d+)/;
print "$1\n";
"##;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Platform {
        Posix,
        Windows,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Listing {
        /// No live helper was published for the root, so nothing was asked.
        NotQueried,
        Sessions(usize),
        /// The reply was longer than the survey reads (`LIST_REPLY_LIMIT`); only a list of
        /// sessions is, so the root is occupied.
        Oversized,
        Failed(String),
    }

    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    pub struct RootId {
        pub tag: String,
        pub digest: String,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct RootFacts {
        pub id: RootId,
        pub endpoint_pid: Option<u32>,
        pub listing: Listing,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct HelperProcess {
        pub pid: u32,
        pub ppid: Option<u32>,
        pub args: String,
    }

    #[derive(Debug, Default, Clone, PartialEq, Eq)]
    pub struct Survey {
        pub roots: Vec<RootFacts>,
        pub processes: Vec<HelperProcess>,
        pub versions: Vec<String>,
    }

    /// One orphaned or dangling `bridge` process scheduled for host-rechecked reaping.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct BridgeReap {
        pub pid: u32,
        pub root: RootId,
        /// True when this bridge targets a root in [`DrainPlan::retire`]; such bridges are reaped
        /// only inside `fx_retire`/`FxRetire` after the root's daemon is confirmed gone, never by
        /// a top-level reap call.
        pub on_retiring_root: bool,
        /// True when selected because the POSIX parent `sshd` exited (`ppid == 1`) rather than a
        /// dead/retiring root; re-verified on the host before signalling.
        pub require_orphan_ppid: bool,
    }

    #[derive(Debug, Default, Clone, PartialEq, Eq)]
    pub struct DrainPlan {
        /// Helpers to stop, each with every surveyed root it serves.
        pub retire: Vec<(u32, Vec<RootId>)>,
        /// Orphaned or dangling `bridge` processes whose daemon is dead/retiring or whose
        /// parent exited (`ppid == 1` on POSIX) and that do not reference any kept root.
        pub reap_bridges: Vec<BridgeReap>,
        /// Roots no live helper serves.
        pub remove: Vec<RootId>,
        pub versions: Vec<String>,
        pub kept: Vec<(RootId, &'static str)>,
    }

    impl DrainPlan {
        pub fn has_work(&self) -> bool {
            !(self.retire.is_empty()
                && self.reap_bridges.is_empty()
                && self.remove.is_empty()
                && self.versions.is_empty())
        }
    }

    /// What the action script did, as the host reported it.
    #[derive(Debug, Default, Clone, PartialEq, Eq)]
    pub struct DrainOutcome {
        pub stopped: Vec<(u32, StopPath)>,
        pub removed_roots: Vec<String>,
        pub removed_versions: Vec<String>,
        pub kept: Vec<(String, String)>,
    }

    fn valid_component(value: &str) -> bool {
        !value.is_empty()
            && value.len() <= 128
            && value != "."
            && value != ".."
            && value
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    }

    fn component_char(c: char) -> bool {
        c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')
    }

    fn root_marker(platform: Platform, id: &RootId) -> String {
        match platform {
            Platform::Posix => format!("/.ferryx/r/{}/{}", id.tag, id.digest),
            Platform::Windows => format!("\\.ferryx\\r\\{}\\{}", id.tag, id.digest),
        }
    }

    fn version_marker(platform: Platform, tag: &str) -> String {
        match platform {
            Platform::Posix => format!("/.ferryx/versions/{tag}/"),
            Platform::Windows => format!("\\.ferryx\\versions\\{tag}\\"),
        }
    }

    /// True when `args` names `marker` as a whole path (a root marker must not match a longer
    /// sibling name). Windows paths compare case-insensitively.
    fn mentions(platform: Platform, args: &str, marker: &str, whole: bool) -> bool {
        let (args, marker) = match platform {
            Platform::Posix => (args.to_string(), marker.to_string()),
            Platform::Windows => (args.to_ascii_lowercase(), marker.to_ascii_lowercase()),
        };
        args.match_indices(&marker).any(|(at, _)| {
            !whole
                || !args[at + marker.len()..]
                    .chars()
                    .next()
                    .is_some_and(component_char)
        })
    }

    /// The regex the host matches helper command lines against: POSIX ERE for `grep -E`, .NET
    /// for PowerShell `-match`. Markers hold only path separators and component characters.
    fn marker_regex(platform: Platform, marker: &str, whole: bool) -> String {
        let escaped = marker.replace('\\', "\\\\").replace('.', "\\.");
        match (platform, whole) {
            (_, false) => escaped,
            (Platform::Posix, true) => format!("{escaped}([^A-Za-z0-9._-]|$)"),
            (Platform::Windows, true) => format!("{escaped}(?![A-Za-z0-9._-])"),
        }
    }

    /// Reads the first frame of a `pty.list` reply (4-byte big-endian length, then JSON).
    pub fn parse_listing(hex: &str) -> Listing {
        let bytes = match decode_hex(hex.trim()) {
            Some(bytes) => bytes,
            None => return Listing::Failed("reply is not hex".into()),
        };
        let Some(header) = bytes.get(..4) else {
            return Listing::Failed("reply has no frame".into());
        };
        let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let Some(body) = bytes.get(4..4 + len) else {
            if 4 + len > LIST_REPLY_LIMIT && bytes.len() == LIST_REPLY_LIMIT {
                return Listing::Oversized;
            }
            return Listing::Failed("reply frame is truncated".into());
        };
        let reply: Value = match serde_json::from_slice(body) {
            Ok(reply) => reply,
            Err(error) => return Listing::Failed(format!("reply is not JSON: {error}")),
        };
        if reply.get("ok").and_then(Value::as_bool) != Some(true) {
            let error = reply
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("helper refused pty.list");
            return Listing::Failed(error.to_string());
        }
        match reply.get("data").and_then(Value::as_array) {
            Some(sessions) => Listing::Sessions(sessions.len()),
            None => Listing::Failed("pty.list data is not a list".into()),
        }
    }

    /// A reply frame (4-byte big-endian length, then `body`) as the lowercase hex `od` prints.
    fn frame_hex(body: &str) -> String {
        (body.len() as u32)
            .to_be_bytes()
            .iter()
            .chain(body.as_bytes())
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn decode_hex(hex: &str) -> Option<Vec<u8>> {
        if !hex.len().is_multiple_of(2) {
            return None;
        }
        (0..hex.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(hex.get(at..at + 2)?, 16).ok())
            .collect()
    }

    /// Parses the survey report. A report without its end marker was cut short and is refused,
    /// so a partial view never drives an action. Names outside the expected component alphabet
    /// are skipped and therefore never touched.
    pub fn parse_survey(stdout: &[u8]) -> Result<Survey, String> {
        let text = String::from_utf8_lossy(stdout);
        let mut survey = Survey::default();
        let mut complete = false;
        for line in text.lines() {
            let line = line.trim_end_matches('\r');
            let mut fields = line.splitn(5, '\t');
            match fields.next() {
                Some("FERRYX_DRAIN_ROOT") => {
                    let (Some(tag), Some(digest), Some(pid), Some(listing)) =
                        (fields.next(), fields.next(), fields.next(), fields.next())
                    else {
                        return Err(format!("malformed survey line: {line}"));
                    };
                    if !valid_component(tag) || !valid_component(digest) {
                        continue;
                    }
                    let listing = if listing == "-" {
                        Listing::NotQueried
                    } else if listing == "big" {
                        Listing::Oversized
                    } else if let Some(hex) = listing.strip_prefix("ok:") {
                        parse_listing(hex)
                    } else if let Some(error) = listing.strip_prefix("err:") {
                        Listing::Failed(error.to_string())
                    } else {
                        Listing::Failed(format!("unknown listing: {listing}"))
                    };
                    survey.roots.push(RootFacts {
                        id: RootId {
                            tag: tag.to_string(),
                            digest: digest.to_string(),
                        },
                        endpoint_pid: pid.parse().ok().filter(|pid| *pid > 0),
                        listing,
                    });
                }
                Some("FERRYX_DRAIN_PROC") => {
                    let rest: Vec<&str> = fields.collect();
                    let (pid_str, ppid, args) = match rest.as_slice() {
                        [pid, ppid, tail @ ..]
                            if !tail.is_empty()
                                && !ppid.trim().is_empty()
                                && ppid.trim().chars().all(|c| c.is_ascii_digit()) =>
                        {
                            let parsed_ppid = ppid
                                .trim()
                                .parse::<u32>()
                                .map_err(|_| format!("malformed survey ppid: {line}"))?;
                            (*pid, Some(parsed_ppid), tail.join("\t"))
                        }
                        [pid, tail @ ..] => (*pid, None, tail.join("\t")),
                        _ => return Err(format!("malformed survey line: {line}")),
                    };
                    let pid = pid_str
                        .trim()
                        .parse()
                        .map_err(|_| format!("malformed survey pid: {line}"))?;
                    survey.processes.push(HelperProcess { pid, ppid, args });
                }
                Some("FERRYX_DRAIN_VERSION") => {
                    if let Some(tag) = fields.next().filter(|tag| valid_component(tag)) {
                        survey.versions.push(tag.to_string());
                    }
                }
                Some("FERRYX_DRAIN_END") => complete = true,
                _ => {}
            }
        }
        if complete {
            Ok(survey)
        } else {
            Err("helper survey ended before its end marker".into())
        }
    }

    /// A helper daemon, as opposed to a `bridge` client of one (same binary, same name). Windows
    /// reports a command line with every argument quoted (`"daemon" "--root" ...`).
    fn is_daemon(args: &str) -> bool {
        args.split_whitespace()
            .any(|word| word.trim_matches('"') == "daemon")
    }

    /// A `bridge` client process (`bridge --mux` / `bridge --stdio`), never a daemon.
    fn is_bridge(args: &str) -> bool {
        !is_daemon(args)
            && args
                .split_whitespace()
                .any(|word| word.trim_matches('"') == "bridge")
    }

    /// True when a POSIX `bridge` process has been reparented to init (`ppid == 1`, meaning its
    /// parent `sshd` exited) and is not published as `root`'s endpoint pid.
    fn is_orphaned_posix_bridge(
        platform: Platform,
        process: &HelperProcess,
        endpoint_pid: Option<u32>,
    ) -> bool {
        platform == Platform::Posix
            && process.ppid == Some(1)
            && is_bridge(&process.args)
            && endpoint_pid != Some(process.pid)
    }

    /// The live helper serving `root`: its published pid when that process is a live helper,
    /// else any live helper whose command line names the root (ignoring orphaned POSIX bridge
    /// processes whose parent `sshd` is dead unless they are named as the published pid).
    fn live_pid(survey: &Survey, platform: Platform, root: &RootFacts) -> Option<u32> {
        if let Some(pid) = root.endpoint_pid {
            if survey
                .processes
                .iter()
                .any(|process| process.pid == pid && is_daemon(&process.args))
            {
                return Some(pid);
            }
        }
        let marker = root_marker(platform, &root.id);
        survey
            .processes
            .iter()
            .find(|process| {
                !is_orphaned_posix_bridge(platform, process, root.endpoint_pid)
                    && mentions(platform, &process.args, &marker, true)
            })
            .map(|process| process.pid)
    }

    /// Extracts a validated `<tag>/<digest>` [`RootId`] from a helper's command line when it
    /// mentions `.ferryx/r/<tag>/<digest>` (POSIX) or `\.ferryx\r\<tag>\<digest>` (Windows).
    /// Returns `None` if no valid root marker is present, keeping bridge reaping fail-closed.
    fn extract_root_id(platform: Platform, args: &str) -> Option<RootId> {
        let (needle, sep) = match platform {
            Platform::Posix => ("/.ferryx/r/", '/'),
            Platform::Windows => ("\\.ferryx\\r\\", '\\'),
        };
        let search_haystack = match platform {
            Platform::Posix => args.to_string(),
            Platform::Windows => args.to_ascii_lowercase(),
        };
        let mut offset = 0;
        while let Some(pos) = search_haystack[offset..].find(needle) {
            let start = offset + pos + needle.len();
            let rest = &args[start..];
            if let Some((tag, after_tag)) = rest.split_once(sep) {
                let digest_len = after_tag
                    .bytes()
                    .take_while(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')
                    })
                    .count();
                let digest = &after_tag[..digest_len];
                if valid_component(tag) && valid_component(digest) {
                    return Some(RootId {
                        tag: tag.to_string(),
                        digest: digest.to_string(),
                    });
                }
            }
            offset = start;
        }
        None
    }

    /// Identifies orphaned or dangling `bridge` processes whose target daemon is dead or being
    /// retired, or whose POSIX parent `sshd` died (`ppid == 1`). Never touches any process named
    /// as a root's published endpoint pid, referencing any kept (occupied/failed/unpublished)
    /// root, or lacking a validated `.ferryx/r/<tag>/<digest>` root marker.
    fn plan_bridge_reaps(
        survey: &Survey,
        platform: Platform,
        drain: &DrainPlan,
    ) -> Vec<BridgeReap> {
        let published_pids: HashSet<u32> = survey
            .roots
            .iter()
            .filter_map(|root| root.endpoint_pid)
            .collect();
        let kept_markers: Vec<String> = drain
            .kept
            .iter()
            .map(|(root_id, _)| root_marker(platform, root_id))
            .collect();
        let retiring_roots: Vec<(&RootId, String)> = drain
            .retire
            .iter()
            .flat_map(|(_, roots)| roots.iter())
            .map(|root_id| (root_id, root_marker(platform, root_id)))
            .collect();
        let removed_roots: Vec<(&RootId, String)> = drain
            .remove
            .iter()
            .map(|root_id| (root_id, root_marker(platform, root_id)))
            .collect();

        let mut planned = Vec::new();
        for process in &survey.processes {
            if !is_bridge(&process.args) || published_pids.contains(&process.pid) {
                continue;
            }
            if kept_markers
                .iter()
                .any(|marker| mentions(platform, &process.args, marker, true))
            {
                continue;
            }
            if let Some((root_id, _)) = retiring_roots
                .iter()
                .find(|(_, marker)| mentions(platform, &process.args, marker, true))
            {
                planned.push(BridgeReap {
                    pid: process.pid,
                    root: (*root_id).clone(),
                    on_retiring_root: true,
                    require_orphan_ppid: false,
                });
                continue;
            }
            if let Some((root_id, _)) = removed_roots
                .iter()
                .find(|(_, marker)| mentions(platform, &process.args, marker, true))
            {
                planned.push(BridgeReap {
                    pid: process.pid,
                    root: (*root_id).clone(),
                    on_retiring_root: false,
                    require_orphan_ppid: false,
                });
                continue;
            }
            if platform == Platform::Posix && process.ppid == Some(1) {
                if let Some(root_id) = extract_root_id(platform, &process.args) {
                    planned.push(BridgeReap {
                        pid: process.pid,
                        root: root_id,
                        on_retiring_root: false,
                        require_orphan_ppid: true,
                    });
                }
            }
        }
        planned
    }

    pub fn plan(survey: &Survey, platform: Platform) -> DrainPlan {
        enum Decision {
            Remove,
            Retire(u32),
            Keep(Option<u32>, &'static str),
        }
        // Only a published pid that is a helper daemon is ever stopped; a `bridge` client of
        // the same binary that names the root keeps it.
        let published_daemon = |pid: u32| {
            survey
                .processes
                .iter()
                .any(|process| process.pid == pid && is_daemon(&process.args))
        };
        let decisions: Vec<(&RootFacts, Decision)> = survey
            .roots
            .iter()
            .map(|root| {
                let decision = match live_pid(survey, platform, root) {
                    None => Decision::Remove,
                    Some(pid) if root.endpoint_pid != Some(pid) || !published_daemon(pid) => {
                        Decision::Keep(Some(pid), UNPUBLISHED)
                    }
                    Some(pid) => match root.listing {
                        Listing::Sessions(0) => Decision::Retire(pid),
                        Listing::Sessions(_) | Listing::Oversized => {
                            Decision::Keep(Some(pid), OCCUPIED)
                        }
                        Listing::NotQueried | Listing::Failed(_) => {
                            Decision::Keep(Some(pid), LIST_FAILED)
                        }
                    },
                };
                (root, decision)
            })
            .collect();

        // A helper is stopped only when every root it serves agrees.
        let blocked: HashSet<u32> = decisions
            .iter()
            .filter_map(|(_, decision)| match decision {
                Decision::Keep(pid, _) => *pid,
                _ => None,
            })
            .collect();

        let mut drain = DrainPlan::default();
        for (root, decision) in decisions {
            match decision {
                Decision::Remove => drain.remove.push(root.id.clone()),
                Decision::Keep(_, reason) => drain.kept.push((root.id.clone(), reason)),
                Decision::Retire(pid) if blocked.contains(&pid) => {
                    drain.kept.push((root.id.clone(), SHARED))
                }
                Decision::Retire(pid) => {
                    match drain.retire.iter_mut().find(|(owner, _)| *owner == pid) {
                        Some((_, roots)) => roots.push(root.id.clone()),
                        None => drain.retire.push((pid, vec![root.id.clone()])),
                    }
                }
            }
        }

        drain.reap_bridges = plan_bridge_reaps(survey, platform, &drain);

        let stopping: HashSet<u32> = drain
            .retire
            .iter()
            .map(|(pid, _)| *pid)
            .chain(drain.reap_bridges.iter().map(|bridge| bridge.pid))
            .collect();
        drain.versions = survey
            .versions
            .iter()
            .filter(|tag| !drain.kept.iter().any(|(root, _)| &root.tag == *tag))
            .filter(|tag| {
                let marker = version_marker(platform, tag);
                !survey.processes.iter().any(|process| {
                    !stopping.contains(&process.pid)
                        && mentions(platform, &process.args, &marker, false)
                })
            })
            .cloned()
            .collect();
        drain
    }

    pub fn parse_outcome(stdout: &[u8]) -> DrainOutcome {
        let text = String::from_utf8_lossy(stdout);
        let mut outcome = DrainOutcome::default();
        for line in text.lines() {
            let mut fields = line.trim_end_matches('\r').splitn(3, '\t');
            match (fields.next(), fields.next(), fields.next()) {
                (Some("FERRYX_DRAIN_STOPPED"), Some(pid), via) => {
                    let via = match via {
                        Some("retire") => StopPath::Retire,
                        Some("sigterm") => StopPath::Sigterm,
                        _ => continue,
                    };
                    if let Ok(pid) = pid.parse() {
                        outcome.stopped.push((pid, via));
                    }
                }
                (Some("FERRYX_DRAIN_REMOVED"), Some(root), _) => {
                    outcome.removed_roots.push(root.to_string())
                }
                (Some("FERRYX_DRAIN_VERSION_REMOVED"), Some(tag), _) => {
                    outcome.removed_versions.push(tag.to_string())
                }
                (Some("FERRYX_DRAIN_KEPT"), Some(what), why) => outcome
                    .kept
                    .push((what.to_string(), why.unwrap_or_default().to_string())),
                _ => {}
            }
        }
        outcome
    }

    /// The `pty.list` request as a `printf` format: a 4-byte big-endian length in octal escapes,
    /// then the JSON. `bridge --stdio` adds the token.
    fn posix_list_frame() -> String {
        let body = r#"{"protocol":1,"op":"pty.list","params":{}}"#;
        let header: String = (body.len() as u32)
            .to_be_bytes()
            .iter()
            .map(|byte| format!("\\{byte:03o}"))
            .collect();
        format!("{header}{body}")
    }

    /// `home` is the remote home as a quoted shell (POSIX) or PowerShell literal.
    fn posix_prelude(home: &str) -> String {
        format!(
            r#"fx={home}/.ferryx
ps -p $$ -o pid= -o ppid= -o stat= -o comm= >/dev/null 2>&1 || exit 1
fx_out=$(mktemp "${{TMPDIR:-/tmp}}/ferryx-drain.XXXXXX") || exit 1
trap 'rm -f "$fx_out" "$fx_out.late"' EXIT
fx_alive() {{ kill -0 "$1" 2>/dev/null || return 1; s=$(ps -p "$1" -o stat= -o comm= 2>/dev/null | sed 's/^ *//') || return 1; case "$s" in Z*|'') return 1;; esac; printf '%s\n' "$s" | grep -Eq '[ /]ferryx-remote-h(elper)? *$' || return 1; ps -p "$1" -o args= 2>/dev/null | grep -Eq '(^| )daemon( |$)'; }}
fx_bridge_alive() {{ kill -0 "$1" 2>/dev/null || return 1; s=$(ps -p "$1" -o stat= -o comm= 2>/dev/null | sed 's/^ *//') || return 1; case "$s" in Z*|'') return 1;; esac; printf '%s\n' "$s" | grep -Eq '[ /]ferryx-remote-h(elper)? *$' || return 1; a=$(ps -p "$1" -o args= 2>/dev/null) || return 1; printf '%s\n' "$a" | grep -Eq '(^| )bridge( |$)' || return 1; if printf '%s\n' "$a" | grep -Eq '(^| )daemon( |$)'; then return 1; fi; return 0; }}
fx_bridge_ppid() {{ ps -p "$1" -o ppid= 2>/dev/null | tr -d ' \t\r\n'; }}
fx_ep_pid() {{ [ -f "$1/endpoint.json" ] && tr -d ' \t\r\n' < "$1/endpoint.json" 2>/dev/null | sed -n 's/.*"pid":\([0-9][0-9]*\).*/\1/p'; }}
fx_procs() {{ ps -u "$(id -u)" -o pid= -o ppid= -o stat= -o comm= 2>/dev/null | while read -r p pp st c; do case "$st" in Z*) continue;; esac; case "$c" in *ferryx-remote-h|*ferryx-remote-helper) printf '%s\t%s\t%s\n' "$p" "$pp" "$(ps -p "$p" -o args= 2>/dev/null)";; esac; done; }}
fx_mentioned() {{ fx_procs | cut -f3- | grep -Eq -- "$1"; }}
fx_daemon_mentioned() {{ fx_procs | cut -f3- | grep -E '(^| )daemon( |$)' | grep -Eq -- "$1"; }}
fx_list() {{
  fx_err=; tag=$(basename "$(dirname "$1")"); bin=
  for b in "$fx/versions/$tag/bin/ferryx-remote-helper" "$fx/bin/ferryx-remote-helper"; do if [ -x "$b" ]; then bin=$b; break; fi; done
  if [ -z "$bin" ]; then fx_err='no helper binary'; return 1; fi
  : > "$fx_out"
  printf '{frame}' | "$bin" bridge --stdio --root "$1" > "$fx_out" 2>/dev/null &
  bp=$!
  # The watchdog kills only this bridge; once it has fired it is left to exit by itself, so no
  # signal goes to a pid that may already be reaped.
  ( sleep {list_secs}; : > "$fx_out.late"; kill -9 "$bp" ) >/dev/null 2>&1 &
  wp=$!
  wait "$bp"; rc=$?
  if [ -e "$fx_out.late" ]; then wait "$wp" 2>/dev/null; rm -f "$fx_out.late"; else kill "$wp" 2>/dev/null; wait "$wp" 2>/dev/null; fi
  if [ "$rc" -ne 0 ]; then fx_err="bridge exited $rc"; return 1; fi
  if [ ! -s "$fx_out" ]; then fx_err='empty reply'; return 1; fi
}}
fx_empty() {{ h=$(od -An -v -tx1 "$fx_out" | tr -d ' \n'); [ "$h" = "{empty_a}" ] || [ "$h" = "{empty_b}" ]; }}
"#,
            frame = posix_list_frame(),
            list_secs = LIST_TIMEOUT_SECS,
            empty_a = frame_hex(EMPTY_REPLIES[0]),
            empty_b = frame_hex(EMPTY_REPLIES[1]),
        )
    }

    fn windows_prelude(home: &str) -> String {
        let timeout_ms = LIST_TIMEOUT_SECS * 1000;
        format!(
            r#"$fx = Join-Path {home} '.ferryx'
function FxOut([string]$line) {{ [Console]::Out.WriteLine($line) }}
function FxProcs {{ @(Get-CimInstance Win32_Process -Filter "Name='ferryx-remote-helper.exe'" -ErrorAction SilentlyContinue | ForEach-Object {{ [pscustomobject]@{{ Id = [int]$_.ProcessId; Ppid = [int]$_.ParentProcessId; Args = [string]$_.CommandLine }} }}) }}
function FxAlive([int]$id) {{ $p = Get-CimInstance Win32_Process -Filter "ProcessId=$id" -ErrorAction SilentlyContinue; [bool]($p -and $p.Name -eq 'ferryx-remote-helper.exe' -and ([string]$p.CommandLine) -match '(^|\s)"?daemon"?(\s|$)') }}
function FxBridgeAlive([int]$id) {{ $p = Get-CimInstance Win32_Process -Filter "ProcessId=$id" -ErrorAction SilentlyContinue; [bool]($p -and $p.Name -eq 'ferryx-remote-helper.exe' -and ([string]$p.CommandLine) -match '(^|\s)"?bridge"?(\s|$)' -and -not (([string]$p.CommandLine) -match '(^|\s)"?daemon"?(\s|$)')) }}
function FxEp([string]$root) {{ try {{ $r = $root -replace '^\\\\\?\\', ''; $f = [IO.Path]::Combine($r, 'endpoint.json'); if (-not [IO.File]::Exists($f)) {{ return $null }}; [IO.File]::ReadAllText($f) | ConvertFrom-Json }} catch {{ $null }} }}
function FxLinked([string]$p) {{ (([IO.File]::GetAttributes($p)) -band [IO.FileAttributes]::ReparsePoint) -ne 0 }}
function FxMentioned([string]$re) {{ [bool](FxProcs | Where-Object {{ $_.Args -match $re }}) }}
function FxDaemonMentioned([string]$re) {{ [bool](FxProcs | Where-Object {{ $_.Args -match '(^|\s)"?daemon"?(\s|$)' -and $_.Args -match $re }}) }}
function FxRead($s, [byte[]]$b) {{ $o = 0; while ($o -lt $b.Length) {{ $n = $s.Read($b, $o, $b.Length - $o); if ($n -le 0) {{ throw 'helper closed the connection' }}; $o += $n }} }}
function FxCall([string]$root, [string]$op) {{
  $ep = FxEp $root; if (-not $ep) {{ throw 'no endpoint' }}
  $i = $ep.address.LastIndexOf(':'); $h = $ep.address.Substring(0, $i).Trim('[', ']'); $port = [int]$ep.address.Substring($i + 1)
  if (-not [Net.IPAddress]::IsLoopback([Net.IPAddress]::Parse($h))) {{ throw 'endpoint is not loopback' }}
  $c = New-Object Net.Sockets.TcpClient
  try {{
    if (-not $c.ConnectAsync($h, $port).Wait({timeout_ms})) {{ throw 'connect timed out' }}
    $c.ReceiveTimeout = {timeout_ms}; $c.SendTimeout = {timeout_ms}; $s = $c.GetStream()
    $body = [Text.Encoding]::UTF8.GetBytes((@{{ protocol = 1; token = [string]$ep.token; op = $op; params = @{{}} }} | ConvertTo-Json -Compress))
    $hdr = [BitConverter]::GetBytes([uint32]$body.Length); [Array]::Reverse($hdr)
    $s.Write($hdr, 0, 4); $s.Write($body, 0, $body.Length)
    $rh = New-Object byte[] 4; FxRead $s $rh
    $len = [int64]$rh[0] * 16777216 + [int64]$rh[1] * 65536 + [int64]$rh[2] * 256 + [int64]$rh[3]
    if ($len -gt {limit}) {{ throw 'FX_OVERSIZED' }}
    $rb = New-Object byte[] $len; FxRead $s $rb
    return ,([byte[]]($rh + $rb))
  }} finally {{ $c.Close() }}
}}
function FxEmpty([byte[]]$frame) {{ $t = [Text.Encoding]::UTF8.GetString($frame, 4, $frame.Length - 4); $t -ceq '{empty_a}' -or $t -ceq '{empty_b}' }}
"#,
            limit = LIST_REPLY_LIMIT,
            empty_a = EMPTY_REPLIES[0],
            empty_b = EMPTY_REPLIES[1],
        )
    }

    /// Reports every helper root, live helper process and versions tree; changes nothing.
    pub fn survey_script(platform: Platform, home: &str) -> String {
        match platform {
            Platform::Posix => format!(
                r#"{prelude}fx_procs | while IFS= read -r line; do printf 'FERRYX_DRAIN_PROC\t%s\n' "$line"; done
for v in "$fx"/versions/*; do if [ -d "$v" ] && [ ! -L "$v" ]; then printf 'FERRYX_DRAIN_VERSION\t%s\n' "${{v##*/}}"; fi; done
for root in "$fx"/r/*/*; do
  if [ -L "$root" ] || [ -L "$(dirname "$root")" ] || [ ! -d "$root" ]; then continue; fi
  pid=$(fx_ep_pid "$root"); listing=-
  if [ -n "$pid" ] && fx_alive "$pid"; then
    if fx_list "$root"; then listing="ok:$(dd bs={limit} count=1 if="$fx_out" 2>/dev/null | od -An -v -tx1 | tr -d ' \n')"; else listing="err:$fx_err"; fi
  fi
  printf 'FERRYX_DRAIN_ROOT\t%s\t%s\t%s\t%s\n' "$(basename "$(dirname "$root")")" "${{root##*/}}" "${{pid:--}}" "$listing"
done
printf 'FERRYX_DRAIN_END\n'
"#,
                prelude = posix_prelude(home),
                limit = LIST_REPLY_LIMIT,
            ),
            Platform::Windows => format!(
                r#"{prelude}foreach ($p in FxProcs) {{ FxOut ("FERRYX_DRAIN_PROC`t" + $p.Id + "`t" + $p.Ppid + "`t" + ($p.Args -replace '[\t\r\n]', ' ')) }}
$vd = Join-Path $fx 'versions'
if ([IO.Directory]::Exists($vd)) {{ foreach ($v in [IO.Directory]::GetDirectories($vd)) {{ if (FxLinked $v) {{ continue }}; FxOut ("FERRYX_DRAIN_VERSION`t" + [IO.Path]::GetFileName($v)) }} }}
$rd = Join-Path $fx 'r'
if ([IO.Directory]::Exists($rd)) {{ foreach ($t in [IO.Directory]::GetDirectories($rd)) {{ if (FxLinked $t) {{ continue }}; foreach ($root in [IO.Directory]::GetDirectories($t)) {{
  if (FxLinked $root) {{ continue }}
  $ep = FxEp $root; $id = '-'; $listing = '-'
  if ($ep -and $ep.pid) {{
    $id = [string]$ep.pid
    if (FxAlive ([int]$ep.pid)) {{
      try {{ $f = FxCall $root 'pty.list'; $listing = 'ok:' + (($f | ForEach-Object {{ $_.ToString('x2') }}) -join '') }}
      catch {{ if ($_.Exception.Message -ceq 'FX_OVERSIZED') {{ $listing = 'big' }} else {{ $listing = 'err:' + ($_.Exception.Message -replace '[\t\r\n]', ' ') }} }}
    }}
  }}
  FxOut ("FERRYX_DRAIN_ROOT`t" + [IO.Path]::GetFileName($t) + "`t" + [IO.Path]::GetFileName($root) + "`t" + $id + "`t" + $listing)
}} }} }}
FxOut 'FERRYX_DRAIN_END'
"#,
                prelude = windows_prelude(home),
            ),
        }
    }

    /// Carries out `plan`, re-checking every decision on the host first: a helper is stopped
    /// only if it is still the published helper of each of its roots and a fresh `pty.list`
    /// is empty; a root is removed only if no live helper serves or names it; a versions tree
    /// only if no root is left under its tag and no live helper runs from it.
    pub fn action_script(plan: &DrainPlan, platform: Platform, home: &str) -> String {
        match platform {
            Platform::Posix => posix_action_script(plan, home),
            Platform::Windows => windows_action_script(plan, home),
        }
    }

    fn posix_action_script(plan: &DrainPlan, home: &str) -> String {
        let mut script = posix_prelude(home);
        let retiring_bridges = plan
            .reap_bridges
            .iter()
            .filter(|bridge| bridge.on_retiring_root)
            .map(|bridge| bridge.pid.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        script.push_str(&format!(
            r#"fx_retire_bridges="{retiring_bridges}"
fx_keep() {{ printf 'FERRYX_DRAIN_KEPT\t%s\t%s\n' "$1" "$2"; }}
fx_keep_pairs() {{ why=$1; shift; while [ $# -ge 2 ]; do fx_keep "$1" "$why"; shift 2; done; }}
fx_jailed() {{
  # $1 is r or versions, then each component below it: none may be a symlink, and the canonical
  # path must be exactly that path below the canonical base.
  base=$1; shift; want=$(cd -P "$fx/$base" 2>/dev/null && pwd -P) || return 1; p=$fx/$base
  for c in "$@"; do p=$p/$c; want=$want/$c; if [ -L "$p" ] || [ ! -d "$p" ]; then return 1; fi; done
  [ "$(cd -P "$p" 2>/dev/null && pwd -P)" = "$want" ]
}}
fx_retire_op() {{
  command -v perl >/dev/null 2>&1 || return 1
  c=$(cd -P "$1" 2>/dev/null && pwd -P) || return 1
  out=$(perl -e '{retire_client}' "$c" 2>/dev/null) || return 1
  case "$out" in ''|*[!0-9]*) return 1;; esac
  printf '%s\n' "$out"
}}
fx_reap_bridge_root() {{
  bp=$1; rdir=$2; re=$3; req_orphan=$4
  if ! fx_bridge_alive "$bp"; then return 0; fi
  a=$(ps -p "$bp" -o args= 2>/dev/null) || return 0
  printf '%s\n' "$a" | grep -Eq -- "$re" || return 0
  if [ "$req_orphan" = 1 ] && [ "$(fx_bridge_ppid "$bp")" != 1 ]; then return 0; fi
  ep=$(fx_ep_pid "$rdir")
  if [ -n "$ep" ] && fx_alive "$ep"; then return 0; fi
  if fx_daemon_mentioned "$re"; then return 0; fi
  kill -TERM "$bp" 2>/dev/null
  n=0; while fx_bridge_alive "$bp" && [ "$n" -lt 2 ]; do sleep 1; n=$((n+1)); done
  if fx_bridge_alive "$bp"; then kill -KILL "$bp" 2>/dev/null; sleep 1; fi
  if ! fx_bridge_alive "$bp"; then printf 'FERRYX_DRAIN_STOPPED\t%s\tsigterm\n' "$bp"; fi
}}
fx_reap_bridges_for() {{
  for bp in $fx_retire_bridges; do
    fx_reap_bridge_root "$bp" "$1" "$2" 0
  done
}}
fx_remove_root() {{
  if [ ! -e "$1" ] && [ ! -L "$1" ]; then return 0; fi
  if ! fx_jailed r "$(basename "$(dirname "$1")")" "$(basename "$1")"; then fx_keep "$1" '{not_jailed}'; return 0; fi
  if fx_mentioned "$2"; then fx_keep "$1" '{unpublished}'; return 0; fi
  pid=$(fx_ep_pid "$1")
  if [ -n "$pid" ] && fx_alive "$pid"; then fx_keep "$1" 'its helper is live'; return 0; fi
  if rm -rf -- "$1"; then printf 'FERRYX_DRAIN_REMOVED\t%s\n' "$1"; else fx_keep "$1" 'remove failed'; fi
  rmdir -- "$(dirname "$1")" 2>/dev/null; return 0
}}
fx_retire() {{
  pid=$1; shift
  if fx_alive "$pid"; then
    moved=; i=0
    for a in "$@"; do i=$((i+1)); if [ $((i % 2)) -eq 1 ]; then ep=$(fx_ep_pid "$a"); if [ -n "$ep" ] && [ "$ep" != "$pid" ]; then moved=1; fi; fi; done
    if [ -n "$moved" ]; then fx_keep_pairs 'its endpoint moved to another helper' "$@"; return 0; fi
    if ! fx_list "$1" || ! fx_empty; then fx_keep_pairs '{occupied} or did not answer pty.list' "$@"; return 0; fi
    if live=$(fx_retire_op "$1"); then
      via=retire
      if [ "$live" != 0 ]; then fx_keep_pairs "its helper is retiring and still serves $live session(s)" "$@"; return 0; fi
    else
      # retire is unreachable (a helper older than it, or no Perl): SIGTERM, after another empty list.
      if ! fx_list "$1" || ! fx_empty; then fx_keep_pairs '{occupied} or did not answer pty.list' "$@"; return 0; fi
      via=sigterm; kill -TERM "$pid" 2>/dev/null
    fi
    n=0; while fx_alive "$pid" && [ "$n" -lt {stop_secs} ]; do sleep 1; n=$((n+1)); done
    if fx_alive "$pid"; then fx_keep_pairs "its helper did not exit after $via" "$@"; return 0; fi
    printf 'FERRYX_DRAIN_STOPPED\t%s\t%s\n' "$pid" "$via"
  fi
  while [ $# -ge 2 ]; do
    ep=$(fx_ep_pid "$1")
    if [ -n "$ep" ] && fx_alive "$ep"; then fx_keep "$1" 'its helper is live'; shift 2; continue; fi
    if fx_daemon_mentioned "$2"; then fx_keep "$1" '{unpublished}'; shift 2; continue; fi
    fx_reap_bridges_for "$1" "$2"
    fx_remove_root "$1" "$2"
    shift 2
  done
}}
fx_remove_version() {{
  if [ ! -e "$fx/versions/$1" ] && [ ! -L "$fx/versions/$1" ]; then return 0; fi
  if [ -n "$(ls -A "$fx/r/$1" 2>/dev/null)" ]; then fx_keep "$fx/versions/$1" 'runtime roots remain'; return 0; fi
  if ! fx_jailed versions "$1"; then fx_keep "$fx/versions/$1" '{not_jailed}'; return 0; fi
  if fx_mentioned "$2"; then fx_keep "$fx/versions/$1" 'a helper runs from it'; return 0; fi
  if rm -rf -- "$fx/versions/$1"; then printf 'FERRYX_DRAIN_VERSION_REMOVED\t%s\n' "$1"; else fx_keep "$fx/versions/$1" 'remove failed'; fi
  rmdir -- "$fx/r/$1" 2>/dev/null; return 0
}}
"#,
            retiring_bridges = retiring_bridges,
            unpublished = UNPUBLISHED,
            occupied = OCCUPIED,
            not_jailed = NOT_JAILED,
            retire_client = RETIRE_CLIENT,
            stop_secs = STOP_WAIT_SECS,
        ));
        // Every name below passed `valid_component`, so it needs no quoting beyond the
        // double quotes that keep `$fx` intact.
        let pair = |id: &RootId| {
            format!(
                " \"$fx/r/{}/{}\" '{}'",
                id.tag,
                id.digest,
                marker_regex(Platform::Posix, &root_marker(Platform::Posix, id), true)
            )
        };
        for (pid, roots) in &plan.retire {
            script.push_str(&format!("fx_retire {pid}"));
            roots.iter().for_each(|id| script.push_str(&pair(id)));
            script.push('\n');
        }
        for bridge in plan.reap_bridges.iter().filter(|b| !b.on_retiring_root) {
            let req_orphan = u8::from(bridge.require_orphan_ppid);
            script.push_str(&format!(
                "fx_reap_bridge_root {}{} {req_orphan}\n",
                bridge.pid,
                pair(&bridge.root)
            ));
        }
        for id in &plan.remove {
            script.push_str(&format!("fx_remove_root{}\n", pair(id)));
        }
        for tag in &plan.versions {
            script.push_str(&format!(
                "fx_remove_version {tag} '{}'\n",
                marker_regex(
                    Platform::Posix,
                    &version_marker(Platform::Posix, tag),
                    false
                )
            ));
        }
        script.push_str("printf 'FERRYX_DRAIN_END\\n'\n");
        script
    }

    fn windows_action_script(plan: &DrainPlan, home: &str) -> String {
        let wait_ms = STOP_WAIT_SECS * 1000;
        let mut script = windows_prelude(home);
        let retiring_bridges = plan
            .reap_bridges
            .iter()
            .filter(|bridge| bridge.on_retiring_root)
            .map(|bridge| bridge.pid.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        script.push_str(&format!(
            r#"$fxRetireBridges = @({retiring_bridges})
function FxKeep([string]$what, [string]$why) {{ FxOut ("FERRYX_DRAIN_KEPT`t" + $what + "`t" + $why) }}
function FxKeepPairs([string[]]$pairs, [string]$why) {{ for ($i = 0; $i -lt $pairs.Length; $i += 2) {{ FxKeep $pairs[$i] $why }} }}
function FxJailed([string]$base, [string[]]$parts) {{
  $b = [IO.Path]::GetFullPath((Join-Path $fx $base)); $p = $b
  foreach ($c in $parts) {{ $p = Join-Path $p $c; if (-not [IO.Directory]::Exists($p) -or (FxLinked $p)) {{ return $false }} }}
  [IO.Path]::GetFullPath($p) -eq ($b + '\' + ($parts -join '\'))
}}
function FxDeleteTree([string]$dir) {{
  # Never descends into a reparse point: a junction or symlink is removed as a link. Directory.Delete
  # with recursion stops with "The parameter is incorrect" at a junction on .NET Framework.
  foreach ($e in [IO.Directory]::GetFileSystemEntries($dir)) {{
    $a = [IO.File]::GetAttributes($e)
    if (($a -band [IO.FileAttributes]::Directory) -ne 0) {{
      if (($a -band [IO.FileAttributes]::ReparsePoint) -ne 0) {{ [IO.Directory]::Delete($e) }} else {{ FxDeleteTree $e }}
    }} else {{
      if (($a -band [IO.FileAttributes]::ReadOnly) -ne 0) {{ [IO.File]::SetAttributes($e, [IO.FileAttributes]::Normal) }}
      [IO.File]::Delete($e)
    }}
  }}
  [IO.Directory]::Delete($dir)
}}
function FxReapBridgeRoot([int]$id, [string]$rdir, [string]$re) {{
  $proc = Get-CimInstance Win32_Process -Filter "ProcessId=$id" -ErrorAction SilentlyContinue
  if (-not $proc -or $proc.Name -ne 'ferryx-remote-helper.exe') {{ return }}
  $cmd = [string]$proc.CommandLine
  if (-not ($cmd -match '(^|\s)"?bridge"?(\s|$)') -or ($cmd -match '(^|\s)"?daemon"?(\s|$)')) {{ return }}
  if (-not ($cmd -match $re)) {{ return }}
  $ep = FxEp $rdir
  if ($ep -and $ep.pid -and (FxAlive ([int]$ep.pid))) {{ return }}
  if (FxDaemonMentioned $re) {{ return }}
  try {{ Stop-Process -Id $id -Force -ErrorAction SilentlyContinue }} catch {{}}
  $p = Get-Process -Id $id -ErrorAction SilentlyContinue; if ($p) {{ [void]$p.WaitForExit(2000) }}
  if (-not (FxBridgeAlive $id)) {{ FxOut ("FERRYX_DRAIN_STOPPED`t" + $id + "`tsigterm") }}
}}
function FxReapBridgesFor([string]$rdir, [string]$re) {{
  foreach ($bp in $fxRetireBridges) {{ FxReapBridgeRoot $bp $rdir $re }}
}}
function FxRemoveRoot([string]$root, [string]$re) {{
  if (-not [IO.Directory]::Exists($root) -and -not [IO.File]::Exists($root)) {{ return }}
  if (-not (FxJailed 'r' @([IO.Path]::GetFileName([IO.Path]::GetDirectoryName($root)), [IO.Path]::GetFileName($root)))) {{ FxKeep $root '{not_jailed}'; return }}
  if (FxMentioned $re) {{ FxKeep $root '{unpublished}'; return }}
  $ep = FxEp $root; if ($ep -and $ep.pid -and (FxAlive ([int]$ep.pid))) {{ FxKeep $root 'its helper is live'; return }}
  try {{ FxDeleteTree $root; FxOut ("FERRYX_DRAIN_REMOVED`t" + $root) }} catch {{ FxKeep $root ('remove failed: ' + $_.Exception.Message); return }}
  $parent = [IO.Path]::GetDirectoryName($root); if (@([IO.Directory]::GetFileSystemEntries($parent)).Count -eq 0) {{ try {{ [IO.Directory]::Delete($parent) }} catch {{}} }}
}}
function FxRetire([int]$id, [string[]]$pairs) {{
  if (FxAlive $id) {{
    for ($i = 0; $i -lt $pairs.Length; $i += 2) {{ $ep = FxEp $pairs[$i]; if ($ep -and $ep.pid -and [int]$ep.pid -ne $id) {{ FxKeepPairs $pairs 'its endpoint moved to another helper'; return }} }}
    $empty = $false; try {{ $empty = FxEmpty (FxCall $pairs[0] 'pty.list') }} catch {{}}
    if (-not $empty) {{ FxKeepPairs $pairs '{occupied} or did not answer pty.list'; return }}
    $rr = ''; try {{ $f = FxCall $pairs[0] 'retire'; $rr = [Text.Encoding]::UTF8.GetString($f, 4, $f.Length - 4) }} catch {{ FxKeepPairs $pairs ('retire failed: ' + $_.Exception.Message); return }}
    $ok = $rr -match '"retiring":\s*true'; if ($ok) {{ $ok = $rr -match '"liveSessions":\s*(\d+)' }}
    if (-not $ok) {{ FxKeepPairs $pairs ('retire refused: ' + ($rr -replace '[\t\r\n]', ' ')); return }}
    if ([int]$Matches[1] -gt 0) {{ FxKeepPairs $pairs ('its helper is retiring and still serves ' + $Matches[1] + ' session(s)'); return }}
    $p = Get-Process -Id $id -ErrorAction SilentlyContinue; if ($p) {{ [void]$p.WaitForExit({wait_ms}) }}
    if (FxAlive $id) {{ FxKeepPairs $pairs 'its helper did not exit after retire'; return }}
    FxOut ("FERRYX_DRAIN_STOPPED`t" + $id + "`tretire")
  }}
  for ($i = 0; $i -lt $pairs.Length; $i += 2) {{
    $ep = FxEp $pairs[$i]
    if ($ep -and $ep.pid -and (FxAlive ([int]$ep.pid))) {{ FxKeep $pairs[$i] 'its helper is live'; continue }}
    if (FxDaemonMentioned $pairs[$i + 1]) {{ FxKeep $pairs[$i] '{unpublished}'; continue }}
    FxReapBridgesFor $pairs[$i] $pairs[$i + 1]
    FxRemoveRoot $pairs[$i] $pairs[$i + 1]
  }}
}}
function FxRemoveVersion([string]$tag, [string]$re) {{
  $rt = Join-Path (Join-Path $fx 'r') $tag; $vt = Join-Path (Join-Path $fx 'versions') $tag
  if (-not [IO.Directory]::Exists($vt) -and -not [IO.File]::Exists($vt)) {{ return }}
  if ([IO.Directory]::Exists($rt) -and @([IO.Directory]::GetFileSystemEntries($rt)).Count -gt 0) {{ FxKeep $vt 'runtime roots remain'; return }}
  if (-not (FxJailed 'versions' @($tag))) {{ FxKeep $vt '{not_jailed}'; return }}
  if (FxMentioned $re) {{ FxKeep $vt 'a helper runs from it'; return }}
  try {{ FxDeleteTree $vt; FxOut ("FERRYX_DRAIN_VERSION_REMOVED`t" + $tag) }} catch {{ FxKeep $vt ('remove failed: ' + $_.Exception.Message); return }}
  if ([IO.Directory]::Exists($rt) -and -not (FxLinked $rt)) {{ try {{ [IO.Directory]::Delete($rt) }} catch {{}} }}
}}
"#,
            retiring_bridges = retiring_bridges,
            unpublished = UNPUBLISHED,
            occupied = OCCUPIED,
            not_jailed = NOT_JAILED,
        ));
        let pair = |id: &RootId| {
            format!(
                "(Join-Path $fx 'r\\{}\\{}'), '{}'",
                id.tag,
                id.digest,
                marker_regex(Platform::Windows, &root_marker(Platform::Windows, id), true)
            )
        };
        for (pid, roots) in &plan.retire {
            let pairs: Vec<String> = roots.iter().map(pair).collect();
            script.push_str(&format!("FxRetire {pid} @({})\n", pairs.join(", ")));
        }
        for bridge in plan.reap_bridges.iter().filter(|b| !b.on_retiring_root) {
            script.push_str(&format!(
                "FxReapBridgeRoot {} {}\n",
                bridge.pid,
                pair(&bridge.root).replacen(", ", " ", 1)
            ));
        }
        for id in &plan.remove {
            script.push_str(&format!(
                "FxRemoveRoot {}\n",
                pair(id).replacen(", ", " ", 1)
            ));
        }
        for tag in &plan.versions {
            script.push_str(&format!(
                "FxRemoveVersion '{tag}' '{}'\n",
                marker_regex(
                    Platform::Windows,
                    &version_marker(Platform::Windows, tag),
                    false
                )
            ));
        }
        script.push_str("FxOut 'FERRYX_DRAIN_END'\n");
        script
    }
}

#[cfg(test)]
#[path = "hygiene_drain_tests.rs"]
mod drain_tests;
