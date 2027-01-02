//! Linear issue tracker provider over GraphQL (`https://api.linear.app/graphql`).
//!
//! Supports `issues` (list), `issue` (get by key, UUID, or Linear URL), and `issueCreate`
//! (create with team UUID or team key lookup). Credentials resolve strictly from
//! [`TrackerSecretStore`] (`ferryx-vault` item or owner-only secret store) and are redacted from
//! all error paths.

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
use super::slug::{detect_issue_reference, is_alpha_issue_key, suggested_branch_slug};

pub const LINEAR_GRAPHQL_URL: &str = "https://api.linear.app/graphql";

const LIST_ISSUES_QUERY: &str = r#"
query ListIssues($first: Int!, $filter: IssueFilter) {
  issues(first: $first, filter: $filter) {
    nodes {
      id
      identifier
      title
      description
      url
      state { name type }
      labels { nodes { name } }
      assignee { name displayName email }
    }
  }
}
"#;

const GET_ISSUE_QUERY: &str = r#"
query GetIssue($id: String!) {
  issue(id: $id) {
    id
    identifier
    title
    description
    url
    state { name type }
    labels { nodes { name } }
    assignee { name displayName email }
  }
}
"#;

const RESOLVE_TEAM_QUERY: &str = r#"
query ResolveTeam($key: String!) {
  teams(filter: { key: { eq: $key } }, first: 1) {
    nodes { id key }
  }
}
"#;

const CREATE_ISSUE_MUTATION: &str = r#"
mutation IssueCreate($input: IssueCreateInput!) {
  issueCreate(input: $input) {
    success
    issue {
      id
      identifier
      title
      description
      url
      state { name type }
      labels { nodes { name } }
      assignee { name displayName email }
    }
  }
}
"#;

#[derive(Debug, Clone)]
pub struct LinearConfig {
    pub endpoint: String,
    pub default_team: Option<String>,
    pub credential: CredentialRef,
}

impl LinearConfig {
    pub fn validate(&self) -> Result<String> {
        self.credential.validate()?;
        let url = Url::parse(self.endpoint.trim())
            .map_err(|_| TrackerError::Invalid("Linear endpoint must be a valid URL".into()))?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(TrackerError::Invalid(
                "Linear endpoint must be an http/https URL without embedded credentials".into(),
            ));
        }
        url.host_str()
            .map(str::to_owned)
            .ok_or_else(|| TrackerError::Invalid("Linear endpoint is missing a host".into()))
    }
}

pub struct LinearProvider {
    config: LinearConfig,
    target_host: String,
    secrets: Arc<dyn TrackerSecretStore>,
    http: Arc<dyn HttpClient>,
}

impl LinearProvider {
    pub fn new(
        config: LinearConfig,
        secrets: Arc<dyn TrackerSecretStore>,
        http: Arc<dyn HttpClient>,
    ) -> Result<Self> {
        let target_host = config.validate()?;
        Ok(Self {
            config,
            target_host,
            secrets,
            http,
        })
    }

    async fn graphql(&self, query: &str, variables: Value) -> Result<Value> {
        let secret = self
            .secrets
            .resolve(&self.config.credential, &self.target_host)
            .await?;
        let token = secret.expose();
        let known = [token];
        // Linear personal API keys (`lin_api_...`) use raw `Authorization: <key>`; OAuth tokens
        // already prefixed with `Bearer ` keep their prefix.
        let request = HttpRequest::new("POST", &self.config.endpoint)
            .header("Accept", "application/json")
            .header("Authorization", token)
            .json_body(&json!({
                "query": query,
                "variables": variables,
            }))?;

        let response = self
            .http
            .send(request)
            .await
            .map_err(|error| TrackerError::Io(redact_secrets(&error.to_string(), &known)))?;
        if !response.ok() {
            return Err(classify_http_error(
                TrackerKind::Linear,
                response.status,
                &response.body,
                &known,
            ));
        }

        let envelope: GraphQlEnvelope = response.json(&known)?;
        if let Some(errors) = envelope.errors.filter(|errs| !errs.is_empty()) {
            let combined = errors
                .iter()
                .map(|err| err.message.as_str())
                .collect::<Vec<_>>()
                .join("; ");
            let redacted = redact_secrets(&combined, &known);
            let lower = redacted.to_ascii_lowercase();
            if lower.contains("not found") || lower.contains("entity not found") {
                return Err(TrackerError::NotFound(redacted));
            }
            if lower.contains("authentication")
                || lower.contains("unauthorized")
                || lower.contains("invalid api key")
            {
                return Err(TrackerError::Unauthorized(redacted));
            }
            return Err(TrackerError::Http {
                status: response.status,
                body: redacted,
            });
        }

        envelope
            .data
            .ok_or_else(|| TrackerError::Parse("Linear GraphQL response was missing `data`".into()))
    }

