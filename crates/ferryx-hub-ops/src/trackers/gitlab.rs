//! GitLab issue tracker provider over REST API v4 (`/api/v4/projects/:id/issues`).
//!
//! Supports both `https://gitlab.com` and self-hosted GitLab instances (including nested subgroup
//! project paths such as `platform/core/api`).

use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::json;
use url::Url;

use super::http::{HttpClient, HttpRequest};
use super::model::{
    bound_chars, classify_http_error, redact_secrets, sanitize_issue_text, CreateIssueInput,
    IssueTrackerProvider, ListIssuesFilter, Result, TrackerError, TrackerIssue, TrackerKind,
    TRACKER_ISSUE_TITLE_MAX_CHARS,
};
use super::secrets::{CredentialRef, TrackerSecretStore};
use super::slug::{detect_issue_reference, parse_positive_u64, suggested_branch_slug};

pub const GITLAB_DEFAULT_BASE_URL: &str = "https://gitlab.com";

#[derive(Debug, Clone)]
pub struct GitLabConfig {
    /// Base URL such as `https://gitlab.com` or `https://git.corp.internal` (or with path prefix).
    pub base_url: String,
    /// Default project ID (`42`) or path (`acme/widgets`, `group/sub/repo`).
    pub default_project: Option<String>,
    pub credential: CredentialRef,
}

impl GitLabConfig {
    pub fn validate(&self) -> Result<(String, String)> {
        self.credential.validate()?;
        let normalized = normalize_gitlab_base_url(&self.base_url)?;
        let url = Url::parse(&normalized)
            .map_err(|_| TrackerError::Invalid("GitLab base URL is invalid".into()))?;
        let host = url
            .host_str()
            .map(str::to_owned)
            .ok_or_else(|| TrackerError::Invalid("GitLab base URL is missing a host".into()))?;
        Ok((normalized, host))
    }
}

pub fn normalize_gitlab_base_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let trimmed = trimmed.strip_suffix("/api/v4").unwrap_or(trimmed);
    let url = Url::parse(trimmed).map_err(|_| {
        TrackerError::Invalid("GitLab base URL must be a valid http/https URL".into())
    })?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(TrackerError::Invalid(
            "GitLab base URL must be an http/https URL without embedded credentials".into(),
        ));
    }
    Ok(trimmed.to_owned())
}

/// Percent-encodes a GitLab project path (`group/sub/repo` -> `group%2Fsub%2Frepo`) while leaving
/// numeric project IDs untouched.
#[must_use]
pub fn encode_project_id(project: &str) -> String {
    let trimmed = project.trim().trim_matches('/');
    let mut encoded = String::with_capacity(trimmed.len() + 8);
    for byte in trimmed.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(char::from(byte));
            }
            other => {
                use std::fmt::Write as _;
                let _ = write!(&mut encoded, "%{other:02X}");
            }
        }
    }
    encoded
}

pub struct GitLabProvider {
    config: GitLabConfig,
    base_url: String,
    target_host: String,
    secrets: Arc<dyn TrackerSecretStore>,
    http: Arc<dyn HttpClient>,
}

impl GitLabProvider {
    pub fn new(
        config: GitLabConfig,
        secrets: Arc<dyn TrackerSecretStore>,
        http: Arc<dyn HttpClient>,
    ) -> Result<Self> {
        let (base_url, target_host) = config.validate()?;
        Ok(Self {
            config,
            base_url,
            target_host,
            secrets,
            http,
        })
    }

    fn resolve_project(&self, requested: Option<&str>) -> Result<String> {
        requested
            .or(self.config.default_project.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                TrackerError::Invalid(
                    "GitLab request requires a project path (`group/repo`) or numeric project id"
                        .into(),
                )
            })
    }

    async fn send_authed(
        &self,
        method: &str,
        url: String,
        body: Option<serde_json::Value>,
    ) -> Result<super::http::HttpResponse> {
        let secret = self
            .secrets
            .resolve(&self.config.credential, &self.target_host)
            .await?;
        let token = secret.expose();
        let known = [token];

        let mut request = HttpRequest::new(method, url).header("Accept", "application/json");
        if token.to_ascii_lowercase().starts_with("bearer ") {
            request = request.header("Authorization", token);
        } else {
            request = request.header("PRIVATE-TOKEN", token);
        }
        if let Some(payload) = body {
            request = request.json_body(&payload)?;
        }

        let response = self
            .http
            .send(request)
            .await
            .map_err(|error| TrackerError::Io(redact_secrets(&error.to_string(), &known)))?;
        if !response.ok() {
            return Err(classify_http_error(
                TrackerKind::GitLab,
                response.status,
                &response.body,
                &known,
            ));
        }
        Ok(response)
    }
}

#[async_trait]
impl IssueTrackerProvider for GitLabProvider {
    fn kind(&self) -> TrackerKind {
        TrackerKind::GitLab
    }

