//! Jira issue tracker provider over REST API v3 (`/rest/api/3/search/jql` and
//! `/rest/api/3/issue`), supporting both Basic (`email:api_token`, Jira Cloud) and Bearer
//! (OAuth / Personal Access Token) authentication.

use std::sync::Arc;

use async_trait::async_trait;
use base64::Engine as _;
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
use super::slug::{detect_issue_reference, is_alpha_issue_key, suggested_branch_slug};

#[derive(Debug, Clone)]
pub struct JiraConfig {
    /// Site base URL, e.g. `https://acme.atlassian.net` or `https://jira.corp.internal`.
    pub base_url: String,
    /// Optional email/username for Basic auth (`email:api_token`). When `None`, Bearer auth is
    /// used instead.
    pub username: Option<String>,
    /// Optional default project key (`PROJ`).
    pub default_project: Option<String>,
    pub credential: CredentialRef,
}

impl JiraConfig {
    pub fn validate(&self) -> Result<(String, String)> {
        self.credential.validate()?;
        let normalized = normalize_jira_base_url(&self.base_url)?;
        let url = Url::parse(&normalized)
            .map_err(|_| TrackerError::Invalid("Jira base URL is invalid".into()))?;
        let host = url
            .host_str()
            .map(str::to_owned)
            .ok_or_else(|| TrackerError::Invalid("Jira base URL is missing a host".into()))?;
        Ok((normalized, host))
    }
}

pub fn normalize_jira_base_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let trimmed = trimmed.strip_suffix("/rest/api/3").unwrap_or(trimmed);
    let url = Url::parse(trimmed).map_err(|_| {
        TrackerError::Invalid("Jira base URL must be a valid http/https URL".into())
    })?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(TrackerError::Invalid(
            "Jira base URL must be an http/https URL without embedded credentials".into(),
        ));
    }
    Ok(trimmed.to_owned())
}

pub struct JiraProvider {
    config: JiraConfig,
    base_url: String,
    target_host: String,
    secrets: Arc<dyn TrackerSecretStore>,
    http: Arc<dyn HttpClient>,
}

impl JiraProvider {
    pub fn new(
        config: JiraConfig,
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

        let (auth_header, encoded_basic) = match self
            .config
            .username
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
        {
            Some(username) => {
                let raw_pair = format!("{username}:{token}");
                let b64 = base64::engine::general_purpose::STANDARD.encode(raw_pair.as_bytes());
                (format!("Basic {b64}"), Some(b64))
            }
            None => {
                if token.to_ascii_lowercase().starts_with("bearer ") {
                    (token.to_owned(), None)
                } else {
                    (format!("Bearer {token}"), None)
                }
            }
        };

        let mut known_secrets = vec![token];
        if let Some(ref b64) = encoded_basic {
            known_secrets.push(b64.as_str());
        }

        let mut request = HttpRequest::new(method, url)
            .header("Accept", "application/json")
            .header("Authorization", auth_header);
        if let Some(payload) = body {
            request = request.json_body(&payload)?;
        }

        let response = self.http.send(request).await.map_err(|error| {
            TrackerError::Io(redact_secrets(&error.to_string(), &known_secrets))
        })?;
        if !response.ok() {
            return Err(classify_http_error(
                TrackerKind::Jira,
                response.status,
                &response.body,
                &known_secrets,
            ));
        }
        Ok(response)
    }

    fn parse_jira_issue_ref(&self, raw: &str) -> Result<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
            return Err(TrackerError::Invalid(
                "enter a Jira issue key (PROJ-99) or Jira issue URL".into(),
            ));
        }
        if let Some(detected) = detect_issue_reference(trimmed, Some(TrackerKind::Jira)) {
            if detected.provider != TrackerKind::Jira {
                return Err(TrackerError::Invalid(format!(
                    "that URL belongs to {}, not Jira",
                    detected.provider.display_name()
                )));
            }
            if let Some(ref_base) = detected.base_url.as_deref() {
                if !same_origin(ref_base, &self.base_url) {
                    return Err(TrackerError::Invalid(format!(
                        "that Jira URL points to `{ref_base}`, which does not match configured site `{}`",
                        self.base_url
                    )));
                }
            }
            return Ok(detected.key);
        }
        if is_alpha_issue_key(trimmed) {
            return Ok(trimmed.to_ascii_uppercase());
        }
        Err(TrackerError::Invalid(
            "enter a Jira issue key (PROJ-99) or Jira browse URL".into(),
        ))
    }

    fn issue_browse_url(&self, key: &str) -> String {
        format!("{}/browse/{key}", self.base_url)
    }
}

