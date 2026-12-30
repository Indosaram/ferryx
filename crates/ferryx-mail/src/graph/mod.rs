//! Microsoft 365 over Microsoft Graph, for accounts whose tenant has IMAP or SMTP AUTH
//! turned off. Messages are named by immutable ids, so a move keeps the id; each folder
//! resumes from its delta link.

pub mod access;
mod http;
mod outgoing;

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use base64::prelude::BASE64_STANDARD;
use base64::Engine as _;
use ferryx_mail_core::error::AppError;
use ferryx_mail_core::folder_normalize::FolderMetadata;
use ferryx_mail_core::imap_client::{
    BodyFetchWithMdn, ImapAttachmentMeta, ImapEnvelope, ImapSearchCriteria, UidFlagsSnapshot,
};
use ferryx_mail_core::mailbox::{
    store, Capabilities, ListRequest, MailProtocol, MailboxAuth, MailboxBackend, MailboxConfig,
    MessageFlag, MessageList, MessageRef, OutgoingMessage,
};
use serde::Deserialize;
use serde_json::{json, Value};

use http::{
    error_code, execute_with_retry, record_throttle, status_error, GraphRequest, GraphResponse,
    GraphTransport, Method, ReqwestGraph, TransportError, ATTEMPTS, MAX_WAIT,
};

const BASE: &str = "https://graph.microsoft.com/v1.0";
/// Message ids never change within a mailbox, so there is one epoch.
const EPOCH: u32 = 1;
const INBOX: &str = "INBOX";
/// How many pages of a first listing are stored at a time.
const FIRST_LISTING_PAGES: usize = 5;
/// Microsoft Graph `$batch` supports at most 20 sub-requests per HTTP call.
const BATCH_LIMIT: usize = 20;
const FOLDER_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const PREFER: &str = "IdType=\"ImmutableId\", odata.maxpagesize=100";
const SELECT: &str = "internetMessageId,subject,from,toRecipients,ccRecipients,receivedDateTime,isRead,isDraft,flag,hasAttachments";
/// PidTagInReplyToId.
const EXPAND: &str = "singleValueExtendedProperties($filter=id eq 'String 0x1042')";
const WELL_KNOWN: [(&str, &str); 6] = [
    ("inbox", "\\Inbox"),
    ("drafts", "\\Drafts"),
    ("sentitems", "\\Sent"),
    ("deleteditems", "\\Trash"),
    ("junkemail", "\\Junk"),
    ("archive", "\\Archive"),
];

struct CachedFolderIds {
    ids: HashMap<String, String>,
    cached_at: Instant,
}

static FOLDER_ID_CACHE: LazyLock<Mutex<HashMap<String, CachedFolderIds>>> =
    LazyLock::new(Default::default);

fn folder_id_cache() -> std::sync::MutexGuard<'static, HashMap<String, CachedFolderIds>> {
    FOLDER_ID_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Debug, Clone)]
pub(crate) struct BatchSubRequest {
    pub method: Method,
    pub url: String,
    pub body: Option<Value>,
}

#[derive(Deserialize)]
struct BatchResponse {
    #[serde(default)]
    responses: Vec<BatchSubResponse>,
}

#[derive(Deserialize)]
struct BatchSubResponse {
    id: String,
    status: u16,
    #[serde(default)]
    headers: HashMap<String, String>,
    #[serde(default)]
    body: Option<Value>,
}

