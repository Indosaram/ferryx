//! Multi-provider issue tracker intake (GitHub, Linear, GitLab, Jira).
//!
//! Connection metadata lives in `<data_dir>/trackers.json` and contains ONLY non-secret fields
//! plus a [`CredentialRef`] pointing at either a `ferryx-vault` item or Ferryx's owner-only
//! secret store (`<data_dir>/tracker-secrets/`). Every HTTP call flows through an injectable
//! [`HttpClient`] so all providers are 100% unit-testable offline with recorded fixtures.

pub mod github;
pub mod gitlab;
pub mod http;
pub mod jira;
pub mod linear;
pub mod model;
pub mod secrets;
pub mod slug;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ferryx_foundation::ipc_error::IpcError;
use ferryx_foundation::worktree_naming;
use serde::{Deserialize, Serialize};
use url::Url;

pub use github::{GitHubConfig, GitHubProvider, GITHUB_API_BASE_URL};
pub use gitlab::{GitLabConfig, GitLabProvider, GITLAB_DEFAULT_BASE_URL};
pub use http::{FixtureHttp, HttpClient, HttpRequest, HttpResponse, ReqwestHttp};
pub use jira::{JiraConfig, JiraProvider};
pub use linear::{LinearConfig, LinearProvider, LINEAR_GRAPHQL_URL};
pub use model::{
    bound_bytes, redact_secrets, CreateIssueInput, IssueTrackerProvider, ListIssuesFilter, Result,
    TrackerError, TrackerIssue, TrackerKind, TRACKER_ISSUE_BODY_MAX_BYTES,
};
pub use secrets::{
    install_vault_resolver, installed_vault_resolver, looks_like_plaintext_secret, CredentialRef,
    MemorySecretStore, OwnerFileSecretStore, OwnerSecretBackend, ResolvedSecret,
    TrackerSecretStore, VaultBackedSecretStore, VaultSecretResolver, TRACKER_SECRET_DIR,
};
pub use slug::{
    detect_issue_reference, detect_issue_url, is_valid_worktree_slug, managed_branch_for_issue,
    managed_worktree_rel_path, suggested_branch_slug, DetectedIssueRef,
};

/// Non-secret connection registry file name inside the Ferryx data directory.
pub const TRACKERS_FILE: &str = "trackers.json";

/// One configured external issue tracker connection. Holds NO secret material.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackerConnection {
    /// Unique lowercase identifier (`linear-1`, `gitlab-corp`, `jira-acme`).
    pub id: String,
    pub provider: TrackerKind,
    #[serde(default)]
    pub label: String,
    /// Optional base URL (required for Jira; optional for self-hosted GitLab / GitHub Enterprise).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Default project or team scope (`owner/repo`, `group/sub/repo`, `ENG`, `PROJ`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_project: Option<String>,
    /// Optional non-secret email/username for Jira Basic authentication.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// Reference to the credential in `ferryx-vault` or the owner-only secret store.
    pub credential: CredentialRef,
}

impl TrackerConnection {
    /// Validates connection metadata and rejects accidental plaintext secrets in any field.
    pub fn validate(&self) -> Result<()> {
        let id_ok = !self.id.is_empty()
            && self.id.len() <= 64
            && self.id.chars().all(|ch| {
                ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '-' | '_')
            });
        if !id_ok {
            return Err(TrackerError::Invalid(
                "tracker connection id must be 1-64 lowercase letters, digits, `-`, or `_`".into(),
            ));
        }
        self.credential.validate()?;

        for field in [
            Some(self.id.as_str()),
            Some(self.label.as_str()),
            self.base_url.as_deref(),
            self.default_project.as_deref(),
            self.username.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if looks_like_plaintext_secret(field) {
                return Err(TrackerError::Invalid(
                    "tracker connection config must not contain raw tokens or secrets; store credentials in ferryx-vault or the owner secret store"
                        .into(),
                ));
            }
        }