    async fn resolve_team_id(&self, team: &str) -> Result<String> {
        let trimmed = team.trim();
        if trimmed.is_empty() {
            return Err(TrackerError::Invalid(
                "Linear issue creation requires a team key or team UUID".into(),
            ));
        }
        if uuid::Uuid::parse_str(trimmed).is_ok() {
            return Ok(trimmed.to_owned());
        }
        let data = self
            .graphql(
                RESOLVE_TEAM_QUERY,
                json!({ "key": trimmed.to_ascii_uppercase() }),
            )
            .await?;
        let nodes = data
            .pointer("/teams/nodes")
            .and_then(Value::as_array)
            .ok_or_else(|| TrackerError::Parse("Linear team lookup returned no nodes".into()))?;
        nodes
            .first()
            .and_then(|node| node.get("id"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| TrackerError::NotFound(format!("Linear team `{trimmed}` not found")))
    }
}

#[async_trait]
impl IssueTrackerProvider for LinearProvider {
    fn kind(&self) -> TrackerKind {
        TrackerKind::Linear
    }

    async fn list_issues(&self, filter: &ListIssuesFilter) -> Result<Vec<TrackerIssue>> {
        let mut gql_filter = serde_json::Map::new();
        let team = filter
            .team
            .as_deref()
            .or(filter.project.as_deref())
            .or(self.config.default_team.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(team) = team {
            if uuid::Uuid::parse_str(team).is_ok() {
                gql_filter.insert("team".into(), json!({ "id": { "eq": team } }));
            } else {
                gql_filter.insert(
                    "team".into(),
                    json!({ "key": { "eq": team.to_ascii_uppercase() } }),
                );
            }
        }
        if let Some(state) = filter
            .state
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            gql_filter.insert("state".into(), json!({ "name": { "eqIgnoreCase": state } }));
        }
        if let Some(query) = filter
            .query
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            gql_filter.insert("title".into(), json!({ "containsIgnoreCase": query }));
        }

        let variables = json!({
            "first": filter.effective_limit(),
            "filter": if gql_filter.is_empty() { Value::Null } else { Value::Object(gql_filter) },
        });
        let data = self.graphql(LIST_ISSUES_QUERY, variables).await?;
        let nodes: Vec<LinearIssueNode> = serde_json::from_value(
            data.pointer("/issues/nodes")
                .cloned()
                .unwrap_or_else(|| Value::Array(Vec::new())),
        )
        .map_err(|error| TrackerError::Parse(error.to_string()))?;

        Ok(nodes.into_iter().map(into_tracker_issue).collect())
    }

    async fn get_issue(&self, issue_ref: &str) -> Result<TrackerIssue> {
        let id = parse_linear_issue_ref(issue_ref)?;
        let data = self.graphql(GET_ISSUE_QUERY, json!({ "id": id })).await?;
        let raw = data.get("issue").cloned().unwrap_or(Value::Null);
        if raw.is_null() {
            return Err(TrackerError::NotFound(format!(
                "Linear issue `{id}` was not found"
            )));
        }
        let node: LinearIssueNode =
            serde_json::from_value(raw).map_err(|error| TrackerError::Parse(error.to_string()))?;
        Ok(into_tracker_issue(node))
    }

    async fn create_issue(&self, input: &CreateIssueInput) -> Result<TrackerIssue> {
        let title = input.title.trim();
        if title.is_empty() {
            return Err(TrackerError::Invalid(
                "issue title must not be empty".into(),
            ));
        }
        let team = input
            .team
            .as_deref()
            .or(input.project.as_deref())
            .or(self.config.default_team.as_deref())
            .ok_or_else(|| {
                TrackerError::Invalid(
                    "Linear issue creation requires a `team` key or team UUID".into(),
                )
            })?;
        let team_id = self.resolve_team_id(team).await?;

        let mut payload = serde_json::Map::new();
        payload.insert("teamId".into(), Value::String(team_id));
        payload.insert("title".into(), Value::String(title.to_owned()));
        if !input.body.trim().is_empty() {
            payload.insert("description".into(), Value::String(input.body.clone()));
        }

        let data = self
            .graphql(
                CREATE_ISSUE_MUTATION,
                json!({ "input": Value::Object(payload) }),
            )
            .await?;
        let created: LinearCreatePayload =
            serde_json::from_value(data.get("issueCreate").cloned().unwrap_or(Value::Null))
                .map_err(|error| TrackerError::Parse(error.to_string()))?;
        if !created.success {
            return Err(TrackerError::Http {
                status: 200,
                body: "Linear issueCreate returned success=false".into(),
            });
        }
        let issue = created
            .issue
            .ok_or_else(|| TrackerError::Parse("Linear issueCreate returned no issue".into()))?;
        Ok(into_tracker_issue(issue))
    }
}

