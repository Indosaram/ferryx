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

#[test]
fn batch_set_flag_chunks_over_20_and_handles_out_of_order_404_and_429() {
    let messages: Vec<MessageRef> = (0..25).map(|i| message(&format!("m{i}"))).collect();
    // Chunk 1 (20 items): item "0" returns 404 (gone), item "1" returns 429 with Retry-After: 2,
    // remaining 18 return 200 (returned in reverse order to verify ID mapping).
    let mut chunk1_responses: Vec<Value> = (2..20)
        .rev()
        .map(|i| json!({"id": i.to_string(), "status": 200, "body": {}}))
        .collect();
    chunk1_responses.push(json!({
        "id": "1",
        "status": 429,
        "headers": {"Retry-After": "2"},
        "body": {}
    }));
    chunk1_responses.push(json!({"id": "0", "status": 404, "body": {}}));

    // Retry for item "1" is sent in a follow-up $batch containing only id "1".
    let retry_item1 = ok(json!({"responses": [{"id": "1", "status": 200, "body": {}}]}));

    // Chunk 2 (5 items): all 200.
    let chunk2_responses: Vec<Value> = (0..5)
        .map(|i| json!({"id": i.to_string(), "status": 200, "body": {}}))
        .collect();

    let mut backend = backend(
        "batch-chunk-429",
        vec![
            ok(json!({"responses": chunk1_responses})),
            retry_item1,
            ok(json!({"responses": chunk2_responses})),
        ],
    );

    backend
        .set_flag("INBOX", &messages, MessageFlag::Seen, true)
        .unwrap();

    let sent = requests(&backend);
    assert_eq!(
        sent.len(),
        3,
        "2 batch chunks + 1 retry batch for throttled item"
    );
    assert_eq!(sent[0].url, format!("{BASE}/$batch"));
    assert_eq!(sent[1].url, format!("{BASE}/$batch"));
    assert_eq!(sent[2].url, format!("{BASE}/$batch"));
    assert_eq!(
        *backend.transport.pauses.lock().unwrap(),
        vec![Duration::from_secs(2)]
    );
}

#[test]
fn batch_falls_back_to_single_requests_on_404() {
    let messages = vec![message("m1"), message("m2")];
    let mut backend = backend(
        "batch-fallback",
        vec![
            status(404, json!({"error": {"code": "NotFound"}})),
            ok(json!({})),
            ok(json!({})),
        ],
    );

    backend
        .set_flag("INBOX", &messages, MessageFlag::Flagged, true)
        .unwrap();

    let sent = requests(&backend);
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[0].url, format!("{BASE}/$batch"));
    assert_eq!(sent[1].url, format!("{BASE}/me/messages/m1"));
    assert_eq!(sent[2].url, format!("{BASE}/me/messages/m2"));
}

#[test]
fn partial_delta_flag_update_for_known_message_avoids_refetch() {
    let known: Vec<String> = (0..50).map(|i| format!("known-{i}")).collect();
    let mut delta_entries: Vec<Value> = (0..50)
        .map(|i| {
            json!({
                "id": format!("known-{i}"),
                "isRead": i % 2 == 0,
                "flag": {"flagStatus": if i % 3 == 0 { "flagged" } else { "notFlagged" }},
            })
        })
        .collect();
    // Add one unknown partial entry that must still be refetched in full.
    delta_entries.push(json!({"id": "unknown-1", "isRead": true}));

    let mut backend = backend(
        "partial-delta-fast",
        vec![
            ok(json!({
                "value": delta_entries,
                "@odata.deltaLink": delta_link("after-flags"),
            })),
            // Only 1 refetch for "unknown-1" (direct fast path since len == 1).
            ok(entry("unknown-1", "2026-01-05T10:00:00Z")),
        ],
    );

    let list = backend
        .list_messages(
            "INBOX",
            ListRequest {
                range: ListRange::After(0),
                sync_state: Some(&delta_link("before-flags")),
                known_remote_ids: &known,
            },
        )
        .unwrap();

    assert_eq!(list.messages.len(), 51);
    assert_eq!(
        requests(&backend).len(),
        2,
        "50 known partial flag updates must require 0 extra GETs; only 1 GET for unknown-1"
    );
    let known0 = list
        .messages
        .iter()
        .find(|m| m.remote_id.as_deref() == Some("known-0"))
        .unwrap();
    assert!(known0.flags.iter().any(|f| f == "\\Seen"));
    assert!(known0.flags.iter().any(|f| f == "\\Flagged"));
    let known1 = list
        .messages
        .iter()
        .find(|m| m.remote_id.as_deref() == Some("known-1"))
        .unwrap();
    assert!(!known1.flags.iter().any(|f| f == "\\Seen"));
    assert!(!known1.flags.iter().any(|f| f == "\\Flagged"));
}

