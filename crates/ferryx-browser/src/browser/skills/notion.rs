//! Notion v3 internal API skill (`loadUserContent`, `search`, `loadPageChunk`) authenticated
//! with the browser's `token_v2` cookie on `https://www.notion.so`.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use super::{
    check_http_ok, get_arg, parse_usize_arg, HttpMethod, SkillActionSpec, SkillArgSpec,
    SkillCookie, SkillError, SkillExecutionPlan, SkillHttpRequest, SkillHttpResponse,
    SkillInvocationMeta, SkillSpec,
};

const NOTION_ORIGIN: &str = "https://www.notion.so";
const NOTION_API_BASE: &str = "https://www.notion.so/api/v3";

fn format_uuid_from_hex32(hex: &str) -> Option<String> {
    if hex.len() != 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let lower = hex.to_ascii_lowercase();
    Some(format!(
        "{}-{}-{}-{}-{}",
        &lower[0..8],
        &lower[8..12],
        &lower[12..16],
        &lower[16..20],
        &lower[20..32]
    ))
}

fn extract_hex32_from_segment(segment: &str) -> Option<String> {
    let stripped: String = segment.chars().filter(|c| *c != '-').collect();
    if stripped.len() >= 32 {
        let tail = &stripped[stripped.len() - 32..];
        if let Some(uuid) = format_uuid_from_hex32(tail) {
            return Some(uuid);
        }
    }
    None
}

/// Parses a Notion page URL, 32-hex ID, or canonical UUID into a lowercase hyphenated UUID.
pub fn parse_notion_page_id(input: &str) -> Result<String, SkillError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(SkillError::InvalidArgument(
            "Notion page ID or URL cannot be empty".into(),
        ));
    }
    if !trimmed.contains("://") {
        let cleaned = trimmed.replace('-', "");
        return format_uuid_from_hex32(&cleaned).ok_or_else(|| {
            SkillError::InvalidArgument(format!("invalid Notion page ID `{trimmed}`"))
        });
    }

    let parsed = url::Url::parse(trimmed).map_err(|e| SkillError::InvalidUrl(e.to_string()))?;
    let host = parsed
        .host_str()
        .map(super::normalize_host)
        .unwrap_or_default();
    if !super::is_domain_allowed(&host, &["notion.so", "notion.site"]) {
        return Err(SkillError::InvalidUrl(format!(
            "expected notion.so or notion.site URL, got `{host}`"
        )));
    }

    // Peek query parameter `?p=<32hex>` (database peek views) first.
    if let Some((_, peek_id)) = parsed.query_pairs().find(|(k, _)| k == "p") {
        if let Some(uuid) = extract_hex32_from_segment(&peek_id) {
            return Ok(uuid);
        }
    }

    if let Some(segments) = parsed.path_segments() {
        for seg in segments.rev() {
            if let Some(uuid) = extract_hex32_from_segment(seg) {
                return Ok(uuid);
            }
        }
    }

    Err(SkillError::InvalidUrl(
        "could not extract 32-hex Notion page ID from URL".into(),
    ))
}

fn has_token_v2(cookies: &[SkillCookie]) -> bool {
    cookies.iter().any(|c| {
        c.name == "token_v2"
            && !c.value.is_empty()
            && super::is_domain_allowed(&c.domain, &["notion.so"])
    })
}

/// Flattens Notion's rich-text array (`[["Hello"], ["world", [["b"]]]]`) to plain text.
pub fn flatten_rich_text(value: Option<&Value>) -> String {
    let Some(chunks) = value.and_then(Value::as_array) else {
        return String::new();
    };
    let mut out = String::new();
    for chunk in chunks {
        if let Some(text) = chunk
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(Value::as_str)
        {
            out.push_str(text);
        }
    }
    out
}

