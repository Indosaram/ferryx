//! The project a folder belongs to, by the identity mhc gives it: the slug and a hash of its
//! repository's canonical `origin` URL, so the same on every machine and in every checkout.
//!
//! mhc's `remote_identity.rs` defines the form; a project must get the same key from both.
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Most characters of the slug in a key.
const SLUG_MAX: usize = 48;

/// The repository a folder is in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Repository {
    /// Its identity; never a path.
    pub key: String,
    /// The main checkout, which linked worktrees share. `None` for a bare repository.
    pub root: Option<PathBuf>,
}

/// The repository `dir` is in. `None` outside a repository and for one without an `origin` that
/// means the same on another machine.
pub(super) fn repository(dir: &Path) -> Option<Repository> {
    let (common, root) = common_git_dir(dir)?;
    let config = std::fs::read_to_string(common.join("config")).ok()?;
    let canonical = canonical_remote(&origin_url(&config)?)?;
    let slug = canonical.rsplit('/').next().unwrap_or(&canonical);
    let hash = ferryx_hub::usage::sha256_hex(&canonical);
    Some(Repository {
        key: format!("{}-{}", safe_form(slug), &hash[..8]),
        root,
    })
}

/// The common git directory and the main checkout of the repository around `dir`.
fn common_git_dir(dir: &Path) -> Option<(PathBuf, Option<PathBuf>)> {
    for checkout in dir.ancestors() {
        let marker = checkout.join(".git");
        let Ok(metadata) = std::fs::metadata(&marker) else {
            continue;
        };
        if metadata.is_dir() {
            return Some((marker, Some(checkout.to_owned())));
        }
        // A linked worktree: its pointer counts only when the repository points back at it.
        let first_line = |path: &Path| {
            let text = std::fs::read_to_string(path).ok()?;
            Some(text.lines().next()?.trim().to_owned())
        };
        let pointer = first_line(&marker)?;
        let admin = checkout.join(pointer.strip_prefix("gitdir:")?.trim());
        let back = admin.join(first_line(&admin.join("gitdir"))?);
        if back.canonicalize().ok()? != marker.canonicalize().ok()? {
            return None;
        }
        let common = admin
            .join(first_line(&admin.join("commondir"))?)
            .canonicalize()
            .ok()?;
        let root = common
            .file_name()
            .is_some_and(|name| name == ".git")
            .then(|| common.parent().map(Path::to_owned))
            .flatten();
        return Some((common, root));
    }
    None
}

/// The first `url` of `[remote "origin"]` in a git config.
fn origin_url(config: &str) -> Option<String> {
    let mut origin = false;
    for line in config.lines().map(str::trim) {
        if let Some(header) = line.strip_prefix('[') {
            let header = header.split(']').next().unwrap_or_default();
            let (section, name) = header.split_once([' ', '\t']).unwrap_or((header, ""));
            origin =
                section.eq_ignore_ascii_case("remote") && name.trim().trim_matches('"') == "origin";
            continue;
        }
        let Some((key, value)) = line.split_once('=').filter(|_| origin) else {
            continue;
        };
        if key.trim().eq_ignore_ascii_case("url") {
            let value = value.split_once(" #").map_or(value, |(value, _)| value);
            let value = value.split_once(" ;").map_or(value, |(value, _)| value);
            let value = value.trim().trim_matches('"').trim();
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
    }
    None
}

fn default_port(scheme: &str) -> Option<&'static str> {
    match scheme {
        "ssh" | "git+ssh" | "ssh+git" => Some("22"),
        "https" => Some("443"),
        "http" => Some("80"),
        "git" => Some("9418"),
        _ => None,
    }
}

/// `host[:port]/path` in lower case, without what differs between clones of one repository: scheme,
/// user, credentials, default port, query and `.git`. `None` for a local path.
fn canonical_remote(url: &str) -> Option<String> {
    let url = url.trim();
    if url.contains(['\n', '\r', '\0']) {
        return None;
    }
    let (host, port, path) = if let Some((scheme, rest)) = url.split_once("://") {
        let scheme = scheme.to_ascii_lowercase();
        if scheme == "file" || scheme.is_empty() {
            return None;
        }
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let (host, port) = split_port(authority.rsplit('@').next().unwrap_or(authority));
        let port = port.filter(|port| Some(*port) != default_port(&scheme));
        (host, port, path)
    } else {
        // `[user@]host:path`. A `/` before the `:` makes it a path, one letter a Windows drive.
        let (head, path) = url.split_once(':')?;
        if head.contains(['/', '\\']) || head.len() == 1 {
            return None;
        }
        (head.rsplit('@').next().unwrap_or(head), None, path)
    };
    let host = host.trim().trim_matches(['[', ']']).to_ascii_lowercase();
    if host.is_empty() || host.contains(char::is_whitespace) {
        return None;
    }
    let path = path.split(['?', '#']).next().unwrap_or_default();
    let segments: Vec<&str> = path
        .split(['/', '\\'])
        .filter(|segment| !matches!(*segment, "" | "." | "~"))
        .collect();
    let mut path = segments.join("/").to_lowercase();
    while let Some(stripped) = path.strip_suffix(".git") {
        path = stripped.trim_end_matches('/').to_owned();
    }
    if path.is_empty() {
        return None;
    }
    Some(match port {
        Some(port) => format!("{host}:{port}/{path}"),
        None => format!("{host}/{path}"),
    })
}

