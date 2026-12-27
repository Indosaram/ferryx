//! Writing messages: submission, which must never be repeated once the server may have
//! accepted it, and drafts, including attachments too large for one request.

use base64::prelude::BASE64_STANDARD;
use base64::Engine as _;
use ferryx_mail_core::error::AppError;
use mail_parser::{MessageParser, MimeHeaders, PartType};
use serde_json::{json, Value};

use super::http::{
    execute_with_retry, status_error, GraphRequest, GraphTransport, Method, TransportError,
};
use super::{graph_link, parse, text, url, GraphBackend};

/// Above this a message exceeds the 4 MB request once base64 encoded.
pub(super) const MIME_LIMIT: usize = 3_000_000;
/// Attachments from this size need an upload session.
const SESSION_FROM: usize = 3 * 1024 * 1024;
const MAX_ATTACHMENT: usize = 150 * 1024 * 1024;
/// A multiple of 320 KiB below 4 MB.
const CHUNK: usize = 12 * 320 * 1024;

fn recipients(list: Option<&mail_parser::Address<'_>>) -> Vec<Value> {
    list.map(|list| {
        list.iter()
            .filter_map(|address| {
                let email = address.address()?;
                Some(json!({ "emailAddress": { "address": email, "name": address.name() } }))
            })
            .collect()
    })
    .unwrap_or_default()
}

impl<T: GraphTransport> GraphBackend<T> {
    /// Asks the server to deliver. Anything that leaves open whether it did is
    /// [`AppError::DeliveryUncertain`], which the engine never replays by itself.
    pub(super) fn submit(
        &self,
        address: String,
        content_type: &str,
        body: Vec<u8>,
    ) -> Result<(), AppError> {
        let response = self
            .request(Method::Post, address, content_type, body)
            .map_err(|error| match error {
                TransportError::NotSent(message) => {
                    AppError::Network(format!("Microsoft Graph: {message}"))
                }
                TransportError::Uncertain(message) => AppError::DeliveryUncertain(message),
            })?;
        match response.status {
            200..=299 => Ok(()),
            500..=599 => Err(AppError::DeliveryUncertain(format!(
                "Microsoft Graph answered {} to a send",
                response.status
            ))),
            _ => Err(status_error(&response)),
        }
    }

    /// Stores the RFC 5322 message as a draft in the collection at `path` and returns
    /// its id.
    pub(super) fn create_message(&self, path: &[&str], mime: &[u8]) -> Result<String, AppError> {
        if mime.len() < MIME_LIMIT {
            let response = self
                .request(
                    Method::Post,
                    url(path, &[])?,
                    "text/plain",
                    BASE64_STANDARD.encode(mime).into_bytes(),
                )
                .map_err(super::transport_error)?;
            return match response.status {
                200..=299 => Ok(text(&parse::<Value>(&response)?, "/id")),
                _ => Err(status_error(&response)),
            };
        }
        let parsed = MessageParser::default()
            .parse(mime)
            .ok_or_else(|| AppError::Validation("unreadable message".into()))?;
        let html = parsed
            .html_part(0)
            .is_some_and(|part| matches!(part.body, PartType::Html(_)));
        let content = if html {
            parsed.body_html(0)
        } else {
            parsed.body_text(0)
        };
        let mut draft = json!({
            "subject": parsed.subject().unwrap_or_default(),
            "body": {
                "contentType": if html { "html" } else { "text" },
                "content": content.unwrap_or_default(),
            },
            "toRecipients": recipients(parsed.to()),
            "ccRecipients": recipients(parsed.cc()),
            "bccRecipients": recipients(parsed.bcc()),
            "isReadReceiptRequested": parsed.header_raw("Disposition-Notification-To").is_some(),
        });
        // Threading headers can only be set through their MAPI properties.
        let properties: Vec<Value> = [
            ("String 0x1042", "In-Reply-To"),
            ("String 0x1039", "References"),
        ]
        .into_iter()
        .filter_map(|(id, header)| {
            let value = parsed.header_raw(header)?.trim().to_string();
            Some(json!({ "id": id, "value": value }))
        })
        .collect();
        if !properties.is_empty() {
            draft["singleValueExtendedProperties"] = Value::Array(properties);
        }
        if parsed
            .attachments()
            .any(|part| part.contents().len() > MAX_ATTACHMENT)
        {
            return Err(AppError::Validation(
                "Microsoft 365 attachments are limited to 150 MB".into(),
            ));
        }
        let response = self.call(Method::Post, url(path, &[])?, Some(&draft))?;
        let id = text(&parse::<Value>(&response)?, "/id");
        for part in parsed.attachments() {
            let content_type = part.content_type().map_or_else(
                || "application/octet-stream".to_string(),
                |kind| {
                    format!(
                        "{}/{}",
                        kind.ctype(),
                        kind.subtype().unwrap_or("octet-stream")
                    )
                },
            );
            let mut item = json!({
                "name": part.attachment_name().unwrap_or("attachment"),
                "contentType": content_type,
            });
            if let Some(content_id) = part.content_id() {
                item["contentId"] = json!(content_id);
                item["isInline"] = json!(true);
            }
            if let Err(error) = self.attach(&id, item, part.contents()) {
                // Nothing was sent; do not leave half a message behind.
                if let Ok(address) = url(&["me", "messages", &id], &[]) {
                    if let Err(cleanup) = self.call(Method::Delete, address, None) {
                        log::warn!("Microsoft Graph: incomplete draft kept: {cleanup}");
                    }
                }
                return Err(error);
            }
        }
        Ok(id)
    }

    fn attach(&self, id: &str, mut item: Value, data: &[u8]) -> Result<(), AppError> {
        if data.len() < SESSION_FROM {
            item["@odata.type"] = json!("#microsoft.graph.fileAttachment");
            item["contentBytes"] = json!(BASE64_STANDARD.encode(data));
            let address = url(&["me", "messages", id, "attachments"], &[])?;
            return self.call(Method::Post, address, Some(&item)).map(drop);
        }
        item["attachmentType"] = json!("file");
        item["size"] = json!(data.len());
        let address = url(
            &["me", "messages", id, "attachments", "createUploadSession"],
            &[],
        )?;
        let response = self.call(
            Method::Post,
            address,
            Some(&json!({ "AttachmentItem": item })),
        )?;
        let upload = text(&parse::<Value>(&response)?, "/uploadUrl");
        // The session URL is on an Outlook host and authorizes itself.
        if graph_link(&upload).is_err() && !upload.starts_with("https://outlook.") {
            return Err(AppError::Validation(
                "Microsoft Graph returned a foreign upload address".into(),
            ));
        }
        for (index, chunk) in data.chunks(CHUNK).enumerate() {
            let start = index * CHUNK;
            let request = GraphRequest {
                method: Method::Put,
                url: upload.clone(),
                headers: vec![
                    ("Content-Type", "application/octet-stream".to_string()),
                    (
                        "Content-Range",
                        format!("bytes {start}-{}/{}", start + chunk.len() - 1, data.len()),
                    ),
                ],
                body: chunk.to_vec(),
                authorize: false,
            };
            let response =
                execute_with_retry(&self.transport, &self.mailbox, &request, &self.token)
                    .map_err(super::transport_error)?;
            if !(200..=299).contains(&response.status) {
                return Err(status_error(&response));
            }
        }
        Ok(())
    }
}
