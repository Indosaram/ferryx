//! Safe worktree branch slug generation (strictly following
//! [`ferryx_foundation::worktree_naming`]) and cross-provider issue URL / key auto-detection.

use std::path::Path;

use ferryx_foundation::worktree_naming;
use serde::{Deserialize, Serialize};
use url::Url;

use super::model::{Result, TrackerError, TrackerKind};

const SLUG_MAX_CHARS: usize = 48;
const SLUG_TITLE_WORDS: usize = 6;
const SLUG_WORD_MAX_CHARS: usize = 12;
const ISSUE_REF_MAX_CHARS: usize = 512;

/// Generates a Git-safe, cross-platform worktree slug for an issue from any supported provider:
/// - Linear: `ENG-123` + `"Fix auth"` -> `"lin-eng-123-fix-auth"`
/// - GitLab: `#42` + `"Fix race"` -> `"gl-42-fix-race"`
/// - Jira: `PROJ-99` + `"Add SSO"` -> `"jira-proj-99-add-sso"`
/// - GitHub: `#12` + `"Fix parser"` -> `"gh-12-fix-parser"`
///
/// The result contains only `[a-z0-9-]`, never starts or ends with `-` or `.`, never contains
/// `..`, `//`, `@{`, `.lock`, or Windows reserved device names, and is bounded to 48 characters.
#[must_use]
pub fn suggested_branch_slug(provider: TrackerKind, key: &str, title: &str) -> String {
    let prefix = provider.slug_prefix();
    let key_part = sanitize_key_component(key);

    let mut slug = if key_part.is_empty() {
        format!("{prefix}-issue")
    } else {
        let base = format!("{prefix}-{key_part}");
        truncate_slug_clean(&base, SLUG_MAX_CHARS)
    };

    for word in ascii_words(title).into_iter().take(SLUG_TITLE_WORDS) {
        let clipped: String = word.chars().take(SLUG_WORD_MAX_CHARS).collect();
        if clipped.is_empty() {
            continue;
        }
        let candidate = format!("{slug}-{clipped}");
        if candidate.chars().count() > SLUG_MAX_CHARS {
            break;
        }
        slug = candidate;
    }

    let cleaned = slug.trim_matches('-').to_owned();
    if is_valid_worktree_slug(&cleaned) {
        cleaned
    } else {
        format!("{prefix}-issue")
    }
}

/// Formats the managed branch name `<prefix>/<ws_id>/<slug>` using
/// [`ferryx_foundation::worktree_naming`] as the single source of truth (never hardcoding
/// `ferryx` or `.ferryx-worktrees`).
pub fn managed_branch_for_issue(
    settings_path: Option<&Path>,
    repo_root: Option<&Path>,
    ws_id: &str,
    slug: &str,
) -> Result<String> {
    let prefix = match repo_root {
        Some(root) => worktree_naming::layout_for_repo(settings_path, root).branch_prefix,
        None => worktree_naming::DEFAULT_BRANCH_PREFIX.to_owned(),
    };
    worktree_naming::validate_branch_prefix(&prefix)
        .map_err(|error| TrackerError::Invalid(error.reason))?;
    let ws = ws_id.trim();
    if ws.is_empty() || ws.contains('/') || ws.contains("..") {
        return Err(TrackerError::Invalid(
            "workspace id is not valid for a managed worktree branch".into(),
        ));
    }
    if !is_valid_worktree_slug(slug) {
        return Err(TrackerError::Invalid(format!(
            "`{slug}` is not a valid worktree slug"
        )));
    }
    let branch = format!("{prefix}/{ws}/{slug}");
    if worktree_naming::parse_branch(&branch, [prefix.as_str()]).is_none() {
        return Err(TrackerError::Invalid(format!(
            "generated branch `{branch}` failed worktree naming validation"
        )));
    }
    Ok(branch)
}

