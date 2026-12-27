use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use ferryx_mail_core::mailbox::ListRange;

use super::*;

/// Answers requests in the order given and records what was asked.
#[derive(Default)]
struct FakeGraph {
    answers: Mutex<VecDeque<Result<GraphResponse, TransportError>>>,
    requests: Mutex<Vec<GraphRequest>>,
    pauses: Mutex<Vec<Duration>>,
}

impl GraphTransport for FakeGraph {
    fn execute(
        &self,
        request: &GraphRequest,
        _token: &str,
    ) -> Result<GraphResponse, TransportError> {
        self.requests.lock().unwrap().push(request.clone());
        self.answers
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected request")
    }

    fn pause(&self, duration: Duration) {
        self.pauses.lock().unwrap().push(duration);
    }
}

fn status(status: u16, body: Value) -> Result<GraphResponse, TransportError> {
    Ok(GraphResponse {
        status,
        retry_after: None,
        body: serde_json::to_vec(&body).unwrap(),
    })
}

fn ok(body: Value) -> Result<GraphResponse, TransportError> {
    status(200, body)
}

fn throttled(seconds: u64) -> Result<GraphResponse, TransportError> {
    Ok(GraphResponse {
        status: 429,
        retry_after: Some(seconds),
        body: Vec::new(),
    })
}

/// Each test names its own mailbox, because throttling is remembered per mailbox.
fn backend(
    mailbox: &str,
    answers: Vec<Result<GraphResponse, TransportError>>,
) -> GraphBackend<FakeGraph> {
    let fake = FakeGraph {
        answers: Mutex::new(answers.into()),
        ..FakeGraph::default()
    };
    let mut backend = GraphBackend::new(fake, "token".into(), mailbox.into());
    backend.folder_ids.insert("INBOX".into(), "inbox-id".into());
    backend
        .folder_ids
        .insert("Archive".into(), "archive-id".into());
    backend
}

fn requests(backend: &GraphBackend<FakeGraph>) -> Vec<GraphRequest> {
    backend.transport.requests.lock().unwrap().clone()
}

fn entry(id: &str, received: &str) -> Value {
    json!({
        "id": id,
        "subject": id,
        "receivedDateTime": received,
        "internetMessageId": format!("<{id}@example.com>"),
        "isRead": false,
    })
}

fn delta_link(token: &str) -> String {
    format!("{BASE}/me/mailFolders/inbox-id/messages/delta?$deltatoken={token}")
}

fn message(id: &str) -> MessageRef {
    MessageRef {
        uid: 1,
        remote_id: Some(id.into()),
    }
}

fn outgoing<'a>(
    to: &'a [String],
    attachments: &'a [ferryx_mail_core::smtp_client::ComposeAttachment],
) -> OutgoingMessage<'a> {
    OutgoingMessage {
        use_xoauth2: true,
        from: "me@example.com",
        to,
        cc: &[],
        bcc: &[],
        subject: "hello",
        body_text: Some("body"),
        body_html: None,
        in_reply_to: None,
        references: None,
        read_receipt_to: None,
        attachments,
        calendar_alternative: None,
    }
}

#[test]
fn a_listing_follows_pages_asks_for_immutable_ids_and_returns_the_delta_link() {
    let mut backend = backend(
        "pages",
        vec![
            ok(json!({
                "value": [entry("new", "2026-02-02T00:00:00Z")],
                "@odata.nextLink": delta_link("page"),
            })),
            ok(json!({
                "value": [entry("old", "2026-01-01T00:00:00Z"), {"id": "x", "@removed": {}}],
                "@odata.deltaLink": delta_link("one"),
            })),
        ],
    );

    let list = backend
        .list_messages("INBOX", ListRequest::range(ListRange::After(0)))
        .unwrap();

    let ids: Vec<_> = list
        .messages
        .iter()
        .map(|message| message.remote_id.clone().unwrap())
        .collect();
    assert_eq!(ids, ["old", "new"]);
    assert_eq!(list.removed, ["x"]);
    assert_eq!(list.sync_state, Some(delta_link("one")));
    assert!(requests(&backend).iter().all(|request| request
        .headers
        .iter()
        .any(|(name, value)| *name == "Prefer" && value.contains("ImmutableId"))));
}

#[test]
fn an_expired_delta_link_reconciles_the_whole_folder_once() {
    let known = vec!["kept".to_string(), "deleted".to_string()];
    let mut backend = backend(
        "expired",
        vec![
            status(410, json!({"error": {"code": "syncStateNotFound"}})),
            ok(json!({
                "value": [
                    entry("kept", "2026-01-01T00:00:00Z"),
                    entry("added", "2026-02-01T00:00:00Z"),
                ],
                "@odata.deltaLink": delta_link("fresh"),
            })),
        ],
    );

    let list = backend
        .list_messages(
            "INBOX",
            ListRequest {
                range: ListRange::After(0),
                sync_state: Some(&delta_link("stale")),
                known_remote_ids: &known,
            },
        )
        .unwrap();

    assert_eq!(list.messages.len(), 2);
    assert_eq!(list.removed, ["deleted"]);
    assert_eq!(list.sync_state, Some(delta_link("fresh")));
    assert!(!requests(&backend)[1].url.contains("deltatoken"));
}

