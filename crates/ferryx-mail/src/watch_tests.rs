use super::*;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

type Log = Arc<Mutex<Vec<(String, String, Value)>>>;

/// Answers the given statuses and bodies in order, one per request.
fn provider(answers: Vec<(u16, Value)>) -> (Providers, Log) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("address"));
    let log: Log = Log::default();
    let seen = Arc::clone(&log);
    std::thread::spawn(move || {
        for (stream, (status, answer)) in listener.incoming().flatten().zip(answers) {
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).expect("request line");
            let mut parts = line.split_whitespace();
            let method = parts.next().unwrap_or_default().to_string();
            let path = parts.next().unwrap_or_default().to_string();
            let mut length = 0;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).expect("header");
                let Some((name, value)) = header.trim_end().split_once(": ") else {
                    break;
                };
                if name.eq_ignore_ascii_case("content-length") {
                    length = value.parse().expect("length");
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).expect("body");
            seen.lock().unwrap().push((
                method,
                path,
                serde_json::from_slice(&body).unwrap_or(Value::Null),
            ));
            let answer = answer.to_string();
            write!(
                reader.get_mut(),
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                answer.len()
            )
            .expect("answer");
        }
    });
    let endpoints = Endpoints {
        gmail: url.clone(),
        graph: url,
    };
    (Providers::new(endpoints, None), log)
}

fn callback() -> Callback {
    Callback {
        notification_url: "https://relay.test/api/mail/v1/outlook/h".into(),
        lifecycle_url: "https://relay.test/api/mail/v1/outlook/h/lifecycle".into(),
        client_state: "secret".into(),
    }
}

#[test]
fn a_gmail_watch_covers_the_inbox_and_reports_its_expiry() {
    let (api, log) = provider(vec![(
        200,
        json!({ "historyId": "1", "expiration": "900000" }),
    )]);
    assert_eq!(api.gmail_watch("t", "projects/p/topics/t"), Ok(900));
    let (method, path, body) = log.lock().unwrap().remove(0);
    assert_eq!(
        (method.as_str(), path.as_str()),
        ("POST", "/users/me/watch")
    );
    assert_eq!(body["labelIds"], json!(["INBOX"]));
    assert_eq!(body["topicName"], "projects/p/topics/t");
}

#[test]
fn gmail_renews_daily_and_under_72_hours_and_reports_a_revoked_login() {
    let day = 24 * 60 * 60;
    assert!(gmail_due(None, 10));
    assert!(!gmail_due(Some((10, 10 + 7 * day)), 10 + day - 1));
    assert!(gmail_due(Some((10, 10 + 7 * day)), 10 + day));
    assert!(gmail_due(Some((10, 10 + 3 * day - 1)), 10));
    let (api, _) = provider(vec![(401, json!({}))]);
    assert_eq!(
        api.gmail_watch("t", "projects/p/topics/t"),
        Err(WatchError::LoginRevoked)
    );
}

#[test]
fn an_outlook_subscription_is_created_renewed_reauthorized_and_recreated() {
    let current = Subscription {
        id: "s".into(),
        expires_at: 1_000_000,
    };
    let early = current.expires_at - RENEW_WINDOW_SECS;
    assert_eq!(outlook_plan(None, Trigger::Routine, 0), Plan::Create);
    assert_eq!(
        outlook_plan(Some(&current), Trigger::Routine, early),
        Plan::Keep
    );
    assert_eq!(
        outlook_plan(Some(&current), Trigger::Routine, early + 1),
        Plan::Renew
    );
    assert_eq!(
        outlook_plan(Some(&current), Trigger::Reauthorize, 0),
        Plan::Renew
    );
    assert_eq!(
        outlook_plan(Some(&current), Trigger::Recreate, 0),
        Plan::Create
    );

    let (api, log) = provider(vec![
        (201, json!({ "id": "new" })),
        (200, json!({})),
        (404, json!({})),
        (404, json!({})),
    ]);
    let created = api.graph_create("t", &callback(), 0).expect("created");
    assert_eq!(created.id, "new");
    assert_eq!(
        api.graph_renew("t", "new", 5).expect("renewed").expires_at,
        5 + GRAPH_LIFETIME_SECS
    );
    assert_eq!(api.graph_renew("t", "new", 5), Err(WatchError::NotFound));
    assert_eq!(api.graph_delete("t", "new"), Ok(()));
    let log = log.lock().unwrap();
    assert_eq!(log[0].2["changeType"], "created");
    assert_eq!(log[0].2["resource"], INBOX);
    assert_eq!(log[0].2["clientState"], "secret");
    assert!(log[0].2.get("includeResourceData").is_none());
    assert_eq!(
        (log[1].0.as_str(), log[1].1.as_str()),
        ("PATCH", "/subscriptions/new")
    );
}

#[test]
fn a_duplicate_is_replaced_only_when_it_is_this_callback() {
    let (api, _) = provider(vec![
        (409, json!({})),
        (
            200,
            json!({ "value": [{ "id": "other", "notificationUrl": "https://relay.test/x" }] }),
        ),
    ]);
    assert_eq!(
        api.graph_create("t", &callback(), 0),
        Err(WatchError::Duplicate)
    );
    let (api, log) = provider(vec![
        (409, json!({})),
        (
            200,
            json!({ "value": [{ "id": "left", "notificationUrl": callback().notification_url }] }),
        ),
        (204, json!({})),
        (201, json!({ "id": "new" })),
    ]);
    assert_eq!(
        api.graph_create("t", &callback(), 0).expect("created").id,
        "new"
    );
    assert_eq!(log.lock().unwrap()[2].1, "/subscriptions/left");
}

#[test]
fn providers_reuses_pooled_client_and_enforces_expired_deadline() {
    let (api, _log) = provider(vec![
        (200, json!({ "historyId": "1", "expiration": "900000" })),
        (200, json!({})),
    ]);
    assert_eq!(api.gmail_watch("t", "projects/p/topics/t"), Ok(900));
    let first_ptr = api.client().expect("client initialized") as *const Client;
    assert_eq!(api.gmail_stop("t"), Ok(()));
    let second_ptr = api.client().expect("client reused") as *const Client;
    assert_eq!(first_ptr, second_ptr);

    let expired = Providers::new(
        Endpoints::default(),
        Some(
            Instant::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap_or_else(Instant::now),
        ),
    );
    assert_eq!(
        expired.gmail_stop("t"),
        Err(WatchError::Unreachable("no time left".into()))
    );
    assert!(expired.client.get().is_none());
}
