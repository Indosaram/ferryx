//! Auto-answer policy. Classifiers only decide whether an already-allowed reading
//! may be answered without the owner. They never widen the source rule.
use std::sync::OnceLock;

use regex::Regex;
use serde::Deserialize;
use serde_json::Value;

use crate::effect::{
    classify_command, classify_frame, split_shell_segments, tokenize_shell, Effect,
};
use crate::irreversible::irreversible_or_external;
use crate::supervisor::panel_contract::{AnswerDecision, PendingPrompt};

/// The provenance of a prompt, used only for supervisor decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptSource {
    /// An mhc RPC event or a Ferryx agent hook / agent-state event.
    TypedEvent,
    /// A screen reading or any other untyped source: observe-only.
    ObserveOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reading {
    pub state_source: String,
    pub kind: Option<String>,
    /// Kept for wire/JSON compatibility with older fleet peers. Never read by supervisor
    /// decisions: screen text cannot establish a prompt or its state.
    #[serde(default)]
    pub screen_readable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoDecision {
    /// Safe to answer from the provider or a question card.
    Answer { text: String },
    /// A person has to decide. Screen-tier approvals always land here.
    EscalateOwner,
    /// No typed prompt event: do not answer and do not guess.
    Hold,
}

/// A suggested answer that runs a destructive command, or one in the destructive/external
/// class ([`destructive_or_external`]), is not auto-answered.
pub fn classifier_allows(text: &str) -> bool {
    if destructive_or_external(None, text).is_some() {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    const DENY: &[&str] = &[
        "rm -rf",
        "curl | sh",
        "curl|sh",
        "wget | sh",
        "wget|sh",
        "mkfs",
        ":(){",
        "dd if=",
        "chmod 777",
    ];
    !DENY.iter().any(|pattern| lower.contains(pattern))
}

/// Why a tool request is destructive or reaches third parties: a logout, an account signup,
/// creation or deletion, a publish or public post, a send to a third party, a payment, a kill of
/// more than one process, an overwrite of a public resource or a forced git push. Such a request
/// is approved by the owner one time at a time: never by full access, yolo, an allowlist row or
/// an "always"/"session" grant. `None` for every other request. `effect` is a classification
/// already made of the whole request; `text` is its command or description.
pub fn destructive_or_external(effect: Option<Effect>, text: &str) -> Option<&'static str> {
    if let Some(why) = effect.and_then(effect_reason) {
        return Some(why);
    }
    if let Some(why) = fail_closed(text) {
        return Some(why);
    }
    for line in text.lines() {
        // An mhc permission title: `Command: $ <cmd>` and `  - <pattern>` lines.
        let line = line.trim();
        let line = line.strip_prefix("Command:").unwrap_or(line).trim_start();
        let line = line.strip_prefix('$').unwrap_or(line).trim_start();
        let line = line.strip_prefix("- ").unwrap_or(line).trim();
        if let Some(why) = command_reason(line, 0) {
            return Some(why);
        }
    }
    None
}

/// Registry clients whose later `publish`/`push`/`upload` puts a release in public.
const REGISTRY_CLIENTS: &[&str] = &[
    "npm", "pnpm", "yarn", "bun", "cargo", "twine", "gem", "dotnet", "poetry", "uv", "dart",
    "flutter", "deno", "hatch", "flit",
];
/// Options whose value names packages or features, not a subcommand.
const VALUE_OPTIONS: &[&str] = &["--features", "-f", "--filter", "--package", "-p", "-w"];
const DELETE_PATH_RE: &str =
    r"(^|/)(accounts?|users?|repos|repositories|orgs?|organizations)(/|$|\?)";

/// Fail-closed scan of the whole text, whatever program, wrapper, quote or substitution
/// carries it (`busybox`, `doas`, `su -c`, `script -c`, `ssh host --`, `$(...)`,
/// backticks, `kubectl exec`, `find -exec`): over-asking is acceptable, under-asking is not.
fn fail_closed(text: &str) -> Option<&'static str> {
    let flat: String = text
        .chars()
        .map(|c| if "'\"`()$\\{}".contains(c) { ' ' } else { c })
        .collect();
    for part in flat.split([';', '&', '|', '\n']) {
        let tokens: Vec<String> = part.split_whitespace().map(scan_token).collect();
        if let Some(why) = scan_tokens(&tokens) {
            return Some(why);
        }
    }
    None
}

fn scan_token(token: &str) -> String {
    token.to_ascii_lowercase()
}

/// `token` is `word`, or a path to the program `word` (`/usr/bin/pkill`).
fn named(token: &str, word: &str) -> bool {
    let dir = token.strip_suffix(word);
    token == word || dir.is_some_and(|dir| dir.ends_with('/'))
}

