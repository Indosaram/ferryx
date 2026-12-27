//! Admission of done checks: one typed model ([`DoneSignal`]) for lanes and supervisor goals,
//! parsed and validated when the work is opened, never discovered at close.
//!
//! A check is admitted only when Ferryx itself can run it later and the worker cannot satisfy it
//! by writing a marker: a bare file existence, a `.ready`/`done.txt` style marker, anything
//! under a temp directory, a shell `-c` string or a command that always succeeds is refused with
//! a reason the caller (the model, in the same turn) can fix. `owner_confirms` is the explicit
//! last resort: nothing runs, the owner answers its question.
//!
//! A model engine that forwards only `requirements` (the pinned mhc engine's `submit` tool has
//! no `checks` field) states a requirement's check inline: `<text> | check: <spec>`, where
//! `<spec>` is a JSON object with a `kind` or one of the one-line forms below.
use std::path::{Component, Path};

use super::signals::{parse_signals, DoneSignal, MAX_COMMAND_TIMEOUT_SECS};

/// The separator of a requirement's inline check.
pub const INLINE_CHECK: &str = "| check:";

/// Longest owner-confirmation question.
const QUESTION_MAX: usize = 500;

/// Programs that are shells: their `-c` string is a script nobody admitted.
const SHELLS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "dash",
    "fish",
    "ksh",
    "cmd",
    "cmd.exe",
    "powershell",
    "pwsh",
];

/// Programs whose success proves nothing about the work, or only that a file exists.
const VACUOUS: &[&str] = &[
    "true", ":", "echo", "printf", "exit", "test", "[", "ls", "stat", "touch", "yes",
];

/// File names a worker writes to announce itself done.
const MARKER_NAMES: &[&str] = &[
    "done",
    "done.txt",
    "done.md",
    ".done",
    "ready",
    ".ready",
    "ready.txt",
    "complete",
    ".complete",
    "completed",
    "finished",
    ".finished",
    "success",
    ".success",
];

/// The accepted forms, quoted in every refusal so the caller can fix its check in place. Kept
/// short enough that a refusal carrying it stays whole under the work tool's message cap
/// ([`crate::supervisor::fault::FAULT_DETAIL_MAX_CHARS`]).
pub const CHECK_SYNTAX: &str = "Give each requirement one check Ferryx runs itself, as \
`<text> | check: <spec>` or a `checks` entry: `command [\"cargo\",\"test\"]` (no shell, <= 120 s), \
`pr_merged owner/repo#12`, `file_hash <path> sha256=<hex>`, `http <url> status=200 body=<regex>`, \
a {\"kind\":\"json_field\",...} object, or, only if nothing can run, `owner_confirms <question>`.";

/// How much of a requirement's text a refusal quotes.
pub const REQUIREMENT_QUOTE_CHARS: usize = 60;

/// A requirement's text as a refusal quotes it: at most [`REQUIREMENT_QUOTE_CHARS`] characters.
pub fn quoted_requirement(text: &str) -> String {
    if text.chars().count() <= REQUIREMENT_QUOTE_CHARS {
        return text.to_owned();
    }
    let mut short: String = text.chars().take(REQUIREMENT_QUOTE_CHARS).collect();
    short.push_str("...");
    short
}

/// A requirement's own text and its inline check spec, if it states one.
pub fn split_inline(requirement: &str) -> (&str, Option<&str>) {
    match requirement.find(INLINE_CHECK) {
        Some(at) => (
            requirement[..at].trim(),
            Some(requirement[at + INLINE_CHECK.len()..].trim()),
        ),
        None => (requirement.trim(), None),
    }
}

/// Parses one check spec: a JSON object with a `kind`, or a one-line form. Not validated; see
/// [`admit_check`].
pub fn parse_check(spec: &str) -> Result<DoneSignal, String> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Err("the check is empty".into());
    }
    if spec.starts_with('{') {
        return serde_json::from_str::<DoneSignal>(spec)
            .map_err(|error| format!("the check JSON does not parse: {error}"));
    }
    let (kind, rest) = match spec.split_once(char::is_whitespace) {
        Some((kind, rest)) => (kind, rest.trim()),
        None => (spec, ""),
    };
    match kind.trim_end_matches(':') {
        "owner_confirms" => Ok(DoneSignal::OwnerConfirms {
            question: rest.trim_start_matches(':').trim().to_owned(),
        }),
        "pr_merged" => parse_pr_merged(rest),
        "file_hash" => one_signal(&format!("file {rest}")),
        "http" => parse_http(rest),
        "json_field" => Err("json_field takes the JSON form: {\"kind\":\"json_field\",\"path\":...,\"pointer\":...,\"equals\":...}".into()),
        _ => one_signal(spec),
    }
}

