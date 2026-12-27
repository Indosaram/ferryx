use std::cell::Cell;

use ferryx_mail::watch::{Endpoints, Trigger as Lifecycle, WatchError, RENEW_WINDOW_SECS};

use super::super::watches::{MailAccounts, Provider, Sources, WatchFailure};
use super::*;

/// Creates answer an id and an expiry; everything answers 200 unless revoked.
#[derive(Default)]
struct Cloud {
    log: Vec<(String, String)>,
    revoked: bool,
    /// Another installation holds the Inbox subscription.
    taken: bool,
    created: u32,
}

fn cloud() -> (String, Arc<Mutex<Cloud>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("address"));
    let cloud = Arc::new(Mutex::new(Cloud::default()));
    let served = Arc::clone(&cloud);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).expect("request line");
            let mut parts = line.split_whitespace().map(str::to_string);
            let (method, path) = (
                parts.next().unwrap_or_default(),
                parts.next().unwrap_or_default(),
            );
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
            reader.read_exact(&mut vec![0; length]).expect("body");
            let (status, answer) = {
                let mut cloud = served.lock().unwrap();
                cloud.log.push((method.clone(), path.clone()));
                if cloud.revoked {
                    (401, json!({}))
                } else if cloud.taken && method == "POST" && path == "/subscriptions" {
                    (409, json!({}))
                } else if method == "POST" && path == "/subscriptions" {
                    cloud.created += 1;
                    (201, json!({ "id": format!("sub{}", cloud.created) }))
                } else {
                    (200, json!({ "historyId": "1", "expiration": "700000000" }))
                }
            };
            let answer = answer.to_string();
            write!(
                reader.get_mut(),
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                answer.len()
            )
            .expect("answer");
        }
    });
    (url, cloud)
}

struct Accounts(Provider, Cell<bool>);

impl MailAccounts for Accounts {
    fn provider(&self, _: &str) -> Result<Provider, WatchFailure> {
        Ok(self.0)
    }
    fn token(&self, _: &str, _: Provider) -> Result<String, WatchFailure> {
        if self.1.get() {
            return Err(WatchFailure::Token("MAIL_TOKEN_UNAVAILABLE"));
        }
        Ok("access".to_string())
    }
}

fn sources<'a>(accounts: &'a Accounts, url: &str) -> Sources<'a> {
    Sources {
        accounts,
        endpoints: Endpoints {
            gmail: url.to_string(),
            graph: url.to_string(),
        },
        gmail_topic: Some("projects/test/topics/test"),
    }
}

fn calls(cloud: &Mutex<Cloud>) -> Vec<String> {
    std::mem::take(&mut cloud.lock().unwrap().log)
        .into_iter()
        .map(|(method, path)| format!("{method} {path}"))
        .collect()
}

#[test]
fn an_outlook_subscription_lives_through_its_lifecycle() {
    let (relay, fake) = fake_relay();
    let (url, graph) = cloud();
    let phone = Phone::new();
    registered(&phone, &relay, 100);
    let accounts = Accounts(Provider::Outlook, Cell::new(false));
    let sources = sources(&accounts, &url);

    alerts(&phone, &relay, 100)
        .watch("a", &sources, None)
        .expect("created");
    assert_eq!(calls(&graph), ["POST /subscriptions"]);
    let expires_at = alerts(&phone, &relay, 100).watches().unwrap()["a"]
        .expires_at
        .unwrap();
    let patches = requests(&fake, "PATCH", "/mailboxes/handle1");
    assert!(patches[0].1["clientState"].is_string());
    assert_eq!(patches[1].1["providerSubscriptionId"], "sub1");

    alerts(&phone, &relay, 200)
        .maintain_watches(&sources, None)
        .expect("kept");
    assert!(calls(&graph).is_empty());
    let late = expires_at - RENEW_WINDOW_SECS + 1;
    alerts(&phone, &relay, late)
        .maintain_watches(&sources, None)
        .expect("renewed");
    assert_eq!(calls(&graph), ["PATCH /subscriptions/sub1"]);
    alerts(&phone, &relay, 300)
        .maintain_watches(&sources, Some(("handle1", Lifecycle::Reauthorize)))
        .expect("reauthorized");
    assert_eq!(calls(&graph), ["PATCH /subscriptions/sub1"]);
    alerts(&phone, &relay, 300)
        .maintain_watches(&sources, Some(("handle1", Lifecycle::Recreate)))
        .expect("recreated");
    assert_eq!(
        calls(&graph),
        ["DELETE /subscriptions/sub1", "POST /subscriptions"]
    );

    accounts.1.set(true);
    assert!(alerts(&phone, &relay, 300)
        .maintain_watches(&sources, Some(("handle1", Lifecycle::Reauthorize)))
        .is_err());
    assert!(alerts(&phone, &relay, 300).watches().unwrap()["a"].needs_app);
    accounts.1.set(false);

    alerts(&phone, &relay, 400)
        .unwatch("a", &sources)
        .expect("removed");
    assert_eq!(calls(&graph), ["DELETE /subscriptions/sub2"]);
}