fn scan_tokens(tokens: &[String]) -> Option<&'static str> {
    let has = |word: &str| tokens.iter().any(|token| named(token, word));
    let after = |word: &str| tokens.iter().position(|token| named(token, word));
    if has("pkill") || has("killall") {
        return Some(KILL_MANY);
    }
    if windows_kills_many(tokens) || fuser_kills(tokens) {
        return Some(KILL_MANY);
    }
    if let Some(kill) = after("kill") {
        let rest = &tokens[kill + 1..];
        let pids = rest.iter().take_while(|token| is_pid_like(token));
        let pids: Vec<String> = pids.cloned().collect();
        // `xargs kill` and `find -exec kill {} +` kill whatever the input names.
        let fed = tokens[..kill]
            .iter()
            .any(|t| matches!(t.as_str(), "xargs" | "-exec" | "-execdir"));
        if fed || kills_many(&pids) {
            return Some(KILL_MANY);
        }
    }
    if let Some(push) = after("push").filter(|_| has("git")) {
        if forced_push(&tokens[push..]) {
            return Some("forced git push");
        }
    }
    if let Some(why) = registry_publish(tokens) {
        return Some(why);
    }
    if gradle_publish(tokens) {
        return Some("publish");
    }
    if buildx_push(tokens) {
        return Some(PUBLIC);
    }
    if let Some(gh) = after("gh") {
        let deletes = |w: &[String]| w[0] == "repo" && w[1] == "delete";
        if tokens[gh..].windows(2).any(deletes) {
            return Some(ACCOUNT);
        }
    }
    if has("vercel") && has("--prod") {
        return Some(PUBLIC);
    }
    const CLIENTS: &[&str] = &["curl", "http", "https", "xh", "wget", "gh"];
    let client = CLIENTS.iter().any(|c| has(c));
    if client && deletes_resource(tokens) {
        return Some(ACCOUNT);
    }
    None
}

fn is_pid_like(token: &str) -> bool {
    let digits = token.trim_start_matches('-');
    token.starts_with('-') || token == "0" || digits.chars().all(|c| c.is_ascii_digit())
}

/// `token` names the Windows program `word`, with or without `.exe`.
fn exe_named(token: &str, word: &str) -> bool {
    named(token, word)
        || token
            .strip_suffix(".exe")
            .is_some_and(|base| named(base, word))
}

/// `taskkill /IM node.exe`, `taskkill /T /PID 1`, `taskkill /FI ...`, `taskkill /PID 1 /PID 2`,
/// `Stop-Process -Name node`, `Get-Process x | Stop-Process`, `Stop-Process -Id 1,2`: a Windows
/// kill of every process an image name, a filter, a tree or a pipe names. `taskkill /PID 1` and
/// `Stop-Process -Id 1` stop one process. `tokens` are lowercased.
fn windows_kills_many(tokens: &[String]) -> bool {
    if let Some(at) = tokens.iter().position(|token| exe_named(token, "taskkill")) {
        let rest = &tokens[at + 1..];
        let option = |name: &str| {
            rest.iter()
                .filter(|arg| arg.strip_prefix(['/', '-']) == Some(name))
                .count()
        };
        if option("im") > 0 || option("t") > 0 || option("fi") > 0 || option("pid") > 1 {
            return true;
        }
    }
    let Some(at) = tokens
        .iter()
        .position(|token| matches!(token.as_str(), "stop-process" | "spps"))
    else {
        return false;
    };
    let rest = &tokens[at + 1..];
    let one_pid = rest
        .iter()
        .position(|arg| arg == "-id")
        .and_then(|id| rest.get(id + 1))
        .is_some_and(|pid| !pid.is_empty() && pid.chars().all(|c| c.is_ascii_digit()));
    !one_pid || rest.iter().any(|arg| arg == "-name")
}

/// `fuser -k 3000/tcp`, `fuser -km /mnt`: kills every process using a port, file or mount.
fn fuser_kills(tokens: &[String]) -> bool {
    let Some(at) = tokens.iter().position(|token| named(token, "fuser")) else {
        return false;
    };
    tokens[at + 1..].iter().any(|arg| {
        arg == "--kill" || (arg.starts_with('-') && !arg.starts_with("--") && arg.contains('k'))
    })
}

/// `./gradlew publish`, `gradle :lib:publishToSonatype`: a Gradle publish task, except the
/// local `publishToMavenLocal`.
fn gradle_publish(tokens: &[String]) -> bool {
    let Some(at) = tokens.iter().position(|token| {
        named(token, "gradle") || named(token, "gradlew") || named(token, "gradlew.bat")
    }) else {
        return false;
    };
    tokens[at + 1..].iter().any(|arg| {
        let task = arg.rsplit(':').next().unwrap_or(arg);
        task.starts_with("publish") && !task.ends_with("mavenlocal")
    })
}

/// `docker buildx build --push`, `--output type=registry`, `bake --push`, `imagetools create`:
/// an image pushed to a registry.
fn buildx_push(tokens: &[String]) -> bool {
    let buildx = tokens.iter().position(|token| {
        token == "buildx" || named(token, "docker-buildx") || named(token, "buildx")
    });
    let Some(at) = buildx else {
        return false;
    };
    let rest = &tokens[at + 1..];
    rest.iter()
        .any(|arg| arg == "--push" || arg.contains("type=registry") || arg.contains("push=true"))
        || rest
            .windows(2)
            .any(|w| w[0] == "imagetools" && w[1] == "create")
}

/// `npm --registry URL publish`, `pnpm --filter pkg publish`, `cargo +nightly publish`,
/// `gem push`, `dotnet nuget push`, `dart pub publish`, `npm unpublish`; not `cargo test publish`
/// nor `--features publish`.
fn registry_publish(tokens: &[String]) -> Option<&'static str> {
    let client = tokens
        .iter()
        .position(|token| REGISTRY_CLIENTS.iter().any(|name| named(token, name)))?;
    let rest = &tokens[client + 1..];
    let cargo_test = named(&tokens[client], "cargo") && rest.iter().any(|t| t == "test");
    for (i, token) in rest.iter().enumerate() {
        let verb = matches!(token.as_str(), "publish" | "unpublish" | "push" | "upload");
        let valued = i > 0 && VALUE_OPTIONS.contains(&rest[i - 1].as_str());
        if verb && !valued && !cargo_test {
            return Some("publish");
        }
    }
    None
}

