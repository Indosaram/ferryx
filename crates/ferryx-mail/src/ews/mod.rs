//! On-premises Exchange 2016 and later over Exchange Web Services. An item's id changes
//! when it moves, so a moved message is found again by its Message-ID; each folder
//! resumes from its sync state.

pub mod autodiscover;
mod http;
mod soap;

use std::collections::{HashMap, HashSet};

use base64::prelude::BASE64_STANDARD;
use base64::Engine as _;
use ferryx_mail_core::error::AppError;
use ferryx_mail_core::folder_normalize::FolderMetadata;
use ferryx_mail_core::imap_client::{
    BodyFetchWithMdn, ImapAttachmentMeta, ImapEnvelope, UidFlagsSnapshot,
};
use ferryx_mail_core::mailbox::{
    Capabilities, ListRequest, MailProtocol, MailboxAuth, MailboxBackend, MailboxConfig,
    MailboxOperation, MessageFlag, MessageList, MessageRef, OutgoingMessage,
};
use roxmltree::Node;

use crate::graph::{encode_segment, split_path};
use http::{EwsResponse, EwsTransport, PostError, ReqwestEws, Session};
use soap::{child, escape, value};

pub(crate) use autodiscover::server_url;

/// Sync states are dropped by the server when invalid, never renumbered.
const EPOCH: u32 = 1;
const INBOX: &str = "INBOX";
const PAGE: usize = 512;
const BATCH: usize = 100;
/// Guards against a parent loop in a folder listing.
const MAX_DEPTH: usize = 64;
const DISTINGUISHED: [(&str, &str); 5] = [
    ("inbox", "\\Inbox"),
    ("drafts", "\\Drafts"),
    ("sentitems", "\\Sent"),
    ("deleteditems", "\\Trash"),
    ("junkemail", "\\Junk"),
];
const ENVELOPE_FIELDS: [&str; 13] = [
    "item:Subject",
    "message:From",
    "message:ToRecipients",
    "message:CcRecipients",
    "item:DateTimeReceived",
    "message:IsRead",
    "item:IsDraft",
    "message:InternetMessageId",
    "item:InReplyTo",
    "item:Size",
    "item:HasAttachments",
    "item:Attachments",
    "item:Flag",
];
/// Fields requested by the fast body path (avoids downloading double-base64 `MimeContent`
/// containing multi-megabyte attachments just to display a small body).
const BODY_FIELDS: [&str; 6] = [
    "item:Body",
    "item:TextBody",
    "item:UniqueBody",
    "item:InternetMessageHeaders",
    "item:ItemClass",
    "item:Attachments",
];
/// Errors after which a message may still have been delivered.
const MAYBE_SENT: [&str; 4] = [
    "ErrorInternalServerError",
    "ErrorInternalServerTransientError",
    "ErrorTimeoutExpired",
    "ErrorMailboxStoreUnavailable",
];

struct Listing {
    /// Ids that are in the folder and new or changed.
    present: Vec<String>,
    removed: Vec<String>,
    state: String,
}

struct RemoteFolder {
    parent: String,
    name: String,
    mail: bool,
}

pub(crate) struct EwsBackend<T> {
    session: Session<T>,
    /// Folder path to EWS folder id, from the last listing.
    folder_ids: HashMap<String, String>,
}

pub(crate) fn from_config(config: &MailboxConfig) -> Result<Box<dyn MailboxBackend>, AppError> {
    let MailboxAuth::Password(password) = &config.auth else {
        return Err(AppError::Auth(
            "Exchange accounts sign in with a password".into(),
        ));
    };
    // The account stores the EWS address as its server; sending gets only the outgoing one.
    let endpoint = config
        .incoming
        .as_ref()
        .or(config.outgoing.as_ref())
        .ok_or_else(|| AppError::Validation("the account has no Exchange address".into()))?;
    let url = server_url(&endpoint.host)?;
    Ok(Box::new(EwsBackend::new(Session::new(
        ReqwestEws::new(&url)?,
        config.username.clone(),
        password.clone(),
    ))))
}

/// Succeeds when the password opens the mailbox at `url`. Blocking.
pub(crate) fn verify_access(url: &str, username: &str, password: &str) -> Result<(), AppError> {
    let url = server_url(url)?;
    EwsBackend::new(Session::new(
        ReqwestEws::new(&url)?,
        username.to_string(),
        password.to_string(),
    ))
    .connect()
}

fn remote_id(message: &MessageRef) -> Result<&str, AppError> {
    message
        .remote_id
        .as_deref()
        .ok_or_else(|| AppError::Validation("message has no Exchange id".into()))
}

fn remote_ids(messages: &[MessageRef]) -> Result<Vec<String>, AppError> {
    messages
        .iter()
        .map(|message| remote_id(message).map(str::to_string))
        .collect()
}

fn item_ids(ids: &[String]) -> String {
    ids.iter()
        .map(|id| format!("<t:ItemId Id=\"{}\"/>", escape(id)))
        .collect()
}

fn folder_ref(id: &str) -> String {
    format!("<t:FolderId Id=\"{}\"/>", escape(id))
}

fn id_of(node: Node<'_, '_>, element: &str) -> String {
    child(node, element)
        .and_then(|id| id.attribute("Id"))
        .unwrap_or_default()
        .to_string()
}