#[test]
fn folder_ids_cache_reuses_across_instances_and_invalidates_on_create() {
    let mailbox = "folder-cache-test-account";
    invalidate_folder_cache(mailbox);

    let wk_responses: Vec<Value> = WELL_KNOWN
        .iter()
        .enumerate()
        .map(|(i, (wk, _))| {
            json!({
                "id": i.to_string(),
                "status": 200,
                "body": {"id": format!("id-{wk}")}
            })
        })
        .collect();
    let folders_page = json!({
        "value": [
            {"id": "id-inbox", "displayName": "Inbox"},
            {"id": "id-archive", "displayName": "Archive"},
        ]
    });

    let fake1 = FakeGraph {
        answers: Mutex::new(vec![ok(json!({"responses": wk_responses})), ok(folders_page)].into()),
        ..FakeGraph::default()
    };
    let mut b1 = GraphBackend::new(fake1, "token".into(), mailbox.into());
    let listed = b1.list_folders().unwrap();
    assert!(listed.iter().any(|f| f.path == "INBOX"));
    assert_eq!(
        requests(&b1).len(),
        2,
        "1 batch for WELL_KNOWN + 1 folder list"
    );

    // Second backend instance for same account must resolve folder_id from process cache (0 HTTP).
    let fake2 = FakeGraph::default();
    let mut b2 = GraphBackend::new(fake2, "token".into(), mailbox.into());
    assert_eq!(b2.folder_id("INBOX").unwrap(), "id-inbox");
    assert!(requests(&b2).is_empty(), "folder_id should hit TTL cache");

    // Creating a folder invalidates the cache.
    let fake3 = FakeGraph {
        answers: Mutex::new(vec![ok(json!({"id": "id-new", "displayName": "Projects"}))].into()),
        ..FakeGraph::default()
    };
    let mut b3 = GraphBackend::new(fake3, "token".into(), mailbox.into());
    b3.create_folder("Projects").unwrap();

    // After invalidation, cache entry is gone.
    let cached = FOLDER_ID_CACHE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .contains_key(mailbox);
    assert!(!cached, "create_folder must invalidate folder_ids cache");
}