        if let Some(base) = self
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let url = Url::parse(base).map_err(|_| {
                TrackerError::Invalid("tracker baseUrl must be a valid http/https URL".into())
            })?;
            if !matches!(url.scheme(), "http" | "https")
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return Err(TrackerError::Invalid(
                    "tracker baseUrl must be http/https without embedded credentials".into(),
                ));
            }
        } else if self.provider == TrackerKind::Jira {
            return Err(TrackerError::Invalid(
                "Jira connections require a site baseUrl (e.g. https://company.atlassian.net)"
                    .into(),
            ));
        }

        Ok(())
    }

    /// Instantiates the concrete [`IssueTrackerProvider`] for this connection.
    pub fn build_provider(
        &self,
        secrets: Arc<dyn TrackerSecretStore>,
        http: Arc<dyn HttpClient>,
    ) -> Result<Box<dyn IssueTrackerProvider>> {
        self.validate()?;
        match self.provider {
            TrackerKind::Linear => Ok(Box::new(LinearProvider::new(
                LinearConfig {
                    endpoint: self
                        .base_url
                        .clone()
                        .unwrap_or_else(|| LINEAR_GRAPHQL_URL.to_owned()),
                    default_team: self.default_project.clone(),
                    credential: self.credential.clone(),
                },
                secrets,
                http,
            )?)),
            TrackerKind::GitLab => Ok(Box::new(GitLabProvider::new(
                GitLabConfig {
                    base_url: self
                        .base_url
                        .clone()
                        .unwrap_or_else(|| GITLAB_DEFAULT_BASE_URL.to_owned()),
                    default_project: self.default_project.clone(),
                    credential: self.credential.clone(),
                },
                secrets,
                http,
            )?)),
            TrackerKind::Jira => {
                let base_url = self.base_url.clone().ok_or_else(|| {
                    TrackerError::Invalid(
                        "Jira connections require a site baseUrl (e.g. https://company.atlassian.net)"
                            .into(),
                    )
                })?;
                Ok(Box::new(JiraProvider::new(
                    JiraConfig {
                        base_url,
                        username: self.username.clone(),
                        default_project: self.default_project.clone(),
                        credential: self.credential.clone(),
                    },
                    secrets,
                    http,
                )?))
            }
            TrackerKind::GitHub => Ok(Box::new(GitHubProvider::new(
                GitHubConfig {
                    base_url: self
                        .base_url
                        .clone()
                        .unwrap_or_else(|| GITHUB_API_BASE_URL.to_owned()),
                    default_project: self.default_project.clone(),
                    credential: self.credential.clone(),
                },
                secrets,
                http,
            )?)),
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TrackerRegistryFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    connections: Vec<TrackerConnection>,
}

/// Request sent by the desktop Issue-to-Worktree dialog to preview an issue from any supported
/// tracker provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TrackerIssuePreviewRequest {
    pub workspace_id: String,
    pub provider: TrackerKind,
    pub issue_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
}

/// Inert preview returned to the desktop UI with bounded description text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackerIssuePreview {
    pub provider: TrackerKind,
    pub id: String,
    pub key: String,
    pub title: String,
    pub body: String,
    pub body_truncated: bool,
    pub url: String,
    pub state: String,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub assignee: Option<String>,
    pub suggested_branch_slug: String,
}

impl From<TrackerIssue> for TrackerIssuePreview {
    fn from(issue: TrackerIssue) -> Self {
        let (body, body_truncated) = bound_bytes(&issue.body, TRACKER_ISSUE_BODY_MAX_BYTES);
        Self {
            provider: issue.provider,
            id: issue.id,
            key: issue.key,
            title: issue.title,
            body,
            body_truncated,
            url: issue.url,
            state: issue.state,
            labels: issue.labels,
            assignee: issue.assignee,
            suggested_branch_slug: issue.suggested_branch_slug,
        }
    }
}

/// Registry of configured external issue trackers backed by a non-secret JSON file, an injected
/// [`TrackerSecretStore`], and an injectable [`HttpClient`].
pub struct TrackerRegistry {
    path: PathBuf,
    writing: Mutex<()>,
    secrets: Arc<dyn TrackerSecretStore>,
    http: Arc<dyn HttpClient>,
}