/// Formats the managed relative worktree path `<dir>/<ws_id>/<slug>` using
/// [`ferryx_foundation::worktree_naming`].
#[must_use]
pub fn managed_worktree_rel_path(
    settings_path: Option<&Path>,
    repo_root: Option<&Path>,
    ws_id: &str,
    slug: &str,
) -> String {
    let dir = match repo_root {
        Some(root) => worktree_naming::layout_for_repo(settings_path, root).worktree_dir,
        None => worktree_naming::WORKTREE_DIR,
    };
    worktree_naming::worktree_rel_path(dir, ws_id, slug)
}

/// Verifies that `slug` obeys Git ref component and cross-platform (including Windows reserved
/// device name) rules.
#[must_use]
pub fn is_valid_worktree_slug(slug: &str) -> bool {
    if slug.is_empty()
        || slug.len() > SLUG_MAX_CHARS
        || slug.starts_with('-')
        || slug.ends_with('-')
        || slug.starts_with('.')
        || slug.ends_with('.')
        || slug.ends_with(".lock")
        || slug.contains("..")
        || slug.contains("//")
        || slug.contains("@{")
    {
        return false;
    }
    if is_windows_reserved_name(slug) {
        return false;
    }
    slug.bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn is_windows_reserved_name(segment: &str) -> bool {
    let stem = segment.split('.').next().unwrap_or(segment);
    let lower = stem.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "con" | "prn" | "aux" | "nul" | "conin$" | "conout$"
    ) {
        return true;
    }
    if let Some(suffix) = lower
        .strip_prefix("com")
        .or_else(|| lower.strip_prefix("lpt"))
    {
        return matches!(suffix, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9");
    }
    false
}

fn sanitize_key_component(key: &str) -> String {
    let trimmed = key.trim().trim_start_matches('#');
    let words = ascii_words(trimmed);
    words.join("-")
}

fn ascii_words(value: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            current.push(ch.to_ascii_lowercase());
        } else if !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn truncate_slug_clean(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_owned();
    }
    let clipped: String = value.chars().take(max_chars).collect();
    clipped.trim_end_matches('-').to_owned()
}

/// Result of auto-detecting a tracker provider and issue identifier from a pasted URL or key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DetectedIssueRef {
    pub provider: TrackerKind,
    /// Normalized issue key (`#12`, `ENG-123`, `#42`, `PROJ-99`).
    pub key: String,
    /// Optional project/team extracted from the URL (`owner/repo`, `group/sub/repo`, `ENG`, `PROJ`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Optional origin base URL extracted from the URL (crucial for self-hosted GitLab and Jira).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
}