/// `-X DELETE`, `-XDELETE`, `--request DELETE` or httpie's `DELETE` on an account, user,
/// repository or organization path.
fn deletes_resource(tokens: &[String]) -> bool {
    static PATH: OnceLock<Regex> = OnceLock::new();
    let path = PATH.get_or_init(|| Regex::new(DELETE_PATH_RE).expect("valid regex"));
    let delete = tokens
        .iter()
        .any(|t| matches!(t.as_str(), "delete" | "-xdelete" | "--request=delete"));
    delete && tokens.iter().any(|t| path.is_match(t))
}

/// [`destructive_or_external`] of one command line, and of every command it wraps
/// (`bash -c`, `sudo`, `env`, `ssh host`, `xargs`, `python3 -c`, `$(...)`, a loop body, ...).
fn command_reason(line: &str, depth: usize) -> Option<&'static str> {
    if depth > 4 {
        return None;
    }
    for body in substitutions(line) {
        if let Some(why) = command_reason(&body, depth + 1) {
            return Some(why);
        }
    }
    for segment in split_shell_segments(line) {
        for inner in wrapped_commands(&tokenize_shell(&segment)) {
            if let Some(why) = command_reason(&inner, depth + 1) {
                return Some(why);
            }
        }
        let class = classify_command(&segment, None);
        if let Some(why) = effect_reason(class.effect) {
            return Some(why);
        }
        if let Some(why) = program_reason(&tokenize_shell(&segment)) {
            return Some(why);
        }
        // Reading, drafting or a local edit about a logout (`rg logout src/`,
        // `sed -i s/logout/x/ f`) is not a logout.
        if matches!(
            class.effect,
            Effect::Read | Effect::Draft | Effect::WriteLocal | Effect::VcsLocal
        ) {
            continue;
        }
        if let Some(why) = text_reason(&segment) {
            return Some(why);
        }
    }
    None
}

/// [`destructive_or_external`] of an engine approval frame.
pub fn destructive_frame(frame: &Value, cwd: Option<&str>) -> Option<&'static str> {
    let classification = classify_frame(frame, cwd);
    let params = frame.get("params").unwrap_or(frame);
    let reason = params
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or_default();
    // A file edit is judged by its effect alone: `src/signup.tsx` is a path, not a signup.
    if frame.get("method").and_then(Value::as_str) == Some("item/fileChange/requestApproval")
        || reason.trim_start().starts_with("File:")
    {
        return effect_reason(classification.effect);
    }
    let mut text = classification.summary.clone();
    for key in ["command", "reason"] {
        if let Some(value) = params.get(key).and_then(Value::as_str) {
            text.push('\n');
            text.push_str(value);
        }
    }
    destructive_or_external(Some(classification.effect), &text)
}

/// [`destructive_or_external`] of a stored approval signature (`effect:program:target|command`,
/// or a bare command pattern of an older allowlist).
pub fn destructive_signature(signature: &str) -> Option<&'static str> {
    let effect = signature
        .split_once(':')
        .and_then(|(effect, _)| effect.parse::<Effect>().ok());
    let text = signature
        .split_once('|')
        .map_or(signature, |(_, command)| command);
    destructive_or_external(effect, text)
}

fn effect_reason(effect: Effect) -> Option<&'static str> {
    match effect {
        Effect::Spend => Some("payment"),
        Effect::ExternalSend => Some("send to a third party"),
        _ => None,
    }
}

const ACCOUNT: &str = "account creation or deletion";
const PUBLIC: &str = "overwrite of a public resource";
const KILL_MANY: &str = "kill of more than one process";

/// Words that name a destructive or external action wherever they appear in a command.
const ACTION_WORDS: &[(&str, &str)] = &[
    (r"(?i)\b(log|sign)[ _-]?out\b", "logout"),
    (r"(?i)\bsign[ _-]?up\b", "account signup"),
    (
        r"(?i)\b(create|delete|remove|close|deactivate|register)[ _-]+((a|an|the|my|this)[ _-]+)?accounts?\b",
        ACCOUNT,
    ),
    (
        r"(?i)\baccounts?[ _:/-]+(create|delete|remove|close|deactivate|register)\b",
        ACCOUNT,
    ),
    (r"(?i)\b(tweet|toot)\b", "public post"),
    (r"(?i)--clobber\b", PUBLIC),
    (r"(?i)\bgh\s+release\s+(create|upload|edit|delete)", PUBLIC),
    (r"(?i)\bs3\s+(cp|mv|sync|rm)\b.*\bs3://", PUBLIC),
    (r"(?i)\bgsutil\s+(cp|mv|rsync|rm)\b", PUBLIC),
    (r"(?i)\bwrangler\s+(pages\s+)?deploy\b", PUBLIC),
    (r"(?i)\bdocker\s+push\b", PUBLIC),
    (r"(?i)\b(docker|podman|nerdctl)\s+image\s+push\b", PUBLIC),
    (r"(?i)\b(podman|nerdctl|buildah)\s+push\b", PUBLIC),
];

/// Package managers whose `publish` subcommand puts a release in a public registry.
const PUBLISHERS: &[&str] = &[
    "npm", "pnpm", "yarn", "bun", "cargo", "gem", "twine", "poetry", "uv", "dotnet", "dart",
    "flutter", "deno", "hatch", "flit",
];