fn parse_linear_issue_ref(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(TrackerError::Invalid(
            "enter a Linear issue key (ENG-123) or Linear issue URL".into(),
        ));
    }
    if let Some(detected) = detect_issue_reference(trimmed, Some(TrackerKind::Linear)) {
        if detected.provider != TrackerKind::Linear {
            return Err(TrackerError::Invalid(format!(
                "that URL belongs to {}, not Linear",
                detected.provider.display_name()
            )));
        }
        return Ok(detected.key);
    }
    if uuid::Uuid::parse_str(trimmed).is_ok() {
        return Ok(trimmed.to_owned());
    }
    if is_alpha_issue_key(trimmed) {
        return Ok(trimmed.to_ascii_uppercase());
    }
    Err(TrackerError::Invalid(
        "enter a Linear issue key (ENG-123), UUID, or linear.app issue URL".into(),
    ))
}

fn into_tracker_issue(node: LinearIssueNode) -> TrackerIssue {
    let title = bound_chars(
        sanitize_issue_text(&node.title).trim(),
        TRACKER_ISSUE_TITLE_MAX_CHARS,
    );
    let body = sanitize_issue_text(node.description.as_deref().unwrap_or_default())
        .trim()
        .to_owned();
    let state = node
        .state
        .map(|s| s.name)
        .unwrap_or_else(|| "unknown".to_owned());
    let labels = node
        .labels
        .map(|wrapper| wrapper.nodes.into_iter().map(|l| l.name).collect())
        .unwrap_or_default();
    let assignee = node
        .assignee
        .and_then(|user| user.display_name.or(user.name).or(user.email));
    let suggested_branch_slug =
        suggested_branch_slug(TrackerKind::Linear, &node.identifier, &title);
    TrackerIssue {
        provider: TrackerKind::Linear,
        id: node.id,
        key: node.identifier,
        title,
        body,
        url: node.url,
        state,
        labels,
        assignee,
        suggested_branch_slug,
    }
}

#[derive(Debug, Deserialize)]
struct GraphQlEnvelope {
    data: Option<Value>,
    errors: Option<Vec<GraphQlError>>,
}

#[derive(Debug, Deserialize)]
struct GraphQlError {
    message: String,
}

#[derive(Debug, Deserialize)]
struct LinearCreatePayload {
    success: bool,
    issue: Option<LinearIssueNode>,
}

#[derive(Debug, Deserialize)]
struct LinearIssueNode {
    id: String,
    identifier: String,
    title: String,
    #[serde(default)]
    description: Option<String>,
    url: String,
    #[serde(default)]
    state: Option<LinearState>,
    #[serde(default)]
    labels: Option<LinearLabels>,
    #[serde(default)]
    assignee: Option<LinearUser>,
}

#[derive(Debug, Deserialize)]
struct LinearState {
    name: String,
}

#[derive(Debug, Deserialize)]
struct LinearLabels {
    #[serde(default)]
    nodes: Vec<LinearLabel>,
}