fn mailboxes(item: Node<'_, '_>, field: &str) -> Vec<String> {
    child(item, field)
        .map(|list| {
            list.children()
                .filter(|node| node.tag_name().name() == "Mailbox")
                .map(|node| value(node, "EmailAddress"))
                .filter(|address| !address.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn is_read(item: Node<'_, '_>) -> bool {
    value(item, "IsRead") == "true"
}

fn is_flagged(item: Node<'_, '_>) -> bool {
    child(item, "Flag").is_some_and(|flag| value(flag, "FlagStatus") == "Flagged")
}

fn attachments(item: Node<'_, '_>) -> Vec<ImapAttachmentMeta> {
    let Some(list) = child(item, "Attachments") else {
        return Vec::new();
    };
    list.children()
        .filter(|node| node.is_element())
        .map(|node| {
            let item_attachment = node.tag_name().name() == "ItemAttachment";
            let text = |name: &str| Some(value(node, name)).filter(|text| !text.is_empty());
            ImapAttachmentMeta {
                part_id: id_of(node, "AttachmentId"),
                filename: text("Name"),
                mime_type: text("ContentType").unwrap_or_else(|| {
                    if item_attachment {
                        "message/rfc822".to_string()
                    } else {
                        "application/octet-stream".to_string()
                    }
                }),
                size: value(node, "Size").parse().unwrap_or_default(),
                content_id: text("ContentId"),
            }
        })
        .collect()
}

/// The envelope of an item, with its arrival time for ordering.
fn envelope(item: Node<'_, '_>) -> (String, ImapEnvelope) {
    let id = id_of(item, "ItemId");
    let received = value(item, "DateTimeReceived");
    let message_id = value(item, "InternetMessageId");
    let from = child(item, "From").and_then(|from| child(from, "Mailbox"));
    let attachments = attachments(item);
    let flags = [
        ("Seen", is_read(item)),
        ("Flagged", is_flagged(item)),
        ("Draft", value(item, "IsDraft") == "true"),
    ]
    .into_iter()
    .filter(|(_, set)| *set)
    .map(|(flag, _)| flag.to_string())
    .collect();
    let envelope = ImapEnvelope {
        internal_date: None,
        uid: 0,
        // A later move is resolved by Message-ID, so every row needs one.
        message_id: if message_id.is_empty() {
            format!("<{id}@ews.invalid>")
        } else {
            message_id
        },
        remote_id: Some(id),
        in_reply_to: Some(value(item, "InReplyTo")).filter(|text| !text.is_empty()),
        subject: value(item, "Subject"),
        from_address: from
            .map(|from| value(from, "EmailAddress"))
            .unwrap_or_default(),
        from_name: from
            .map(|from| value(from, "Name"))
            .filter(|name| !name.is_empty()),
        to_addresses: mailboxes(item, "ToRecipients"),
        cc_addresses: mailboxes(item, "CcRecipients"),
        date: chrono::DateTime::parse_from_rfc3339(&received)
            .map(|date| date.to_rfc2822())
            .unwrap_or_default(),
        flags,
        size: value(item, "Size").parse().unwrap_or_default(),
        has_attachments: !attachments.is_empty(),
        attachments,
    };
    (received, envelope)
}

/// The item a successful per-item result carries; `None` when the server no longer has it.
fn result_item<'a, 'input>(
    message: Node<'a, 'input>,
) -> Result<Option<Node<'a, 'input>>, AppError> {
    match soap::failure(message) {
        Some(code) if code == "ErrorItemNotFound" => Ok(None),
        Some(code) => Err(soap::response_error(&code)),
        None => child(message, "Items")
            .and_then(|items| items.children().find(|node| node.is_element()))
            .map(Some)
            .ok_or_else(|| AppError::Validation("Exchange returned no item".into())),
    }
}

fn check_version(document: &roxmltree::Document<'_>) -> Result<(), AppError> {
    let Some(version) = soap::find(document, "ServerVersionInfo") else {
        return Ok(());
    };
    let number = |name: &str| {
        version
            .attribute(name)
            .and_then(|text| text.parse::<u32>().ok())
    };
    match (number("MajorVersion"), number("MinorVersion")) {
        // Exchange Online reports 15.20, whatever host name leads to it.
        (Some(15), Some(minor)) if minor >= 20 => Err(autodiscover::online_refusal()),
        (Some(major), Some(minor)) if (major, minor) < (15, 1) => Err(AppError::Validation(
            "Ferryx supports Exchange 2016 and later".into(),
        )),
        _ => Ok(()),
    }
}

/// Parses the SOAP XML once, validates HTTP status, SOAP faults, and Exchange server version,
/// and hands the parsed `Document` directly to `f` so callers avoid double-parsing large payloads.
fn with_response_doc<R>(
    response: &EwsResponse,
    f: impl FnOnce(&roxmltree::Document<'_>) -> Result<R, AppError>,
) -> Result<R, AppError> {
    match response.status {
        200 | 500 => {
            let text = soap::text_of(&response.body)?;
            let document = soap::parse(&text).map_err(|error| match response.status {
                500 => status_error(500),
                _ => error,
            })?;
            if let Some(code) = soap::fault_code(&document) {
                return Err(soap::response_error(&code));
            }
            check_version(&document)?;
            f(&document)
        }
        301 | 302 | 303 | 307 | 308 => Err(AppError::Validation(format!(
            "The Exchange address redirects to {}; enter that address instead",
            response.location.as_deref().unwrap_or("another server")
        ))),
        403 => Err(soap::response_error("ErrorAccessDenied")),
        404 => Err(AppError::Validation(
            "No Exchange Web Services at this address".into(),
        )),
        // Not a network failure: repeating the same request cannot succeed.
        413 => Err(AppError::Validation(
            "The message is larger than this Exchange server accepts".into(),
        )),
        status => Err(status_error(status)),
    }
}

/// The XML of a response that carries results, or the error it stands for.
fn read_response(response: &EwsResponse) -> Result<String, AppError> {
    match response.status {
        200 | 500 => {
            let text = soap::text_of(&response.body)?;
            {
                let document = soap::parse(&text).map_err(|error| match response.status {
                    500 => status_error(500),
                    _ => error,
                })?;
                if let Some(code) = soap::fault_code(&document) {
                    return Err(soap::response_error(&code));
                }
                check_version(&document)?;
            }
            Ok(text)
        }
        _ => with_response_doc(response, |_| Ok(String::new())),
    }
}

enum FastBodyOutcome {
    Found(BodyFetchWithMdn),
    NotFound,
    FallbackToMime,
}

fn internet_header(item: Node<'_, '_>, name: &str) -> Option<String> {
    child(item, "InternetMessageHeaders")?
        .children()
        .filter(|node| node.is_element() && node.tag_name().name() == "InternetMessageHeader")
        .find(|node| {
            node.attribute("HeaderName")
                .is_some_and(|header| header.eq_ignore_ascii_case(name))
        })
        .and_then(|node| node.text())
        .map(|val| val.trim().to_string())
        .filter(|val| !val.is_empty())
}

fn extract_fast_body(item: Node<'_, '_>) -> FastBodyOutcome {
    let item_class = value(item, "ItemClass");
    if item_class
        .trim()
        .to_ascii_uppercase()
        .starts_with("IPM.NOTE.SMIME")
    {
        return FastBodyOutcome::FallbackToMime;
    }

    let mut text_body = child(item, "TextBody")
        .and_then(|node| node.text())
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mut body_text: Option<String> = None;
    let mut body_html: Option<String> = None;

    if let Some(body_node) = child(item, "Body") {
        let content = body_node.text().unwrap_or_default();
        if !content.is_empty() {
            match body_node.attribute("BodyType") {
                Some(kind) if kind.eq_ignore_ascii_case("HTML") => {
                    body_html = Some(content.to_string());
                    body_text = text_body.take();
                }
                Some(kind) if kind.eq_ignore_ascii_case("Text") => {
                    body_text = Some(content.to_string());
                }
                _ => {
                    body_text = Some(content.to_string());
                }
            }
        }
    }

    if body_text.is_none() && body_html.is_none() {
        if let Some(unique_node) = child(item, "UniqueBody") {
            let content = unique_node.text().unwrap_or_default();
            if !content.is_empty() {
                match unique_node.attribute("BodyType") {
                    Some(kind) if kind.eq_ignore_ascii_case("HTML") => {
                        body_html = Some(content.to_string());
                        body_text = text_body.take();
                    }
                    _ => {
                        body_text = Some(content.to_string());
                    }
                }
            }
        }
        if body_text.is_none() && body_html.is_none() {
            body_text = text_body.take();
        }
    }

    if body_text.is_none() && body_html.is_none() {
        return FastBodyOutcome::FallbackToMime;
    }

    FastBodyOutcome::Found(BodyFetchWithMdn {
        body_text,
        body_html,
        mdn_requested: internet_header(item, "Disposition-Notification-To"),
    })
}

fn is_property_schema_error(code: &str) -> bool {
    matches!(
        code,
        "ErrorInvalidPropertyRequest" | "ErrorSchemaValidation"
    )
}

/// A status that says nothing about the request itself. Only a busy server keeps every other
/// request waiting too.
fn status_error(status: u16) -> AppError {
    match status {
        429 | 503 | 504 => soap::response_error("ErrorServerBusy"),
        _ => AppError::Server(format!("Exchange answered {status}")),
    }
}

/// The address inside `Name <address>`.
fn bare_address(recipient: &str) -> &str {
    recipient
        .rsplit_once('<')
        .and_then(|(_, rest)| rest.split_once('>'))
        .map_or(recipient, |(address, _)| address)
        .trim()
}

fn mime_content(mime: &[u8]) -> String {
    format!(
        "<t:MimeContent CharacterSet=\"UTF-8\">{}</t:MimeContent>",
        BASE64_STANDARD.encode(mime)
    )
}

impl<T: EwsTransport> EwsBackend<T> {
    pub(crate) fn new(session: Session<T>) -> Self {
        Self {
            session,
            folder_ids: HashMap::new(),
        }
    }

    /// Runs an operation that is safe to repeat.
    fn call(&mut self, operation: &str) -> Result<String, AppError> {
        let response = self
            .session
            .post(&soap::envelope(operation))
            .map_err(PostError::into_app_error)?;
        read_response(&response)
    }

    /// Runs an operation and parses the SOAP XML response once, avoiding double-parsing.
    fn call_doc<R>(
        &mut self,
        operation: &str,
        f: impl FnOnce(&roxmltree::Document<'_>) -> Result<R, AppError>,
    ) -> Result<R, AppError> {
        let response = self
            .session
            .post(&soap::envelope(operation))
            .map_err(PostError::into_app_error)?;
        with_response_doc(&response, f)
    }

    /// Runs a change whose every result must succeed, except those `ignored`.
    fn change(&mut self, operation: &str, ignored: Option<&str>) -> Result<(), AppError> {
        self.call_doc(operation, |document| {
            for message in soap::response_messages(document)? {
                if let Some(code) = soap::failure(message) {
                    if ignored != Some(code.as_str()) {
                        return Err(soap::response_error(&code));
                    }
                }
            }
            Ok(())
        })
    }

    fn get_items_operation(
        ids: &[String],
        fields: &[&str],
        mime: bool,
        body_type: Option<&str>,
    ) -> String {
        let fields: String = fields
            .iter()
            .map(|field| format!("<t:FieldURI FieldURI=\"{field}\"/>"))
            .collect();
        let fields = if fields.is_empty() {
            fields
        } else {
            format!("<t:AdditionalProperties>{fields}</t:AdditionalProperties>")
        };
        let mime = if mime {
            "<t:IncludeMimeContent>true</t:IncludeMimeContent>"
        } else {
            ""
        };
        let body_type = body_type
            .map(|bt| format!("<t:BodyType>{bt}</t:BodyType>"))
            .unwrap_or_default();
        format!(
            "<m:GetItem><m:ItemShape><t:BaseShape>IdOnly</t:BaseShape>{mime}{body_type}{fields}</m:ItemShape><m:ItemIds>{}</m:ItemIds></m:GetItem>",
            item_ids(ids)
        )
    }

    fn get_items_doc<R>(
        &mut self,
        ids: &[String],
        fields: &[&str],
        mime: bool,
        body_type: Option<&str>,
        f: impl FnOnce(&roxmltree::Document<'_>) -> Result<R, AppError>,
    ) -> Result<R, AppError> {
        let operation = Self::get_items_operation(ids, fields, mime, body_type);
        self.call_doc(&operation, f)
    }

    fn fetch_body_via_mime(&mut self, id: &str) -> Result<Option<BodyFetchWithMdn>, AppError> {
        self.get_items_doc(&[id.to_string()], &[], true, None, |document| {
            let Some(item) = result_item(soap::response_messages(document)?[0])? else {
                return Ok(None);
            };
            let content = value(item, "MimeContent");
            if content.is_empty() {
                return Ok(None);
            }
            let raw = BASE64_STANDARD
                .decode(content.trim())
                .map_err(|_| AppError::Validation("unreadable Exchange message".into()))?;
            ferryx_mail_core::mailbox::pop3::body(&raw).map(Some)
        })
    }

    /// Envelopes of those ids the server still has, and the ids it does not.
    fn envelopes(
        &mut self,
        ids: &[String],
    ) -> Result<(Vec<(String, ImapEnvelope)>, Vec<String>), AppError> {
        let mut found = Vec::new();
        let mut gone = Vec::new();
        for batch in ids.chunks(BATCH) {
            self.get_items_doc(batch, &ENVELOPE_FIELDS, false, None, |document| {
                let results = soap::response_messages(document)?;
                if results.len() != batch.len() {
                    return Err(AppError::Validation(
                        "Exchange answered for a different number of items".into(),
                    ));
                }
                for (id, message) in batch.iter().zip(results) {
                    match result_item(message)? {
                        Some(item) => found.push(envelope(item)),
                        None => gone.push(id.clone()),
                    }
                }
                Ok(())
            })?;
        }
        Ok((found, gone))
    }

    fn hierarchy(&mut self) -> Result<HashMap<String, RemoteFolder>, AppError> {
        let mut folders = HashMap::new();
        let mut state = String::new();
        loop {
            let resume = if state.is_empty() {
                String::new()
            } else {
                format!("<m:SyncState>{}</m:SyncState>", escape(&state))
            };
            let text = self.call(&format!(
                "<m:SyncFolderHierarchy><m:FolderShape><t:BaseShape>IdOnly</t:BaseShape><t:AdditionalProperties>\
<t:FieldURI FieldURI=\"folder:DisplayName\"/><t:FieldURI FieldURI=\"folder:ParentFolderId\"/><t:FieldURI FieldURI=\"folder:FolderClass\"/>\
</t:AdditionalProperties></m:FolderShape><m:SyncFolderId><t:DistinguishedFolderId Id=\"msgfolderroot\"/></m:SyncFolderId>{resume}</m:SyncFolderHierarchy>"
            ))?;
            let document = soap::parse(&text)?;
            let message = soap::response_messages(&document)?[0];
            if let Some(code) = soap::failure(message) {
                return Err(soap::response_error(&code));
            }
            let changes = child(message, "Changes")
                .into_iter()
                .flat_map(|changes| changes.children())
                .filter(|change| change.is_element());
            for change in changes {
                let Some(folder) = change.children().find(|node| node.is_element()) else {
                    continue;
                };
                let id = id_of(folder, "FolderId");
                if change.tag_name().name() == "Delete" {
                    folders.remove(&id_of(change, "FolderId"));
                    continue;
                }
                let class = value(folder, "FolderClass");
                folders.insert(
                    id,
                    RemoteFolder {
                        parent: id_of(folder, "ParentFolderId"),
                        name: value(folder, "DisplayName"),
                        mail: folder.tag_name().name() == "Folder"
                            && (class.is_empty() || class.starts_with("IPF.Note")),
                    },
                );
            }
            if value(message, "IncludesLastFolderInRange") != "false" {
                return Ok(folders);
            }
            let next = value(message, "SyncState");
            if next.is_empty() || next == state {
                return Err(AppError::Validation(
                    "Exchange did not advance the folder listing".into(),
                ));
            }
            state = next;
        }
    }

    fn special_folders(&mut self) -> Result<HashMap<String, &'static str>, AppError> {
        let ids: String = DISTINGUISHED
            .iter()
            .map(|(name, _)| format!("<t:DistinguishedFolderId Id=\"{name}\"/>"))
            .collect();
        let text = self.call(&format!(
            "<m:GetFolder><m:FolderShape><t:BaseShape>IdOnly</t:BaseShape></m:FolderShape><m:FolderIds>{ids}</m:FolderIds></m:GetFolder>"
        ))?;
        let document = soap::parse(&text)?;
        let mut special = HashMap::new();
        for ((_, attribute), message) in DISTINGUISHED
            .iter()
            .zip(soap::response_messages(&document)?)
        {
            let folder = child(message, "Folders")
                .and_then(|list| list.children().find(|node| node.is_element()));
            match soap::failure(message) {
                // A mailbox need not have each of them.
                Some(code) if code == "ErrorFolderNotFound" => {}
                // Anything else would rename the Inbox or lose a role for this pass.
                Some(code) => return Err(soap::response_error(&code)),
                None => {
                    if let Some(folder) = folder {
                        special.insert(id_of(folder, "FolderId"), *attribute);
                    }
                }
            }
        }
        Ok(special)
    }

    fn load_folders(&mut self) -> Result<Vec<FolderMetadata>, AppError> {
        let remote = self.hierarchy()?;
        let special = self.special_folders()?;
        let segment = |id: &str, folder: &RemoteFolder| {
            if special.get(id) == Some(&"\\Inbox") {
                INBOX.to_string()
            } else {
                encode_segment(&folder.name)
            }
        };
        let mut folders = Vec::new();
        let mut ids = HashMap::new();
        for (id, folder) in remote.iter().filter(|(_, folder)| folder.mail) {
            let mut path = segment(id, folder);
            let mut parent = folder.parent.as_str();
            for _ in 0..MAX_DEPTH {
                let Some(above) = remote.get(parent) else {
                    break;
                };
                path = format!("{}/{path}", segment(parent, above));
                parent = above.parent.as_str();
            }
            ids.insert(path.clone(), id.clone());
            folders.push(FolderMetadata {
                raw_path: path,
                display_name: folder.name.clone(),
                attributes: special
                    .get(id)
                    .into_iter()
                    .map(|attribute| attribute.to_string())
                    .collect(),
                is_selectable: true,
                is_canonical: true,
                delimiter: Some("/".to_string()),
            });
        }
        folders.sort_by(|left, right| left.raw_path.cmp(&right.raw_path));
        self.folder_ids = ids;
        Ok(folders)
    }

    fn folder_id(&mut self, path: &str) -> Result<String, AppError> {
        if !self.folder_ids.contains_key(path) {
            self.load_folders()?;
        }
        self.folder_ids
            .get(path)
            .cloned()
            .ok_or_else(|| AppError::NotFound(format!("mail folder {}", split_path(path).1)))
    }

    /// Every change since `state`, or `None` when the server no longer accepts it.
    fn sync_items(
        &mut self,
        folder_id: &str,
        state: Option<&str>,
    ) -> Result<Option<Listing>, AppError> {
        let mut state = state.unwrap_or_default().to_string();
        let mut order = Vec::new();
        // The latest change of each id: true while it is in the folder.
        let mut latest: HashMap<String, bool> = HashMap::new();
        loop {
            let resume = if state.is_empty() {
                String::new()
            } else {
                format!("<m:SyncState>{}</m:SyncState>", escape(&state))
            };
            let text = self.call(&format!(
                "<m:SyncFolderItems><m:ItemShape><t:BaseShape>IdOnly</t:BaseShape></m:ItemShape><m:SyncFolderId>{}</m:SyncFolderId>{resume}<m:MaxChangesReturned>{PAGE}</m:MaxChangesReturned></m:SyncFolderItems>",
                folder_ref(folder_id)
            ))?;
            let document = soap::parse(&text)?;
            let message = soap::response_messages(&document)?[0];
            match soap::failure(message) {
                Some(code) if code == "ErrorInvalidSyncStateData" => return Ok(None),
                Some(code) => return Err(soap::response_error(&code)),
                None => {}
            }
            let changes = child(message, "Changes")
                .into_iter()
                .flat_map(|changes| changes.children())
                .filter(|change| change.is_element());
            for change in changes {
                let kind = change.tag_name().name();
                // Create and Update wrap the item; Delete and ReadFlagChange name it.
                let holder = if matches!(kind, "Create" | "Update") {
                    change.children().find(|node| node.is_element())
                } else {
                    Some(change)
                };
                let id = holder.map(|node| id_of(node, "ItemId")).unwrap_or_default();
                if id.is_empty() {
                    continue;
                }
                if latest.insert(id.clone(), kind != "Delete").is_none() {
                    order.push(id);
                }
            }
            let next = value(message, "SyncState");
            if next.is_empty() {
                return Err(AppError::Validation(
                    "Exchange ended a listing without a sync state".into(),
                ));
            }
            let last = value(message, "IncludesLastItemInRange") != "false";
            if !last && next == state {
                return Err(AppError::Validation(
                    "Exchange did not advance the message listing".into(),
                ));
            }
            state = next;
            if last {
                let (present, removed) = order
                    .into_iter()
                    .partition(|id| latest.get(id) == Some(&true));
                return Ok(Some(Listing {
                    present,
                    removed,
                    state,
                }));
            }
        }
    }

    /// Asks Exchange to deliver, exactly once. Anything that leaves open whether it did is
    /// [`AppError::DeliveryUncertain`], which the engine never replays by itself.
    fn submit(&mut self, operation: &str) -> Result<(), AppError> {
        // Everything that can fail without sending (address, version, sign-in) fails here.
        self.connect()?;
        // The message goes on a connection signed in just now, not an idle one.
        self.session.reauthenticate();
        let response =
            self.session
                .post(&soap::envelope(operation))
                .map_err(|error| match error {
                    PostError::Refused(error) => error,
                    PostError::Uncertain(message) => AppError::DeliveryUncertain(message),
                })?;
        let uncertain = || {
            AppError::DeliveryUncertain(format!("Exchange answered {} to a send", response.status))
        };
        // Only an Exchange response code says why it did not send; a bare SOAP fault
        // such as `s:Server` leaves that open.
        let definite = |code: &str| {
            let name = code.rsplit(':').next().unwrap_or(code);
            if !name.starts_with("Error") || MAYBE_SENT.contains(&name) {
                uncertain()
            } else {
                soap::response_error(code)
            }
        };
        match response.status {
            200 => {
                let text = soap::text_of(&response.body).map_err(|_| uncertain())?;
                let document = soap::parse(&text).map_err(|_| uncertain())?;
                if let Some(code) = soap::fault_code(&document) {
                    return Err(definite(&code));
                }
                let results = soap::response_messages(&document).map_err(|_| uncertain())?;
                match soap::failure(results[0]) {
                    Some(code) => Err(definite(&code)),
                    None => Ok(()),
                }
            }
            500 => {
                let text = soap::text_of(&response.body).map_err(|_| uncertain())?;
                let document = soap::parse(&text).map_err(|_| uncertain())?;
                Err(soap::fault_code(&document).map_or_else(uncertain, |code| definite(&code)))
            }
            501..=599 => Err(uncertain()),
            _ => Err(read_response(&response).err().unwrap_or_else(uncertain)),
        }
    }
}

impl<T: EwsTransport> MailboxBackend for EwsBackend<T> {
    fn capabilities(&self) -> Capabilities {
        MailProtocol::Ews.capabilities()
    }

    fn connect(&mut self) -> Result<(), AppError> {
        self.change(
            "<m:GetFolder><m:FolderShape><t:BaseShape>IdOnly</t:BaseShape></m:FolderShape><m:FolderIds><t:DistinguishedFolderId Id=\"inbox\"/></m:FolderIds></m:GetFolder>",
            None,
        )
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
        let mut full = request.sync_state.is_none();
        let mut listing = self.sync_items(&folder_id, request.sync_state)?;
        if listing.is_none() && !full {
            full = true;
            listing = self.sync_items(&folder_id, None)?;
        }
        let listing = listing
            .ok_or_else(|| AppError::Network("Exchange could not start a new listing".into()))?;
        let (mut found, gone) = self.envelopes(&listing.present)?;
        let mut removed = listing.removed;
        removed.extend(gone);
        // A new full listing names everything the folder holds: what it does not name
        // is gone. Known ids keep their UIDs, so nothing is stored twice.
        if full {
            let present: HashSet<&String> = listing.present.iter().collect();
            let listed: HashSet<String> = removed.iter().cloned().collect();
            removed.extend(
                request
                    .known_remote_ids
                    .iter()
                    .filter(|id| !present.contains(id) && !listed.contains(*id))
                    .cloned(),
            );
        }
        // Oldest first, so the store numbers newer messages higher.
        found.sort_by(|left, right| left.0.cmp(&right.0));
        let messages: Vec<ImapEnvelope> = found.into_iter().map(|(_, envelope)| envelope).collect();
        Ok(MessageList {
            exists: u32::try_from(messages.len()).unwrap_or(u32::MAX),
            messages,
            epoch: EPOCH,
            sync_state: Some(listing.state),
            removed,
        })
    }

    fn fetch_body(
        &mut self,
        _folder: &str,
        message: &MessageRef,
    ) -> Result<Option<BodyFetchWithMdn>, AppError> {
        let id = remote_id(message)?.to_string();
        let fast = self.get_items_doc(
            &[id.clone()],
            &BODY_FIELDS,
            false,
            Some("Best"),
            |document| {
                let result = soap::response_messages(document)?[0];
                if let Some(code) = soap::failure(result) {
                    if code == "ErrorItemNotFound" {
                        return Ok(FastBodyOutcome::NotFound);
                    }
                    if is_property_schema_error(&code) {
                        return Ok(FastBodyOutcome::FallbackToMime);
                    }
                    return Err(soap::response_error(&code));
                }
                let Some(item) = result_item(result)? else {
                    return Ok(FastBodyOutcome::NotFound);
                };
                Ok(extract_fast_body(item))
            },
        );

        match fast {
            Ok(FastBodyOutcome::Found(body)) => Ok(Some(body)),
            Ok(FastBodyOutcome::NotFound) => Ok(None),
            Ok(FastBodyOutcome::FallbackToMime) => self.fetch_body_via_mime(&id),
            Err(err)
                if err.to_string().contains("ErrorInvalidPropertyRequest")
                    || err.to_string().contains("ErrorSchemaValidation") =>
            {
                self.fetch_body_via_mime(&id)
            }
            Err(err) => Err(err),
        }
    }

    fn fetch_attachment(
        &mut self,
        _folder: &str,
        _message: &MessageRef,
        part_id: &str,
    ) -> Result<Vec<u8>, AppError> {
        let operation = format!(
            "<m:GetAttachment><m:AttachmentShape><t:IncludeMimeContent>true</t:IncludeMimeContent></m:AttachmentShape><m:AttachmentIds><t:AttachmentId Id=\"{}\"/></m:AttachmentIds></m:GetAttachment>",
            escape(part_id)
        );
        self.call_doc(&operation, |document| {
            let message = soap::response_messages(document)?[0];
            if let Some(code) = soap::failure(message) {
                return Err(soap::response_error(&code));
            }
            // A file carries Content, empty for an empty file; an attached item carries its MIME.
            let content = message
                .descendants()
                .find(|node| matches!(node.tag_name().name(), "Content" | "MimeContent"))
                .ok_or_else(|| AppError::Validation("Exchange returned no attachment".into()))?
                .text()
                .unwrap_or_default();
            BASE64_STANDARD
                .decode(content.trim())
                .map_err(|_| AppError::Validation("unreadable Exchange attachment".into()))
        })
    }

    fn message_flags(
        &mut self,
        _folder: &str,
        messages: &[MessageRef],
    ) -> Result<UidFlagsSnapshot, AppError> {
        let mut snapshot = Vec::new();
        for batch in messages.chunks(BATCH) {
            self.get_items_doc(
                &remote_ids(batch)?,
                &["message:IsRead", "item:Flag"],
                false,
                None,
                |document| {
                    for (message, result) in batch.iter().zip(soap::response_messages(document)?) {
                        if let Some(item) = result_item(result)? {
                            snapshot.push((message.uid, is_read(item), is_flagged(item)));
                        }
                    }
                    Ok(())
                },
            )?;
        }
        Ok((snapshot, EPOCH))
    }

    fn set_flag(
        &mut self,
        _folder: &str,
        messages: &[MessageRef],
        flag: MessageFlag,
        set: bool,
    ) -> Result<(), AppError> {
        let (field, update) = match flag {
            MessageFlag::Seen => ("message:IsRead", format!("<t:IsRead>{set}</t:IsRead>")),
            MessageFlag::Flagged => (
                "item:Flag",
                format!(
                    "<t:Flag><t:FlagStatus>{}</t:FlagStatus></t:Flag>",
                    if set { "Flagged" } else { "NotFlagged" }
                ),
            ),
            // Exchange decides what is a draft; it cannot be changed afterwards.
            MessageFlag::Draft => return Err(AppError::Unsupported(MailboxOperation::Flags)),
        };
        for batch in messages.chunks(BATCH) {
            // A change needs the item's current change key.
            let changes = self.get_items_doc(&remote_ids(batch)?, &[], false, None, |document| {
                let mut changes = String::new();
                for result in soap::response_messages(document)? {
                    // As with an IMAP STORE, a message that is gone is nothing to change.
                    let Some(item) = result_item(result)? else {
                        continue;
                    };
                    let id = child(item, "ItemId");
                    let attribute = |name: &str| {
                        escape(id.and_then(|id| id.attribute(name)).unwrap_or_default())
                    };
                    changes.push_str(&format!(
                        "<t:ItemChange><t:ItemId Id=\"{}\" ChangeKey=\"{}\"/><t:Updates><t:SetItemField><t:FieldURI FieldURI=\"{field}\"/><t:Message>{update}</t:Message></t:SetItemField></t:Updates></t:ItemChange>",
                        attribute("Id"),
                        attribute("ChangeKey"),
                    ));
                }
                Ok(changes)
            })?;
            if changes.is_empty() {
                continue;
            }
            self.change(
                &format!("<m:UpdateItem MessageDisposition=\"SaveOnly\" ConflictResolution=\"AlwaysOverwrite\" SuppressReadReceipts=\"true\"><m:ItemChanges>{changes}</m:ItemChanges></m:UpdateItem>"),
                Some("ErrorItemNotFound"),
            )?;
        }
        Ok(())
    }

    fn move_messages(
        &mut self,
        _folder: &str,
        messages: &[MessageRef],
        target: &str,
    ) -> Result<(), AppError> {
        let destination = folder_ref(&self.folder_id(target)?);
        for batch in messages.chunks(BATCH) {
            let ids = item_ids(&remote_ids(batch)?);
            self.change(
                &format!("<m:MoveItem><m:ToFolderId>{destination}</m:ToFolderId><m:ItemIds>{ids}</m:ItemIds></m:MoveItem>"),
                // A replayed move finds its items gone; the rest of the batch still moves.
                Some("ErrorItemNotFound"),
            )?;
        }
        Ok(())
    }

    fn delete_messages(&mut self, _folder: &str, messages: &[MessageRef]) -> Result<(), AppError> {
        for batch in messages.chunks(BATCH) {
            let ids = item_ids(&remote_ids(batch)?);
            self.change(
                &format!("<m:DeleteItem DeleteType=\"HardDelete\" SendMeetingCancellations=\"SendToNone\" AffectedTaskOccurrences=\"AllOccurrences\" SuppressReadReceipts=\"true\"><m:ItemIds>{ids}</m:ItemIds></m:DeleteItem>"),
                Some("ErrorItemNotFound"),
            )?;
        }
        Ok(())
    }

    fn append(
        &mut self,
        folder: &str,
        content: &[u8],
        flags: &[MessageFlag],
    ) -> Result<(), AppError> {
        let destination = folder_ref(&self.folder_id(folder)?);
        // Without PR_MESSAGE_FLAGS an imported message is shown as an unsent draft.
        let state = if flags.contains(&MessageFlag::Draft) {
            String::new()
        } else {
            format!(
                "<t:ExtendedProperty><t:ExtendedFieldURI PropertyTag=\"0x0E07\" PropertyType=\"Integer\"/><t:Value>{}</t:Value></t:ExtendedProperty>",
                u8::from(flags.contains(&MessageFlag::Seen))
            )
        };
        self.change(
            &format!(
                "<m:CreateItem MessageDisposition=\"SaveOnly\"><m:SavedItemFolderId>{destination}</m:SavedItemFolderId><m:Items><t:Message>{}{state}</t:Message></m:Items></m:CreateItem>",
                mime_content(content)
            ),
            None,
        )
    }

    fn find_by_message_id(
        &mut self,
        folder: &str,
        message_id: &str,
    ) -> Result<Option<MessageRef>, AppError> {
        let parent = folder_ref(&self.folder_id(folder)?);
        let text = self.call(&format!(
            "<m:FindItem Traversal=\"Shallow\"><m:ItemShape><t:BaseShape>IdOnly</t:BaseShape></m:ItemShape><m:IndexedPageItemView MaxEntriesReturned=\"1\" Offset=\"0\" BasePoint=\"Beginning\"/><m:Restriction><t:IsEqualTo><t:FieldURI FieldURI=\"message:InternetMessageId\"/><t:FieldURIOrConstant><t:Constant Value=\"{}\"/></t:FieldURIOrConstant></t:IsEqualTo></m:Restriction><m:ParentFolderIds>{parent}</m:ParentFolderIds></m:FindItem>",
            escape(message_id)
        ))?;
        let document = soap::parse(&text)?;
        let message = soap::response_messages(&document)?[0];
        if let Some(code) = soap::failure(message) {
            return Err(soap::response_error(&code));
        }
        Ok(soap::find(&document, "ItemId")
            .and_then(|id| id.attribute("Id"))
            .map(|id| MessageRef {
                uid: 0,
                remote_id: Some(id.to_string()),
            }))
    }

    fn fetch_envelopes(
        &mut self,
        _folder: &str,
        messages: &[MessageRef],
    ) -> Result<Vec<ImapEnvelope>, AppError> {
        let (found, _) = self.envelopes(&remote_ids(messages)?)?;
        Ok(found.into_iter().map(|(_, envelope)| envelope).collect())
    }

    fn send(&mut self, message: &OutgoingMessage<'_>) -> Result<Vec<u8>, AppError> {
        let mime = ferryx_mail_core::smtp_client::format_for_submission(message)?;
        let blind: String = message
            .bcc
            .iter()
            .map(|recipient| {
                format!(
                    "<t:Mailbox><t:EmailAddress>{}</t:EmailAddress></t:Mailbox>",
                    escape(bare_address(recipient))
                )
            })
            .collect();
        let blind = if blind.is_empty() {
            blind
        } else {
            format!("<t:BccRecipients>{blind}</t:BccRecipients>")
        };
        // The engine files its own copy in Sent, so Exchange only sends.
        self.submit(&format!(
            "<m:CreateItem MessageDisposition=\"SendOnly\"><m:Items><t:Message>{}{blind}</t:Message></m:Items></m:CreateItem>",
            mime_content(&mime)
        ))?;
        Ok(mime)
    }
}

#[cfg(test)]
mod tests;