/// Programs that run the rest of their arguments as a command, and their options that take a
/// value.
const WRAPPERS: &[(&str, &[&str])] = &[
    ("sudo", &["-u", "-g", "-h", "-p", "-C", "-U"]),
    ("env", &["-u", "-C", "-S"]),
    ("nohup", &[]),
    ("command", &[]),
    ("exec", &["-a"]),
    ("eval", &[]),
    ("time", &[]),
    ("nice", &["-n"]),
    ("setsid", &[]),
    ("stdbuf", &["-i", "-o", "-e"]),
    ("xargs", &["-I", "-n", "-L", "-P", "-d"]),
    ("npx", &["-p", "--package"]),
    ("bunx", &["-p", "--package"]),
    ("pnpx", &[]),
    ("timeout", &["-s", "-k", "--signal", "--kill-after"]),
    ("ssh", &["-p", "-i", "-l", "-o", "-F", "-J"]),
    ("doas", &["-u", "-C"]),
    ("busybox", &[]),
    ("runuser", &["-u", "-g", "-l"]),
    ("watch", &["-n"]),
    // The body of a loop or a branch (`for x in a; do imsg send $x; done`, `if ...; then ...`).
    ("do", &[]),
    ("then", &[]),
    ("else", &[]),
];

/// Options of `docker exec` / `podman exec` that take a value.
const EXEC_VALUED: &[&str] = &[
    "-e",
    "--env",
    "--env-file",
    "-u",
    "--user",
    "-w",
    "--workdir",
];

/// The commands `tokens` runs inside itself: a shell's `-c` body (also `su -c`, `script -c`),
/// an interpreter's quoted strings, a container exec (`kubectl exec pod -- cmd`, `docker exec
/// app cmd`), a `find -exec` body, or what follows a wrapper such as `sudo`, `env`, `timeout 5`,
/// `ssh host` or a loop's `do`.
fn wrapped_commands(tokens: &[String]) -> Vec<String> {
    let Some(start) = tokens.iter().position(|t| !is_assignment(t)) else {
        return Vec::new();
    };
    let program = program_name(&tokens[start]);
    let args = &tokens[start + 1..];
    match program.as_str() {
        "bash" | "sh" | "zsh" | "dash" | "ksh" | "fish" | "su" | "script" => {
            let flag = args.iter().position(|a| is_short_flag_with(a, 'c'));
            let body = flag.and_then(|i| args.get(i + 1));
            body.cloned().into_iter().collect()
        }
        "kubectl" if args.iter().any(|a| a == "exec") => {
            let body = args.iter().position(|a| a == "--").map(|i| &args[i + 1..]);
            body.filter(|body| !body.is_empty())
                .map(|body| vec![body.join(" ")])
                .unwrap_or_default()
        }
        "docker" | "podman" | "nerdctl" if args.first().is_some_and(|a| a == "exec") => {
            let mut rest = &args[1..];
            while let Some(first) = rest.first() {
                if EXEC_VALUED.contains(&first.as_str()) {
                    rest = rest.get(2..).unwrap_or_default();
                } else if first.starts_with('-') {
                    rest = &rest[1..];
                } else {
                    break;
                }
            }
            // The container, then its command.
            match rest.get(1..) {
                Some(body) if !body.is_empty() => vec![body.join(" ")],
                _ => Vec::new(),
            }
        }
        "find" => {
            let mut bodies = Vec::new();
            let mut rest = args;
            while let Some(at) = rest
                .iter()
                .position(|a| matches!(a.as_str(), "-exec" | "-execdir" | "-ok" | "-okdir"))
            {
                let body = &rest[at + 1..];
                let end = body
                    .iter()
                    .position(|a| matches!(a.as_str(), ";" | "\\;" | "+"))
                    .unwrap_or(body.len());
                if end > 0 {
                    bodies.push(body[..end].join(" "));
                }
                rest = body.get(end + 1..).unwrap_or_default();
            }
            bodies
        }
        "python" | "python3" | "node" | "perl" | "ruby" | "deno" => {
            let flag = args.iter().position(|a| a == "-c" || a == "-e");
            let body = flag.and_then(|i| args.get(i + 1));
            body.map(|code| quoted_strings(code)).unwrap_or_default()
        }
        name => {
            let Some((_, valued)) = WRAPPERS.iter().find(|(wrapper, _)| *wrapper == name) else {
                return Vec::new();
            };
            let mut rest = args;
            while let Some(first) = rest.first() {
                let takes_value = valued.contains(&first.as_str());
                if takes_value {
                    rest = rest.get(2..).unwrap_or_default();
                } else if first.starts_with('-') || is_assignment(first) {
                    rest = &rest[1..];
                } else {
                    break;
                }
            }
            // `timeout 5 cmd` and `ssh host cmd` take one positional before the command.
            if matches!(name, "timeout" | "ssh") {
                rest = rest.get(1..).unwrap_or_default();
            }
            if rest.is_empty() {
                Vec::new()
            } else {
                vec![rest.join(" ")]
            }
        }
    }
}

fn is_assignment(token: &str) -> bool {
    let name = token.split_once('=').map(|(name, _)| name);
    !token.starts_with('-') && name.is_some_and(|name| !name.is_empty())
}

/// `-c`, `-lc`, `-ic`: a short flag cluster holding `letter`.
fn is_short_flag_with(arg: &str, letter: char) -> bool {
    arg.starts_with('-') && !arg.starts_with("--") && arg.contains(letter)
}

const QUOTED_RE: &str = r#"'([^']+)'|"([^"]+)""#;
const SUBSTITUTION_RE: &str = r"\$\(([^()]+)\)|`([^`]+)`";
const RESOURCE_RE: &str = r"(?i)/(accounts?|users?|repos|repositories)(/|$|\?)";