#[test]
fn a_stored_link_outside_graph_is_never_sent_the_token() {
    let mut backend = backend("foreign", Vec::new());
    let result = backend.list_messages(
        "INBOX",
        ListRequest {
            range: ListRange::After(0),
            sync_state: Some("https://graph.microsoft.com.evil.example/v1.0/x"),
            known_remote_ids: &[],
        },
    );
    assert!(matches!(result, Err(AppError::Validation(_))));
    assert!(requests(&backend).is_empty());
}

#[test]
fn throttling_waits_as_retry_after_says() {
    let mut backend = backend(
        "short-throttle",
        vec![throttled(7), ok(json!({"id": "inbox"}))],
    );

    backend.connect().unwrap();

    assert_eq!(
        *backend.transport.pauses.lock().unwrap(),
        [Duration::from_secs(7)]
    );
}

#[test]
fn a_long_retry_after_is_reported_and_keeps_later_calls_away() {
    let mut backend = backend("long-throttle", vec![throttled(600)]);

    assert!(
        matches!(backend.connect(), Err(AppError::Network(message)) if message.contains("600"))
    );
    assert!(matches!(backend.connect(), Err(AppError::Network(_))));

    assert_eq!(requests(&backend).len(), 1);
}

#[test]
fn a_denied_permission_says_an_administrator_may_need_to_approve() {
    let mut backend = backend(
        "denied",
        vec![status(403, json!({"error": {"code": "ErrorAccessDenied"}}))],
    );

    let error = backend.connect().unwrap_err();

    assert!(matches!(error, AppError::Validation(message) if message.contains("administrator")));
}

#[test]
fn an_uncertain_send_is_reported_and_never_replayed() {
    let to = vec!["you@example.com".to_string()];
    for (mailbox, answer) in [
        ("lost", Err(TransportError::Uncertain("reset".into()))),
        ("unavailable", status(503, json!({}))),
    ] {
        let mut backend = backend(mailbox, vec![answer]);

        let result = backend.send(&outgoing(&to, &[]));

        assert!(matches!(result, Err(AppError::DeliveryUncertain(_))));
        assert_eq!(requests(&backend).len(), 1);
    }
}

#[test]
fn a_small_message_is_submitted_once_as_mime() {
    let to = vec!["you@example.com".to_string()];
    let mut backend = backend("small-send", vec![status(202, json!({}))]);

    let mime = backend.send(&outgoing(&to, &[])).unwrap();

    let sent = requests(&backend);
    assert!(sent[0].url.ends_with("/me/sendMail"));
    assert_eq!(BASE64_STANDARD.decode(&sent[0].body).unwrap(), mime);
}

#[test]
fn a_large_attachment_goes_through_a_draft_and_an_upload_session() {
    let size = 4 * 1024 * 1024;
    let attachments = [ferryx_mail_core::smtp_client::ComposeAttachment {
        filename: "big.bin".into(),
        mime_type: "application/octet-stream".into(),
        data: BASE64_STANDARD.encode(vec![7u8; size]),
    }];
    let to = vec!["you@example.com".to_string()];
    let mut backend = backend(
        "large-send",
        vec![
            status(201, json!({"id": "draft"})),
            status(
                201,
                json!({"uploadUrl": "https://outlook.office.com/upload?t=1"}),
            ),
            status(200, json!({})),
            status(201, json!({})),
            status(202, json!({})),
        ],
    );

    backend.send(&outgoing(&to, &attachments)).unwrap();

    let sent = requests(&backend);
    let ranges: Vec<_> = sent
        .iter()
        .filter(|request| request.method == Method::Put)
        .map(|request| {
            assert!(!request.authorize);
            request.headers[1].1.clone()
        })
        .collect();
    assert_eq!(
        ranges,
        [
            format!("bytes 0-3932159/{size}"),
            format!("bytes 3932160-{}/{size}", size - 1),
        ]
    );
    assert!(sent[4].url.ends_with("/me/messages/draft/send"));
}

#[test]
fn flags_moves_and_permanent_deletes_address_the_immutable_id() {
    let mut backend = backend(
        "mutations",
        vec![
            ok(json!({})),
            status(201, json!({})),
            status(204, json!({})),
        ],
    );

    backend
        .set_flag("INBOX", &[message("m")], MessageFlag::Seen, true)
        .unwrap();
    backend
        .move_messages("INBOX", &[message("m")], "Archive")
        .unwrap();
    backend.delete_messages("Archive", &[message("m")]).unwrap();

    let sent = requests(&backend);
    assert_eq!(sent[0].method, Method::Patch);
    assert!(sent[1].url.ends_with("/me/messages/m/move"));
    assert!(String::from_utf8_lossy(&sent[1].body).contains("archive-id"));
    assert!(sent[2].url.ends_with("/me/messages/m/permanentDelete"));
}