pub fn spec() -> SkillSpec {
    SkillSpec {
        name: "notion",
        title: "Notion v3 Internal API",
        summary: "Inspect workspaces (`loadUserContent`), search pages (`search`), and read page blocks (`loadPageChunk`) via `token_v2` cookie.",
        required_origin: NOTION_ORIGIN,
        allowed_domains: vec!["www.notion.so", "notion.so"],
        requires_cookies: true,
        actions: vec![
            SkillActionSpec {
                name: "loadUserContent",
                summary: "List signed-in Notion users and workspaces (aliases: `me`, `spaces`).",
                requires_cookies: true,
                args: vec![],
            },
            SkillActionSpec {
                name: "search",
                summary: "Search blocks and pages inside a Notion workspace.",
                requires_cookies: true,
                args: vec![
                    SkillArgSpec {
                        name: "query",
                        required: true,
                        description: "Search query string.",
                    },
                    SkillArgSpec {
                        name: "space_id",
                        required: true,
                        description: "Workspace UUID from `loadUserContent`.",
                    },
                    SkillArgSpec {
                        name: "limit",
                        required: false,
                        description: "Maximum hits (default 20, max 100).",
                    },
                ],
            },
            SkillActionSpec {
                name: "loadPageChunk",
                summary: "Read a Notion page's title and text blocks as Markdown (aliases: `page`, `read`).",
                requires_cookies: true,
                args: vec![
                    SkillArgSpec {
                        name: "page_id",
                        required: true,
                        description: "Notion page URL, 32-hex ID, or UUID (alias: `url`).",
                    },
                    SkillArgSpec {
                        name: "limit",
                        required: false,
                        description: "Block chunk limit (default 100, max 300).",
                    },
                ],
            },
        ],
        doc_markdown: "# notion\n\n\
Read Notion workspaces, search pages, and extract structured page text using the `token_v2` cookie from a signed-in Notion tab.\n\n\
## Actions\n\
- `loadUserContent`: `ferryx-cli browser skills run notion loadUserContent`\n\
- `search`: `ferryx-cli browser skills run notion search --arg space_id=<uuid> --arg query=\"roadmap\"`\n\
- `loadPageChunk`: `ferryx-cli browser skills run notion loadPageChunk --arg page_id=\"https://www.notion.so/...\"`\n",
    }
}

fn canonical_action(action: &str) -> Option<&'static str> {
    match action {
        "loadUserContent" | "me" | "spaces" => Some("loadUserContent"),
        "search" => Some("search"),
        "loadPageChunk" | "page" | "read" => Some("loadPageChunk"),
        _ => None,
    }
}

pub fn describe_invocation(action: &str) -> Result<SkillInvocationMeta, SkillError> {
    let canonical = canonical_action(action).ok_or_else(|| SkillError::UnknownAction {
        skill: "notion".into(),
        action: action.to_owned(),
    })?;
    Ok(SkillInvocationMeta {
        skill: "notion".into(),
        action: canonical.to_owned(),
        required_origin: NOTION_ORIGIN.to_owned(),
        allowed_cookie_domains: vec!["www.notion.so".into(), "notion.so".into()],
        requires_cookies: true,
    })
}

pub fn build_execution(
    action: &str,
    args: &BTreeMap<String, String>,
    cookies: &[SkillCookie],
) -> Result<SkillExecutionPlan, SkillError> {
    let canonical = canonical_action(action).ok_or_else(|| SkillError::UnknownAction {
        skill: "notion".into(),
        action: action.to_owned(),
    })?;
    if !has_token_v2(cookies) {
        return Err(SkillError::MissingAuth(
            "missing Notion `token_v2` cookie for `https://www.notion.so`".into(),
        ));
    }

    let headers = vec![
        ("Accept".into(), "application/json".into()),
        ("Content-Type".into(), "application/json".into()),
        ("Origin".into(), NOTION_ORIGIN.into()),
    ];

    let (endpoint, body) = match canonical {
        "loadUserContent" => ("loadUserContent", json!({})),
        "search" => {
            let query =
                get_arg(args, &["query", "q"]).ok_or(SkillError::MissingArgument("query"))?;
            let raw_space = get_arg(args, &["space_id", "spaceId"])
                .ok_or(SkillError::MissingArgument("space_id"))?;
            let space_id = parse_notion_page_id(raw_space)?;
            let limit = parse_usize_arg(args, "limit", 20, 1, 100)?;
            (
                "search",
                json!({
                    "type": "BlocksInSpace",
                    "query": query,
                    "spaceId": space_id,
                    "limit": limit,
                    "filters": {
                        "isDeletedOnly": false,
                        "excludeTemplates": false,
                        "isNavigableOnly": false,
                        "requireEditPermissions": false,
                        "ancestors": [],
                        "createdBy": [],
                        "editedBy": [],
                        "lastEditedTime": {},
                        "createdTime": {},
                    },
                    "sort": { "field": "relevance" },
                    "source": "quick_find",
                }),
            )
        }
        "loadPageChunk" => {
            let raw_page = get_arg(args, &["page_id", "pageId", "url", "id"])
                .ok_or(SkillError::MissingArgument("page_id"))?;
            let page_id = parse_notion_page_id(raw_page)?;
            let limit = parse_usize_arg(args, "limit", 100, 1, 300)?;
            (
                "loadPageChunk",
                json!({
                    "pageId": page_id,
                    "limit": limit,
                    "cursor": { "stack": [] },
                    "chunkNumber": 0,
                    "verticalColumns": false,
                }),
            )
        }
        _ => unreachable!(),
    };

    Ok(SkillExecutionPlan::Http(SkillHttpRequest {
        method: HttpMethod::Post,
        url: format!("{NOTION_API_BASE}/{endpoint}"),
        required_origin: NOTION_ORIGIN.to_owned(),
        allowed_cookie_domains: vec!["www.notion.so".into(), "notion.so".into()],
        headers,
        body: Some(body.to_string()),
        requires_cookies: true,
    }))
}