#[test]
fn a_second_phone_reports_the_other_subscription_and_takes_over_when_it_is_gone() {
    let (relay, _fake) = fake_relay();
    let (url, graph) = cloud();
    let phone = Phone::new();
    registered(&phone, &relay, 100);
    let accounts = Accounts(Provider::Outlook, Cell::new(false));
    let sources = sources(&accounts, &url);
    graph.lock().unwrap().taken = true;

    let refused = alerts(&phone, &relay, 100)
        .watch("a", &sources, None)
        .unwrap_err();
    assert_eq!(refused.code(), "MAIL_WATCH_OTHER_DEVICE");
    assert!(!alerts(&phone, &relay, 100).watches().unwrap()["a"].needs_app);
    // Another installation's subscription is listed but never deleted.
    assert_eq!(calls(&graph), ["POST /subscriptions", "GET /subscriptions"]);

    graph.lock().unwrap().taken = false;
    alerts(&phone, &relay, 200)
        .maintain_watches(&sources, None)
        .expect("taken over");
    assert_eq!(calls(&graph), ["POST /subscriptions"]);
}

#[test]
fn a_gmail_watch_without_a_google_sign_in_asks_google_for_nothing() {
    let (relay, _fake) = fake_relay();
    let (url, gmail) = cloud();
    let phone = Phone::new();
    registered(&phone, &relay, 100);
    let accounts = Accounts(Provider::Gmail, Cell::new(false));
    let sources = sources(&accounts, &url);

    assert_eq!(
        alerts(&phone, &relay, 100).watch("a", &sources, None),
        Err(WatchFailure::NeedsGoogleSignIn)
    );
    assert!(calls(&gmail).is_empty());
}

#[test]
fn a_gmail_watch_renews_daily_reports_a_revoked_login_and_stops_only_when_alone() {
    let (relay, fake) = fake_relay();
    let (url, gmail) = cloud();
    let phone = Phone::new();
    registered(&phone, &relay, 100);
    let accounts = Accounts(Provider::Gmail, Cell::new(false));
    let sources = sources(&accounts, &url);
    let id_token = Some("id-token".to_string());

    alerts(&phone, &relay, 100)
        .watch("a", &sources, id_token.clone())
        .expect("watched");
    assert_eq!(calls(&gmail), ["POST /users/me/watch"]);
    let (_, created) = requests(&fake, "POST", "/mailboxes").remove(0);
    assert_eq!(created["expiresAt"], 700_000);

    alerts(&phone, &relay, 200)
        .maintain_watches(&sources, None)
        .expect("fresh");
    assert!(calls(&gmail).is_empty());
    let next_day = 100 + 24 * 60 * 60;
    alerts(&phone, &relay, next_day)
        .maintain_watches(&sources, None)
        .expect("renewed");
    assert_eq!(calls(&gmail), ["POST /users/me/watch"]);

    gmail.lock().unwrap().revoked = true;
    assert_eq!(
        alerts(&phone, &relay, 2 * next_day).maintain_watches(&sources, None),
        Err(WatchFailure::Provider(WatchError::LoginRevoked))
    );
    assert!(alerts(&phone, &relay, 2 * next_day).watches().unwrap()["a"].needs_app);
    gmail.lock().unwrap().revoked = false;
    calls(&gmail);

    fake.lock().unwrap().shared = true;
    alerts(&phone, &relay, 2 * next_day)
        .unwatch("a", &sources)
        .expect("kept for the other");
    assert!(calls(&gmail).is_empty());
    fake.lock().unwrap().shared = false;
    alerts(&phone, &relay, 2 * next_day)
        .watch("a", &sources, id_token)
        .expect("watched again");
    alerts(&phone, &relay, 2 * next_day)
        .unwatch("a", &sources)
        .expect("stopped");
    assert_eq!(
        calls(&gmail),
        ["POST /users/me/watch", "POST /users/me/stop"]
    );
}