impl TrackerRegistry {
    #[must_use]
    pub fn new(
        path: PathBuf,
        secrets: Arc<dyn TrackerSecretStore>,
        http: Arc<dyn HttpClient>,
    ) -> Self {
        Self {
            path,
            writing: Mutex::new(()),
            secrets,
            http,
        }
    }

    /// Opens the default registry under `data_dir`: `<data_dir>/trackers.json`, credentials from
    /// `ferryx-vault` (when installed) and `<data_dir>/tracker-secrets/`, HTTP via rustls.
    pub fn open_default(data_dir: &Path) -> Result<Self> {
        let http = ReqwestHttp::try_new()?;
        let secrets = VaultBackedSecretStore::new(
            installed_vault_resolver(),
            Arc::new(OwnerFileSecretStore::new(data_dir.join(TRACKER_SECRET_DIR))),
        );
        Ok(Self::new(
            data_dir.join(TRACKERS_FILE),
            Arc::new(secrets),
            Arc::new(http),
        ))
    }

    /// Resolves Ferryx's canonical data directory using [`worktree_naming::data_dir_with_env`].
    #[must_use]
    pub fn default_data_dir() -> Option<PathBuf> {
        worktree_naming::data_dir_with_env(|key| std::env::var_os(key))
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Synchronous read of all saved connections (call via `spawn_blocking` in async contexts).
    pub fn connections(&self) -> Result<Vec<TrackerConnection>> {
        read_connections_file(&self.path)
    }

    /// Synchronous upsert of a non-secret connection entry (atomic temp file + rename).
    pub fn upsert_connection(&self, connection: TrackerConnection) -> Result<()> {
        connection.validate()?;
        let _guard = self
            .writing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut connections = read_connections_file(&self.path)?;
        if let Some(existing) = connections.iter_mut().find(|c| c.id == connection.id) {
            *existing = connection;
        } else {
            connections.push(connection);
        }
        write_connections_file(&self.path, &connections)
    }

    /// Synchronous removal of a connection by id.
    pub fn remove_connection(&self, id: &str) -> Result<bool> {
        let _guard = self
            .writing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut connections = read_connections_file(&self.path)?;
        let before = connections.len();
        connections.retain(|c| c.id != id);
        let removed = connections.len() != before;
        if removed {
            write_connections_file(&self.path, &connections)?;
        }
        Ok(removed)
    }

    /// Reads connections off the async worker pool via `spawn_blocking`.
    pub async fn list_connections_async(&self) -> Result<Vec<TrackerConnection>> {
        let path = self.path.clone();
        ferryx_foundation::task::spawn_blocking(move || read_connections_file(&path))
            .await
            .map_err(|error| TrackerError::Io(format!("tracker registry read failed: {error}")))?
    }

    /// Resolves a concrete [`IssueTrackerProvider`] matching `provider`, optional `connection_id`,
    /// and optional `issue_ref` URL origin hint (e.g. picking the right self-hosted GitLab or Jira
    /// connection when multiple are configured).
    pub async fn resolve_provider(
        &self,
        provider: Option<TrackerKind>,
        connection_id: Option<&str>,
        issue_ref: Option<&str>,
    ) -> Result<Box<dyn IssueTrackerProvider>> {
        let connections = self.list_connections_async().await?;

        if let Some(id) = connection_id.map(str::trim).filter(|s| !s.is_empty()) {
            let conn = connections
                .into_iter()
                .find(|c| c.id == id)
                .ok_or_else(|| {
                    TrackerError::Unavailable(format!(
                        "tracker connection `{id}` is not configured"
                    ))
                })?;
            if let Some(expected) = provider {
                if conn.provider != expected {
                    return Err(TrackerError::Invalid(format!(
                        "connection `{id}` is configured for {}, not {}",
                        conn.provider.display_name(),
                        expected.display_name()
                    )));
                }
            }
            return conn.build_provider(Arc::clone(&self.secrets), Arc::clone(&self.http));
        }

        let detected = issue_ref.and_then(detect_issue_url);
        let target_provider = provider
            .or_else(|| detected.as_ref().map(|d| d.provider))
            .ok_or_else(|| {
                TrackerError::Invalid("specify a tracker `provider` or `connectionId`".into())
            })?;

        let matching: Vec<TrackerConnection> = connections
            .into_iter()
            .filter(|c| c.provider == target_provider)
            .collect();
        if matching.is_empty() {
            return Err(TrackerError::Unavailable(format!(
                "no {} tracker connection is configured; add a connection in trackers.json with a ferryx-vault item or secret store reference",
                target_provider.display_name()
            )));
        }

        if let Some(ref_origin) = detected.as_ref().and_then(|d| d.base_url.as_deref()) {
            if let Some(by_origin) = matching.iter().find(|conn| {
                let conn_base = conn
                    .base_url
                    .as_deref()
                    .or_else(|| conn.provider.default_base_url());
                conn_base.is_some_and(|base| origins_match(ref_origin, base))
            }) {
                return by_origin.build_provider(Arc::clone(&self.secrets), Arc::clone(&self.http));
            }
        }

        matching[0].build_provider(Arc::clone(&self.secrets), Arc::clone(&self.http))
    }

    pub async fn list_issues(
        &self,
        provider: Option<TrackerKind>,
        connection_id: Option<&str>,
        filter: &ListIssuesFilter,
    ) -> Result<Vec<TrackerIssue>> {
        let client = self.resolve_provider(provider, connection_id, None).await?;
        client.list_issues(filter).await
    }

    pub async fn get_issue(
        &self,
        provider: Option<TrackerKind>,
        connection_id: Option<&str>,
        issue_ref: &str,
    ) -> Result<TrackerIssue> {
        let client = self
            .resolve_provider(provider, connection_id, Some(issue_ref))
            .await?;
        client.get_issue(issue_ref).await
    }

    pub async fn create_issue(
        &self,
        provider: Option<TrackerKind>,
        connection_id: Option<&str>,
        input: &CreateIssueInput,
    ) -> Result<TrackerIssue> {
        let client = self.resolve_provider(provider, connection_id, None).await?;
        client.create_issue(input).await
    }

    pub async fn preview_issue(
        &self,
        request: &TrackerIssuePreviewRequest,
    ) -> Result<TrackerIssuePreview> {
        let issue = self
            .get_issue(
                Some(request.provider),
                request.connection_id.as_deref(),
                &request.issue_ref,
            )
            .await?;
        Ok(TrackerIssuePreview::from(issue))
    }
}

/// Opens the default [`TrackerRegistry`] (on a blocking thread) and fetches one issue preview for
/// desktop IPC callers.
pub async fn preview_tracker_issue_default(
    request: &TrackerIssuePreviewRequest,
) -> std::result::Result<TrackerIssuePreview, IpcError> {
    let registry = ferryx_foundation::task::spawn_blocking(|| {
        let data_dir = TrackerRegistry::default_data_dir().ok_or_else(|| {
            TrackerError::Unavailable("could not resolve Ferryx data directory".into())
        })?;
        TrackerRegistry::open_default(&data_dir)
    })
    .await
    .map_err(|error| IpcError::internal(format!("tracker registry init failed: {error}")))?
    .map_err(|error| error.to_ipc_error())?;

    registry
        .preview_issue(request)
        .await
        .map_err(|error| error.to_ipc_error())
}

fn read_connections_file(path: &Path) -> Result<Vec<TrackerConnection>> {
    match std::fs::read(path) {
        Ok(bytes) => {
            let parsed: TrackerRegistryFile = serde_json::from_slice(&bytes)
                .map_err(|error| TrackerError::Parse(format!("invalid trackers.json: {error}")))?;
            Ok(parsed.connections)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(TrackerError::Io(error.to_string())),
    }
}

fn write_connections_file(path: &Path, connections: &[TrackerConnection]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| TrackerError::Io(error.to_string()))?;
    }
    let file = TrackerRegistryFile {
        version: 1,
        connections: connections.to_vec(),
    };
    let bytes = serde_json::to_vec_pretty(&file)
        .map_err(|error| TrackerError::Invalid(error.to_string()))?;
    let temp = path.with_extension(format!(
        "json.{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::write(&temp, bytes).map_err(|error| TrackerError::Io(error.to_string()))?;
    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(TrackerError::Io(error.to_string()));
    }
    Ok(())
}

fn origins_match(left: &str, right: &str) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn registry_persists_no_secrets_and_routes_multi_host_gitlab_and_preview_truncation() {
        let dir = std::env::temp_dir().join(format!(
            "ferryx-tracker-registry-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join(TRACKERS_FILE);

        let cloud_secret = concat!("glpat-", "cloudSecret123456");
        let corp_secret = concat!("glpat-", "corpSecret987654");
        let secrets = Arc::new(MemorySecretStore::new());
        secrets.insert_vault_item("ferryx-tracker:gitlab-cloud", cloud_secret);
        secrets.insert_vault_item("ferryx-tracker:gitlab-corp", corp_secret);

        let long_desc = "x".repeat(TRACKER_ISSUE_BODY_MAX_BYTES + 2048);
        let http = Arc::new(
            FixtureHttp::new().once(
                "GET",
                "https://git.corp.internal/api/v4/projects/core%2Fengine/issues/42",
                200,
                json!({
                    "id": 500,
                    "iid": 42,
                    "title": "Fix race",
                    "description": long_desc,
                    "web_url": "https://git.corp.internal/core/engine/-/issues/42",
                    "state": "opened",
                    "labels": ["concurrency"],
                    "assignee": null
                })
                .to_string(),
            ),
        );

        let registry = TrackerRegistry::new(config_path.clone(), secrets, http.clone());
        registry
            .upsert_connection(TrackerConnection {
                id: "gitlab-cloud".into(),
                provider: TrackerKind::GitLab,
                label: "GitLab.com".into(),
                base_url: None,
                default_project: Some("oss/repo".into()),
                username: None,
                credential: CredentialRef::VaultItem {
                    item: "ferryx-tracker:gitlab-cloud".into(),
                },
            })
            .unwrap();
        registry
            .upsert_connection(TrackerConnection {
                id: "gitlab-corp".into(),
                provider: TrackerKind::GitLab,
                label: "Corp GitLab".into(),
                base_url: Some("https://git.corp.internal".into()),
                default_project: Some("core/engine".into()),
                username: None,
                credential: CredentialRef::VaultItem {
                    item: "ferryx-tracker:gitlab-corp".into(),
                },
            })
            .unwrap();

        // Plaintext config JSON MUST NOT contain any secret material.
        let persisted = std::fs::read_to_string(&config_path).unwrap();
        assert!(!persisted.contains(cloud_secret));
        assert!(!persisted.contains(corp_secret));

        // URL origin auto-selects the matching self-hosted connection (`gitlab-corp`).
        let preview = registry
            .preview_issue(&TrackerIssuePreviewRequest {
                workspace_id: "ws-1".into(),
                provider: TrackerKind::GitLab,
                issue_ref: "https://git.corp.internal/core/engine/-/issues/42".into(),
                connection_id: None,
            })
            .await
            .unwrap();
        assert_eq!(preview.key, "#42");
        assert_eq!(preview.suggested_branch_slug, "gl-42-fix-race");
        assert!(preview.body_truncated);
        assert_eq!(preview.body.len(), TRACKER_ISSUE_BODY_MAX_BYTES);
        assert_eq!(
            http.requests()[0].header_value("PRIVATE-TOKEN"),
            Some(corp_secret)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn registry_rejects_plaintext_token_in_connection_config() {
        let dir = std::env::temp_dir().join(format!(
            "ferryx-tracker-reject-secret-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let registry = TrackerRegistry::new(
            dir.join(TRACKERS_FILE),
            Arc::new(MemorySecretStore::new()),
            Arc::new(FixtureHttp::new()),
        );
        let err = registry
            .upsert_connection(TrackerConnection {
                id: "linear-1".into(),
                provider: TrackerKind::Linear,
                label: concat!("lin_api_", "accidentalPaste999").into(),
                base_url: None,
                default_project: None,
                username: None,
                credential: CredentialRef::VaultItem {
                    item: "ferryx-tracker:linear".into(),
                },
            })
            .unwrap_err();
        assert!(matches!(err, TrackerError::Invalid(_)));
    }
}
