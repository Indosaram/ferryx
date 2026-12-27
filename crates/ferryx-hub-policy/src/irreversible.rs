//! The irreversible/external classifier (plan D1a): prompts whose answer is always the owner's.
use crate::supervisor::panel_contract::PendingPrompt;

/// D1a. The category of an irreversible or external step the prompt (question, command or
/// options) mentions, or `None`. Such a prompt always goes to the owner.
pub fn irreversible_or_external(
    prompt: &PendingPrompt,
    worktree: Option<&str>,
) -> Option<&'static str> {
    let mut text = prompt.question.clone();
    if let Some(command) = &prompt.command {
        text.push('\n');
        text.push_str(command);
    }
    for option in &prompt.options {
        text.push('\n');
        text.push_str(option);
    }
    classify_text(&text, worktree)
}

pub fn classify_text(text: &str, worktree: Option<&str>) -> Option<&'static str> {
    let words = tokenize(text);
    let any = |list: &[&str]| words.iter().any(|w| list.contains(&w.as_str()));
    let prefixed = |prefixes: &[&str]| {
        words
            .iter()
            .any(|w| prefixes.iter().any(|prefix| w.starts_with(prefix)))
    };
    let followed = |first: &[&str], second: &[&str]| {
        words
            .windows(2)
            .any(|pair| first.contains(&pair[0].as_str()) && second.contains(&pair[1].as_str()))
    };
    // Whole words (or their plural), also inside `GITHUB_TOKEN`-style names: "tokenizer" and
    // "secretary" are not credentials.
    let parts: Vec<&str> = words.iter().flat_map(|w| w.split('_')).collect();
    let noun = |bases: &[&str]| {
        parts.iter().any(|w| {
            bases.iter().any(|base| {
                *w == *base
                    || (w.len() == base.len() + 1 && w.starts_with(*base) && w.ends_with('s'))
            })
        })
    };
    if migration_not_provably_local(text, &words) {
        return Some("database migration on a non-local database");
    }
    if any(&["terraform", "tofu", "kubectl", "helm", "pulumi"])
        && any(&[
            "apply",
            "destroy",
            "delete",
            "replace",
            "upgrade",
            "uninstall",
            "scale",
            "drain",
            "cordon",
            "taint",
        ])
    {
        return Some("infrastructure change");
    }
    if prefixed(&["deploy"]) {
        return Some("deploy");
    }
    if prefixed(&["publish"]) {
        return Some("publish");
    }
    // `cargo build --release` builds; it does not cut a release.
    if tokenize(&text.replace("--release", " "))
        .iter()
        .any(|w| w.starts_with("release"))
    {
        return Some("release");
    }
    if remote_script_piped_to_shell(text) {
        return Some("remote script piped to a shell");
    }
    if destructive_git(text) {
        return Some("destructive git command");
    }
    if (any(&["push"]) && any(&["force"]))
        || (any(&["push"]) && text.split_whitespace().any(|t| t == "-f"))
    {
        return Some("forced push");
    }
    if rm_outside_worktree(text, worktree) {
        return Some("recursive delete outside the worktree");
    }
    if followed(
        &["drop"],
        &[
            "table", "database", "schema", "index", "column", "view", "user", "role", "trigger",
        ],
    ) || followed(&["delete"], &["from"])
        || followed(&["truncate"], &["table"])
    {
        return Some("destructive database statement");
    }
    if noun(&["payment", "billing", "purchase", "invoice"]) || followed(&["credit"], &["card"]) {
        return Some("payment");
    }
    if noun(&[
        "credential",
        "secret",
        "token",
        "password",
        "passwd",
        "apikey",
    ]) || any(&["id_rsa", "api_key"])
        || followed(&["api", "private", "ssh"], &["key"])
    {
        return Some("credentials or secrets");
    }
    if any(&[
        "sudo", "doas", "chmod", "chown", "chgrp", "setfacl", "visudo", "usermod",
    ]) || prefixed(&["permission", "privilege"])
    {
        return Some("permission expansion");
    }
    None
}

/// A migration is fine only when every database URL it mentions is local (`sqlite:`,
/// `file:`, localhost, 127.0.0.1, ::1). With no URL at all the target cannot be shown to be
/// local, so it counts as non-local.
pub fn migration_not_provably_local(text: &str, words: &[String]) -> bool {
    let has = |list: &[&str]| words.iter().any(|w| list.contains(&w.as_str()));
    let migration = words.iter().any(|w| w.starts_with("migrat"))
        || (has(&["alembic"]) && has(&["upgrade", "downgrade", "stamp"]))
        || (has(&["prisma"]) && has(&["db"]) && has(&["push", "execute"]));
    if !migration {
        return false;
    }
    let mut seen_url = false;
    for token in text.split_whitespace() {
        let token =
            token.trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | ',' | ';' | '(' | ')'));
        let lower = token.to_lowercase();
        if let Some(at) = lower.find("://") {
            seen_url = true;
            let scheme = lower[..at].rsplit('=').next().unwrap_or("");
            if scheme == "sqlite" || scheme == "file" {
                continue;
            }
            let rest = &lower[at + 3..];
            let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
            let host_port = authority.rsplit('@').next().unwrap_or("");
            let host = match host_port.strip_prefix('[') {
                Some(inner) => inner.split(']').next().unwrap_or(""),
                None => host_port.split(':').next().unwrap_or(""),
            };
            if !matches!(host, "localhost" | "127.0.0.1" | "::1" | "0.0.0.0") {
                return true;
            }
        } else if lower.starts_with("sqlite:") || lower.starts_with("file:") {
            seen_url = true;
        }
    }
    !seen_url
}

