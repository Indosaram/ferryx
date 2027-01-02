//! GitHub issue tracker provider over the GitHub REST API (`/repos/:owner/:repo/issues`).
//!
//! Complements the local `gh` CLI issue intake path (`ferryx_worktree::github_issue`) so MCP
//! tools (`tracker.issues`) and unified tracker registries can treat GitHub alongside Linear,
//! GitLab, and Jira using vault/secret-store credentials.

use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use url::Url;

use super::http::{HttpClient, HttpRequest};
use super::model::{
    bound_chars, classify_http_error, redact_secrets, sanitize_issue_text, CreateIssueInput,
    IssueTrackerProvider, ListIssuesFilter, Result, TrackerError, TrackerIssue, TrackerKind,
    TRACKER_ISSUE_TITLE_MAX_CHARS,
};
use super::secrets::{CredentialRef, TrackerSecretStore};
use super::slug::{
    detect_issue_reference, is_repo_segment, parse_positive_u64, suggested_branch_slug,
};

pub const GITHUB_API_BASE_URL: &str = "https://api.github.com";

#[derive(Debug, Clone)]
pub struct GitHubConfig {
    pub base_url: String,
    /// Default `owner/repo` target.
    pub default_project: Option<String>,
    pub credential: CredentialRef,
}

impl GitHubConfig {
    pub fn validate(&self) -> Result<(String, String)> {
        self.credential.validate()?;
        let normalized = self.base_url.trim().trim_end_matches('/').to_owned();
        let url = Url::parse(&normalized)
            .map_err(|_| TrackerError::Invalid("GitHub API base URL is invalid".into()))?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(TrackerError::Invalid(
                "GitHub API base URL must be http/https without embedded credentials".into(),
            ));
        }
        let host = url
            .host_str()
            .map(str::to_owned)
            .ok_or_else(|| TrackerError::Invalid("GitHub API base URL is missing a host".into()))?;
        Ok((normalized, host))
    }
}

pub struct GitHubProvider {
    config: GitHubConfig,
    base_url: String,
    target_host: String,
    secrets: Arc<dyn TrackerSecretStore>,
    http: Arc<dyn HttpClient>,
}

impl GitHubProvider {
    pub fn new(
        config: GitHubConfig,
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

    fn resolve_repo(&self, requested: Option<&str>) -> Result<(String, String)> {
        let raw = requested
            .or(self.config.default_project.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                TrackerError::Invalid(
                    "GitHub tracker request requires a repository (`owner/repo`)".into(),
                )
            })?;
        let parts: Vec<&str> = raw.split('/').collect();
        let [owner, repo] = parts[..] else {
            return Err(TrackerError::Invalid(format!(
                "GitHub repository `{raw}` must be `owner/repo`"
            )));
        };
        if !is_repo_segment(owner) || !is_repo_segment(repo) {
            return Err(TrackerError::Invalid(format!(
                "GitHub repository `{raw}` contains invalid characters"
            )));
        }
        Ok((owner.to_owned(), repo.to_owned()))
    }

    async fn send_authed(
        &self,
        method: &str,
        url: String,
        body: Option<Value>,
    ) -> Result<super::http::HttpResponse> {
        let secret = self
            .secrets
            .resolve(&self.config.credential, &self.target_host)
            .await?;
        let token = secret.expose();
        let known = [token];
        let auth = if token.to_ascii_lowercase().starts_with("bearer ") {
            token.to_owned()
        } else {
            format!("Bearer {token}")
        };
        let mut request = HttpRequest::new(method, url)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("Authorization", auth);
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
                TrackerKind::GitHub,
                response.status,
                &response.body,
                &known,
            ));
        }
        Ok(response)
    }
}

#[async_trait]
impl IssueTrackerProvider for GitHubProvider {
    fn kind(&self) -> TrackerKind {
        TrackerKind::GitHub
    }

    async fn list_issues(&self, filter: &ListIssuesFilter) -> Result<Vec<TrackerIssue>> {
        let (owner, repo) = self.resolve_repo(filter.project.as_deref())?;
        let mut url = Url::parse(&format!("{}/repos/{owner}/{repo}/issues", self.base_url))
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
                let gh_state = match lowered.as_str() {
                    "open" | "opened" => "open",
                    "closed" => "closed",
                    "all" => "all",
                    other => other,
                };
                pairs.append_pair("state", gh_state);
            }
        }
        let response = self.send_authed("GET", url.to_string(), None).await?;
        let raw_items: Vec<GitHubIssue> = response.json(&[])?;
        let query = filter
            .query
            .as_deref()
            .map(|q| q.trim().to_ascii_lowercase())
            .filter(|q| !q.is_empty());

        Ok(raw_items
            .into_iter()
            // GitHub's /issues endpoint includes pull requests; filter them out.
            .filter(|item| item.pull_request.is_none())
            .map(into_tracker_issue)
            .filter(|issue| match &query {
                Some(q) => {
                    issue.title.to_ascii_lowercase().contains(q)
                        || issue.body.to_ascii_lowercase().contains(q)
                }
                None => true,
            })
            .collect())
    }

    async fn get_issue(&self, issue_ref: &str) -> Result<TrackerIssue> {
        let trimmed = issue_ref.trim();
        let detected =
            detect_issue_reference(trimmed, Some(TrackerKind::GitHub)).ok_or_else(|| {
                TrackerError::Invalid(
                    "enter a GitHub issue number (#12), `owner/repo#12`, or github.com issue URL"
                        .into(),
                )
            })?;
        if detected.provider != TrackerKind::GitHub {
            return Err(TrackerError::Invalid(format!(
                "that URL belongs to {}, not GitHub",
                detected.provider.display_name()
            )));
        }
        let number = parse_positive_u64(detected.key.trim_start_matches('#'))
            .ok_or_else(|| TrackerError::Invalid("invalid GitHub issue number".into()))?;
        let (owner, repo) = self.resolve_repo(detected.project.as_deref())?;
        let url = format!("{}/repos/{owner}/{repo}/issues/{number}", self.base_url);
        let response = self.send_authed("GET", url, None).await?;
        let issue: GitHubIssue = response.json(&[])?;
        if issue.pull_request.is_some() {
            return Err(TrackerError::Invalid(format!(
                "#{number} is a pull request, not an issue"
            )));
        }
        Ok(into_tracker_issue(issue))
    }

    async fn create_issue(&self, input: &CreateIssueInput) -> Result<TrackerIssue> {
        let title = input.title.trim();
        if title.is_empty() {
            return Err(TrackerError::Invalid(
                "issue title must not be empty".into(),
            ));
        }
        let (owner, repo) = self.resolve_repo(input.project.as_deref())?;
        let url = format!("{}/repos/{owner}/{repo}/issues", self.base_url);
        let mut payload = json!({
            "title": title,
            "body": input.body,
        });
        if !input.labels.is_empty() {
            payload["labels"] = json!(input.labels);
        }
        let response = self.send_authed("POST", url, Some(payload)).await?;
        let issue: GitHubIssue = response.json(&[])?;
        Ok(into_tracker_issue(issue))
    }
}