/// Auto-detects provider, key, optional project, and base URL from a pasted issue URL.
/// Returns `None` for non-URLs, malformed URLs, or URLs carrying embedded credentials.
#[must_use]
pub fn detect_issue_url(raw: &str) -> Option<DetectedIssueRef> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > ISSUE_REF_MAX_CHARS
        || trimmed.chars().any(char::is_control)
    {
        return None;
    }
    let lowered = trimmed.to_ascii_lowercase();
    let candidate = if trimmed.contains("://") {
        trimmed.to_owned()
    } else if lowered.starts_with("github.com/")
        || lowered.starts_with("linear.app/")
        || lowered.starts_with("gitlab.com/")
    {
        format!("https://{trimmed}")
    } else {
        return None;
    };

    let url = Url::parse(&candidate).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    let origin = url_origin(&url)?;
    let segments: Vec<&str> = url
        .path()
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();

    // 1. Linear: https://linear.app/<workspace>/issue/<KEY>[/<slug>]
    if host == "linear.app" {
        if segments.len() >= 3
            && segments[1].eq_ignore_ascii_case("issue")
            && is_alpha_issue_key(segments[2])
        {
            let key = segments[2].to_ascii_uppercase();
            let team = key.split('-').next().map(str::to_owned);
            return Some(DetectedIssueRef {
                provider: TrackerKind::Linear,
                key,
                project: team,
                base_url: Some("https://api.linear.app/graphql".to_owned()),
            });
        }
        return None;
    }

    // 2. GitHub: https://github.com/<owner>/<repo>/issues/<number>
    if host == "github.com" {
        if let [owner, repo, "issues", num] = segments[..] {
            if is_repo_segment(owner) && is_repo_segment(repo) {
                let number = parse_positive_u64(num)?;
                return Some(DetectedIssueRef {
                    provider: TrackerKind::GitHub,
                    key: format!("#{number}"),
                    project: Some(format!("{owner}/{repo}")),
                    base_url: Some("https://api.github.com".to_owned()),
                });
            }
        }
        return None;
    }

    // 3. GitLab (gitlab.com OR self-hosted): https://<host>/<group...>/<repo>/-/issues/<number>
    if let Some(dash_idx) = segments.iter().position(|segment| *segment == "-") {
        if dash_idx >= 2
            && segments.get(dash_idx + 1) == Some(&"issues")
            && segments.len() == dash_idx + 3
        {
            let project_segments = &segments[..dash_idx];
            if project_segments.iter().all(|seg| is_repo_segment(seg)) {
                let number = parse_positive_u64(segments[dash_idx + 2])?;
                return Some(DetectedIssueRef {
                    provider: TrackerKind::GitLab,
                    key: format!("#{number}"),
                    project: Some(project_segments.join("/")),
                    base_url: Some(origin),
                });
            }
        }
    }
    // Legacy GitLab path without `/-/` on gitlab.com or gitlab.* host:
    if (host == "gitlab.com" || host.starts_with("gitlab.")) && segments.len() >= 4 {
        let len = segments.len();
        if segments[len - 2] == "issues" {
            let project_segments = &segments[..len - 2];
            if project_segments.iter().all(|seg| is_repo_segment(seg)) {
                if let Some(number) = parse_positive_u64(segments[len - 1]) {
                    return Some(DetectedIssueRef {
                        provider: TrackerKind::GitLab,
                        key: format!("#{number}"),
                        project: Some(project_segments.join("/")),
                        base_url: Some(origin),
                    });
                }
            }
        }
    }

    // 4. Jira (Atlassian Cloud or self-hosted):
    //    - https://<host>/browse/PROJ-99
    //    - https://<host>/jira/software/projects/PROJ/issues/PROJ-99
    //    - https://<host>/projects/PROJ/issues/PROJ-99
    //    - https://<host>/...?selectedIssue=PROJ-99
    if let Some(selected) = url
        .query_pairs()
        .find(|(k, _)| k == "selectedIssue")
        .map(|(_, v)| v.into_owned())
    {
        if is_alpha_issue_key(&selected) {
            let key = selected.to_ascii_uppercase();
            let project = key.split('-').next().map(str::to_owned);
            return Some(DetectedIssueRef {
                provider: TrackerKind::Jira,
                key,
                project,
                base_url: Some(origin),
            });
        }
    }
    if let [browse, raw_key] = segments[..] {
        if browse.eq_ignore_ascii_case("browse") && is_alpha_issue_key(raw_key) {
            let key = raw_key.to_ascii_uppercase();
            let project = key.split('-').next().map(str::to_owned);
            return Some(DetectedIssueRef {
                provider: TrackerKind::Jira,
                key,
                project,
                base_url: Some(origin),
            });
        }
    }
    if let Some(issues_idx) = segments.iter().position(|segment| *segment == "issues") {
        let is_jira_host = host.ends_with(".atlassian.net")
            || host.starts_with("jira.")
            || segments
                .first()
                .is_some_and(|s| s.eq_ignore_ascii_case("jira"))
            || issues_idx
                .checked_sub(2)
                .and_then(|idx| segments.get(idx))
                .is_some_and(|s| s.eq_ignore_ascii_case("projects"));
        if is_jira_host {
            if let Some(raw_key) = segments.get(issues_idx + 1) {
                if is_alpha_issue_key(raw_key) {
                    let key = raw_key.to_ascii_uppercase();
                    let project = key.split('-').next().map(str::to_owned);
                    return Some(DetectedIssueRef {
                        provider: TrackerKind::Jira,
                        key,
                        project,
                        base_url: Some(origin),
                    });
                }
            }
        }
    }

    None
}