#[derive(Debug, Deserialize)]
struct LinearLabel {
    name: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinearUser {
    name: Option<String>,
    display_name: Option<String>,
    email: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trackers::http::FixtureHttp;
    use crate::trackers::secrets::MemorySecretStore;

    fn test_secrets(token: &str) -> Arc<MemorySecretStore> {
        let store = Arc::new(MemorySecretStore::new());
        store.insert_vault_item("ferryx-tracker:linear", token);
        store
    }

    fn config() -> LinearConfig {
        LinearConfig {
            endpoint: LINEAR_GRAPHQL_URL.to_owned(),
            default_team: Some("ENG".to_owned()),
            credential: CredentialRef::VaultItem {
                item: "ferryx-tracker:linear".to_owned(),
            },
        }
    }

    #[tokio::test]
    async fn linear_list_get_and_create_work_with_recorded_fixtures() {
        let list_body = json!({
            "data": {
                "issues": {
                    "nodes": [{
                        "id": "lin-uuid-1",
                        "identifier": "ENG-123",
                        "title": "Fix auth",
                        "description": "Token refresh races on reconnect",
                        "url": "https://linear.app/acme/issue/ENG-123/fix-auth",
                        "state": { "name": "In Progress", "type": "started" },
                        "labels": { "nodes": [{ "name": "bug" }, { "name": "auth" }] },
                        "assignee": { "displayName": "Ada" }
                    }]
                }
            }
        })
        .to_string();
        let get_body = json!({
            "data": {
                "issue": {
                    "id": "lin-uuid-1",
                    "identifier": "ENG-123",
                    "title": "Fix auth",
                    "description": "Token refresh races on reconnect",
                    "url": "https://linear.app/acme/issue/ENG-123/fix-auth",
                    "state": { "name": "In Progress", "type": "started" },
                    "labels": { "nodes": [{ "name": "bug" }] },
                    "assignee": { "name": "Ada Lovelace" }
                }
            }
        })
        .to_string();
        let team_body = json!({
            "data": { "teams": { "nodes": [{ "id": "11111111-1111-1111-1111-111111111111", "key": "ENG" }] } }
        })
        .to_string();
        let create_body = json!({
            "data": {
                "issueCreate": {
                    "success": true,
                    "issue": {
                        "id": "lin-uuid-2",
                        "identifier": "ENG-124",
                        "title": "Add SSO",
                        "description": "Wire SAML callback",
                        "url": "https://linear.app/acme/issue/ENG-124/add-sso",
                        "state": { "name": "Todo", "type": "unstarted" },
                        "labels": { "nodes": [] },
                        "assignee": null
                    }
                }
            }
        })
        .to_string();

        let http = Arc::new(
            FixtureHttp::new()
                .once("POST", LINEAR_GRAPHQL_URL, 200, list_body)
                .once("POST", LINEAR_GRAPHQL_URL, 200, get_body)
                .once("POST", LINEAR_GRAPHQL_URL, 200, team_body)
                .once("POST", LINEAR_GRAPHQL_URL, 200, create_body),
        );
        let provider = LinearProvider::new(
            config(),
            test_secrets(concat!("lin_api_", "testSecretValue12345")),
            http.clone(),
        )
        .unwrap();

        let issues = provider
            .list_issues(&ListIssuesFilter {
                state: Some("In Progress".into()),
                query: Some("auth".into()),
                limit: Some(10),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].key, "ENG-123");
        assert_eq!(issues[0].suggested_branch_slug, "lin-eng-123-fix-auth");
        assert_eq!(issues[0].labels, vec!["bug", "auth"]);
        assert_eq!(issues[0].assignee.as_deref(), Some("Ada"));

        // Accepts full Linear URL and extracts ENG-123 cleanly.
        let fetched = provider
            .get_issue("https://linear.app/acme/issue/ENG-123/fix-auth")
            .await
            .unwrap();
        assert_eq!(fetched.id, "lin-uuid-1");
        assert_eq!(fetched.key, "ENG-123");
        assert_eq!(fetched.suggested_branch_slug, "lin-eng-123-fix-auth");

        let created = provider
            .create_issue(&CreateIssueInput {
                title: "Add SSO".into(),
                body: "Wire SAML callback".into(),
                labels: vec![],
                project: None,
                team: Some("ENG".into()),
                issue_type: None,
            })
            .await
            .unwrap();
        assert_eq!(created.key, "ENG-124");
        assert_eq!(created.suggested_branch_slug, "lin-eng-124-add-sso");

        let requests = http.requests();
        assert_eq!(requests.len(), 4);
        assert_eq!(
            requests[0].header_value("Authorization"),
            Some(concat!("lin_api_", "testSecretValue12345"))
        );
        assert!(requests[1].body_text().contains("\"ENG-123\""));
        assert!(requests[3]
            .body_text()
            .contains("11111111-1111-1111-1111-111111111111"));
    }

    #[tokio::test]
    async fn linear_redacts_api_key_from_http_and_graphql_errors() {
        let secret = concat!("lin_api_", "neverLeakThisToken999");
        let http = Arc::new(
            FixtureHttp::new()
                .once(
                    "POST",
                    LINEAR_GRAPHQL_URL,
                    401,
                    format!("Unauthorized for token {secret}"),
                )
                .once(
                    "POST",
                    LINEAR_GRAPHQL_URL,
                    200,
                    json!({
                        "errors": [{ "message": format!("Entity not found while using {secret}") }]
                    })
                    .to_string(),
                ),
        );
        let provider = LinearProvider::new(config(), test_secrets(secret), http).unwrap();

        let unauth = provider.get_issue("ENG-123").await.unwrap_err();
        assert!(matches!(unauth, TrackerError::Unauthorized(_)));
        assert!(!unauth.to_string().contains(secret), "{unauth}");

        let missing = provider.get_issue("ENG-999").await.unwrap_err();
        assert!(matches!(missing, TrackerError::NotFound(_)));
        assert!(!missing.to_string().contains(secret), "{missing}");
    }
}