fn one_signal(spec: &str) -> Result<DoneSignal, String> {
    let mut signals = parse_signals(spec).map_err(|error| error.to_string())?;
    match signals.len() {
        1 => Ok(signals.remove(0)),
        count => Err(format!("one check per requirement, found {count}")),
    }
}

fn parse_pr_merged(rest: &str) -> Result<DoneSignal, String> {
    if let Some((repo, branch)) = rest.split_once(" branch=") {
        return Ok(DoneSignal::Merged {
            owner_repo: repo.trim().to_owned(),
            pr_number: None,
            branch: Some(branch.trim().to_owned()),
        });
    }
    one_signal(&format!("merged {rest}"))
}

fn parse_http(rest: &str) -> Result<DoneSignal, String> {
    // A body pattern runs to the end of the spec, spaces included.
    let (head, body_regex) = match rest.find(" body=") {
        Some(at) => (
            &rest[..at],
            Some(rest[at + " body=".len()..].trim().to_owned()).filter(|text| !text.is_empty()),
        ),
        None => (rest, None),
    };
    let mut words = head.split_whitespace();
    let url = words.next().unwrap_or("").to_owned();
    let mut status = 200u16;
    for word in words {
        let code = word
            .strip_prefix("status=")
            .ok_or_else(|| format!("unexpected http option: {word}"))?;
        status = code
            .parse()
            .map_err(|_| format!("status={code} is not an HTTP status"))?;
    }
    Ok(DoneSignal::Url {
        url,
        status,
        body_regex,
    })
}

/// A path the check reads must be inside the worktree: relative, no `..`, not a temp
/// directory, not a done marker.
fn worktree_path(path: &Path, what: &str) -> Result<(), String> {
    let text = path.to_string_lossy();
    if text.trim().is_empty() {
        return Err(format!("{what} names no path"));
    }
    if path.is_absolute() || text.starts_with('~') || text.starts_with('$') || text.contains(':') {
        return Err(format!(
            "{what} {text} is outside the worktree; name a path relative to it (anything under /tmp or another absolute path is something the worker can write itself)"
        ));
    }
    if path
        .components()
        .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(format!("{what} {text} leaves the worktree with `..`"));
    }
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if is_marker_name(&name) || path.components().any(|part| part.as_os_str() == "tmp") {
        return Err(format!(
            "{what} {text} is a done marker or a temp file the worker can create itself; check the work's real output instead"
        ));
    }
    Ok(())
}

fn is_marker_name(name: &str) -> bool {
    MARKER_NAMES.contains(&name) || name.ends_with(".ready") || name.ends_with(".done")
}

fn is_temp_arg(arg: &str) -> bool {
    let lower = arg.to_ascii_lowercase();
    [
        "/tmp",
        "/private/tmp",
        "/var/tmp",
        "/var/folders",
        "$tmpdir",
        "%temp%",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix) || lower.contains(&format!("={prefix}")))
}