/// Detects a pasted URL first, falling back to bare issue keys interpreted under `hint`.
#[must_use]
pub fn detect_issue_reference(raw: &str, hint: Option<TrackerKind>) -> Option<DetectedIssueRef> {
    if let Some(detected) = detect_issue_url(raw) {
        return Some(detected);
    }
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > ISSUE_REF_MAX_CHARS
        || trimmed.chars().any(char::is_control)
    {
        return None;
    }

    let provider = hint?;
    match provider {
        TrackerKind::Linear | TrackerKind::Jira => {
            if is_alpha_issue_key(trimmed) {
                let key = trimmed.to_ascii_uppercase();
                let project = key.split('-').next().map(str::to_owned);
                return Some(DetectedIssueRef {
                    provider,
                    key,
                    project,
                    base_url: None,
                });
            }
            None
        }
        TrackerKind::GitHub | TrackerKind::GitLab => {
            if let Some(number) = parse_positive_u64(trimmed.strip_prefix('#').unwrap_or(trimmed)) {
                return Some(DetectedIssueRef {
                    provider,
                    key: format!("#{number}"),
                    project: None,
                    base_url: None,
                });
            }
            if let Some((project, num)) = trimmed.rsplit_once('#') {
                let project_ok = project
                    .split('/')
                    .all(|seg| !seg.is_empty() && is_repo_segment(seg))
                    && project.contains('/');
                if project_ok {
                    if let Some(number) = parse_positive_u64(num) {
                        return Some(DetectedIssueRef {
                            provider,
                            key: format!("#{number}"),
                            project: Some(project.to_owned()),
                            base_url: None,
                        });
                    }
                }
            }
            None
        }
    }
}

/// Validates `KEY-123` shaped Linear / Jira issue keys (`^[A-Za-z][A-Za-z0-9_]{0,19}-[1-9][0-9]{0,9}$`).
#[must_use]
pub fn is_alpha_issue_key(value: &str) -> bool {
    let Some((prefix, digits)) = value.split_once('-') else {
        return false;
    };
    if prefix.is_empty() || prefix.len() > 20 || digits.is_empty() || digits.len() > 10 {
        return false;
    }
    let mut chars = prefix.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        && parse_positive_u64(digits).is_some()
}

pub(crate) fn parse_positive_u64(value: &str) -> Option<u64> {
    if value.is_empty() || value.len() > 10 || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let number = value.parse::<u64>().ok()?;
    (number > 0).then_some(number)
}

pub(crate) fn is_repo_segment(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 100
        && !value.starts_with('.')
        && !value.starts_with('-')
        && !value.ends_with('.')
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
}