#[derive(Deserialize)]
struct Page {
    #[serde(default)]
    value: Vec<Value>,
    #[serde(rename = "@odata.nextLink")]
    next: Option<String>,
    #[serde(rename = "@odata.deltaLink")]
    delta: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Folder {
    id: String,
    display_name: String,
    #[serde(default)]
    child_folder_count: u32,
}

enum DeltaRound {
    /// `link` is the delta link, or a `partial_state` when the round stopped early.
    Done {
        /// The latest entry of each id; `None` when it left the folder.
        changes: Vec<(String, Option<Value>)>,
        link: String,
    },
    /// The stored link is no longer accepted.
    Expired,
}

pub(crate) struct GraphBackend<T> {
    transport: T,
    token: String,
    mailbox: String,
    /// Folder path to Graph folder id, from the last listing.
    folder_ids: HashMap<String, String>,
}

pub(crate) fn from_config(config: &MailboxConfig) -> Result<Box<dyn MailboxBackend>, AppError> {
    let MailboxAuth::OAuth2 { access_token } = &config.auth else {
        return Err(AppError::Auth(
            "Microsoft Graph accounts sign in with Microsoft".into(),
        ));
    };
    Ok(Box::new(GraphBackend::new(
        ReqwestGraph::new()?,
        access_token.clone(),
        config.username.clone(),
    )))
}

/// Succeeds when `access_token` can open the mailbox through Graph.
pub(crate) fn verify_access(access_token: &str) -> Result<(), AppError> {
    GraphBackend::new(
        ReqwestGraph::new()?,
        access_token.to_string(),
        String::new(),
    )
    .connect()
}

fn url(segments: &[&str], query: &[(&str, &str)]) -> Result<String, AppError> {
    let invalid = || AppError::Internal("Microsoft Graph address".into());
    let mut url = reqwest::Url::parse(BASE).map_err(|_| invalid())?;
    url.path_segments_mut()
        .map_err(|()| invalid())?
        .extend(segments);
    if !query.is_empty() {
        url.query_pairs_mut().extend_pairs(query);
    }
    Ok(url.into())
}

/// A link Graph returned. The token is only ever sent to Graph itself.
fn graph_link(link: &str) -> Result<(), AppError> {
    link.strip_prefix(BASE)
        .filter(|rest| rest.starts_with('/'))
        .map(drop)
        .ok_or_else(|| AppError::Validation("Microsoft Graph returned a foreign link".into()))
}

fn parse<D: serde::de::DeserializeOwned>(response: &GraphResponse) -> Result<D, AppError> {
    Ok(serde_json::from_slice(&response.body)?)
}

fn transport_error(error: TransportError) -> AppError {
    match error {
        TransportError::NotSent(message) | TransportError::Uncertain(message) => {
            AppError::Network(format!("Microsoft Graph: {message}"))
        }
    }
}

fn remote_id(message: &MessageRef) -> Result<&str, AppError> {
    message
        .remote_id
        .as_deref()
        .ok_or_else(|| AppError::Validation("message has no Microsoft Graph id".into()))
}

fn text(value: &Value, pointer: &str) -> String {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn addresses(value: &Value, field: &str) -> Vec<String> {
    value[field]
        .as_array()
        .map(|list| {
            list.iter()
                .map(|entry| text(entry, "/emailAddress/address"))
                .filter(|address| !address.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn flags(value: &Value) -> Vec<String> {
    [
        ("Seen", value["isRead"].as_bool() == Some(true)),
        ("Flagged", text(value, "/flag/flagStatus") == "flagged"),
        ("Draft", value["isDraft"].as_bool() == Some(true)),
    ]
    .into_iter()
    .filter(|(_, set)| *set)
    .map(|(flag, _)| flag.to_string())
    .collect()
}

/// A delta entry for a changed message may carry only the changed properties.
fn is_complete(value: &Value) -> bool {
    value.get("receivedDateTime").is_some() && value.get("subject").is_some()
}

pub(crate) fn encode_segment(name: &str) -> String {
    name.replace('%', "%25").replace('/', "%2F")
}

pub(crate) fn split_path(path: &str) -> (Option<&str>, String) {
    let (parent, name) = match path.rsplit_once('/') {
        Some((parent, name)) => (Some(parent), name),
        None => (None, path),
    };
    (parent, name.replace("%2F", "/").replace("%25", "%"))
}

impl<T: GraphTransport> GraphBackend<T> {
    pub(crate) fn new(transport: T, token: String, mailbox: String) -> Self {
        Self {
            transport,
            token,
            mailbox,
            folder_ids: HashMap::new(),
        }
    }

    fn request(
        &self,
        method: Method,
        url: String,
        content_type: &str,
        body: Vec<u8>,
    ) -> Result<GraphResponse, TransportError> {
        let mut headers = vec![("Prefer", PREFER.to_string())];
        if !content_type.is_empty() {
            headers.push(("Content-Type", content_type.to_string()));
        }
        execute_with_retry(
            &self.transport,
            &self.mailbox,
            &GraphRequest {
                method,
                url,
                headers,
                body,
                authorize: true,
            },
            &self.token,
        )
    }

    /// A request whose failure statuses become errors.
    fn call(
        &self,
        method: Method,
        url: String,
        body: Option<&Value>,
    ) -> Result<GraphResponse, AppError> {
        let (content_type, body) = match body {
            Some(body) => ("application/json", serde_json::to_vec(body)?),
            None => ("", Vec::new()),
        };
        let response = self
            .request(method, url, content_type, body)
            .map_err(transport_error)?;
        match response.status {
            200..=299 => Ok(response),
            _ => Err(status_error(&response)),
        }
    }

    fn get(&self, url: String) -> Result<GraphResponse, AppError> {
        self.call(Method::Get, url, None)
    }

    /// `None` when the server no longer has the item.
    fn get_optional(&self, url: String) -> Result<Option<GraphResponse>, AppError> {
        match self.get(url) {
            Ok(response) => Ok(Some(response)),
            Err(AppError::NotFound(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn pages(&self, first: String) -> Result<Vec<Value>, AppError> {
        let mut values = Vec::new();
        let mut next = Some(first);
        while let Some(link) = next {
            graph_link(&link)?;
            let page: Page = parse(&self.get(link)?)?;
            values.extend(page.value);
            next = page.next;
        }
        Ok(values)
    }

    fn single_sub_request(&self, sub: &BatchSubRequest) -> Result<GraphResponse, AppError> {
        let (content_type, body) = match &sub.body {
            Some(body) => ("application/json", serde_json::to_vec(body)?),
            None => ("", Vec::new()),
        };
        self.request(sub.method, sub.url.clone(), content_type, body)
            .map_err(transport_error)
    }

    /// Executes sub-requests through Microsoft Graph `POST /v1.0/$batch` in chunks of 20.
    /// Single-item slices execute directly without batch framing. Per-item 429/503/504
    /// responses are retried in smaller batches honoring `Retry-After`, and a 400/404
    /// on `/$batch` itself falls back to individual requests.
    pub(crate) fn batch_execute(
        &self,
        requests: &[BatchSubRequest],
    ) -> Result<Vec<GraphResponse>, AppError> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }
        if requests.len() == 1 {
            return Ok(vec![self.single_sub_request(&requests[0])?]);
        }

        let batch_url = format!("{BASE}/$batch");
        let mut all_responses = Vec::with_capacity(requests.len());

        for chunk in requests.chunks(BATCH_LIMIT) {
            let mut results: Vec<Option<GraphResponse>> = vec![None; chunk.len()];
            let mut pending: Vec<usize> = (0..chunk.len()).collect();
            let mut attempt = 0u32;

            loop {
                let mut payload_requests = Vec::with_capacity(pending.len());
                for &idx in &pending {
                    let sub = &chunk[idx];
                    let rel_url = sub
                        .url
                        .strip_prefix(BASE)
                        .filter(|rest| rest.starts_with('/'))
                        .ok_or_else(|| {
                            AppError::Validation("Microsoft Graph returned a foreign link".into())
                        })?;
                    let mut entry = if sub.body.is_some() {
                        json!({
                            "id": idx.to_string(),
                            "method": sub.method.as_str(),
                            "url": rel_url,
                            "headers": {
                                "Content-Type": "application/json",
                                "Prefer": PREFER,
                            },
                        })
                    } else {
                        json!({
                            "id": idx.to_string(),
                            "method": sub.method.as_str(),
                            "url": rel_url,
                            "headers": {
                                "Prefer": PREFER,
                            },
                        })
                    };
                    if let Some(ref body) = sub.body {
                        entry["body"] = body.clone();
                    }
                    payload_requests.push(entry);
                }

                let payload = serde_json::to_vec(&json!({ "requests": payload_requests }))?;
                let response = self
                    .request(Method::Post, batch_url.clone(), "application/json", payload)
                    .map_err(transport_error)?;

                if matches!(response.status, 400 | 404) {
                    for &idx in &pending {
                        results[idx] = Some(self.single_sub_request(&chunk[idx])?);
                    }
                    break;
                }
                if !(200..=299).contains(&response.status) {
                    return Err(status_error(&response));
                }

                let parsed: BatchResponse = parse(&response)?;
                for sub_resp in parsed.responses {
                    let Ok(idx) = sub_resp.id.parse::<usize>() else {
                        continue;
                    };
                    if idx >= results.len() {
                        continue;
                    }
                    let retry_after = sub_resp
                        .headers
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("retry-after"))
                        .and_then(|(_, v)| v.trim().parse::<u64>().ok());
                    let body = match sub_resp.body {
                        Some(val) => serde_json::to_vec(&val)?,
                        None => Vec::new(),
                    };
                    results[idx] = Some(GraphResponse {
                        status: sub_resp.status,
                        retry_after,
                        body,
                    });
                }

                let mut retry_indices = Vec::new();
                let mut max_retry_after: Option<u64> = None;
                for &idx in &pending {
                    let Some(ref resp) = results[idx] else {
                        continue;
                    };
                    let retryable = resp.status == 429
                        || (matches!(resp.status, 503 | 504) && chunk[idx].method != Method::Post);
                    if retryable {
                        retry_indices.push(idx);
                        if let Some(secs) = resp.retry_after {
                            max_retry_after = Some(max_retry_after.map_or(secs, |m| m.max(secs)));
                        }
                    }
                }

                if retry_indices.is_empty() {
                    break;
                }
                attempt += 1;
                let wait = Duration::from_secs(max_retry_after.unwrap_or(1 << attempt).min(86_400));
                if wait > MAX_WAIT || attempt >= ATTEMPTS {
                    record_throttle(&self.mailbox, wait);
                    break;
                }
                self.transport.pause(wait);
                pending = retry_indices;
            }

            for slot in results {
                all_responses.push(slot.unwrap_or(GraphResponse {
                    status: 500,
                    retry_after: None,
                    body: Vec::new(),
                }));
            }
        }

        Ok(all_responses)
    }

    fn invalidate_folder_cache(&mut self) {
        self.folder_ids.clear();
        if !self.mailbox.is_empty() {
            folder_id_cache().remove(&self.mailbox);
        }
    }

    fn load_folders(&mut self) -> Result<Vec<FolderMetadata>, AppError> {
        let mut special = HashMap::new();
        let well_known_reqs: Vec<BatchSubRequest> = WELL_KNOWN
            .iter()
            .map(|(name, _)| {
                Ok(BatchSubRequest {
                    method: Method::Get,
                    url: url(&["me", "mailFolders", name], &[("$select", "id")])?,
                    body: None,
                })
            })
            .collect::<Result<_, AppError>>()?;
        let well_known_resps = self.batch_execute(&well_known_reqs)?;
        for ((_, attribute), response) in WELL_KNOWN.iter().zip(well_known_resps) {
            if (200..=299).contains(&response.status) {
                special.insert(text(&parse::<Value>(&response)?, "/id"), *attribute);
            } else if response.status != 404 {
                return Err(status_error(&response));
            }
        }
        let mut folders = Vec::new();
        let mut ids = HashMap::new();
        let mut parents = vec![(None::<String>, String::new())];
        while let Some((parent, prefix)) = parents.pop() {
            let segments: Vec<&str> = match parent.as_deref() {
                Some(id) => vec!["me", "mailFolders", id, "childFolders"],
                None => vec!["me", "mailFolders"],
            };
            for value in self.pages(url(&segments, &[("$top", "100")])?)? {
                let folder: Folder = serde_json::from_value(value)?;
                let attribute = special.get(&folder.id).copied();
                // IMAP and Graph name the inbox differently; the store knows INBOX.
                let segment = if attribute == Some("\\Inbox") {
                    INBOX.to_string()
                } else {
                    encode_segment(&folder.display_name)
                };
                let path = format!("{prefix}{segment}");
                if folder.child_folder_count > 0 {
                    parents.push((Some(folder.id.clone()), format!("{path}/")));
                }
                ids.insert(path.clone(), folder.id);
                folders.push(FolderMetadata {
                    raw_path: path,
                    display_name: folder.display_name,
                    attributes: attribute.into_iter().map(str::to_string).collect(),
                    is_selectable: true,
                    is_canonical: true,
                    delimiter: Some("/".to_string()),
                });
            }
        }
        if !self.mailbox.is_empty() {
            folder_id_cache().insert(
                self.mailbox.clone(),
                CachedFolderIds {
                    ids: ids.clone(),
                    cached_at: Instant::now(),
                },
            );
        }
        self.folder_ids = ids;
        Ok(folders)
    }

    fn folder_id(&mut self, path: &str) -> Result<String, AppError> {
        if let Some(id) = self.folder_ids.get(path) {
            return Ok(id.clone());
        }
        if !self.mailbox.is_empty() {
            let cached = folder_id_cache()
                .get(&self.mailbox)
                .filter(|entry| entry.cached_at.elapsed() < FOLDER_CACHE_TTL)
                .map(|entry| entry.ids.clone());
            if let Some(ids) = cached {
                self.folder_ids = ids;
                if let Some(id) = self.folder_ids.get(path) {
                    return Ok(id.clone());
                }
            }
        }
        self.load_folders()?;
        self.folder_ids
            .get(path)
            .cloned()
            .ok_or_else(|| AppError::NotFound(format!("mail folder {path}")))
    }

    /// Follows the pages from `first` to the delta link, or at most `max_pages` of them of a
    /// first listing that began at `started_ms`.
    fn delta_round(
        &self,
        first: String,
        max_pages: usize,
        started_ms: i64,
    ) -> Result<DeltaRound, AppError> {
        let mut order = Vec::new();
        let mut entries: HashMap<String, Option<Value>> = HashMap::new();
        let mut link = first;
        let mut pages = 0;
        loop {
            graph_link(&link)?;
            let response = self
                .request(Method::Get, link, "", Vec::new())
                .map_err(transport_error)?;
            if !(200..=299).contains(&response.status) {
                let code = error_code(&response).to_ascii_lowercase();
                if response.status == 410
                    || code == "syncstatenotfound"
                    || code == "resyncrequired"
                    || code == "errorinvalidsyncstatedata"
                {
                    return Ok(DeltaRound::Expired);
                }
                return Err(status_error(&response));
            }
            let page: Page = parse(&response)?;
            for value in page.value {
                let id = text(&value, "/id");
                if id.is_empty() {
                    continue;
                }
                let entry = value.get("@removed").is_none().then_some(value);
                if entries.insert(id.clone(), entry).is_none() {
                    order.push(id);
                }
            }
            pages += 1;
            let link = match (page.next, page.delta) {
                (Some(next), _) if pages < max_pages => {
                    link = next;
                    continue;
                }
                (Some(next), _) => store::partial_state(started_ms, &next),
                (None, Some(delta)) => delta,
                (None, None) => {
                    return Err(AppError::Validation(
                        "Microsoft Graph ended a listing without a delta link".into(),
                    ))
                }
            };
            let changes = order
                .into_iter()
                .map(|id| {
                    let entry = entries.remove(&id).flatten();
                    (id, entry)
                })
                .collect();
            return Ok(DeltaRound::Done { changes, link });
        }
    }

    fn messages_batch(
        &self,
        folder_id: &str,
        ids: &[String],
    ) -> Result<Vec<(String, Option<Value>)>, AppError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let sub_requests: Vec<BatchSubRequest> = ids
            .iter()
            .map(|id| {
                Ok(BatchSubRequest {
                    method: Method::Get,
                    url: url(
                        &["me", "mailFolders", folder_id, "messages", id],
                        &[("$select", SELECT), ("$expand", EXPAND)],
                    )?,
                    body: None,
                })
            })
            .collect::<Result<_, AppError>>()?;
        let responses = self.batch_execute(&sub_requests)?;
        let mut out = Vec::with_capacity(ids.len());
        for (id, response) in ids.iter().zip(responses) {
            match response.status {
                200..=299 => out.push((id.clone(), Some(parse(&response)?))),
                404 => out.push((id.clone(), None)),
                _ => return Err(status_error(&response)),
            }
        }
        Ok(out)
    }

    fn attachments_batch(
        &self,
        ids: &[String],
    ) -> Result<HashMap<String, Vec<ImapAttachmentMeta>>, AppError> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let sub_requests: Vec<BatchSubRequest> = ids
            .iter()
            .map(|id| {
                Ok(BatchSubRequest {
                    method: Method::Get,
                    url: url(
                        &["me", "messages", id, "attachments"],
                        &[(
                            "$select",
                            "name,contentType,size,microsoft.graph.fileAttachment/contentId",
                        )],
                    )?,
                    body: None,
                })
            })
            .collect::<Result<_, AppError>>()?;
        let responses = self.batch_execute(&sub_requests)?;
        let mut out = HashMap::with_capacity(ids.len());
        for (id, response) in ids.iter().zip(responses) {
            if response.status == 404 {
                out.insert(id.clone(), Vec::new());
                continue;
            }
            if !(200..=299).contains(&response.status) {
                return Err(status_error(&response));
            }
            let page: Page = parse(&response)?;
            let mut values = page.value;
            if let Some(next) = page.next {
                values.extend(self.pages(next)?);
            }
            let metas = values
                .iter()
                .map(|value| ImapAttachmentMeta {
                    part_id: text(value, "/id"),
                    filename: value["name"].as_str().map(str::to_string),
                    mime_type: value["contentType"]
                        .as_str()
                        .unwrap_or("application/octet-stream")
                        .to_string(),
                    size: value["size"].as_i64().unwrap_or_default(),
                    content_id: value["contentId"].as_str().map(str::to_string),
                })
                .collect();
            out.insert(id.clone(), metas);
        }
        Ok(out)
    }

    fn envelope_with_attachments(
        &self,
        id: &str,
        value: &Value,
        attachments: Vec<ImapAttachmentMeta>,
    ) -> ImapEnvelope {
        let message_id = text(value, "/internetMessageId");
        ImapEnvelope {
            internal_date: None,
            uid: 0,
            remote_id: Some(id.to_string()),
            // A later move is resolved by Message-ID, so every row needs one.
            message_id: if message_id.is_empty() {
                format!("<{id}@graph.invalid>")
            } else {
                message_id
            },
            in_reply_to: value["singleValueExtendedProperties"][0]["value"]
                .as_str()
                .map(str::to_string),
            subject: text(value, "/subject"),
            from_address: text(value, "/from/emailAddress/address"),
            from_name: value
                .pointer("/from/emailAddress/name")
                .and_then(Value::as_str)
                .map(str::to_string),
            to_addresses: addresses(value, "toRecipients"),
            cc_addresses: addresses(value, "ccRecipients"),
            date: chrono::DateTime::parse_from_rfc3339(&text(value, "/receivedDateTime"))
                .map(|date| date.to_rfc2822())
                .unwrap_or_default(),
            flags: flags(value),
            size: 0,
            has_attachments: !attachments.is_empty(),
            attachments,
        }
    }

    /// Lightweight flag-only envelope emitted for a partial Graph delta entry whose
    /// `remote_id` is already stored locally (only `isRead` / `flag` changed).
    fn flag_only_envelope(id: &str, value: &Value) -> ImapEnvelope {
        ImapEnvelope {
            internal_date: None,
            uid: 0,
            remote_id: Some(id.to_string()),
            message_id: format!("<{id}@graph.invalid>"),
            in_reply_to: None,
            subject: String::new(),
            from_address: String::new(),
            from_name: None,
            to_addresses: Vec::new(),
            cc_addresses: Vec::new(),
            date: String::new(),
            flags: flags(value),
            size: 0,
            has_attachments: false,
            attachments: Vec::new(),
        }
    }

    fn patch_message(&self, id: &str, body: &Value) -> Result<(), AppError> {
        let address = url(&["me", "messages", id], &[])?;
        self.call(Method::Patch, address, Some(body)).map(drop)
    }
}

impl<T: GraphTransport> MailboxBackend for GraphBackend<T> {
    fn capabilities(&self) -> Capabilities {
        MailProtocol::Graph.capabilities()
    }

    fn connect(&mut self) -> Result<(), AppError> {
        let address = url(&["me", "mailFolders", "inbox"], &[("$select", "id")])?;
        self.get(address).map(drop)
    }

    fn disconnect(&mut self) -> Result<(), AppError> {
        Ok(())
    }

    fn is_connection_broken(&self) -> bool {
        false
    }

    fn list_folders(&mut self) -> Result<Vec<FolderMetadata>, AppError> {
        self.load_folders()
    }

    fn take_folder_ids(&mut self) -> Option<HashMap<String, String>> {
        if self.folder_ids.is_empty() {
            None
        } else {
            Some(self.folder_ids.clone())
        }
    }

    fn seed_folder_ids(&mut self, ids: &HashMap<String, String>) {
        if self.folder_ids.is_empty() {
            self.folder_ids = ids.clone();
        }
    }

    fn folder_epoch(&mut self, _folder: &str) -> Result<u32, AppError> {
        Ok(EPOCH)
    }

    fn list_messages(
        &mut self,
        folder: &str,
        request: ListRequest<'_>,
    ) -> Result<MessageList, AppError> {
        let folder_id = self.folder_id(folder)?;
        let initial = url(
            &["me", "mailFolders", &folder_id, "messages", "delta"],
            &[("$select", SELECT), ("$expand", EXPAND)],
        )?;
        let partial = request.sync_state.and_then(store::partial_listing);
        let started_ms = partial.map_or_else(
            || chrono::Utc::now().timestamp_millis(),
            |partial| partial.started_ms,
        );
        let link = partial
            .map(|partial| partial.link)
            .or(request.sync_state)
            .filter(|link| !link.is_empty());
        let mut full = link.is_none();
        // Only a folder with nothing stored is listed in parts: a full listing of known
        // messages has to name them all before it can tell which are gone.
        let in_parts = if full {
            request.known_remote_ids.is_empty()
        } else {
            partial.is_some()
        };
        let max_pages = if in_parts {
            FIRST_LISTING_PAGES
        } else {
            usize::MAX
        };
        let start = link.map_or_else(|| initial.clone(), str::to_string);
        let mut round = match self.delta_round(start, max_pages, started_ms) {
            Ok(round) => round,
            Err(AppError::NotFound(message)) => {
                self.invalidate_folder_cache();
                return Err(AppError::NotFound(message));
            }
            Err(error) => return Err(error),
        };
        if matches!(round, DeltaRound::Expired) && !full {
            full = true;
            round = self.delta_round(initial, usize::MAX, started_ms)?;
        }
        let DeltaRound::Done { changes, link } = round else {
            return Err(AppError::Network(
                "Microsoft Graph could not start a new listing".into(),
            ));
        };
        let known_ids: HashSet<&str> = request
            .known_remote_ids
            .iter()
            .map(String::as_str)
            .collect();
        let mut removed = Vec::new();
        let mut present = HashSet::new();
        let mut listed = Vec::new();
        let mut incomplete_ids = Vec::new();
        let mut flag_only_envelopes = Vec::new();
        for (id, entry) in changes {
            match entry {
                Some(value) if is_complete(&value) => {
                    present.insert(id.clone());
                    listed.push((text(&value, "/receivedDateTime"), id, value));
                }
                Some(value)
                    if known_ids.contains(id.as_str())
                        && (value.get("isRead").is_some() || value.get("flag").is_some()) =>
                {
                    present.insert(id.clone());
                    flag_only_envelopes.push(Self::flag_only_envelope(&id, &value));
                }
                Some(_) => {
                    incomplete_ids.push(id);
                }
                None => removed.push(id),
            }
        }
        if !incomplete_ids.is_empty() {
            for (id, value) in self.messages_batch(&folder_id, &incomplete_ids)? {
                match value {
                    Some(value) => {
                        present.insert(id.clone());
                        listed.push((text(&value, "/receivedDateTime"), id, value));
                    }
                    None => removed.push(id),
                }
            }
        }
        // A new full listing names everything the folder holds: what it does not name
        // is gone. Known ids keep their UIDs, so nothing is stored twice.
        if full {
            let gone: HashSet<&str> = removed.iter().map(String::as_str).collect();
            let missing: Vec<String> = request
                .known_remote_ids
                .iter()
                .filter(|id| !present.contains(*id) && !gone.contains(id.as_str()))
                .cloned()
                .collect();
            removed.extend(missing);
        }
        // Oldest first, so the store numbers newer messages higher.
        listed.sort_by(|left, right| left.0.cmp(&right.0));
        let attachment_ids: Vec<String> = listed
            .iter()
            .filter(|(_, _, value)| value["hasAttachments"].as_bool() == Some(true))
            .map(|(_, id, _)| id.clone())
            .collect();
        let mut attachments_by_id = self.attachments_batch(&attachment_ids)?;
        let mut messages: Vec<ImapEnvelope> = listed
            .iter()
            .map(|(_, id, value)| {
                let attachments = attachments_by_id.remove(id).unwrap_or_default();
                self.envelope_with_attachments(id, value, attachments)
            })
            .collect();
        messages.extend(flag_only_envelopes);
        Ok(MessageList {
            exists: u32::try_from(messages.len()).unwrap_or(u32::MAX),
            messages,
            epoch: EPOCH,
            sync_state: Some(link),
            removed,
        })
    }

    fn fetch_body(
        &mut self,
        _folder: &str,
        message: &MessageRef,
    ) -> Result<Option<BodyFetchWithMdn>, AppError> {
        let address = url(&["me", "messages", remote_id(message)?, "$value"], &[])?;
        self.get_optional(address)?
            .map(|response| ferryx_mail_core::mailbox::pop3::body(&response.body))
            .transpose()
    }

    fn fetch_attachment(
        &mut self,
        _folder: &str,
        message: &MessageRef,
        part_id: &str,
    ) -> Result<Vec<u8>, AppError> {
        let address = url(
            &[
                "me",
                "messages",
                remote_id(message)?,
                "attachments",
                part_id,
                "$value",
            ],
            &[],
        )?;
        Ok(self.get(address)?.body)
    }

    fn message_flags(
        &mut self,
        _folder: &str,
        messages: &[MessageRef],
    ) -> Result<UidFlagsSnapshot, AppError> {
        let sub_requests: Vec<BatchSubRequest> = messages
            .iter()
            .map(|message| {
                Ok(BatchSubRequest {
                    method: Method::Get,
                    url: url(
                        &["me", "messages", remote_id(message)?],
                        &[("$select", "isRead,flag")],
                    )?,
                    body: None,
                })
            })
            .collect::<Result<_, AppError>>()?;
        let responses = self.batch_execute(&sub_requests)?;
        let mut snapshot = Vec::new();
        for (message, response) in messages.iter().zip(responses) {
            match response.status {
                200..=299 => {
                    let value: Value = parse(&response)?;
                    snapshot.push((
                        message.uid,
                        value["isRead"].as_bool() == Some(true),
                        text(&value, "/flag/flagStatus") == "flagged",
                    ));
                }
                404 => {}
                _ => return Err(status_error(&response)),
            }
        }
        Ok((snapshot, EPOCH))
    }

    fn set_flag(
        &mut self,
        _folder: &str,
        messages: &[MessageRef],
        flag: MessageFlag,
        value: bool,
    ) -> Result<(), AppError> {
        let body = match flag {
            MessageFlag::Seen => json!({ "isRead": value }),
            MessageFlag::Flagged => {
                json!({ "flag": { "flagStatus": if value { "flagged" } else { "notFlagged" } } })
            }
            // Graph decides what is a draft; the property cannot be written.
            MessageFlag::Draft => {
                return Err(AppError::Unsupported(
                    ferryx_mail_core::mailbox::MailboxOperation::Flags,
                ))
            }
        };
        let sub_requests: Vec<BatchSubRequest> = messages
            .iter()
            .map(|message| {
                Ok(BatchSubRequest {
                    method: Method::Patch,
                    url: url(&["me", "messages", remote_id(message)?], &[])?,
                    body: Some(body.clone()),
                })
            })
            .collect::<Result<_, AppError>>()?;
        for response in self.batch_execute(&sub_requests)? {
            if !(200..=299).contains(&response.status) {
                return Err(status_error(&response));
            }
        }
        Ok(())
    }

    fn move_messages(
        &mut self,
        _folder: &str,
        messages: &[MessageRef],
        target: &str,
    ) -> Result<(), AppError> {
        let destination = self.folder_id(target)?;
        let body = json!({ "destinationId": destination });
        let sub_requests: Vec<BatchSubRequest> = messages
            .iter()
            .map(|message| {
                Ok(BatchSubRequest {
                    method: Method::Post,
                    url: url(&["me", "messages", remote_id(message)?, "move"], &[])?,
                    body: Some(body.clone()),
                })
            })
            .collect::<Result<_, AppError>>()?;
        for response in self.batch_execute(&sub_requests)? {
            if !(200..=299).contains(&response.status) {
                if response.status == 404 {
                    self.invalidate_folder_cache();
                }
                return Err(status_error(&response));
            }
        }
        Ok(())
    }

    fn delete_messages(&mut self, _folder: &str, messages: &[MessageRef]) -> Result<(), AppError> {
        let sub_requests: Vec<BatchSubRequest> = messages
            .iter()
            .map(|message| {
                Ok(BatchSubRequest {
                    method: Method::Post,
                    url: url(
                        &["me", "messages", remote_id(message)?, "permanentDelete"],
                        &[],
                    )?,
                    body: None,
                })
            })
            .collect::<Result<_, AppError>>()?;
        for response in self.batch_execute(&sub_requests)? {
            match response.status {
                200..=299 | 404 => {}
                _ => return Err(status_error(&response)),
            }
        }
        Ok(())
    }

    fn append(
        &mut self,
        folder: &str,
        content: &[u8],
        flags: &[MessageFlag],
    ) -> Result<(), AppError> {
        let folder_id = self.folder_id(folder)?;
        let id = self.create_message(&["me", "mailFolders", &folder_id, "messages"], content)?;
        if flags.contains(&MessageFlag::Seen) {
            self.patch_message(&id, &json!({ "isRead": true }))?;
        }
        Ok(())
    }

    fn find_by_message_id(
        &mut self,
        folder: &str,
        message_id: &str,
    ) -> Result<Option<MessageRef>, AppError> {
        let folder_id = self.folder_id(folder)?;
        let filter = format!("internetMessageId eq '{}'", message_id.replace('\'', "''"));
        let address = url(
            &["me", "mailFolders", &folder_id, "messages"],
            &[("$filter", &filter), ("$select", "id"), ("$top", "1")],
        )?;
        let page: Page = parse(&self.get(address)?)?;
        Ok(page.value.first().map(|value| MessageRef {
            uid: 0,
            remote_id: Some(text(value, "/id")),
        }))
    }

    fn search(
        &mut self,
        folder: &str,
        criteria: &ImapSearchCriteria,
        limit: usize,
    ) -> Result<(Vec<MessageRef>, u32), AppError> {
        let folder_id = self.folder_id(folder)?;
        let clean = |value: &str| value.replace(['"', '\\'], " ");
        let mut terms = Vec::new();
        for (prefix, value) in [
            ("", &criteria.text),
            ("from:", &criteria.from),
            ("to:", &criteria.to),
            ("subject:", &criteria.subject),
            ("received>=", &criteria.since),
            ("received<", &criteria.before),
        ] {
            if let Some(value) = value.as_deref().filter(|value| !value.trim().is_empty()) {
                terms.push(format!("{prefix}{}", clean(value)));
            }
        }
        // $search cannot be combined with $filter, so read and starred are checked here.
        let query = format!("\"{}\"", terms.join(" "));
        let mut parameters = vec![("$select", "isRead,flag"), ("$top", "100")];
        if !terms.is_empty() {
            parameters.push(("$search", &query));
        }
        let mut next = Some(url(
            &["me", "mailFolders", &folder_id, "messages"],
            &parameters,
        )?);
        let mut found = Vec::new();
        while let Some(link) = next.take().filter(|_| found.len() < limit) {
            graph_link(&link)?;
            let page: Page = parse(&self.get(link)?)?;
            for value in &page.value {
                let unread = value["isRead"].as_bool() == Some(false);
                let starred = text(value, "/flag/flagStatus") == "flagged";
                if criteria.is_unread.is_some_and(|wanted| wanted != unread)
                    || criteria.is_starred.is_some_and(|wanted| wanted != starred)
                    || found.len() >= limit
                {
                    continue;
                }
                found.push(MessageRef {
                    uid: 0,
                    remote_id: Some(text(value, "/id")),
                });
            }
            next = page.next;
        }
        Ok((found, EPOCH))
    }

    fn fetch_envelopes(
        &mut self,
        folder: &str,
        messages: &[MessageRef],
    ) -> Result<Vec<ImapEnvelope>, AppError> {
        let folder_id = self.folder_id(folder)?;
        let ids: Vec<String> = messages
            .iter()
            .map(|message| remote_id(message).map(str::to_string))
            .collect::<Result<_, _>>()?;
        let fetched = self.messages_batch(&folder_id, &ids)?;
        let present: Vec<(String, Value)> = fetched
            .into_iter()
            .filter_map(|(id, value)| value.map(|v| (id, v)))
            .collect();
        let attachment_ids: Vec<String> = present
            .iter()
            .filter(|(_, value)| value["hasAttachments"].as_bool() == Some(true))
            .map(|(id, _)| id.clone())
            .collect();
        let mut attachments_by_id = self.attachments_batch(&attachment_ids)?;
        Ok(present
            .into_iter()
            .map(|(id, value)| {
                let attachments = attachments_by_id.remove(&id).unwrap_or_default();
                self.envelope_with_attachments(&id, &value, attachments)
            })
            .collect())
    }

    fn create_folder(&mut self, folder: &str) -> Result<(), AppError> {
        let (parent, name) = split_path(folder);
        let address = match parent {
            Some(parent) => {
                let parent = self.folder_id(parent)?;
                url(&["me", "mailFolders", &parent, "childFolders"], &[])?
            }
            None => url(&["me", "mailFolders"], &[])?,
        };
        self.call(Method::Post, address, Some(&json!({ "displayName": name })))?;
        self.invalidate_folder_cache();
        Ok(())
    }

    fn rename_folder(&mut self, from: &str, to: &str) -> Result<(), AppError> {
        let id = self.folder_id(from)?;
        let (_, name) = split_path(to);
        let address = url(&["me", "mailFolders", &id], &[])?;
        self.call(
            Method::Patch,
            address,
            Some(&json!({ "displayName": name })),
        )?;
        self.invalidate_folder_cache();
        Ok(())
    }

    fn delete_folder(&mut self, folder: &str) -> Result<(), AppError> {
        let id = self.folder_id(folder)?;
        self.call(Method::Delete, url(&["me", "mailFolders", &id], &[])?, None)?;
        self.invalidate_folder_cache();
        Ok(())
    }

    fn send(&mut self, message: &OutgoingMessage<'_>) -> Result<Vec<u8>, AppError> {
        let mime = ferryx_mail_core::smtp_client::format_for_submission(message)?;
        if mime.len() < outgoing::MIME_LIMIT {
            let address = url(&["me", "sendMail"], &[])?;
            self.submit(
                address,
                "text/plain",
                BASE64_STANDARD.encode(&mime).into_bytes(),
            )?;
        } else if message.calendar_alternative.is_some() {
            return Err(AppError::Validation(
                "a calendar reply this large cannot be sent through Microsoft Graph".into(),
            ));
        } else {
            let id = self.create_message(&["me", "messages"], &mime)?;
            let address = url(&["me", "messages", &id, "send"], &[])?;
            self.submit(address, "", Vec::new())?;
        }
        Ok(mime)
    }
}

#[cfg(test)]
mod tests;