/// Whether `signal` is a check admission accepts. `Err` is the reason, worded for the caller to
/// fix the check in the same turn.
pub fn admit_check(signal: &DoneSignal) -> Result<(), String> {
    match signal {
        DoneSignal::File { path, sha256 } => {
            if sha256.is_none() {
                return Err(format!(
                    "`file {}` only checks that a file exists, which the worker can do itself; use file_hash with the expected sha256 or a command that checks the content",
                    path.display()
                ));
            }
            worktree_path(path, "file_hash")
        }
        DoneSignal::JsonField {
            path,
            pointer,
            equals: _,
        } => {
            if !pointer.is_empty() && !pointer.starts_with('/') {
                return Err(format!("json_field pointer {pointer} must start with `/`"));
            }
            worktree_path(path, "json_field")
        }
        DoneSignal::Command {
            argv,
            stdout_regex,
            cwd,
            timeout_secs,
        } => {
            let Some(program) = argv.first().filter(|program| !program.trim().is_empty()) else {
                return Err("command has an empty argv".into());
            };
            let name = program
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(program)
                .to_ascii_lowercase();
            if SHELLS.contains(&name.as_str())
                && argv
                    .iter()
                    .skip(1)
                    .any(|arg| matches!(arg.as_str(), "-c" | "/c" | "/C" | "-Command" | "-command"))
            {
                return Err(format!(
                    "command {argv:?} runs a shell string; give the program and its arguments as argv (no shell)"
                ));
            }
            if VACUOUS.contains(&name.as_str()) {
                return Err(format!(
                    "command {argv:?} succeeds without proving the work (or only that a file exists); run the test, build or tool that checks it"
                ));
            }
            if let Some(arg) = argv.iter().find(|arg| is_temp_arg(arg)) {
                return Err(format!(
                    "command {argv:?} reads {arg}, a temp path the worker can write itself"
                ));
            }
            if let Some(arg) = argv.iter().skip(1).find(|arg| {
                let lower = arg.to_ascii_lowercase();
                let name = lower.rsplit(['/', '\\']).next().unwrap_or(&lower);
                is_marker_name(name)
            }) {
                return Err(format!(
                    "command {argv:?} reads {arg}, a done marker the worker can create itself"
                ));
            }
            if let Some(cwd) = cwd {
                worktree_path(Path::new(cwd), "command cwd")?;
            }
            if let Some(timeout) = timeout_secs {
                if *timeout == 0 || *timeout > MAX_COMMAND_TIMEOUT_SECS {
                    return Err(format!(
                        "command timeout_secs {timeout} is outside 1..={MAX_COMMAND_TIMEOUT_SECS}"
                    ));
                }
            }
            if let Some(pattern) = stdout_regex {
                regex::Regex::new(pattern)
                    .map_err(|error| format!("stdout_pattern does not compile: {error}"))?;
            }
            Ok(())
        }
        DoneSignal::Merged {
            owner_repo,
            pr_number,
            branch,
        } => {
            let parts: Vec<&str> = owner_repo.split('/').collect();
            if parts.len() != 2 || parts.iter().any(|part| part.trim().is_empty()) {
                return Err(format!("pr_merged repo {owner_repo} is not owner/repo"));
            }
            match (pr_number, branch.as_deref().map(str::trim)) {
                (Some(number), _) if *number > 0 => Ok(()),
                (None, Some(branch))
                    if !branch.is_empty() && !branch.contains(char::is_whitespace) =>
                {
                    Ok(())
                }
                _ => Err("pr_merged needs a pull request number or a branch".into()),
            }
        }
        DoneSignal::Url {
            url,
            status,
            body_regex,
        } => {
            if !(url.starts_with("https://") || url.starts_with("http://")) {
                return Err(format!("http url {url} is not an http(s) URL"));
            }
            if !(100..=599).contains(status) {
                return Err(format!("http status {status} is not an HTTP status"));
            }
            if let Some(pattern) = body_regex {
                regex::Regex::new(pattern)
                    .map_err(|error| format!("http body pattern does not compile: {error}"))?;
            }
            Ok(())
        }
        DoneSignal::OwnerConfirms { question } => {
            let question = question.trim();
            if question.is_empty() {
                return Err("owner_confirms needs the question the owner answers".into());
            }
            if question.chars().count() > QUESTION_MAX {
                return Err(format!(
                    "owner_confirms question is longer than {QUESTION_MAX} characters"
                ));
            }
            Ok(())
        }
        DoneSignal::Closed { .. } | DoneSignal::Published { .. } => Err(
            "closed and published are not checks Ferryx runs; use pr_merged, http or a command"
                .into(),
        ),
    }
}

/// Parses and admits one spec.
pub fn admitted_check(spec: &str) -> Result<DoneSignal, String> {
    let signal = parse_check(spec)?;
    admit_check(&signal)?;
    Ok(signal)
}