#[async_trait]
impl IssueTrackerProvider for JiraProvider {
    fn kind(&self) -> TrackerKind {
        TrackerKind::Jira
    }

    async fn list_issues(&self, filter: &ListIssuesFilter) -> Result<Vec<TrackerIssue>> {
        let jql = build_jql(filter, self.config.default_project.as_deref());
        let url = format!("{}/rest/api/3/search/jql", self.base_url);
        let payload = json!({
            "jql": jql,
            "maxResults": filter.effective_limit(),
            "fields": ["summary", "description", "status", "labels", "assignee"],
        });

        let response = self.send_authed("POST", url, Some(payload)).await?;
        let search: JiraSearchResponse = response.json(&[])?;
        Ok(search
            .issues
            .into_iter()
            .map(|item| into_tracker_issue(item, &self.base_url))
            .collect())
    }

    async fn get_issue(&self, issue_ref: &str) -> Result<TrackerIssue> {
        let key = self.parse_jira_issue_ref(issue_ref)?;
        let url = format!(
            "{}/rest/api/3/issue/{key}?fields=summary,description,status,labels,assignee",
            self.base_url
        );
        let response = self.send_authed("GET", url, None).await?;
        let issue: JiraIssue = response.json(&[])?;
        Ok(into_tracker_issue(issue, &self.base_url))
    }

    async fn create_issue(&self, input: &CreateIssueInput) -> Result<TrackerIssue> {
        let title = input.title.trim();
        if title.is_empty() {
            return Err(TrackerError::Invalid(
                "issue title must not be empty".into(),
            ));
        }
        let project = input
            .project
            .as_deref()
            .or(self.config.default_project.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                TrackerError::Invalid(
                    "Jira issue creation requires a `project` key (e.g. `PROJ`)".into(),
                )
            })?
            .to_ascii_uppercase();
        let issue_type = input
            .issue_type
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Task");

        let mut fields = serde_json::Map::new();
        fields.insert("project".into(), json!({ "key": project }));
        fields.insert("summary".into(), Value::String(title.to_owned()));
        fields.insert("issuetype".into(), json!({ "name": issue_type }));
        if !input.body.trim().is_empty() {
            fields.insert("description".into(), text_to_adf(&input.body));
        }
        if !input.labels.is_empty() {
            fields.insert("labels".into(), json!(input.labels));
        }

        let url = format!("{}/rest/api/3/issue", self.base_url);
        let response = self
            .send_authed(
                "POST",
                url,
                Some(json!({ "fields": Value::Object(fields) })),
            )
            .await?;
        let created: JiraCreateResponse = response.json(&[])?;
        let clean_title = bound_chars(
            sanitize_issue_text(title).trim(),
            TRACKER_ISSUE_TITLE_MAX_CHARS,
        );
        let clean_body = sanitize_issue_text(&input.body).trim().to_owned();
        let suggested_branch_slug =
            suggested_branch_slug(TrackerKind::Jira, &created.key, &clean_title);

        Ok(TrackerIssue {
            provider: TrackerKind::Jira,
            id: created.id,
            url: self.issue_browse_url(&created.key),
            key: created.key,
            title: clean_title,
            body: clean_body,
            state: "Open".to_owned(),
            labels: input.labels.clone(),
            assignee: None,
            suggested_branch_slug,
        })
    }
}

fn build_jql(filter: &ListIssuesFilter, default_project: Option<&str>) -> String {
    let mut clauses = Vec::new();
    if let Some(project) = filter
        .project
        .as_deref()
        .or(default_project)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        clauses.push(format!(
            "project = \"{}\"",
            escape_jql_literal(&project.to_ascii_uppercase())
        ));
    }
    if let Some(state) = filter
        .state
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        clauses.push(format!("status = \"{}\"", escape_jql_literal(state)));
    }
    if let Some(query) = filter
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        clauses.push(format!("text ~ \"{}\"", escape_jql_literal(query)));
    }
    if clauses.is_empty() {
        "updated >= -30d ORDER BY updated DESC".to_owned()
    } else {
        format!("{} ORDER BY updated DESC", clauses.join(" AND "))
    }
}

fn escape_jql_literal(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace(['\r', '\n'], " ")
}