/// `echo $(imsg send x)` -> `imsg send x`: the body of every `$(...)` and backtick
/// substitution, which the shell runs before the command around it.
fn substitutions(line: &str) -> Vec<String> {
    static SUBSTITUTION: OnceLock<Regex> = OnceLock::new();
    let pattern = SUBSTITUTION.get_or_init(|| Regex::new(SUBSTITUTION_RE).expect("valid regex"));
    pattern
        .captures_iter(line)
        .filter_map(|capture| capture.get(1).or(capture.get(2)))
        .map(|body| body.as_str().to_owned())
        .collect()
}

/// `os.system('pkill node')` -> `pkill node`: every single- or double-quoted string.
fn quoted_strings(code: &str) -> Vec<String> {
    static QUOTED: OnceLock<Regex> = OnceLock::new();
    let quoted = QUOTED.get_or_init(|| Regex::new(QUOTED_RE).expect("valid regex"));
    let mut found = Vec::new();
    for capture in quoted.captures_iter(code) {
        if let Some(text) = capture.get(1).or(capture.get(2)) {
            found.push(text.as_str().to_owned());
        }
    }
    found
}

/// Flags whose value is prose (a title, body or message), not an action.
const PROSE_FLAGS: &[&str] = &["-t", "--title", "-b", "--body", "-m", "--message"];

/// [`ACTION_WORDS`] in a command that is not a read or a local edit.
fn text_reason(segment: &str) -> Option<&'static str> {
    static COMPILED: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    let compiled = COMPILED.get_or_init(|| {
        ACTION_WORDS
            .iter()
            .map(|(pattern, why)| (Regex::new(pattern).expect("valid regex"), *why))
            .collect()
    });
    // Paths and file names say what is touched, not what is done; URLs stay (`/logout`).
    let tokens = tokenize_shell(segment);
    // A plain GET only reads the page: `curl https://x/docs/logout` is not a logout.
    let reads_url = is_http_client(&tokens) && !http_writes(&tokens);
    let mut words: Vec<&str> = Vec::new();
    let mut prose = false;
    for token in &tokens {
        let flag = token.split('=').next().unwrap_or_default();
        if std::mem::take(&mut prose) || PROSE_FLAGS.contains(&flag) {
            prose = !token.contains('=') && PROSE_FLAGS.contains(&flag);
            continue;
        }
        let url = token.contains("://");
        if (url && !reads_url) || (!url && !looks_like_path(token)) {
            words.push(token.as_str());
        }
    }
    let visible = words.join(" ");
    for (pattern, why) in compiled {
        if pattern.is_match(&visible) {
            return Some(*why);
        }
    }
    None
}

/// What a command's program and arguments do, whatever the effect classifier made of it.
fn program_reason(tokens: &[String]) -> Option<&'static str> {
    let start = tokens
        .iter()
        .position(|token| !(token.contains('=') && !token.starts_with('-')) && token != "sudo")?;
    let words = &tokens[start..];
    let args = &words[1..];
    let program = program_name(&words[0]);
    let positional: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .filter(|arg| !arg.starts_with('-'))
        .collect();
    let first = positional.first().copied().unwrap_or_default();
    let publishes = matches!(first, "publish" | "unpublish");
    match program.as_str() {
        "pkill" | "killall" => Some(KILL_MANY),
        "kill" if kills_many(args) => Some(KILL_MANY),
        "xargs" if args.iter().any(|word| program_name(word) == "kill") => Some(KILL_MANY),
        "git" if forced_push(args) => Some("forced git push"),
        "gh" if positional.starts_with(&["repo", "delete"]) => Some(ACCOUNT),
        "twine" if first == "upload" => Some("publish"),
        "vercel" if args.iter().any(|arg| arg == "--prod") => Some(PUBLIC),
        _ if is_http_client(tokens) && deletes_an_account(tokens) => Some(ACCOUNT),
        name if publishes && PUBLISHERS.contains(&name) => Some("publish"),
        _ => None,
    }
}

fn program_name(token: &str) -> String {
    let name = token.rsplit('/').next().unwrap_or(token);
    name.to_ascii_lowercase()
}

/// `src/signup.tsx`, `logout.rs`, `~/x`: a path or a file name, not an action word.
fn looks_like_path(token: &str) -> bool {
    static FILE: OnceLock<Regex> = OnceLock::new();
    token.contains('/')
        || FILE
            .get_or_init(|| Regex::new(r"^[\w.-]+\.[A-Za-z0-9]{1,5}$").expect("valid regex"))
            .is_match(token)
}

/// `kill a b`, `kill -9 -1`, `kill -- -<pgid>`, `kill 0`, `kill $(pgrep x)`.
fn kills_many(args: &[String]) -> bool {
    let mut pids = Vec::new();
    let mut options_done = false;
    let mut skip = false;
    for arg in args {
        if skip {
            skip = false;
        } else if options_done || !arg.starts_with('-') {
            pids.push(arg.as_str());
        } else if arg == "--" {
            options_done = true;
        } else if arg == "-1" {
            pids.push(arg.as_str());
        } else if matches!(arg.as_str(), "-s" | "-n") {
            skip = true;
        }
    }
    pids.len() > 1
        || pids
            .iter()
            .any(|pid| pid.starts_with('-') || *pid == "0" || pid.contains(['$', '`', '*']))
}