/// The stored form of a check: its JSON object.
pub fn canonical(signal: &DoneSignal) -> String {
    serde_json::to_string(signal).unwrap_or_default()
}

/// A stored verifier read back as a typed check: the JSON object [`canonical`] wrote.
pub fn stored_check(verifier: &str) -> Option<DoneSignal> {
    let verifier = verifier.trim();
    if !verifier.starts_with('{') {
        return None;
    }
    serde_json::from_str(verifier).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(spec: &str) -> String {
        admitted_check(spec).expect_err(spec)
    }

    #[test]
    fn every_typed_kind_parses_and_is_admitted() {
        let accepted = [
            r#"command ["cargo","test","-p","ferryx-hub"]"#,
            r#"{"kind":"command","argv":["cargo","test"],"cwd":"crates/hub","timeout_secs":120,"stdout_pattern":"test result: ok"}"#,
            "pr_merged acme/app#12",
            "pr_merged acme/app branch=feat/fix",
            r#"{"kind":"pr_merged","repo":"acme/app","number":3}"#,
            "merged acme/app#12",
            &format!("file_hash out/report.json sha256={}", "a".repeat(64)),
            r#"{"kind":"json_field","path":"out/status.json","pointer":"/ok","equals":"true"}"#,
            "http https://example.com/health status=200 body=ok",
            r#"{"kind":"http","url":"https://example.com","body_pattern":"up"}"#,
            "owner_confirms Does the new logo look right?",
        ];
        for spec in accepted {
            let signal = admitted_check(spec).unwrap_or_else(|error| panic!("{spec}: {error}"));
            assert_eq!(stored_check(&canonical(&signal)), Some(signal), "{spec}");
        }
    }

    #[test]
    fn agent_creatable_signals_are_refused() {
        assert!(refused("file done.txt").contains("exists"));
        assert!(refused("file result.txt").contains("exists"));
        let sha = "b".repeat(64);
        assert!(refused(&format!("file_hash .omo/x.ready sha256={sha}")).contains("marker"));
        assert!(refused(&format!("file_hash /tmp/out sha256={sha}")).contains("outside"));
        assert!(refused(&format!("file_hash ../out sha256={sha}")).contains(".."));
        assert!(refused(r#"command ["sh","-c","cargo test"]"#).contains("shell"));
        assert!(refused(r#"command ["test","-f","out.txt"]"#).contains("without proving"));
        assert!(refused(r#"command ["cat","/tmp/result"]"#).contains("temp"));
        assert!(refused(r#"command ["grep","ok","done.txt"]"#).contains("marker"));
        assert!(
            refused(r#"{"kind":"command","argv":["cargo","test"],"timeout_secs":600}"#)
                .contains("timeout")
        );
        assert!(
            refused(r#"{"kind":"command","argv":["cargo","test"],"cwd":"/etc"}"#)
                .contains("outside")
        );
        assert!(refused("owner_confirms").contains("question"));
        assert!(refused("closed acme/app#3").contains("not checks"));
    }

    /// A refusal quoting the syntax for a long requirement still fits the work tool's message
    /// cap, so the model sees every accepted form.
    #[test]
    fn the_syntax_fits_a_refusal_whole() {
        let refusal = format!(
            "requirement r12 ({}) has no check Ferryx can run, so it could never be verified. {CHECK_SYNTAX}",
            quoted_requirement(&"word ".repeat(100))
        );
        assert!(
            refusal.chars().count() <= crate::supervisor::fault::FAULT_DETAIL_MAX_CHARS,
            "{}",
            refusal.chars().count()
        );
    }

    #[test]
    fn invalid_specs_say_what_is_wrong() {
        assert!(refused("tests pass").contains("unknown signal kind"));
        assert!(refused(r#"{"kind":"command"}"#).contains("does not parse"));
        assert!(refused("pr_merged acme#12").contains("owner/repo"));
        assert!(refused("http ftp://x").contains("http(s)"));
    }

    #[test]
    fn an_inline_check_is_split_from_its_requirement() {
        assert_eq!(
            split_inline(r#"tests pass | check: command ["cargo","test"]"#),
            ("tests pass", Some(r#"command ["cargo","test"]"#))
        );
        assert_eq!(split_inline(" plain prose "), ("plain prose", None));
    }
}