#[test]
fn a_watch_that_starts_waiting_for_the_user_is_announced_once() {
    let (relay, _fake) = fake_relay();
    let (url, _graph) = cloud();
    let phone = Phone::new();
    registered(&phone, &relay, 100);
    let accounts = Accounts(Provider::Outlook, Cell::new(false));
    let sources = sources(&accounts, &url);
    alerts(&phone, &relay, 100)
        .watch("a", &sources, None)
        .expect("created");
    accounts.1.set(true);
    let posted = Cell::new(0);
    for _ in 0..2 {
        assert!(alerts(&phone, &relay, 300)
            .maintain_and_notify(&sources, Some(("handle1", Lifecycle::Reauthorize)), || {
                posted.set(posted.get() + 1)
            })
            .is_err());
    }
    assert_eq!(posted.get(), 1);
}

#[test]
fn a_provider_removal_that_failed_is_retried_until_the_provider_confirmed() {
    let (relay, _fake) = fake_relay();
    let (url, graph) = cloud();
    let phone = Phone::new();
    registered(&phone, &relay, 100);
    let accounts = Accounts(Provider::Outlook, Cell::new(false));
    let sources = sources(&accounts, &url);
    alerts(&phone, &relay, 100)
        .watch("a", &sources, None)
        .expect("created");
    calls(&graph);

    accounts.1.set(true);
    assert!(alerts(&phone, &relay, 100)
        .alerts_off("a", &sources)
        .is_ok());
    assert!(alerts(&phone, &relay, 100).watches().unwrap()["a"].removing);
    assert!(alerts(&phone, &relay, 100)
        .maintain_watches(&sources, None)
        .is_err());
    assert!(calls(&graph).is_empty());

    accounts.1.set(false);
    alerts(&phone, &relay, 100)
        .maintain_watches(&sources, None)
        .expect("removed");
    assert_eq!(calls(&graph), ["DELETE /subscriptions/sub1"]);
    assert!(alerts(&phone, &relay, 100).watches().unwrap().is_empty());
}

#[test]
fn turning_alerts_off_removes_the_subscription_and_mailbox_and_on_creates_them_again() {
    let (relay, fake) = fake_relay();
    let (url, graph) = cloud();
    let phone = Phone::new();
    registered(&phone, &relay, 100);
    let accounts = Accounts(Provider::Outlook, Cell::new(false));
    let sources = sources(&accounts, &url);

    let on = alerts(&phone, &relay, 100)
        .alerts_on("a", &sources, None)
        .expect("on");
    assert_eq!(on.problem, None);
    assert_eq!(calls(&graph), ["POST /subscriptions"]);
    // Saving another preview of a working account asks the provider for nothing.
    alerts(&phone, &relay, 100)
        .alerts_on("a", &sources, None)
        .expect("kept");
    assert!(calls(&graph).is_empty());

    alerts(&phone, &relay, 100)
        .alerts_off("a", &sources)
        .expect("off");
    assert_eq!(calls(&graph), ["DELETE /subscriptions/sub1"]);
    assert_eq!(requests(&fake, "DELETE", "/mailboxes/handle1").len(), 1);
    assert!(alerts(&phone, &relay, 100).watches().unwrap().is_empty());
    assert!(alerts(&phone, &relay, 100).mailbox("a").unwrap().is_none());

    // The last mailbox took the registration with it: the relay's nonce comes first.
    let first = alerts(&phone, &relay, 100)
        .alerts_on("a", &sources, None)
        .expect("on again");
    assert_eq!(first.problem.as_deref(), Some("NOT_REGISTERED"));
    alerts(&phone, &relay, 100)
        .confirm("nonce")
        .expect("confirm");
    let again = alerts(&phone, &relay, 100)
        .alerts_on("a", &sources, None)
        .expect("registered");
    assert_eq!(again.problem, None);
    assert_eq!(calls(&graph), ["POST /subscriptions"]);
    assert_eq!(requests(&fake, "POST", "/mailboxes").len(), 2);
}

#[test]
fn an_account_another_device_turned_on_gets_its_watch_here() {
    let (relay, _fake) = fake_relay();
    let (url, graph) = cloud();
    let phone = Phone::new();
    registered(&phone, &relay, 100);
    let accounts = Accounts(Provider::Outlook, Cell::new(false));
    let sources = sources(&accounts, &url);

    assert!(alerts(&phone, &relay, 100)
        .follow_turned_on("a", &sources)
        .expect("followed"));
    assert_eq!(calls(&graph), ["POST /subscriptions"]);
    assert!(alerts(&phone, &relay, 100)
        .watches()
        .unwrap()
        .contains_key("a"));
}