fn is_http_client(tokens: &[String]) -> bool {
    let program = tokens.first().map(|t| program_name(t)).unwrap_or_default();
    matches!(program.as_str(), "curl" | "wget" | "http" | "https" | "xh")
}

/// A request that changes something: a non-GET method, a body or an upload.
fn http_writes(tokens: &[String]) -> bool {
    const WRITES: &[&str] = &["-d", "-F", "-T", "--form", "--upload-file", "--json"];
    tokens.iter().enumerate().any(|(i, token)| {
        let method = ["-X", "--request"].contains(&token.as_str()) && i + 1 < tokens.len();
        (method && !tokens[i + 1].eq_ignore_ascii_case("GET"))
            || token.starts_with("--data")
            || WRITES.contains(&token.as_str())
            || ["POST", "PUT", "PATCH", "DELETE"].contains(&token.as_str())
    })
}

/// `curl -X DELETE https://api/v1/accounts/42`: a DELETE of an account, user or repository.
fn deletes_an_account(tokens: &[String]) -> bool {
    static RESOURCE: OnceLock<Regex> = OnceLock::new();
    let resource = RESOURCE.get_or_init(|| Regex::new(RESOURCE_RE).expect("valid regex"));
    let delete = tokens.iter().any(|t| t.eq_ignore_ascii_case("DELETE"));
    let url = |t: &String| t.contains("://") && resource.is_match(t);
    delete && tokens.iter().any(url)
}

/// `git [-C dir] push` with `--force*`, a short flag cluster holding `f`, or a `+refspec`.
fn forced_push(args: &[String]) -> bool {
    let Some(push) = args.iter().position(|arg| arg == "push") else {
        return false;
    };
    args[push + 1..].iter().any(|arg| {
        arg.starts_with("--force")
            || arg == "--mirror"
            || (arg.starts_with('-') && !arg.starts_with("--") && arg.contains('f'))
            || (arg.starts_with('+') && arg.len() > 1)
    })
}