fn split_port(host_port: &str) -> (&str, Option<&str>) {
    // `[::1]:2222`: the port follows the closing bracket.
    if let Some(end) = host_port.find(']') {
        let (host, rest) = host_port.split_at(end + 1);
        return (host, rest.strip_prefix(':').filter(|port| !port.is_empty()));
    }
    match host_port.rsplit_once(':') {
        Some((host, "")) => (host, None),
        Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => (host, Some(port)),
        _ => (host_port, None),
    }
}

/// `raw` in lower case with every run of characters outside `[a-z0-9._-]` as one `-`.
fn safe_form(raw: &str) -> String {
    let mut out = String::new();
    let mut pending = false;
    for ch in raw.to_lowercase().chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-') {
            if std::mem::take(&mut pending) {
                out.push('-');
            }
            out.push(ch);
        } else {
            pending = true;
        }
    }
    let cut: String = out
        .trim_matches(['-', '.'])
        .chars()
        .take(SLUG_MAX)
        .collect();
    match cut.trim_matches(['-', '.']) {
        "" => "agent".to_owned(),
        cut => cut.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_project_has_the_key_mhc_gives_it() {
        for url in [
            "git@github.com:Indosaram/ferryx.git",
            "https://user:token@GitHub.com:443/indosaram/FERRYX.git/",
            "ssh://git@github.com:22/Indosaram/ferryx",
        ] {
            let canonical = canonical_remote(url).unwrap();
            assert_eq!(canonical, "github.com/indosaram/ferryx", "{url}");
        }
        // The same pair is pinned in mhc (`engine.rs`, `a_remote_identity_is_the_one_other_programs_expect`).
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::write(
            dir.path().join(".git/config"),
            "[remote \"origin\"]\n\turl = git@github.com:Indosaram/ferryx.git\n",
        )
        .unwrap();
        assert_eq!(repository(dir.path()).unwrap().key, "ferryx-787dc34f");
        for (url, expected) in [
            (
                "ssh://git@git.example.com:2222/team/app.git",
                Some("git.example.com:2222/team/app"),
            ),
            ("https://[::1]:8443/team/app", Some("::1:8443/team/app")),
            ("/srv/git/app.git", None),
            ("../app.git", None),
            ("file:///srv/git/app.git", None),
            ("C:\\repos\\app.git", None),
            ("https://github.com/", None),
        ] {
            assert_eq!(canonical_remote(url).as_deref(), expected, "{url}");
        }
        assert_eq!(safe_form("My App!"), "my-app");
        assert_eq!(safe_form(&"a".repeat(60)).len(), SLUG_MAX);
        assert_eq!(safe_form("--"), "agent");
    }

    #[test]
    fn a_linked_worktree_belongs_to_its_main_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let (main, linked) = (base.join("main"), base.join("linked"));
        let admin = main.join(".git/worktrees/linked");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::create_dir_all(linked.join("deep")).unwrap();
        std::fs::write(
            main.join(".git/config"),
            "[core]\n\turl = no\n[remote \"origin\"]\n\turl = git@github.com:Indosaram/ferryx.git\n",
        )
        .unwrap();
        std::fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            admin.join("gitdir"),
            format!("{}\n", linked.join(".git").display()),
        )
        .unwrap();
        let expected = Some(Repository {
            key: "ferryx-787dc34f".into(),
            root: Some(main.clone()),
        });
        assert_eq!(repository(&main), expected);
        assert_eq!(repository(&linked.join("deep")), expected);

        std::fs::write(admin.join("gitdir"), "/elsewhere/.git\n").unwrap();
        assert_eq!(repository(&linked), None, "a pointer nobody confirms");
        assert_eq!(repository(&base), None);
    }
}