#[test]
#[ignore = "10WH benchmark"]
fn bench_graph_500_msg_sync_and_bulk_flag_roundtrips() {
    use std::time::Instant;

    // 1) 500-msg initial sync with 30% (150) messages having attachments.
    let mut answers = Vec::new();
    for page in 0..5 {
        let mut items = Vec::with_capacity(100);
        for i in 0..100 {
            let idx = page * 100 + i;
            let has_att = idx % 10 < 3; // 30%
            items.push(json!({
                "id": format!("msg-{idx}"),
                "subject": format!("Subject {idx}"),
                "receivedDateTime": "2026-06-01T12:00:00Z",
                "internetMessageId": format!("<msg-{idx}@example.com>"),
                "isRead": false,
                "hasAttachments": has_att,
            }));
        }
        let mut page_body = json!({"value": items});
        if page < 4 {
            page_body["@odata.nextLink"] = json!(delta_link(&format!("p{}", page + 1)));
        } else {
            page_body["@odata.deltaLink"] = json!(delta_link("done-500"));
        }
        answers.push(ok(page_body));
    }
    // 150 attachment fetches -> ceil(150 / 20) = 8 $batch requests.
    for chunk in 0..8 {
        let count = if chunk == 7 { 10 } else { 20 };
        let responses: Vec<Value> = (0..count)
            .map(|i| {
                json!({
                    "id": i.to_string(),
                    "status": 200,
                    "body": {"value": [{"id": "a1", "name": "doc.pdf", "contentType": "application/pdf", "size": 2048, "isInline": false}]}
                })
            })
            .collect();
        answers.push(ok(json!({"responses": responses})));
    }

    let t0 = Instant::now();
    let mut b_init = backend("bench-graph-init-500", answers);
    let init_list = b_init
        .list_messages("INBOX", ListRequest::range(ListRange::After(0)))
        .unwrap();
    let init_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let init_rtts = requests(&b_init).len();
    assert_eq!(init_list.messages.len(), 500);
    assert!(init_rtts <= 13, "expected <= 13 RTTs, got {init_rtts}");

    // 2) 500 partial-delta flag updates for known IDs -> 5 page RTTs, 0 message/attachment RTTs.
    let known: Vec<String> = (0..500).map(|i| format!("msg-{i}")).collect();
    let mut delta_answers = Vec::new();
    for page in 0..5 {
        let items: Vec<Value> = (0..100)
            .map(|i| {
                let idx = page * 100 + i;
                json!({"id": format!("msg-{idx}"), "isRead": true})
            })
            .collect();
        let mut page_body = json!({"value": items});
        if page < 4 {
            page_body["@odata.nextLink"] = json!(delta_link(&format!("dp{}", page + 1)));
        } else {
            page_body["@odata.deltaLink"] = json!(delta_link("done-delta"));
        }
        delta_answers.push(ok(page_body));
    }
    let t1 = Instant::now();
    let mut b_delta = backend("bench-graph-delta-500", delta_answers);
    let delta_list = b_delta
        .list_messages(
            "INBOX",
            ListRequest {
                range: ListRange::After(0),
                sync_state: Some(&delta_link("done-500")),
                known_remote_ids: &known,
            },
        )
        .unwrap();
    let delta_ms = t1.elapsed().as_secs_f64() * 1000.0;
    let delta_rtts = requests(&b_delta).len();
    assert_eq!(delta_list.messages.len(), 500);
    assert_eq!(delta_rtts, 5);

    // 3) 500 bulk set_flag -> 25 $batch RTTs (vs 500 single RTTs).
    let refs: Vec<MessageRef> = (0..500).map(|i| message(&format!("msg-{i}"))).collect();
    let flag_answers: Vec<_> = (0..25)
        .map(|_| {
            let responses: Vec<Value> = (0..20)
                .map(|i| json!({"id": i.to_string(), "status": 200, "body": {}}))
                .collect();
            ok(json!({"responses": responses}))
        })
        .collect();
    let t2 = Instant::now();
    let mut b_flag = backend("bench-graph-flag-500", flag_answers);
    b_flag
        .set_flag("INBOX", &refs, MessageFlag::Seen, true)
        .unwrap();
    let flag_ms = t2.elapsed().as_secs_f64() * 1000.0;
    let flag_rtts = requests(&b_flag).len();
    assert_eq!(flag_rtts, 25);

    eprintln!(
        "10WH_BENCH graph_500_initial_sync rtts={init_rtts} (baseline=163) elapsed_ms={init_ms:.2}"
    );
    eprintln!(
        "10WH_BENCH graph_500_partial_delta rtts={delta_rtts} (baseline=663) elapsed_ms={delta_ms:.2}"
    );
    eprintln!(
        "10WH_BENCH graph_500_bulk_flag rtts={flag_rtts} (baseline=500) elapsed_ms={flag_ms:.2}"
    );
}