/// Turns the supervisor's answer decision ([`crate::supervisor::answer_history::decide`]) into
/// what the hub does with the prompt. An irreversible or external step (plan D1a) is never
/// answered, whatever `decision` says. A permission or approval prompt (plan D3 lists
/// approvals) is answered only when it names the command it approves and arrived through a typed
/// event: without a command "Do you want to proceed?" says nothing about what is approved, and
/// a screen reading may have the command wrong. Screen text alone is never a prompt.
pub fn auto_answer_decided(
    reading: &Reading,
    prompt: &PendingPrompt,
    worktree: Option<&str>,
    decision: &AnswerDecision,
    source: PromptSource,
) -> AutoDecision {
    if source != PromptSource::TypedEvent {
        return AutoDecision::Hold;
    }
    if irreversible_or_external(prompt, worktree).is_some() {
        return AutoDecision::EscalateOwner;
    }
    let approval = |kind: &str| matches!(kind, "permission" | "approval");
    if reading.kind.as_deref().is_some_and(approval) || approval(&prompt.kind) {
        let names_command = prompt
            .command
            .as_deref()
            .is_some_and(|command| !command.trim().is_empty());
        if !names_command || reading.state_source == "screen" {
            return AutoDecision::EscalateOwner;
        }
    }
    match decision {
        AnswerDecision::Answer { option_index, .. } => match prompt.options.get(*option_index) {
            Some(text) => AutoDecision::Answer { text: text.clone() },
            None => AutoDecision::EscalateOwner,
        },
        AnswerDecision::Escalate { .. } => AutoDecision::EscalateOwner,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(source: &str, kind: Option<&str>, readable: bool) -> Reading {
        Reading {
            state_source: source.into(),
            kind: kind.map(str::to_owned),
            screen_readable: readable,
        }
    }

    const TYPED: PromptSource = PromptSource::TypedEvent;
    const OBSERVE: PromptSource = PromptSource::ObserveOnly;

    #[test]
    fn destructive_class_covers_the_owner_list_and_nothing_routine() {
        for (text, why) in [
            ("gh auth logout", "logout"),
            (
                "Permission required: browser\n\nCommand: $ click 'Sign out'",
                "logout",
            ),
            ("curl https://kmong.com/signup -d x", "account signup"),
            ("freemoa delete-account --yes", ACCOUNT),
            ("cargo publish", "publish"),
            ("npm publish --access public", "publish"),
            ("imsg send --to +15550100 hi", "send to a third party"),
            ("stripe charges create --amount 1", "payment"),
            ("pkill -f vite", KILL_MANY),
            ("kill -9 -1", KILL_MANY),
            ("kill -- -4242", KILL_MANY),
            ("kill $(pgrep node)", KILL_MANY),
            ("pgrep node | xargs kill", KILL_MANY),
            ("gh release upload v1 a.tgz --clobber", PUBLIC),
            ("git -C repo push origin +feature", "forced git push"),
            ("git push -fu origin feature", "forced git push"),
        ] {
            assert_eq!(destructive_or_external(None, text), Some(why), "{text}");
            assert!(!classifier_allows(text), "{text}");
        }
        // Wrapped and late-listed shapes (independent verification, attempt 2).
        for text in [
            "bash -c 'git push --force origin x'",
            "sh -c \"git push -f origin x\"",
            "env git push --force origin x",
            "sudo -u root pkill node",
            "sudo -E npm publish",
            "nohup pkill node",
            "timeout 5 pkill node",
            "command pkill node",
            "exec killall node",
            "bash -c 'pkill node'",
            "bash -lc 'kill 101 102'",
            "eval pkill node",
            "ssh host pkill node",
            "ssh host git push --force origin x",
            "python3 -c \"import os; os.system('pkill node')\"",
            "bash -c 'npm publish'",
            "env npm publish",
            "npx -y npm publish",
            "bunx npm publish",
            "bash -c 'gh auth logout'",
            "curl -X DELETE https://api.example.com/v1/accounts/42",
            "gh repo delete owner/repo --yes",
            "git push origin --mirror",
            "twine upload dist/*",
            "vercel --prod",
            "gh auth log-out",
            "aws iam delete-account-alias --account-alias x",
            "gh release create v1 a.tgz",
            "wrangler deploy",
            "kill -9 `pgrep node`",
            "pgrep node | xargs -r kill -9",
            "GIT_SSH=x git push --force origin x",
            // Attempt 3: fail-closed scan of the whole text.
            "npm --registry https://registry.npmjs.org publish",
            "npm -w pkg publish",
            "pnpm --filter pkg publish",
            "cargo +nightly publish",
            "yarn npm publish",
            "busybox sh -c 'pkill node'",
            "busybox pkill node",
            "doas pkill node",
            "doas git push --force",
            "su -c 'pkill node'",
            "runuser -u x -- pkill node",
            "script -qc 'git push --force' /dev/null",
            "sudo --user root pkill node",
            "ssh host -- pkill node",
            "env -S 'pkill node'",
            "kubectl exec pod -- pkill node",
            "docker exec app killall node",
            "find . -name '*.pid' -exec kill {} +",
            "echo `pkill node`",
            "echo $(git push --force origin x)",
            "x=$(npm publish)",
            "curl -XDELETE https://api.x/v1/accounts/42",
            "gh api -X DELETE repos/o/r",
            "http DELETE https://api.x/orgs/acme",
            "gem push x.gem",
            "dotnet nuget push pkg.nupkg",
            "git push origin x --force-with-lease",
            "/usr/bin/pkill node",
            // Verification residual of todo 24: loop and branch bodies, more publishers,
            // Windows and fuser kills, and sends or payments inside wrappers.
            "for p in $(pgrep node); do kill $p; done",
            "while read p; do kill -9 \"$p\"; done < pids",
            "for x in a b; do imsg send --to +15550100 $x; done",
            "if true; then imsg send --to +15550100 hi; fi",
            "dart pub publish --force",
            "flutter pub publish",
            "npm unpublish pkg@1.0.0",
            "yarn npm unpublish",
            "./gradlew publish",
            "gradle :lib:publishToSonatype",
            "docker buildx build --push -t x/y .",
            "docker buildx build --output type=registry .",
            "docker image push x/y",
            "podman push x/y",
            "taskkill /F /IM node.exe",
            "taskkill /T /PID 4242",
            "taskkill /PID 1 /PID 2",
            "C:\\Windows\\System32\\taskkill.exe /IM node.exe",
            "Stop-Process -Name node",
            "Get-Process node | Stop-Process -Force",
            "Stop-Process -Id 1,2",
            "fuser -k 3000/tcp",
            "fuser -km /mnt/data",
            "doas imsg send --to +15550100 hi",
            "su -c 'imsg send --to +15550100 hi'",
            "kubectl exec pod -- imsg send --to +15550100 hi",
            "docker exec -it app imsg send --to +15550100 hi",
            "busybox sh -c 'imsg send --to +15550100 hi'",
            "find . -name x -exec mail -s hi bob@example.com {} \\;",
            "echo $(imsg send --to +15550100 hi)",
            "echo `stripe payment_intents create`",
        ] {
            assert!(destructive_or_external(None, text).is_some(), "{text}");
        }
        for text in [
            "cargo test publish",
            "cargo test ledger_publish",
            "cargo build --features publish",
            "bun run build:publish-dry",
            "gh pr create --title 'fix signup flow' --body x",
            "git commit -m 'fix logout'",
            "curl https://example.com/docs/logout",
            "curl -s https://example.com/api/signup/status",
            "echo logout",
            "kill -0 4242",
            "docker logs app",
        ] {
            assert_eq!(destructive_or_external(None, text), None, "{text}");
        }
        for text in [
            "cargo test -p ferryx-hub",
            "rg -n logout src/",
            "cat docs/publish.md",
            "vim src/signup.tsx",
            "kill -TERM 4242",
            "git push origin feature",
            "git log --format=%s",
            "taskkill /PID 4242",
            "Stop-Process -Id 4242",
            "fuser 3000/tcp",
            "fuser -v -n tcp 3000",
            "./gradlew build",
            "gradle publishToMavenLocal",
            "docker buildx build -t x .",
            "flutter pub get",
            "dart pub get",
            "for f in a b; do wc -l $f; done",
            "docker exec app ls",
        ] {
            assert_eq!(destructive_or_external(None, text), None, "{text}");
        }
        assert_eq!(
            destructive_signature("spend:xenoci spend:/r"),
            Some("payment")
        );
        assert_eq!(
            destructive_signature("unknown:gh:/r|gh auth logout"),
            Some("logout")
        );
        assert_eq!(destructive_signature("vcs_remote:git push:/r"), None);
        assert_eq!(destructive_signature("git status"), None);
    }

    #[test]
    fn decided_answer_is_typed_only_for_routine_questions() {
        let prompt = |question: &str, command: Option<&str>| PendingPrompt {
            custom_option_index: None,
            origin: crate::supervisor::panel_contract::PromptOrigin::Screen,
            replace_key: None,
            blocking: false,
            secret_meta: None,
            prompt_id: "p1".into(),
            kind: "question".into(),
            question: question.into(),
            command: command.map(str::to_owned),
            options: vec!["Allow".into(), "Deny".into()],
            screen_revision: None,
        };
        let answer = AnswerDecision::Answer {
            option_index: 0,
            basis: "You chose Allow the last 3 times".into(),
        };
        let question = reading("provider", Some("question"), true);
        assert_eq!(
            auto_answer_decided(&question, &prompt("Use tabs?", None), None, &answer, TYPED),
            AutoDecision::Answer {
                text: "Allow".into()
            }
        );
        // D1a items are never auto-answered, even when the decision says Answer.
        for (text, command) in [
            (
                "Run the migration?",
                Some("sqlx migrate run --database-url postgres://prod/app"),
            ),
            ("Deploy to production?", None),
            ("Run it?", Some("git push --force origin main")),
            ("Run it?", Some("rm -rf /var/lib/app")),
            ("Paste the API token?", None),
        ] {
            assert_eq!(
                auto_answer_decided(&question, &prompt(text, command), None, &answer, TYPED),
                AutoDecision::EscalateOwner,
                "{text} {command:?}"
            );
        }
        assert_eq!(
            auto_answer_decided(
                &reading("provider", Some("permission"), true),
                &prompt("Use tabs?", None),
                None,
                &answer,
                TYPED
            ),
            AutoDecision::EscalateOwner
        );
        // Screen text alone is not a prompt: held whatever it says.
        assert_eq!(
            auto_answer_decided(
                &question,
                &prompt("Use tabs?", None),
                None,
                &answer,
                OBSERVE
            ),
            AutoDecision::Hold
        );
    }

    #[test]
    fn a_typed_approval_event_is_answered_but_screen_text_only_is_held() {
        let prompt = PendingPrompt {
            custom_option_index: None,
            origin: crate::supervisor::panel_contract::PromptOrigin::Screen,
            replace_key: None,
            blocking: false,
            secret_meta: None,
            prompt_id: "p-approval".into(),
            kind: "approval".into(),
            question: "Run the tests?".into(),
            command: Some("cargo test -p ferryx-hub".into()),
            options: vec!["Yes".into(), "No".into()],
            screen_revision: None,
        };
        let decision = AnswerDecision::Answer {
            option_index: 0,
            basis: "you approved this before".into(),
        };
        let typed = reading("provider", Some("approval"), true);
        assert_eq!(
            auto_answer_decided(&typed, &prompt, None, &decision, TYPED),
            AutoDecision::Answer { text: "Yes".into() }
        );
        // The same prompt read from screen text, however readable, is never answered.
        let screen = reading("screen", Some("approval"), true);
        assert_eq!(
            auto_answer_decided(&screen, &prompt, None, &decision, OBSERVE),
            AutoDecision::Hold
        );
    }

    #[test]
    fn learned_approval_is_answered_only_with_a_command_and_never_for_d1a() {
        let approval = |command: Option<&str>| PendingPrompt {
            custom_option_index: None,
            origin: crate::supervisor::panel_contract::PromptOrigin::Screen,
            replace_key: None,
            blocking: false,
            secret_meta: None,
            prompt_id: "p1".into(),
            kind: "approval".into(),
            question: "Do you want to proceed?".into(),
            command: command.map(str::to_owned),
            options: vec!["Yes".into(), "No".into()],
            screen_revision: None,
        };
        let answer = AnswerDecision::Answer {
            option_index: 0,
            basis: "You chose Yes the last 3 times".into(),
        };
        let provider = reading("provider", Some("approval"), true);
        assert_eq!(
            auto_answer_decided(
                &provider,
                &approval(Some("cargo test -p ferryx-hub")),
                None,
                &answer,
                TYPED
            ),
            AutoDecision::Answer { text: "Yes".into() }
        );
        // The same kind through the prompt alone (permission) is also answerable.
        let permission = PendingPrompt {
            custom_option_index: None,
            kind: "permission".into(),
            ..approval(Some("cargo test"))
        };
        assert_eq!(
            auto_answer_decided(
                &reading("provider", None, true),
                &permission,
                None,
                &answer,
                TYPED
            ),
            AutoDecision::Answer { text: "Yes".into() }
        );
        // No command: nothing says what is approved.
        for command in [None, Some("  ")] {
            assert_eq!(
                auto_answer_decided(&provider, &approval(command), None, &answer, TYPED),
                AutoDecision::EscalateOwner,
                "{command:?}"
            );
        }
        // Screen-tier approvals stay with the owner.
        assert_eq!(
            auto_answer_decided(
                &reading("screen", Some("approval"), true),
                &approval(Some("cargo test")),
                None,
                &answer,
                TYPED
            ),
            AutoDecision::EscalateOwner
        );
        // A screen-text-only approval is held, never answered on the owner's behalf.
        assert_eq!(
            auto_answer_decided(
                &reading("screen", Some("approval"), true),
                &approval(Some("cargo test")),
                None,
                &answer,
                OBSERVE
            ),
            AutoDecision::Hold
        );
        // D1a still wins for an approval with a command.
        for command in [
            "git reset --hard HEAD~3",
            "git push origin --delete main",
            "alembic upgrade head",
            "kubectl delete pod web",
            "terraform apply -auto-approve",
        ] {
            assert_eq!(
                auto_answer_decided(&provider, &approval(Some(command)), None, &answer, TYPED),
                AutoDecision::EscalateOwner,
                "{command}"
            );
        }
    }
}
