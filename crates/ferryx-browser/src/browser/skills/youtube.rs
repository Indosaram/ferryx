//! YouTube skill: video URL/ID parser, oEmbed/watch metadata, timedtext/Innertube transcript
//! extraction, and YouTube search parsing.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use super::{
    check_http_ok, decode_html_entities, extract_balanced_json_object, form_encode_pairs, get_arg,
    parse_usize_arg, HttpMethod, SkillActionSpec, SkillArgSpec, SkillCookie, SkillError,
    SkillExecutionPlan, SkillHttpRequest, SkillHttpResponse, SkillInvocationMeta, SkillSpec,
};

const YOUTUBE_ORIGIN: &str = "https://www.youtube.com";

fn is_valid_video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// Parses a YouTube URL (`watch`, `youtu.be`, `shorts`, `embed`, `live`) or raw 11-char video ID.
pub fn parse_youtube_video_id(input: &str) -> Result<String, SkillError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(SkillError::InvalidArgument(
            "YouTube video URL or ID cannot be empty".into(),
        ));
    }
    if !trimmed.contains("://") {
        if is_valid_video_id(trimmed) {
            return Ok(trimmed.to_owned());
        }
        return Err(SkillError::InvalidArgument(format!(
            "invalid YouTube video ID `{trimmed}`"
        )));
    }

    let parsed = url::Url::parse(trimmed).map_err(|e| SkillError::InvalidUrl(e.to_string()))?;
    let host = parsed
        .host_str()
        .map(super::normalize_host)
        .unwrap_or_default();

    let candidate = if host == "youtu.be" {
        parsed
            .path_segments()
            .and_then(|mut segs| segs.next())
            .map(str::to_owned)
    } else if super::is_domain_allowed(&host, &["youtube.com", "youtube-nocookie.com"]) {
        if let Some((_, v)) = parsed.query_pairs().find(|(k, _)| k == "v") {
            Some(v.into_owned())
        } else {
            let segs: Vec<&str> = parsed
                .path_segments()
                .map(|s| s.filter(|p| !p.is_empty()).collect())
                .unwrap_or_default();
            match segs.as_slice() {
                ["shorts" | "embed" | "live" | "v", id, ..] => Some((*id).to_owned()),
                _ => None,
            }
        }
    } else {
        return Err(SkillError::InvalidUrl(format!(
            "expected youtube.com or youtu.be URL, got `{host}`"
        )));
    };

    candidate
        .filter(|id| is_valid_video_id(id))
        .ok_or_else(|| {
            SkillError::InvalidUrl("could not extract 11-character YouTube video ID".into())
        })
}