    async fn list_issues(&self, filter: &ListIssuesFilter) -> Result<Vec<TrackerIssue>> {
        let project = self.resolve_project(filter.project.as_deref())?;
        let encoded = encode_project_id(&project);
        let mut url = Url::parse(&format!(
            "{}/api/v4/projects/{encoded}/issues",
            self.base_url
        ))
        .map_err(|error| TrackerError::Invalid(error.to_string()))?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("per_page", &filter.effective_limit().to_string());
            if let Some(state) = filter
                .state
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let lowered = state.to_ascii_lowercase();
                let gl_state = match lowered.as_str() {
                    "open" | "opened" => "opened",
                    "closed" => "closed",
                    "all" => "all",
                    other => other,
                };
                pairs.append_pair("state", gl_state);
            }
            if let Some(query) = filter
                .query
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                pairs.append_pair("search", query);
            }
        }

        let response = self.send_authed("GET", url.to_string(), None).await?;
        let items: Vec<GitLabIssue> = response.json(&[])?;
        Ok(items.into_iter().map(into_tracker_issue).collect())
    }

    async fn get_issue(&self, issue_ref: &str) -> Result<TrackerIssue> {
        let (project, iid) = self.parse_gitlab_issue_ref(issue_ref)?;
        let encoded = encode_project_id(&project);
        let url = format!("{}/api/v4/projects/{encoded}/issues/{iid}", self.base_url);
        let response = self.send_authed("GET", url, None).await?;
        let issue: GitLabIssue = response.json(&[])?;
        Ok(into_tracker_issue(issue))
    }

    async fn create_issue(&self, input: &CreateIssueInput) -> Result<TrackerIssue> {
        let title = input.title.trim();
        if title.is_empty() {
            return Err(TrackerError::Invalid(
                "issue title must not be empty".into(),
            ));
        }
        let project = self.resolve_project(input.project.as_deref())?;
        let encoded = encode_project_id(&project);
        let url = format!("{}/api/v4/projects/{encoded}/issues", self.base_url);

        let mut payload = json!({
            "title": title,
            "description": input.body,
        });
        if !input.labels.is_empty() {
            payload["labels"] = json!(input.labels.join(","));
        }

        let response = self.send_authed("POST", url, Some(payload)).await?;
        let issue: GitLabIssue = response.json(&[])?;
        Ok(into_tracker_issue(issue))
    }
}

impl GitLabProvider {
    fn parse_gitlab_issue_ref(&self, raw: &str) -> Result<(String, u64)> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
            return Err(TrackerError::Invalid(
                "enter a GitLab issue number (#42), `group/repo#42`, or GitLab issue URL".into(),
            ));
        }
        let detected =
            detect_issue_reference(trimmed, Some(TrackerKind::GitLab)).ok_or_else(|| {
                TrackerError::Invalid(
                    "enter a GitLab issue number (#42), `group/repo#42`, or GitLab issue URL"
                        .into(),
                )
            })?;
        if detected.provider != TrackerKind::GitLab {
            return Err(TrackerError::Invalid(format!(
                "that URL belongs to {}, not GitLab",
                detected.provider.display_name()
            )));
        }
        if let Some(ref_base) = detected.base_url.as_deref() {
            if !same_origin(ref_base, &self.base_url) {
                return Err(TrackerError::Invalid(format!(
                    "that GitLab URL points to `{ref_base}`, which does not match configured host `{}`",
                    self.base_url
                )));
            }
        }
        let iid = parse_positive_u64(detected.key.trim_start_matches('#'))
            .ok_or_else(|| TrackerError::Invalid("invalid GitLab issue iid".into()))?;
        let project = self.resolve_project(detected.project.as_deref())?;
        Ok((project, iid))
    }
}

fn same_origin(left: &str, right: &str) -> bool {
    let Ok(a) = Url::parse(left) else {
        return false;
    };
    let Ok(b) = Url::parse(right) else {
        return false;
    };
    a.scheme().eq_ignore_ascii_case(b.scheme())
        && a.host_str()
            .zip(b.host_str())
            .is_some_and(|(ha, hb)| ha.eq_ignore_ascii_case(hb))
        && a.port_or_known_default() == b.port_or_known_default()
}

fn into_tracker_issue(issue: GitLabIssue) -> TrackerIssue {
    let title = bound_chars(
        sanitize_issue_text(&issue.title).trim(),
        TRACKER_ISSUE_TITLE_MAX_CHARS,
    );
    let body = sanitize_issue_text(issue.description.as_deref().unwrap_or_default())
        .trim()
        .to_owned();
    let key = format!("#{}", issue.iid);
    let assignee = issue
        .assignee
        .or_else(|| issue.assignees.into_iter().next())
        .map(|user| user.name.unwrap_or(user.username));
    let suggested_branch_slug =
        suggested_branch_slug(TrackerKind::GitLab, &issue.iid.to_string(), &title);
    TrackerIssue {
        provider: TrackerKind::GitLab,
        id: issue.id.to_string(),
        key,
        title,
        body,
        url: issue.web_url,
        state: issue.state,
        labels: issue.labels,
        assignee,
        suggested_branch_slug,
    }
}

