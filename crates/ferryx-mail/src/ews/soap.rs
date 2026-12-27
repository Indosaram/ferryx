//! EWS SOAP messages: building requests and reading bounded responses. The parser
//! refuses DTDs, so no entity, internal or external, is ever expanded.

use ferryx_mail_core::error::AppError;
use roxmltree::{Document, Node, ParsingOptions};

/// Above this a response is refused. It leaves room for one large message as base64.
pub(super) const MAX_RESPONSE: usize = 100 * 1024 * 1024;
const MAX_NODES: u32 = 500_000;

/// Text that is safe inside an element or a quoted attribute.
pub(super) fn escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            '\t' | '\n' | '\r' => escaped.push(character),
            // XML 1.0 has no way to carry other control characters.
            character if character < ' ' => {}
            character => escaped.push(character),
        }
    }
    escaped
}

/// A request for Exchange 2016 and later; every one of them accepts this schema.
pub(super) fn envelope(operation: &str) -> Vec<u8> {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<soap:Envelope xmlns:soap=\"http://schemas.xmlsoap.org/soap/envelope/\" \
xmlns:t=\"http://schemas.microsoft.com/exchange/services/2006/types\" \
xmlns:m=\"http://schemas.microsoft.com/exchange/services/2006/messages\">\
<soap:Header><t:RequestServerVersion Version=\"Exchange2013_SP1\"/></soap:Header>\
<soap:Body>{operation}</soap:Body></soap:Envelope>"
    )
    .into_bytes()
}

/// Exchange writes control characters found in mail as numeric references that XML
/// forbids; one of them would otherwise make a whole folder unreadable.
fn drop_forbidden_references(xml: &str) -> String {
    let mut clean = String::with_capacity(xml.len());
    let mut rest = xml;
    while let Some(start) = rest.find("&#") {
        clean.push_str(&rest[..start]);
        rest = &rest[start..];
        let forbidden = rest
            .bytes()
            .take(12)
            .position(|byte| byte == b';')
            .and_then(|end| {
                let number = &rest[2..end];
                let code = match number.strip_prefix('x') {
                    Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                    None => number.parse().ok()?,
                };
                let allowed = matches!(code, 0x9 | 0xA | 0xD | 0x20..=0xD7FF | 0xE000..=0xFFFD)
                    || (0x10000..=0x10FFFF).contains(&code);
                (!allowed).then_some(end)
            });
        match forbidden {
            Some(end) => rest = &rest[end + 1..],
            None => {
                clean.push_str("&#");
                rest = &rest[2..];
            }
        }
    }
    clean.push_str(rest);
    clean
}

/// The response body as text ready for [`parse`].
pub(super) fn text_of(body: &[u8]) -> Result<String, AppError> {
    if body.len() > MAX_RESPONSE {
        return Err(AppError::Validation(
            "the Exchange response is too large".into(),
        ));
    }
    let text = std::str::from_utf8(body)
        .map_err(|_| AppError::Validation("the Exchange response is not UTF-8".into()))?;
    Ok(drop_forbidden_references(
        text.trim_start_matches('\u{feff}'),
    ))
}

pub(super) fn parse(text: &str) -> Result<Document<'_>, AppError> {
    let options = ParsingOptions {
        allow_dtd: false,
        nodes_limit: MAX_NODES,
        ..ParsingOptions::default()
    };
    Document::parse_with_options(text, options)
        .map_err(|error| AppError::Validation(format!("unreadable Exchange response: {error}")))
}

/// The first child element with this local name.
pub(super) fn child<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Option<Node<'a, 'input>> {
    node.children()
        .find(|child| child.is_element() && child.tag_name().name() == name)
}

/// The text of the child `name`, or nothing.
pub(super) fn value(node: Node<'_, '_>, name: &str) -> String {
    child(node, name)
        .and_then(|child| child.text())
        .unwrap_or_default()
        .to_string()
}

pub(super) fn find<'a, 'input>(
    document: &'a Document<'input>,
    name: &str,
) -> Option<Node<'a, 'input>> {
    document
        .descendants()
        .find(|node| node.is_element() && node.tag_name().name() == name)
}

/// The per-item results of an operation, in request order.
pub(super) fn response_messages<'a, 'input>(
    document: &'a Document<'input>,
) -> Result<Vec<Node<'a, 'input>>, AppError> {
    find(document, "ResponseMessages")
        .map(|list| {
            list.children()
                .filter(|node| node.is_element())
                .collect::<Vec<_>>()
        })
        .filter(|list| !list.is_empty())
        .ok_or_else(|| AppError::Validation("the Exchange response has no result".into()))
}

/// The response code of a failed result; `None` for success and warnings.
pub(super) fn failure(message: Node<'_, '_>) -> Option<String> {
    (message.attribute("ResponseClass") == Some("Error")).then(|| value(message, "ResponseCode"))
}

/// The response code of a SOAP fault, which rejects the request as a whole.
pub(super) fn fault_code(document: &Document<'_>) -> Option<String> {
    let fault = find(document, "Fault")?;
    Some(
        child(fault, "detail")
            .map(|detail| value(detail, "ResponseCode"))
            .filter(|code| !code.is_empty())
            .unwrap_or_else(|| value(fault, "faultcode")),
    )
}

pub(super) fn response_error(code: &str) -> AppError {
    match code {
        "ErrorItemNotFound" | "ErrorFolderNotFound" => {
            AppError::NotFound(format!("Exchange: {code}"))
        }
        "ErrorServerBusy" => AppError::Network("Exchange is busy; try again later".into()),
        "ErrorAccessDenied" => AppError::Validation(
            "Exchange denied access. An administrator may have turned off Exchange Web Services for this mailbox.".into(),
        ),
        code => AppError::Validation(format!("Exchange refused the request: {code}")),
    }
}