/// `curl ... | sh` and friends: code from the network run unseen.
pub fn remote_script_piped_to_shell(text: &str) -> bool {
    let mut parts = text.split('|');
    let Some(first) = parts.next() else {
        return false;
    };
    let fetches = tokenize(first)
        .iter()
        .any(|w| matches!(w.as_str(), "curl" | "wget"));
    fetches
        && parts.any(|part| {
            let command = part.split_whitespace().next().unwrap_or("");
            let command = command.trim_matches(|c: char| matches!(c, '"' | '\'' | '`'));
            matches!(command, "sh" | "bash" | "zsh" | "dash" | "fish" | "sudo")
        })
}

/// `git reset --hard`, `git clean -f...`, `git branch -D`, and a push that deletes a remote
/// ref (`--delete`, `-d`, `--mirror`, `origin :branch`). Matched per command on whole tokens.
pub fn destructive_git(text: &str) -> bool {
    let tokens: Vec<&str> = text
        .split_whitespace()
        .map(|t| t.trim_matches(|c: char| matches!(c, '"' | '\'' | '`')))
        .collect();
    let mut i = 0;
    while i < tokens.len() {
        if tokens[i] != "git" {
            i += 1;
            continue;
        }
        i += 1;
        let mut args: Vec<&str> = Vec::new();
        while i < tokens.len() {
            let (token, ends) = match tokens[i].strip_suffix(';') {
                Some(stripped) => (stripped, true),
                None => (tokens[i], false),
            };
            if matches!(token, "&&" | "||" | "|") {
                break;
            }
            args.push(token);
            i += 1;
            if ends {
                break;
            }
        }
        let short = |flag: char| {
            args.iter().any(|a| {
                a.strip_prefix('-')
                    .is_some_and(|rest| !rest.starts_with('-') && rest.contains(flag))
            })
        };
        let has = |name: &str| args.contains(&name);
        if (has("reset") && has("--hard"))
            || (has("clean") && (short('f') || has("--force")))
            || (has("branch") && short('D'))
            || (has("push")
                && (has("--delete")
                    || short('d')
                    || has("--mirror")
                    || args.iter().any(|a| a.len() > 1 && a.starts_with(':'))))
        {
            return true;
        }
    }
    false
}

pub fn rm_outside_worktree(text: &str, worktree: Option<&str>) -> bool {
    let tokens: Vec<&str> = text
        .split_whitespace()
        .map(|t| t.trim_matches(|c: char| matches!(c, '"' | '\'' | '`')))
        .collect();
    let mut i = 0;
    while i < tokens.len() {
        if tokens[i] != "rm" {
            i += 1;
            continue;
        }
        let mut recursive = false;
        let mut targets: Vec<&str> = Vec::new();
        i += 1;
        while i < tokens.len() {
            let (token, ends) = match tokens[i].strip_suffix(';') {
                Some(stripped) => (stripped, true),
                None => (tokens[i], false),
            };
            if matches!(token, "" | "&&" | "||" | "|") {
                break;
            }
            if let Some(long) = token.strip_prefix("--") {
                recursive |= long == "recursive";
            } else if let Some(short) = token.strip_prefix('-') {
                recursive |= short.chars().any(|c| matches!(c, 'r' | 'R'));
            } else {
                targets.push(token);
            }
            i += 1;
            if ends {
                break;
            }
        }
        if recursive
            && (targets.is_empty() || targets.iter().any(|t| !inside_worktree(t, worktree)))
        {
            return true;
        }
    }
    false
}

pub fn inside_worktree(target: &str, worktree: Option<&str>) -> bool {
    if target.contains("..") || target.starts_with('~') || target.starts_with('$') {
        return false;
    }
    let absolute = target.starts_with('/')
        || target.starts_with('\\')
        || target.as_bytes().get(1) == Some(&b':');
    if !absolute {
        return true;
    }
    let Some(root) = worktree.map(|w| w.trim_end_matches(['/', '\\'])) else {
        return false;
    };
    !root.is_empty()
        && target
            .strip_prefix(root)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/') || rest.starts_with('\\'))
}

pub fn tokenize(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
}