pub(crate) fn url_origin(url: &Url) -> Option<String> {
    let host = url.host_str()?;
    match url.port() {
        Some(port) => Some(format!("{}://{host}:{port}", url.scheme())),
        None => Some(format!("{}://{host}", url.scheme())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggested_slugs_match_provider_conventions() {
        assert_eq!(
            suggested_branch_slug(TrackerKind::Linear, "ENG-123", "Fix auth"),
            "lin-eng-123-fix-auth"
        );
        assert_eq!(
            suggested_branch_slug(TrackerKind::GitLab, "#42", "Fix race"),
            "gl-42-fix-race"
        );
        assert_eq!(
            suggested_branch_slug(TrackerKind::Jira, "PROJ-99", "Add SSO"),
            "jira-proj-99-add-sso"
        );
        assert_eq!(
            suggested_branch_slug(TrackerKind::GitHub, "#12", "Fix parser"),
            "gh-12-fix-parser"
        );
    }

    #[test]
    fn slug_sanitization_neutralizes_hostile_and_unicode_inputs() {
        for (provider, key, title) in [
            (
                TrackerKind::Linear,
                "../../../etc/passwd",
                "rm -rf / && $(id)",
            ),
            (TrackerKind::GitLab, "CON.lock", "NUL PRN AUX COM1"),
            (TrackerKind::Jira, "", "한국어 제목만 있음"),
            (
                TrackerKind::Jira,
                "PROJ-999999",
                "Very long issue title with lots of punctuation !!! ??? @{0} .. // \\\\",
            ),
            (TrackerKind::GitHub, "--repo=evil", "\x1b[31mred\x1b[0m"),
        ] {
            let slug = suggested_branch_slug(provider, key, title);
            assert!(
                is_valid_worktree_slug(&slug),
                "invalid slug `{slug}` for ({provider}, {key:?}, {title:?})"
            );
            let branch = managed_branch_for_issue(None, None, "ws-main", &slug).unwrap();
            assert_eq!(
                worktree_naming::parse_branch(&branch, [worktree_naming::DEFAULT_BRANCH_PREFIX]),
                Some(("ws-main".to_owned(), slug.clone()))
            );
        }
    }

    #[test]
    fn url_auto_detection_handles_linear_gitlab_selfhosted_jira_and_github() {
        let lin = detect_issue_url("https://linear.app/acme/issue/ENG-123/fix-auth-race").unwrap();
        assert_eq!(lin.provider, TrackerKind::Linear);
        assert_eq!(lin.key, "ENG-123");
        assert_eq!(lin.project.as_deref(), Some("ENG"));

        let gl_cloud = detect_issue_url("https://gitlab.com/acme/widgets/-/issues/42").unwrap();
        assert_eq!(gl_cloud.provider, TrackerKind::GitLab);
        assert_eq!(gl_cloud.key, "#42");
        assert_eq!(gl_cloud.project.as_deref(), Some("acme/widgets"));
        assert_eq!(gl_cloud.base_url.as_deref(), Some("https://gitlab.com"));

        let gl_self =
            detect_issue_url("https://git.corp.internal:8443/team/sub/api/-/issues/77").unwrap();
        assert_eq!(gl_self.provider, TrackerKind::GitLab);
        assert_eq!(gl_self.key, "#77");
        assert_eq!(gl_self.project.as_deref(), Some("team/sub/api"));
        assert_eq!(
            gl_self.base_url.as_deref(),
            Some("https://git.corp.internal:8443")
        );

        let jira_cloud = detect_issue_url("https://acme.atlassian.net/browse/PROJ-99").unwrap();
        assert_eq!(jira_cloud.provider, TrackerKind::Jira);
        assert_eq!(jira_cloud.key, "PROJ-99");
        assert_eq!(jira_cloud.project.as_deref(), Some("PROJ"));
        assert_eq!(
            jira_cloud.base_url.as_deref(),
            Some("https://acme.atlassian.net")
        );

        let jira_board = detect_issue_url(
            "https://acme.atlassian.net/jira/software/projects/PROJ/boards/5?selectedIssue=PROJ-108",
        )
        .unwrap();
        assert_eq!(jira_board.provider, TrackerKind::Jira);
        assert_eq!(jira_board.key, "PROJ-108");

        let jira_self = detect_issue_url("https://jira.internal.dev/browse/CORE-7").unwrap();
        assert_eq!(jira_self.provider, TrackerKind::Jira);
        assert_eq!(jira_self.key, "CORE-7");
        assert_eq!(
            jira_self.base_url.as_deref(),
            Some("https://jira.internal.dev")
        );

        let gh =
            detect_issue_url("https://github.com/acme/widgets/issues/12#issuecomment-5").unwrap();
        assert_eq!(gh.provider, TrackerKind::GitHub);
        assert_eq!(gh.key, "#12");
        assert_eq!(gh.project.as_deref(), Some("acme/widgets"));

        // Rejects embedded credentials, bad schemes, and non-issue URLs.
        for rejected in [
            "https://user:pass@gitlab.com/acme/widgets/-/issues/42",
            "file:///etc/passwd",
            "https://github.com/acme/widgets/pull/12",
            "https://linear.app/acme/team/ENG",
            "not a url",
        ] {
            assert!(detect_issue_url(rejected).is_none(), "{rejected}");
        }
    }
}