#[test]
fn body_and_attachment_come_from_the_message() {
    let mime = b"Subject: a\r\nContent-Type: text/plain\r\n\r\nhello".to_vec();
    let raw = |body: Vec<u8>| {
        Ok(GraphResponse {
            status: 200,
            retry_after: None,
            body,
        })
    };
    let mut backend = backend("body", vec![raw(mime), raw(b"bytes".to_vec())]);

    let body = backend.fetch_body("INBOX", &message("m")).unwrap().unwrap();
    let attachment = backend
        .fetch_attachment("INBOX", &message("m"), "a1")
        .unwrap();

    assert_eq!(body.body_text.as_deref(), Some("hello"));
    assert_eq!(attachment, b"bytes");
    assert!(requests(&backend)[1]
        .url
        .ends_with("/me/messages/m/attachments/a1/$value"));
}

#[test]
fn a_draft_is_created_in_its_folder() {
    let mut backend = backend("draft", vec![status(201, json!({"id": "d"}))]);

    backend
        .append("Archive", b"Subject: a\r\n\r\nb", &[MessageFlag::Draft])
        .unwrap();

    assert!(requests(&backend)[0]
        .url
        .ends_with("/me/mailFolders/archive-id/messages"));
}

#[test]
fn search_applies_read_state_and_limit() {
    let mut backend = backend(
        "search",
        vec![ok(json!({"value": [
            {"id": "read", "isRead": true},
            {"id": "unread", "isRead": false},
        ]}))],
    );
    let criteria = ImapSearchCriteria {
        text: Some("invoice".into()),
        from: None,
        to: None,
        subject: None,
        since: None,
        before: None,
        is_unread: Some(true),
        is_starred: None,
    };

    let (found, _) = backend.search("INBOX", &criteria, 10).unwrap();

    assert_eq!(found.len(), 1);
    assert_eq!(found[0].remote_id.as_deref(), Some("unread"));
    assert!(requests(&backend)[0].url.contains("search="));
}

#[test]
fn a_first_listing_stops_after_some_pages_and_resumes_there() {
    let page = |index: usize| {
        ok(json!({
            "value": [entry(&format!("m{index}"), "2026-01-01T00:00:00Z")],
            "@odata.nextLink": delta_link(&format!("page{index}")),
        }))
    };
    let mut answers: Vec<_> = (1..=FIRST_LISTING_PAGES).map(page).collect();
    answers.push(ok(json!({
        "value": [entry("last", "2026-01-01T00:00:00Z")],
        "@odata.deltaLink": delta_link("done"),
    })));
    let mut backend = backend("parts", answers);

    let first = backend
        .list_messages("INBOX", ListRequest::range(ListRange::After(0)))
        .unwrap();
    let state = first.sync_state.unwrap();
    let known: Vec<String> = first
        .messages
        .into_iter()
        .filter_map(|envelope| envelope.remote_id)
        .collect();
    let resume = delta_link(&format!("page{FIRST_LISTING_PAGES}"));
    assert_eq!(known.len(), FIRST_LISTING_PAGES);
    assert_eq!(
        store::partial_listing(&state).map(|partial| partial.link),
        Some(resume.as_str())
    );

    let rest = backend
        .list_messages(
            "INBOX",
            ListRequest {
                range: ListRange::After(0),
                sync_state: Some(&state),
                known_remote_ids: &known,
            },
        )
        .unwrap();
    assert_eq!(rest.messages.len(), 1);
    assert_eq!(rest.sync_state, Some(delta_link("done")));
    assert!(rest.removed.is_empty(), "earlier parts are not gone");
    assert_eq!(requests(&backend).last().unwrap().url, resume);
}

#[test]
fn a_first_listing_that_starts_over_names_everything_again() {
    let known = vec!["kept".to_string(), "deleted".to_string()];
    let mut backend = backend(
        "restart",
        vec![ok(json!({
            "value": [
                entry("kept", "2026-01-01T00:00:00Z"),
                entry("next", "2026-01-02T00:00:00Z"),
            ],
            "@odata.deltaLink": delta_link("done"),
        }))],
    );

    let list = backend
        .list_messages(
            "INBOX",
            ListRequest {
                range: ListRange::After(0),
                sync_state: Some(&store::partial_state(7, "")),
                known_remote_ids: &known,
            },
        )
        .unwrap();

    assert_eq!(list.messages.len(), 2);
    assert_eq!(list.removed, ["deleted"]);
    assert_eq!(list.sync_state, Some(delta_link("done")));
    assert!(!requests(&backend)[0].url.contains("deltatoken"));
}

#[test]
fn only_a_busy_service_counts_as_unreachable() {
    let error = |status| {
        status_error(&GraphResponse {
            status,
            retry_after: None,
            body: Vec::new(),
        })
    };
    for status in [429, 503, 504] {
        assert!(matches!(error(status), AppError::Network(_)), "{status}");
    }
    for status in [500, 501, 502, 507] {
        assert!(matches!(error(status), AppError::Server(_)), "{status}");
    }
}