fn validate_caption_url(raw: &str) -> Result<String, SkillError> {
    let parsed = url::Url::parse(raw.trim()).map_err(|e| SkillError::InvalidUrl(e.to_string()))?;
    if parsed.scheme() != "https" {
        return Err(SkillError::InvalidUrl(
            "caption_url must use https".into(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(SkillError::InvalidUrl(
            "caption_url must not contain userinfo".into(),
        ));
    }
    if parsed.port().is_some() {
        return Err(SkillError::InvalidUrl(
            "caption_url must use the default HTTPS port".into(),
        ));
    }
    let host = parsed
        .host_str()
        .map(super::normalize_host)
        .unwrap_or_default();
    if !super::is_domain_allowed(&host, &["youtube.com", "googlevideo.com"]) {
        return Err(SkillError::InvalidUrl(format!(
            "caption_url host `{host}` is not a YouTube caption domain"
        )));
    }
    Ok(parsed.to_string())
}

/// Parses YouTube timedtext transcript in either `json3` format or XML `<text start="..." dur="...">`.
pub fn parse_transcript_response(body: &str) -> Result<Value, SkillError> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Ok(json!({
            "segmentCount": 0,
            "segments": [],
            "fullText": "",
        }));
    }

    let mut segments: Vec<Value> = Vec::new();
    let mut text_parts: Vec<String> = Vec::new();

    if trimmed.starts_with('{') {
        let parsed: Value = serde_json::from_str(trimmed)
            .map_err(|e| SkillError::ParseError(format!("invalid json3 transcript: {e}")))?;
        if let Some(events) = parsed.get("events").and_then(Value::as_array) {
            for ev in events {
                let Some(segs) = ev.get("segs").and_then(Value::as_array) else {
                    continue;
                };
                let mut text = String::new();
                for s in segs {
                    if let Some(utf8) = s.get("utf8").and_then(Value::as_str) {
                        text.push_str(utf8);
                    }
                }
                let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
                if collapsed.is_empty() {
                    continue;
                }
                let start_sec = ev
                    .get("tStartMs")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0)
                    / 1000.0;
                let duration_sec = ev
                    .get("dDurationMs")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0)
                    / 1000.0;
                text_parts.push(collapsed.clone());
                segments.push(json!({
                    "startSec": start_sec,
                    "durationSec": duration_sec,
                    "text": collapsed,
                }));
            }
        }
    } else if trimmed.contains("<text") {
        let mut rest = trimmed;
        while let Some(pos) = rest.find("<text") {
            let after = &rest[pos + "<text".len()..];
            let Some(gt) = after.find('>') else {
                break;
            };
            let attrs = &after[..gt];
            let body_start = &after[gt + 1..];
            let Some(close) = body_start.find("</text>") else {
                break;
            };
            let raw_text = &body_start[..close];
            rest = &body_start[close + "</text>".len()..];

            let start_sec = extract_attr_f64(attrs, "start").unwrap_or(0.0);
            let duration_sec = extract_attr_f64(attrs, "dur").unwrap_or(0.0);
            let decoded = decode_html_entities(raw_text);
            let collapsed: String = decoded.split_whitespace().collect::<Vec<_>>().join(" ");
            if collapsed.is_empty() {
                continue;
            }
            text_parts.push(collapsed.clone());
            segments.push(json!({
                "startSec": start_sec,
                "durationSec": duration_sec,
                "text": collapsed,
            }));
        }
    } else {
        return Err(SkillError::ParseError(
            "unrecognized YouTube transcript payload (expected json3 or timedtext XML)".into(),
        ));
    }

    Ok(json!({
        "segmentCount": segments.len(),
        "segments": segments,
        "fullText": text_parts.join(" "),
    }))
}

fn extract_attr_f64(attrs: &str, name: &str) -> Option<f64> {
    let needle = format!("{name}=\"");
    let idx = attrs.find(&needle)?;
    let after = &attrs[idx + needle.len()..];
    let end = after.find('"')?;
    after[..end].parse::<f64>().ok()
}

