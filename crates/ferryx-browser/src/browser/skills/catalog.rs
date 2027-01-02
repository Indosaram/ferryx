//! Built-in Site API skill catalog & dispatch router.

use std::collections::BTreeMap;

use serde_json::Value;

use super::{
    google, notion, slack, youtube, SkillCookie, SkillError, SkillExecutionPlan, SkillHttpResponse,
    SkillInvocationMeta, SkillSpec,
};

/// Returns all built-in site skills in stable catalog order.
pub fn list_skills() -> Vec<SkillSpec> {
    vec![
        google::google_accounts_spec(),
        google::gmail_spec(),
        google::google_docs_spec(),
        google::google_sheets_spec(),
        slack::spec(),
        notion::spec(),
        youtube::spec(),
    ]
}

/// Looks up one built-in skill by canonical name (case-insensitive).
pub fn get_skill(name: &str) -> Option<SkillSpec> {
    let key = name.trim().to_ascii_lowercase();
    list_skills().into_iter().find(|spec| spec.name == key)
}

/// Returns the concise Markdown documentation guide for a skill (`browser skills show <name>`).
pub fn show_skill_markdown(name: &str) -> Result<String, SkillError> {
    let spec = get_skill(name).ok_or_else(|| SkillError::UnknownSkill(name.to_owned()))?;
    Ok(spec.doc_markdown.to_owned())
}

/// Pre-flight metadata describing which exact origin and cookie domains an invocation needs.
pub fn describe_invocation(
    skill: &str,
    action: &str,
    args: &BTreeMap<String, String>,
) -> Result<SkillInvocationMeta, SkillError> {
    let key = skill.trim().to_ascii_lowercase();
    match key.as_str() {
        "google-accounts" | "gmail" | "google-docs" | "google-sheets" => {
            google::describe_invocation(&key, action)
        }
        "slack" => slack::describe_invocation(action, args),
        "notion" => notion::describe_invocation(action),
        "youtube" => youtube::describe_invocation(action),
        _ => Err(SkillError::UnknownSkill(skill.to_owned())),
    }
}

/// Builds a pure HTTP request descriptor (or local-only JSON result) for `(skill, action)`.
pub fn build_execution(
    skill: &str,
    action: &str,
    args: &BTreeMap<String, String>,
    cookies: &[SkillCookie],
) -> Result<SkillExecutionPlan, SkillError> {
    let key = skill.trim().to_ascii_lowercase();
    match key.as_str() {
        "google-accounts" | "gmail" | "google-docs" | "google-sheets" => {
            google::build_execution(&key, action, args, cookies)
        }
        "slack" => slack::build_execution(action, args, cookies),
        "notion" => notion::build_execution(action, args, cookies),
        "youtube" => youtube::build_execution(action, args, cookies),
        _ => Err(SkillError::UnknownSkill(skill.to_owned())),
    }
}

/// Normalizes an upstream HTTP response into compact structured JSON for `(skill, action)`.
pub fn parse_response(
    skill: &str,
    action: &str,
    args: &BTreeMap<String, String>,
    response: &SkillHttpResponse,
) -> Result<Value, SkillError> {
    let key = skill.trim().to_ascii_lowercase();
    match key.as_str() {
        "google-accounts" | "gmail" | "google-docs" | "google-sheets" => {
            google::parse_response(&key, action, args, response)
        }
        "slack" => slack::parse_response(action, response),
        "notion" => notion::parse_response(action, args, response),
        "youtube" => youtube::parse_response(action, args, response),
        _ => Err(SkillError::UnknownSkill(skill.to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::skills::CookieHeader;

    #[test]
    fn catalog_contains_all_seven_builtin_skills_with_docs() {
        let skills = list_skills();
        let names: Vec<&str> = skills.iter().map(|s| s.name).collect();
        assert_eq!(
            names,
            vec![
                "google-accounts",
                "gmail",
                "google-docs",
                "google-sheets",
                "slack",
                "notion",
                "youtube",
            ]
        );
        for spec in &skills {
            assert!(!spec.actions.is_empty(), "{} has actions", spec.name);
            let md = show_skill_markdown(spec.name).unwrap();
            assert!(md.starts_with(&format!("# {}", spec.name)), "{md}");
        }
        assert!(matches!(
            show_skill_markdown("unknown-skill"),
            Err(SkillError::UnknownSkill(_))
        ));
    }

    #[test]
    fn catalog_cookie_headers_never_leak_across_skill_origins() {
        let mixed_cookies = vec![
            SkillCookie::new("SID", "google-secret", ".google.com"),
            SkillCookie::new("token_v2", "notion-secret", ".notion.so"),
            SkillCookie::new("d", "slack-secret", ".slack.com"),
        ];

        // Google Docs request must ONLY carry Google cookies, never Notion or Slack cookies.
        let mut docs_args = BTreeMap::new();
        docs_args.insert("url".into(), "1AbCdEfGhIjKlMnOpQrStUvWxYz".into());
        let SkillExecutionPlan::Http(docs_req) =
            build_execution("google-docs", "read", &docs_args, &mixed_cookies).unwrap()
        else {
            panic!("expected HTTP");
        };
        let allowed: Vec<&str> = docs_req
            .allowed_cookie_domains
            .iter()
            .map(String::as_str)
            .collect();
        let header = CookieHeader::build_for_url(&docs_req.url, &allowed, &mixed_cookies).unwrap();
        assert!(header.has_cookie("SID"));
        assert!(!header.has_cookie("token_v2"));
        assert!(!header.has_cookie("d"));

        // Notion request must ONLY carry Notion cookies.
        let SkillExecutionPlan::Http(notion_req) =
            build_execution("notion", "loadUserContent", &BTreeMap::new(), &mixed_cookies).unwrap()
        else {
            panic!("expected HTTP");
        };
        let notion_allowed: Vec<&str> = notion_req
            .allowed_cookie_domains
            .iter()
            .map(String::as_str)
            .collect();
        let notion_header =
            CookieHeader::build_for_url(&notion_req.url, &notion_allowed, &mixed_cookies).unwrap();
        assert!(notion_header.has_cookie("token_v2"));
        assert!(!notion_header.has_cookie("SID"));
        assert!(!notion_header.has_cookie("d"));
    }
}