fn text_to_adf(body: &str) -> Value {
    let paragraphs: Vec<Value> = body
        .split("\n\n")
        .map(|para| {
            json!({
                "type": "paragraph",
                "content": [{ "type": "text", "text": para }]
            })
        })
        .collect();
    json!({
        "type": "doc",
        "version": 1,
        "content": paragraphs,
    })
}

/// Extracts plain text from either a Jira REST v3 Atlassian Document Format (ADF) JSON object or
/// a plain description string.
pub(crate) fn extract_jira_description(value: Option<&Value>) -> String {
    let Some(value) = value else {
        return String::new();
    };
    if let Some(text) = value.as_str() {
        return text.to_owned();
    }
    let mut out = String::new();
    collect_adf_text(value, &mut out);
    out.trim().to_owned()
}

fn collect_adf_text(node: &Value, out: &mut String) {
    if let Some(text) = node.get("text").and_then(Value::as_str) {
        out.push_str(text);
    }
    let node_type = node.get("type").and_then(Value::as_str).unwrap_or("");
    if node_type == "hardBreak" {
        out.push('\n');
    }
    if let Some(children) = node.get("content").and_then(Value::as_array) {
        for child in children {
            collect_adf_text(child, out);
        }
        if matches!(
            node_type,
            "paragraph" | "heading" | "listItem" | "codeBlock" | "blockquote"
        ) && !out.ends_with('\n')
        {
            out.push('\n');
        }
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

fn into_tracker_issue(issue: JiraIssue, base_url: &str) -> TrackerIssue {
    let title = bound_chars(
        sanitize_issue_text(&issue.fields.summary).trim(),
        TRACKER_ISSUE_TITLE_MAX_CHARS,
    );
    let raw_body = extract_jira_description(issue.fields.description.as_ref());
    let body = sanitize_issue_text(&raw_body).trim().to_owned();
    let state = issue
        .fields
        .status
        .map(|s| s.name)
        .unwrap_or_else(|| "Unknown".to_owned());
    let assignee = issue
        .fields
        .assignee
        .and_then(|user| user.display_name.or(user.email_address).or(user.name));
    let suggested_branch_slug = suggested_branch_slug(TrackerKind::Jira, &issue.key, &title);
    TrackerIssue {
        provider: TrackerKind::Jira,
        id: issue.id,
        url: format!("{base_url}/browse/{}", issue.key),
        key: issue.key,
        title,
        body,
        state,
        labels: issue.fields.labels,
        assignee,
        suggested_branch_slug,
    }
}

#[derive(Debug, Deserialize)]
struct JiraSearchResponse {
    #[serde(default)]
    issues: Vec<JiraIssue>,
}

#[derive(Debug, Deserialize)]
struct JiraCreateResponse {
    id: String,
    key: String,
}

#[derive(Debug, Deserialize)]
struct JiraIssue {
    id: String,
    key: String,
    fields: JiraFields,
}

#[derive(Debug, Deserialize)]
struct JiraFields {
    summary: String,
    #[serde(default)]
    description: Option<Value>,
    #[serde(default)]
    status: Option<JiraStatus>,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    assignee: Option<JiraUser>,
}

#[derive(Debug, Deserialize)]
struct JiraStatus {
    name: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JiraUser {
    display_name: Option<String>,
    email_address: Option<String>,
    name: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trackers::http::FixtureHttp;
    use crate::trackers::secrets::MemorySecretStore;

    #[tokio::test]
    async fn jira_v3_basic_auth_search_jql_get_adf_and_create() {
        let token = concat!("ATATT3x", "JiraTestTokenSecret1234");
        let store = Arc::new(MemorySecretStore::new());
        store.insert_vault_item("ferryx-tracker:jira", token);

        let issue_payload = json!({
            "id": "10099",
            "key": "PROJ-99",
            "fields": {
                "summary": "Add SSO",
                "description": {
                    "type": "doc",
                    "version": 1,
                    "content": [
                        {
                            "type": "paragraph",
                            "content": [{ "type": "text", "text": "Support OIDC login" }]
                        },
                        {
                            "type": "paragraph",
                            "content": [{ "type": "text", "text": "Preserve existing sessions" }]
                        }
                    ]
                },
                "status": { "name": "In Progress" },
                "labels": ["security", "sso"],
                "assignee": { "displayName": "Linus" }
            }
        });

        let http = Arc::new(
            FixtureHttp::new()
                .once(
                    "POST",
                    "https://acme.atlassian.net/rest/api/3/search/jql",
                    200,
                    json!({ "issues": [issue_payload] }).to_string(),
                )
                .once(
                    "GET",
                    "https://acme.atlassian.net/rest/api/3/issue/PROJ-99",
                    200,
                    issue_payload.to_string(),
                )
                .once(
                    "POST",
                    "https://acme.atlassian.net/rest/api/3/issue",
                    201,
                    json!({ "id": "10100", "key": "PROJ-100" }).to_string(),
                ),
        );

        let provider = JiraProvider::new(
            JiraConfig {
                base_url: "https://acme.atlassian.net/".into(),
                username: Some("dev@acme.test".into()),
                default_project: Some("PROJ".into()),
                credential: CredentialRef::VaultItem {
                    item: "ferryx-tracker:jira".into(),
                },
            },
            store,
            http.clone(),
        )
        .unwrap();

        let listed = provider
            .list_issues(&ListIssuesFilter {
                state: Some("In Progress".into()),
                query: Some("SSO".into()),
                limit: Some(20),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].key, "PROJ-99");
        assert_eq!(listed[0].suggested_branch_slug, "jira-proj-99-add-sso");
        assert_eq!(
            listed[0].body,
            "Support OIDC login\nPreserve existing sessions"
        );
        assert_eq!(listed[0].url, "https://acme.atlassian.net/browse/PROJ-99");

        let fetched = provider
            .get_issue("https://acme.atlassian.net/browse/PROJ-99")
            .await
            .unwrap();
        assert_eq!(fetched.id, "10099");
        assert_eq!(fetched.assignee.as_deref(), Some("Linus"));

        let created = provider
            .create_issue(&CreateIssueInput {
                title: "Rotate signing keys".into(),
                body: "Annual rotation".into(),
                labels: vec!["ops".into()],
                project: None,
                team: None,
                issue_type: Some("Story".into()),
            })
            .await
            .unwrap();
        assert_eq!(created.key, "PROJ-100");
        assert_eq!(
            created.suggested_branch_slug,
            "jira-proj-100-rotate-signing-keys"
        );

        let requests = http.requests();
        assert_eq!(requests.len(), 3);
        let expected_basic = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("dev@acme.test:{token}"))
        );
        assert_eq!(
            requests[0].header_value("Authorization"),
            Some(expected_basic.as_str())
        );
        assert!(requests[0].body_text().contains("project = \\\"PROJ\\\""));
        assert!(requests[2].body_text().contains("\"Story\""));
    }

    #[tokio::test]
    async fn jira_bearer_auth_and_basic_secret_redaction_on_failure() {
        let token = "jira-pat-superSecretValue888";
        let store = Arc::new(MemorySecretStore::new());
        store.insert_secret("tracker:jira-dc", token);

        let http = Arc::new(FixtureHttp::new().once(
            "GET",
            "https://jira.corp.internal/rest/api/3/issue/CORE-7",
            401,
            format!("Invalid Authorization: Bearer {token}"),
        ));

        let provider = JiraProvider::new(
            JiraConfig {
                base_url: "https://jira.corp.internal".into(),
                username: None,
                default_project: Some("CORE".into()),
                credential: CredentialRef::secret_store_account("jira-dc"),
            },
            store.clone(),
            http.clone(),
        )
        .unwrap();

        let err = provider.get_issue("CORE-7").await.unwrap_err();
        assert!(matches!(err, TrackerError::Unauthorized(_)));
        assert!(!err.to_string().contains(token), "{err}");
        assert_eq!(
            http.requests()[0].header_value("Authorization"),
            Some("Bearer jira-pat-superSecretValue888")
        );

        // Also confirm base64-encoded Basic auth credentials are redacted if echoed back.
        let basic_b64 =
            base64::engine::general_purpose::STANDARD.encode(format!("user@corp.test:{token}"));
        let http_basic = Arc::new(FixtureHttp::new().once(
            "GET",
            "https://jira.corp.internal/rest/api/3/issue/CORE-8",
            401,
            format!("Proxy echoed Basic {basic_b64} and raw {token}"),
        ));
        let provider_basic = JiraProvider::new(
            JiraConfig {
                base_url: "https://jira.corp.internal".into(),
                username: Some("user@corp.test".into()),
                default_project: Some("CORE".into()),
                credential: CredentialRef::secret_store_account("jira-dc"),
            },
            store,
            http_basic,
        )
        .unwrap();

        let basic_err = provider_basic.get_issue("CORE-8").await.unwrap_err();
        assert!(!basic_err.to_string().contains(&basic_b64), "{basic_err}");
        assert!(!basic_err.to_string().contains(token), "{basic_err}");
    }
}