#[derive(Debug, Deserialize)]
struct GitLabIssue {
    id: u64,
    iid: u64,
    title: String,
    #[serde(default)]
    description: Option<String>,
    web_url: String,
    state: String,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    assignee: Option<GitLabUser>,
    #[serde(default)]
    assignees: Vec<GitLabUser>,
}

#[derive(Debug, Deserialize)]
struct GitLabUser {
    username: String,
    #[serde(default)]
    name: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trackers::http::FixtureHttp;
    use crate::trackers::secrets::MemorySecretStore;

    #[tokio::test]
    async fn gitlab_supports_self_hosted_subgroups_list_get_and_create() {
        let base = "https://git.corp.internal";
        let secret = concat!("glpat-", "selfHostedSecret0001");
        let store = Arc::new(MemorySecretStore::new());
        store.insert_secret("tracker:gitlab-corp", secret);

        let issue_json = json!({
            "id": 9001,
            "iid": 42,
            "title": "Fix race",
            "description": "Daemon reconnect drops lock",
            "web_url": "https://git.corp.internal/platform/core/api/-/issues/42",
            "state": "opened",
            "labels": ["bug", "daemon"],
            "assignee": { "username": "grace", "name": "Grace Hopper" }
        });
        let created_json = json!({
            "id": 9002,
            "iid": 43,
            "title": "Add metrics",
            "description": "Emit reconnect counters",
            "web_url": "https://git.corp.internal/platform/core/api/-/issues/43",
            "state": "opened",
            "labels": ["observability"],
            "assignee": null
        });

        let http = Arc::new(
            FixtureHttp::new()
                .once(
                    "GET",
                    "https://git.corp.internal/api/v4/projects/platform%2Fcore%2Fapi/issues?",
                    200,
                    json!([issue_json]).to_string(),
                )
                .once(
                    "GET",
                    "https://git.corp.internal/api/v4/projects/platform%2Fcore%2Fapi/issues/42",
                    200,
                    issue_json.to_string(),
                )
                .once(
                    "POST",
                    "https://git.corp.internal/api/v4/projects/platform%2Fcore%2Fapi/issues",
                    201,
                    created_json.to_string(),
                ),
        );

        let provider = GitLabProvider::new(
            GitLabConfig {
                base_url: format!("{base}/api/v4/"),
                default_project: Some("platform/core/api".into()),
                credential: CredentialRef::secret_store_account("gitlab-corp"),
            },
            store,
            http.clone(),
        )
        .unwrap();

        let listed = provider
            .list_issues(&ListIssuesFilter {
                state: Some("open".into()),
                query: Some("race".into()),
                limit: Some(15),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].key, "#42");
        assert_eq!(listed[0].suggested_branch_slug, "gl-42-fix-race");
        assert_eq!(listed[0].assignee.as_deref(), Some("Grace Hopper"));

        let fetched = provider
            .get_issue("https://git.corp.internal/platform/core/api/-/issues/42")
            .await
            .unwrap();
        assert_eq!(fetched.id, "9001");
        assert_eq!(fetched.suggested_branch_slug, "gl-42-fix-race");

        let created = provider
            .create_issue(&CreateIssueInput {
                title: "Add metrics".into(),
                body: "Emit reconnect counters".into(),
                labels: vec!["observability".into()],
                project: None,
                team: None,
                issue_type: None,
            })
            .await
            .unwrap();
        assert_eq!(created.key, "#43");
        assert_eq!(created.suggested_branch_slug, "gl-43-add-metrics");

        let requests = http.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].header_value("PRIVATE-TOKEN"), Some(secret));
        assert!(requests[0].url.contains("state=opened"));
        assert!(requests[0].url.contains("search=race"));
    }

    #[tokio::test]
    async fn gitlab_rejects_mismatched_host_and_redacts_token_on_error() {
        let secret = concat!("glpat-", "doNotLeakThisToken777");
        let store = Arc::new(MemorySecretStore::new());
        store.insert_secret("tracker:gl", secret);

        let http = Arc::new(FixtureHttp::new().once(
            "GET",
            "https://gitlab.com/api/v4/projects/acme%2Fwidgets/issues/42",
            401,
            format!(r#"{{"message":"401 Unauthorized: PRIVATE-TOKEN: {secret}"}}"#),
        ));

        let provider = GitLabProvider::new(
            GitLabConfig {
                base_url: GITLAB_DEFAULT_BASE_URL.to_owned(),
                default_project: Some("acme/widgets".into()),
                credential: CredentialRef::secret_store_account("gl"),
            },
            store,
            http,
        )
        .unwrap();

        let mismatch = provider
            .get_issue("https://evil.example/acme/widgets/-/issues/42")
            .await
            .unwrap_err();
        assert!(matches!(mismatch, TrackerError::Invalid(_)));

        let unauth = provider.get_issue("#42").await.unwrap_err();
        assert!(matches!(unauth, TrackerError::Unauthorized(_)));
        assert!(!unauth.to_string().contains(secret), "{unauth}");
    }
}