pub fn parse_response(
    action: &str,
    args: &BTreeMap<String, String>,
    resp: &SkillHttpResponse,
) -> Result<Value, SkillError> {
    check_http_ok(resp, "notion")?;
    let canonical = canonical_action(action).ok_or_else(|| SkillError::UnknownAction {
        skill: "notion".into(),
        action: action.to_owned(),
    })?;
    let raw: Value = serde_json::from_str(&resp.body)
        .map_err(|e| SkillError::ParseError(format!("invalid Notion JSON response: {e}")))?;

    match canonical {
        "loadUserContent" => {
            let users: Vec<Value> = raw
                .pointer("/recordMap/notion_user")
                .and_then(Value::as_object)
                .map(|map| {
                    map.iter()
                        .map(|(id, entry)| {
                            let v = entry.get("value").unwrap_or(entry);
                            json!({
                                "id": id,
                                "email": v.get("email"),
                                "name": v.get("name"),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            let spaces: Vec<Value> = raw
                .pointer("/recordMap/space")
                .and_then(Value::as_object)
                .map(|map| {
                    map.iter()
                        .map(|(id, entry)| {
                            let v = entry.get("value").unwrap_or(entry);
                            json!({
                                "id": id,
                                "name": v.get("name"),
                                "domain": v.get("domain"),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Ok(json!({
                "users": users,
                "spaces": spaces,
            }))
        }
        "search" => {
            let blocks = raw.pointer("/recordMap/block").and_then(Value::as_object);
            let results: Vec<Value> = raw
                .get("results")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|hit| {
                            let id = hit.get("id").and_then(Value::as_str).unwrap_or("");
                            let title = blocks
                                .and_then(|map| map.get(id))
                                .and_then(|b| b.pointer("/value/properties/title"))
                                .map(|t| flatten_rich_text(Some(t)))
                                .filter(|s| !s.is_empty())
                                .or_else(|| {
                                    hit.pointer("/highlight/pathText")
                                        .and_then(Value::as_str)
                                        .map(str::to_owned)
                                })
                                .unwrap_or_default();
                            let highlight = hit
                                .pointer("/highlight/text")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let compact_id = id.replace('-', "");
                            json!({
                                "id": id,
                                "title": title,
                                "highlight": highlight,
                                "score": hit.get("score"),
                                "url": format!("https://www.notion.so/{compact_id}"),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Ok(json!({
                "total": raw.get("total").and_then(Value::as_u64).unwrap_or(results.len() as u64),
                "results": results,
            }))
        }
        "loadPageChunk" => {
            let requested_id = get_arg(args, &["page_id", "pageId", "url", "id"])
                .and_then(|raw_id| parse_notion_page_id(raw_id).ok());
            let Some(blocks_map) = raw.pointer("/recordMap/block").and_then(Value::as_object)
            else {
                return Err(SkillError::ParseError(
                    "Notion loadPageChunk response missing recordMap.block".into(),
                ));
            };

            let root_id = requested_id
                .filter(|id| blocks_map.contains_key(id))
                .or_else(|| {
                    blocks_map
                        .iter()
                        .find(|(_, b)| {
                            b.pointer("/value/type").and_then(Value::as_str) == Some("page")
                        })
                        .map(|(id, _)| id.clone())
                })
                .or_else(|| blocks_map.keys().next().cloned())
                .unwrap_or_default();

            let root_block = blocks_map.get(&root_id).and_then(|b| b.get("value"));
            let page_title = root_block
                .and_then(|v| v.pointer("/properties/title"))
                .map(|t| flatten_rich_text(Some(t)))
                .unwrap_or_default();

            let child_ids: Vec<&str> = root_block
                .and_then(|v| v.get("content"))
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();

            let mut markdown_lines = Vec::new();
            if !page_title.is_empty() {
                markdown_lines.push(format!("# {page_title}"));
            }
            let mut extracted_blocks = Vec::new();
            for child_id in child_ids {
                let Some(val) = blocks_map.get(child_id).and_then(|b| b.get("value")) else {
                    continue;
                };
                let block_type = val
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("text");
                let text = flatten_rich_text(val.pointer("/properties/title"));
                let md_line = match block_type {
                    "header" => format!("# {text}"),
                    "sub_header" => format!("## {text}"),
                    "sub_sub_header" => format!("### {text}"),
                    "bulleted_list" => format!("- {text}"),
                    "numbered_list" => format!("1. {text}"),
                    "to_do" => {
                        let checked = val
                            .pointer("/properties/checked/0/0")
                            .and_then(Value::as_str)
                            == Some("Yes");
                        if checked {
                            format!("- [x] {text}")
                        } else {
                            format!("- [ ] {text}")
                        }
                    }
                    "quote" | "callout" => format!("> {text}"),
                    "code" => format!("```\n{text}\n```"),
                    "divider" => "---".to_owned(),
                    _ => text.clone(),
                };
                if !md_line.trim().is_empty() {
                    markdown_lines.push(md_line);
                }
                extracted_blocks.push(json!({
                    "id": child_id,
                    "type": block_type,
                    "text": text,
                }));
            }

            Ok(json!({
                "pageId": root_id,
                "title": page_title,
                "blockCount": extracted_blocks.len(),
                "blocks": extracted_blocks,
                "markdown": markdown_lines.join("\n\n"),
            }))
        }
        _ => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_notion_urls_and_uuids() {
        let expected = "01234567-89ab-cdef-0123-456789abcdef";
        assert_eq!(parse_notion_page_id(expected).unwrap(), expected);
        assert_eq!(
            parse_notion_page_id("0123456789abcdef0123456789abcdef").unwrap(),
            expected
        );
        assert_eq!(
            parse_notion_page_id(
                "https://www.notion.so/myteam/Design-Doc-0123456789abcdef0123456789abcdef?pvs=4"
            )
            .unwrap(),
            expected
        );
        assert_eq!(
            parse_notion_page_id(
                "https://acme.notion.site/Roadmap?p=0123456789abcdef0123456789abcdef"
            )
            .unwrap(),
            expected
        );
        assert!(parse_notion_page_id("https://evil.example/0123456789abcdef0123456789abcdef").is_err());
    }

    #[test]
    fn notion_requires_token_v2_and_renders_page_chunk() {
        let mut args = BTreeMap::new();
        args.insert("page_id".into(), "0123456789abcdef0123456789abcdef".into());
        assert!(matches!(
            build_execution("loadPageChunk", &args, &[]),
            Err(SkillError::MissingAuth(_))
        ));

        let cookies = vec![SkillCookie::new("token_v2", "secret-v2", ".notion.so")];
        let plan = build_execution("loadPageChunk", &args, &cookies).unwrap();
        let SkillExecutionPlan::Http(req) = plan else {
            panic!("expected HTTP");
        };
        assert_eq!(req.url, "https://www.notion.so/api/v3/loadPageChunk");
        assert!(req.body.as_deref().unwrap().contains("01234567-89ab-cdef-0123-456789abcdef"));

        let resp = SkillHttpResponse {
            status: 200,
            content_type: Some("application/json".into()),
            body: json!({
                "recordMap": {
                    "block": {
                        "01234567-89ab-cdef-0123-456789abcdef": {
                            "value": {
                                "type": "page",
                                "properties": { "title": [["Q4 Plan"]] },
                                "content": ["b1", "b2"]
                            }
                        },
                        "b1": {
                            "value": {
                                "type": "sub_header",
                                "properties": { "title": [["Goals"]] }
                            }
                        },
                        "b2": {
                            "value": {
                                "type": "to_do",
                                "properties": {
                                    "title": [["Ship Parity"]],
                                    "checked": [["Yes"]]
                                }
                            }
                        }
                    }
                }
            })
            .to_string(),
        };
        let parsed = parse_response("loadPageChunk", &args, &resp).unwrap();
        assert_eq!(parsed["title"], "Q4 Plan");
        assert_eq!(parsed["blockCount"], 2);
        let md = parsed["markdown"].as_str().unwrap();
        assert!(md.contains("# Q4 Plan"));
        assert!(md.contains("## Goals"));
        assert!(md.contains("- [x] Ship Parity"));
    }
}