fn into_tracker_issue(issue: GitHubIssue) -> TrackerIssue {
    let title = bound_chars(
        sanitize_issue_text(&issue.title).trim(),
        TRACKER_ISSUE_TITLE_MAX_CHARS,
    );
    let body = sanitize_issue_text(issue.body.as_deref().unwrap_or_default())
        .trim()
        .to_owned();
    let labels = issue.labels.into_iter().map(|l| l.name).collect();
    let assignee = issue.assignee.map(|u| u.login);
    let suggested_branch_slug =
        suggested_branch_slug(TrackerKind::GitHub, &issue.number.to_string(), &title);
    TrackerIssue {
        provider: TrackerKind::GitHub,
        id: issue.id.to_string(),
        key: format!("#{}", issue.number),
        title,
        body,
        url: issue.html_url,
        state: issue.state,
        labels,
        assignee,
        suggested_branch_slug,
    }
}

#[derive(Debug, Deserialize)]
struct GitHubIssue {
    id: u64,
    number: u64,
    title: String,
    #[serde(default)]
    body: Option<String>,
    html_url: String,
    state: String,
    #[serde(default)]
    labels: Vec<GitHubLabel>,
    #[serde(default)]
    assignee: Option<GitHubUser>,
    #[serde(default)]
    pull_request: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct GitHubLabel {
    name: String,
}

#[derive(Debug, Deserialize)]
struct GitHubUser {
    login: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trackers::http::FixtureHttp;
    use crate::trackers::secrets::MemorySecretStore;

    #[tokio::test]
    async fn github_provider_filters_pull_requests_and_creates_issues() {
        let token = concat!("ghp_", "testSecretValue1234567890");
        let store = Arc::new(MemorySecretStore::new());
        store.insert_vault_item("ferryx-tracker:github", token);

        let list_payload = json!([
            {
                "id": 1001,
                "number": 12,
                "title": "Fix parser",
                "body": "Trailing tokens dropped",
                "html_url": "https://github.com/acme/widgets/issues/12",
                "state": "open",
                "labels": [{ "name": "bug" }],
                "assignee": { "login": "octocat" }
            },
            {
                "id": 1002,
                "number": 13,
                "title": "PR should be excluded",
                "body": "",
                "html_url": "https://github.com/acme/widgets/pull/13",
                "state": "open",
                "labels": [],
                "pull_request": { "url": "https://api.github.com/repos/acme/widgets/pulls/13" }
            }
        ]);
        let create_payload = json!({
            "id": 1003,
            "number": 14,
            "title": "Add docs",
            "body": "Document tracker intake",
            "html_url": "https://github.com/acme/widgets/issues/14",
            "state": "open",
            "labels": [{ "name": "docs" }],
            "assignee": null
        });

        let http = Arc::new(
            FixtureHttp::new()
                .once(
                    "GET",
                    "https://api.github.com/repos/acme/widgets/issues?",
                    200,
                    list_payload.to_string(),
                )
                .once(
                    "POST",
                    "https://api.github.com/repos/acme/widgets/issues",
                    201,
                    create_payload.to_string(),
                ),
        );

        let provider = GitHubProvider::new(
            GitHubConfig {
                base_url: GITHUB_API_BASE_URL.to_owned(),
                default_project: Some("acme/widgets".into()),
                credential: CredentialRef::VaultItem {
                    item: "ferryx-tracker:github".into(),
                },
            },
            store,
            http.clone(),
        )
        .unwrap();

        let listed = provider
            .list_issues(&ListIssuesFilter::default())
            .await
            .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].key, "#12");
        assert_eq!(listed[0].suggested_branch_slug, "gh-12-fix-parser");

        let created = provider
            .create_issue(&CreateIssueInput {
                title: "Add docs".into(),
                body: "Document tracker intake".into(),
                labels: vec!["docs".into()],
                project: None,
                team: None,
                issue_type: None,
            })
            .await
            .unwrap();
        assert_eq!(created.key, "#14");
        assert_eq!(created.suggested_branch_slug, "gh-14-add-docs");
        assert_eq!(
            http.requests()[0].header_value("Authorization"),
            Some(concat!("Bearer ghp_", "testSecretValue1234567890"))
        );
    }
}