/// Parses `ytInitialPlayerResponse` embedded in a YouTube watch page (or direct Innertube player JSON).
pub fn parse_watch_player_response(body: &str) -> Result<Value, SkillError> {
    let json_text = if body.trim_start().starts_with('{') {
        body.trim().to_owned()
    } else {
        extract_balanced_json_object(body, "ytInitialPlayerResponse =")
            .or_else(|| extract_balanced_json_object(body, "ytInitialPlayerResponse="))
            .ok_or_else(|| {
                SkillError::ParseError(
                    "could not locate ytInitialPlayerResponse JSON in watch page".into(),
                )
            })?
    };
    let parsed: Value = serde_json::from_str(&json_text)
        .map_err(|e| SkillError::ParseError(format!("invalid player JSON: {e}")))?;
    let details = parsed.get("videoDetails").unwrap_or(&Value::Null);
    let caption_tracks: Vec<Value> = parsed
        .pointer("/captions/playerCaptionsTracklistRenderer/captionTracks")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|t| {
                    let name = t
                        .pointer("/name/simpleText")
                        .and_then(Value::as_str)
                        .or_else(|| {
                            t.pointer("/name/runs/0/text")
                                .and_then(Value::as_str)
                        })
                        .unwrap_or("");
                    json!({
                        "languageCode": t.get("languageCode"),
                        "name": name,
                        "kind": t.get("kind"),
                        "baseUrl": t.get("baseUrl"),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    Ok(json!({
        "videoId": details.get("videoId"),
        "title": details.get("title"),
        "author": details.get("author"),
        "channelId": details.get("channelId"),
        "lengthSeconds": details.get("lengthSeconds"),
        "viewCount": details.get("viewCount"),
        "shortDescription": details.get("shortDescription"),
        "captionTracks": caption_tracks,
    }))
}

fn collect_video_renderers(node: &Value, out: &mut Vec<Value>, limit: usize) {
    if out.len() >= limit {
        return;
    }
    match node {
        Value::Object(map) => {
            if let Some(vr) = map.get("videoRenderer").and_then(Value::as_object) {
                if let Some(video_id) = vr.get("videoId").and_then(Value::as_str) {
                    let title = vr
                        .get("title")
                        .and_then(|t| {
                            t.get("simpleText").and_then(Value::as_str).or_else(|| {
                                t.pointer("/runs/0/text").and_then(Value::as_str)
                            })
                        })
                        .unwrap_or("");
                    let channel = vr
                        .get("ownerText")
                        .and_then(|t| t.pointer("/runs/0/text").and_then(Value::as_str))
                        .unwrap_or("");
                    let duration = vr
                        .get("lengthText")
                        .and_then(|t| t.get("simpleText").and_then(Value::as_str))
                        .unwrap_or("");
                    let views = vr
                        .get("viewCountText")
                        .and_then(|t| t.get("simpleText").and_then(Value::as_str))
                        .unwrap_or("");
                    let published = vr
                        .get("publishedTimeText")
                        .and_then(|t| t.get("simpleText").and_then(Value::as_str))
                        .unwrap_or("");
                    out.push(json!({
                        "videoId": video_id,
                        "url": format!("https://www.youtube.com/watch?v={video_id}"),
                        "title": title,
                        "channel": channel,
                        "duration": duration,
                        "views": views,
                        "published": published,
                    }));
                    return;
                }
            }
            for child in map.values() {
                collect_video_renderers(child, out, limit);
                if out.len() >= limit {
                    return;
                }
            }
        }
        Value::Array(items) => {
            for child in items {
                collect_video_renderers(child, out, limit);
                if out.len() >= limit {
                    return;
                }
            }
        }
        _ => {}
    }
}

/// Parses YouTube search results from `ytInitialData` embedded in `/results?search_query=...`.
pub fn parse_search_results(body: &str, query: &str, limit: usize) -> Result<Value, SkillError> {
    let json_text = if body.trim_start().starts_with('{') {
        body.trim().to_owned()
    } else {
        extract_balanced_json_object(body, "ytInitialData =")
            .or_else(|| extract_balanced_json_object(body, "ytInitialData="))
            .ok_or_else(|| {
                SkillError::ParseError(
                    "could not locate ytInitialData JSON in YouTube search page".into(),
                )
            })?
    };
    let parsed: Value = serde_json::from_str(&json_text)
        .map_err(|e| SkillError::ParseError(format!("invalid ytInitialData JSON: {e}")))?;
    let mut results = Vec::new();
    collect_video_renderers(&parsed, &mut results, limit);
    Ok(json!({
        "query": query,
        "count": results.len(),
        "results": results,
    }))
}

pub fn spec() -> SkillSpec {
    SkillSpec {
        name: "youtube",
        title: "YouTube",
        summary: "Fetch video oEmbed/watch metadata, extract timedtext/Innertube transcripts, and search YouTube videos.",
        required_origin: YOUTUBE_ORIGIN,
        allowed_domains: vec!["www.youtube.com", "youtube.com", "googlevideo.com"],
        requires_cookies: false,
        actions: vec![
            SkillActionSpec {
                name: "metadata",
                summary: "Fetch lightweight oEmbed title, author, and thumbnail metadata.",
                requires_cookies: false,
                args: vec![SkillArgSpec {
                    name: "url",
                    required: true,
                    description: "YouTube video URL or 11-char video ID (alias: `video_id`).",
                }],
            },
            SkillActionSpec {
                name: "watch",
                summary: "Extract full video details and available caption track URLs from the watch page.",
                requires_cookies: false,
                args: vec![SkillArgSpec {
                    name: "url",
                    required: true,
                    description: "YouTube video URL or 11-char video ID (alias: `video_id`).",
                }],
            },
            SkillActionSpec {
                name: "transcript",
                summary: "Fetch and normalize timedtext transcript segments and full text.",
                requires_cookies: false,
                args: vec![
                    SkillArgSpec {
                        name: "url",
                        required: false,
                        description: "YouTube video URL or 11-char video ID (alias: `video_id`).",
                    },
                    SkillArgSpec {
                        name: "lang",
                        required: false,
                        description: "Caption language code (default `en`).",
                    },
                    SkillArgSpec {
                        name: "caption_url",
                        required: false,
                        description: "Explicit caption track `baseUrl` returned by `watch`.",
                    },
                ],
            },
            SkillActionSpec {
                name: "search",
                summary: "Search YouTube videos and extract structured results.",
                requires_cookies: false,
                args: vec![
                    SkillArgSpec {
                        name: "query",
                        required: true,
                        description: "Search keywords.",
                    },
                    SkillArgSpec {
                        name: "limit",
                        required: false,
                        description: "Maximum results (default 10, max 50).",
                    },
                ],
            },
        ],
        doc_markdown: "# youtube\n\n\
Fetch YouTube video metadata, caption tracks, transcripts, and search results without opening a browser tab.\n\n\
## Actions\n\
- `metadata`: `ferryx-cli browser skills run youtube metadata --arg url=\"https://youtu.be/dQw4w9WgXcQ\"`\n\
- `watch`: `ferryx-cli browser skills run youtube watch --arg video_id=dQw4w9WgXcQ`\n\
- `transcript`: `ferryx-cli browser skills run youtube transcript --arg video_id=dQw4w9WgXcQ [--arg lang=en]`\n\
- `search`: `ferryx-cli browser skills run youtube search --arg query=\"rust async\" [--arg limit=10]`\n",
    }
}

pub fn describe_invocation(action: &str) -> Result<SkillInvocationMeta, SkillError> {
    if !matches!(action, "metadata" | "watch" | "transcript" | "search") {
        return Err(SkillError::UnknownAction {
            skill: "youtube".into(),
            action: action.to_owned(),
        });
    }
    Ok(SkillInvocationMeta {
        skill: "youtube".into(),
        action: action.to_owned(),
        required_origin: YOUTUBE_ORIGIN.to_owned(),
        allowed_cookie_domains: vec![
            "www.youtube.com".into(),
            "youtube.com".into(),
            "googlevideo.com".into(),
        ],
        requires_cookies: false,
    })
}

pub fn build_execution(
    action: &str,
    args: &BTreeMap<String, String>,
    _cookies: &[SkillCookie],
) -> Result<SkillExecutionPlan, SkillError> {
    let allowed = vec![
        "www.youtube.com".into(),
        "youtube.com".into(),
        "googlevideo.com".into(),
    ];
    let req = match action {
        "metadata" => {
            let raw = get_arg(args, &["url", "video_id", "videoId", "id"])
                .ok_or(SkillError::MissingArgument("url"))?;
            let video_id = parse_youtube_video_id(raw)?;
            let watch_url = format!("https://www.youtube.com/watch?v={video_id}");
            let qs = form_encode_pairs(&[("url", &watch_url), ("format", "json")]);
            SkillHttpRequest {
                method: HttpMethod::Get,
                url: format!("https://www.youtube.com/oembed?{qs}"),
                required_origin: YOUTUBE_ORIGIN.to_owned(),
                allowed_cookie_domains: allowed,
                headers: vec![("Accept".into(), "application/json".into())],
                body: None,
                requires_cookies: false,
            }
        }
        "watch" => {
            let raw = get_arg(args, &["url", "video_id", "videoId", "id"])
                .ok_or(SkillError::MissingArgument("url"))?;
            let video_id = parse_youtube_video_id(raw)?;
            let qs = form_encode_pairs(&[("v", &video_id), ("hl", "en")]);
            SkillHttpRequest {
                method: HttpMethod::Get,
                url: format!("https://www.youtube.com/watch?{qs}"),
                required_origin: YOUTUBE_ORIGIN.to_owned(),
                allowed_cookie_domains: allowed,
                headers: vec![
                    ("Accept".into(), "text/html".into()),
                    ("Accept-Language".into(), "en-US,en;q=0.9".into()),
                ],
                body: None,
                requires_cookies: false,
            }
        }
        "transcript" => {
            let url = if let Some(caption_url) = get_arg(args, &["caption_url", "captionUrl"]) {
                validate_caption_url(caption_url)?
            } else {
                let raw = get_arg(args, &["url", "video_id", "videoId", "id"])
                    .ok_or(SkillError::MissingArgument("url"))?;
                let video_id = parse_youtube_video_id(raw)?;
                let lang = get_arg(args, &["lang"]).unwrap_or("en");
                let qs = form_encode_pairs(&[("v", &video_id), ("lang", lang), ("fmt", "json3")]);
                format!("https://www.youtube.com/api/timedtext?{qs}")
            };
            SkillHttpRequest {
                method: HttpMethod::Get,
                url,
                required_origin: YOUTUBE_ORIGIN.to_owned(),
                allowed_cookie_domains: allowed,
                headers: vec![("Accept".into(), "application/json, text/xml".into())],
                body: None,
                requires_cookies: false,
            }
        }
        "search" => {
            let query =
                get_arg(args, &["query", "q"]).ok_or(SkillError::MissingArgument("query"))?;
            let qs = form_encode_pairs(&[("search_query", query), ("hl", "en")]);
            SkillHttpRequest {
                method: HttpMethod::Get,
                url: format!("https://www.youtube.com/results?{qs}"),
                required_origin: YOUTUBE_ORIGIN.to_owned(),
                allowed_cookie_domains: allowed,
                headers: vec![
                    ("Accept".into(), "text/html".into()),
                    ("Accept-Language".into(), "en-US,en;q=0.9".into()),
                ],
                body: None,
                requires_cookies: false,
            }
        }
        other => {
            return Err(SkillError::UnknownAction {
                skill: "youtube".into(),
                action: other.to_owned(),
            });
        }
    };
    Ok(SkillExecutionPlan::Http(req))
}

pub fn parse_response(
    action: &str,
    args: &BTreeMap<String, String>,
    resp: &SkillHttpResponse,
) -> Result<Value, SkillError> {
    check_http_ok(resp, "youtube")?;
    match action {
        "metadata" => {
            let raw: Value = serde_json::from_str(&resp.body)
                .map_err(|e| SkillError::ParseError(format!("invalid oEmbed JSON: {e}")))?;
            let video_id = get_arg(args, &["url", "video_id", "videoId", "id"])
                .and_then(|v| parse_youtube_video_id(v).ok());
            Ok(json!({
                "videoId": video_id,
                "url": video_id.as_ref().map(|id| format!("https://www.youtube.com/watch?v={id}")),
                "title": raw.get("title"),
                "authorName": raw.get("author_name"),
                "authorUrl": raw.get("author_url"),
                "thumbnailUrl": raw.get("thumbnail_url"),
                "providerName": raw.get("provider_name"),
            }))
        }
        "watch" => parse_watch_player_response(&resp.body),
        "transcript" => parse_transcript_response(&resp.body),
        "search" => {
            let query = get_arg(args, &["query", "q"]).unwrap_or("");
            let limit = parse_usize_arg(args, "limit", 10, 1, 50)?;
            parse_search_results(&resp.body, query, limit)
        }
        other => Err(SkillError::UnknownAction {
            skill: "youtube".into(),
            action: other.to_owned(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_youtube_url_shapes() {
        let id = "dQw4w9WgXcQ";
        for sample in [
            "dQw4w9WgXcQ",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=42s",
            "https://youtu.be/dQw4w9WgXcQ?si=abc",
            "https://www.youtube.com/shorts/dQw4w9WgXcQ",
            "https://www.youtube.com/embed/dQw4w9WgXcQ",
            "https://m.youtube.com/watch?v=dQw4w9WgXcQ",
        ] {
            assert_eq!(parse_youtube_video_id(sample).unwrap(), id, "{sample}");
        }
        assert!(parse_youtube_video_id("https://evil.example/watch?v=dQw4w9WgXcQ").is_err());
        assert!(parse_youtube_video_id("short").is_err());
    }

    #[test]
    fn parses_json3_and_xml_transcripts_and_watch_and_search() {
        let json3 = r#"{"events":[{"tStartMs":1500,"dDurationMs":2000,"segs":[{"utf8":"Hello "},{"utf8":"world"}]}]}"#;
        let parsed = parse_transcript_response(json3).unwrap();
        assert_eq!(parsed["segmentCount"], 1);
        assert_eq!(parsed["fullText"], "Hello world");
        assert_eq!(parsed["segments"][0]["startSec"], 1.5);

        let xml = r#"<transcript><text start="0.5" dur="3.0">Rust &amp; Tokio</text></transcript>"#;
        let parsed_xml = parse_transcript_response(xml).unwrap();
        assert_eq!(parsed_xml["fullText"], "Rust & Tokio");

        let watch_html = r#"<script>var ytInitialPlayerResponse = {"videoDetails":{"videoId":"dQw4w9WgXcQ","title":"Demo","author":"Channel","lengthSeconds":"120"},"captions":{"playerCaptionsTracklistRenderer":{"captionTracks":[{"languageCode":"en","name":{"simpleText":"English"},"baseUrl":"https://www.youtube.com/api/timedtext?v=dQw4w9WgXcQ&lang=en"}]}}};</script>"#;
        let watch = parse_watch_player_response(watch_html).unwrap();
        assert_eq!(watch["title"], "Demo");
        assert_eq!(watch["captionTracks"][0]["languageCode"], "en");

        let search_html = r#"<script>var ytInitialData = {"contents":{"a":[{"videoRenderer":{"videoId":"dQw4w9WgXcQ","title":{"runs":[{"text":"Async Rust"}]},"ownerText":{"runs":[{"text":"DevChan"}]},"lengthText":{"simpleText":"12:34"}}}]}};</script>"#;
        let search = parse_search_results(search_html, "rust", 5).unwrap();
        assert_eq!(search["count"], 1);
        assert_eq!(search["results"][0]["title"], "Async Rust");
        assert_eq!(search["results"][0]["channel"], "DevChan");
    }

    #[test]
    fn caption_url_rejects_userinfo_non_default_ports_and_non_https() {
        assert!(validate_caption_url("https://www.youtube.com/api/timedtext?v=abc").is_ok());
        assert!(validate_caption_url("https://www.youtube.com:443/api/timedtext?v=abc").is_ok());
        assert!(validate_caption_url("https://r1.googlevideo.com/timedtext").is_ok());

        for bad in [
            "http://www.youtube.com/api/timedtext",
            "https://user:pass@www.youtube.com/api/timedtext",
            "https://user@www.youtube.com/api/timedtext",
            "https://www.youtube.com:8443/api/timedtext",
            "https://r1.googlevideo.com:8080/timedtext",
            "https://evil.example/api/timedtext",
        ] {
            assert!(validate_caption_url(bad).is_err(), "{bad} must be rejected");
        }
    }
}
