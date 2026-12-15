use super::*;
use crate::account::service::router;
use crate::account::store::{random_token, token_hash, SessionRecord, UserRecord};
use serde_json::{json, Value};
use std::time::Duration;

struct Fixture {
    _dir: tempfile::TempDir,
    state: Arc<AccountState>,
    url: String,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::account::mailer::FileMailer::with_dir(
            dir.path().join("mail"),
        ));
        let state = Arc::new(AccountState::new(dir.path(), "https://relay.test", mailer));
        let app = router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            _dir: dir,
            state,
            url,
            server,
        }
    }

    fn user(&self, id: &str) -> String {
        let token = random_token();
        self.state
            .mutate(|store| {
                store.users.insert(
                    id.into(),
                    UserRecord {
                        user_id: id.into(),
                        email: format!("{id}@test.local"),
                        created_at: 1,
                    },
                );
                store.sessions.insert(
                    token_hash(&token),
                    SessionRecord {
                        user_id: id.into(),
                        expires_at: now_secs() + 3600,
                    },
                );
                Ok(())
            })
            .unwrap();
        token
    }

    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        token: Option<&str>,
        key_id: Option<&str>,
        body: Option<Value>,
    ) -> (u16, Value) {
        tokio::time::timeout(Duration::from_secs(10), async {
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let mut request = client.request(method, format!("{}{path}", self.url));
            if let Some(token) = token {
                request = request.bearer_auth(token);
            }
            if let Some(key_id) = key_id {
                request = request.header(SYNC_KEY_HEADER, key_id);
            }
            if let Some(body) = body {
                request = request.json(&body);
            }
            let response = request.send().await.unwrap();
            let status = response.status().as_u16();
            let text = response.text().await.unwrap();
            (status, serde_json::from_str(&text).unwrap_or(Value::Null))
        })
        .await
        .expect("request timed out")
    }

    async fn set_key(&self, token: &str, expected: Option<&str>, key: &str) -> (u16, Value) {
        self.call(
            reqwest::Method::PUT,
            "/api/account/v1/sync/key",
            Some(token),
            None,
            Some(json!({ "expectedKeyId": expected, "keyId": key })),
        )
        .await
    }

    async fn write(&self, token: &str, key: &str, records: Value) -> (u16, Value) {
        self.call(
            reqwest::Method::POST,
            "/api/account/v1/sync/records",
            Some(token),
            Some(key),
            Some(json!({ "records": records })),
        )
        .await
    }

    async fn changes(&self, token: &str, since: i64, limit: usize) -> (u16, Value) {
        self.call(
            reqwest::Method::GET,
            &format!("/api/account/v1/sync/changes?since={since}&limit={limit}"),
            Some(token),
            None,
            None,
        )
        .await
    }
}

fn blob(bytes: &[u8]) -> String {
    BASE64.encode(bytes)
}

fn record(collection: &str, id: &str, expected: i64, bytes: &[u8]) -> Value {
    json!({ "collection": collection, "id": id, "expectedVersion": expected, "ciphertext": blob(bytes) })
}

#[tokio::test(flavor = "multi_thread")]
async fn every_sync_route_requires_an_account_session() {
    let fixture = Fixture::new().await;
    for (method, path) in [
        (reqwest::Method::GET, "/api/account/v1/sync/meta"),
        (reqwest::Method::GET, "/api/account/v1/sync/changes?since=0"),
        (reqwest::Method::DELETE, "/api/account/v1/sync"),
    ] {
        let (status, body) = fixture.call(method, path, None, None, None).await;
        assert_eq!(status, 401, "{path}");
        assert_eq!(body["code"], "UNAUTHORIZED");
    }
    let (status, _) = fixture
        .call(
            reqwest::Method::GET,
            "/api/account/v1/sync/meta",
            Some("not-a-session"),
            None,
            None,
        )
        .await;
    assert_eq!(status, 401);
}

#[tokio::test(flavor = "multi_thread")]
async fn key_is_compare_and_set_and_replacing_it_wipes_records() {
    let fixture = Fixture::new().await;
    let token = fixture.user("u1");
    let (status, meta) = fixture
        .call(
            reqwest::Method::GET,
            "/api/account/v1/sync/meta",
            Some(&token),
            None,
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(meta["keyId"], Value::Null);
    assert_eq!(meta["accountId"], "u1");

    assert_eq!(fixture.set_key(&token, None, "k1").await.0, 200);
    // A second device that also believed no key was set loses the race.
    let (status, body) = fixture.set_key(&token, None, "k2").await;
    assert_eq!(status, 409);
    assert_eq!(body["code"], "SYNC_KEY_CONFLICT");
    assert_eq!(body["details"]["currentKeyId"], "k1");

    assert_eq!(
        fixture
            .write(&token, "k1", json!([record("bookmarks", "a", 0, b"x")]))
            .await
            .0,
        200
    );
    let (status, meta) = fixture.set_key(&token, Some("k1"), "k2").await;
    assert_eq!(status, 200);
    assert_eq!(meta["keyId"], "k2");
    assert_eq!(meta["recordCount"], 0);
    assert_eq!(meta["usedBytes"], 0);
    let (_, feed) = fixture.changes(&token, 0, 100).await;
    assert_eq!(feed["changes"].as_array().unwrap().len(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn writes_need_the_current_key_id_and_bump_versions() {
    let fixture = Fixture::new().await;
    let token = fixture.user("u1");
    let (status, body) = fixture
        .write(&token, "k1", json!([record("bookmarks", "a", 0, b"x")]))
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (409, Some("SYNC_KEY_UNSET"))
    );
    fixture.set_key(&token, None, "k1").await;
    let (status, body) = fixture
        .write(&token, "old", json!([record("bookmarks", "a", 0, b"x")]))
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (409, Some("SYNC_KEY_MISMATCH"))
    );

    let (status, body) = fixture
        .write(&token, "k1", json!([record("bookmarks", "a", 0, b"v1")]))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["written"][0]["version"], 1);
    let (status, body) = fixture
        .write(&token, "k1", json!([record("bookmarks", "a", 1, b"v2")]))
        .await;
    assert_eq!(status, 200);
    assert_eq!(body["written"][0]["version"], 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stale_version_conflicts_and_the_whole_batch_is_refused() {
    let fixture = Fixture::new().await;
    let token = fixture.user("u1");
    fixture.set_key(&token, None, "k1").await;
    fixture
        .write(&token, "k1", json!([record("history", "h", 0, b"one")]))
        .await;
    let (status, body) = fixture
        .write(
            &token,
            "k1",
            json!([
                record("history", "new", 0, b"fresh"),
                record("history", "h", 0, b"stale")
            ]),
        )
        .await;
    assert_eq!(status, 409);
    assert_eq!(body["code"], "SYNC_CONFLICT");
    assert_eq!(body["details"]["conflicts"][0]["id"], "h");
    assert_eq!(body["details"]["conflicts"][0]["currentVersion"], 1);
    let (_, feed) = fixture.changes(&token, 0, 100).await;
    let ids: Vec<&str> = feed["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["h"], "the conflicting batch wrote nothing");
}

#[tokio::test(flavor = "multi_thread")]
async fn change_feed_pages_in_sequence_and_sends_each_record_once() {
    let fixture = Fixture::new().await;
    let token = fixture.user("u1");
    fixture.set_key(&token, None, "k1").await;
    for id in ["a", "b", "c"] {
        fixture
            .write(
                &token,
                "k1",
                json!([record("bookmarks", id, 0, id.as_bytes())]),
            )
            .await;
    }
    fixture
        .write(&token, "k1", json!([record("bookmarks", "a", 1, b"a2")]))
        .await;

    let (_, page) = fixture.changes(&token, 0, 2).await;
    let ids: Vec<&str> = page["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["b", "c"]);
    assert_eq!(page["more"], true);
    let cursor = page["cursor"].as_i64().unwrap();
    let (_, page) = fixture.changes(&token, cursor, 2).await;
    let change = &page["changes"][0];
    assert_eq!(change["id"], "a");
    assert_eq!(change["version"], 2);
    assert_eq!(
        BASE64
            .decode(change["ciphertext"].as_str().unwrap())
            .unwrap(),
        b"a2"
    );
    assert_eq!(page["more"], false);
    let (_, empty) = fixture
        .changes(&token, page["cursor"].as_i64().unwrap(), 2)
        .await;
    assert!(empty["changes"].as_array().unwrap().is_empty());
    assert_eq!(empty["cursor"], page["cursor"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn accounts_never_see_each_others_records() {
    let fixture = Fixture::new().await;
    let alice = fixture.user("alice");
    let bob = fixture.user("bob");
    fixture.set_key(&alice, None, "ka").await;
    fixture.set_key(&bob, None, "kb").await;
    fixture
        .write(
            &alice,
            "ka",
            json!([record("bookmarks", "same-id", 0, b"alice")]),
        )
        .await;
    let (_, feed) = fixture.changes(&bob, 0, 100).await;
    assert!(feed["changes"].as_array().unwrap().is_empty());
    // Bob writing the same id starts at version 0 in his own namespace.
    let (status, _) = fixture
        .write(
            &bob,
            "kb",
            json!([record("bookmarks", "same-id", 0, b"bob")]),
        )
        .await;
    assert_eq!(status, 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn invalid_records_are_refused_with_typed_errors() {
    let fixture = Fixture::new().await;
    let token = fixture.user("u1");
    fixture.set_key(&token, None, "k1").await;
    let cases = [
        (
            record("cookies", "a", 0, b"x"),
            400,
            "INVALID_SYNC_COLLECTION",
        ),
        (
            record("bookmarks", "../etc", 0, b"x"),
            400,
            "INVALID_SYNC_RECORD",
        ),
        (
            record("bookmarks", "a", -1, b"x"),
            400,
            "INVALID_SYNC_RECORD",
        ),
        (
            json!({"collection":"bookmarks","id":"a","expectedVersion":0,"ciphertext":"%%%"}),
            400,
            "INVALID_SYNC_RECORD",
        ),
        (
            record("bookmarks", "a", 0, &vec![0u8; MAX_RECORD_BYTES + 1]),
            413,
            "SYNC_RECORD_TOO_LARGE",
        ),
    ];
    for (body, status, code) in cases {
        let (got, response) = fixture.write(&token, "k1", json!([body])).await;
        assert_eq!((got, response["code"].as_str()), (status, Some(code)));
    }
    let (status, response) = fixture
        .write(
            &token,
            "k1",
            json!([record("tabs", "d", 0, b"x"), record("tabs", "d", 0, b"y")]),
        )
        .await;
    assert_eq!(
        (status, response["code"].as_str()),
        (400, Some("INVALID_SYNC_RECORD"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn quota_counts_bytes_and_refuses_growth_past_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store_sqlite::open_sqlite_connection(dir.path()).unwrap();
    conn.execute(
        "INSERT INTO users (user_id, email, created_at) VALUES ('u', 'u@test.local', 1)",
        [],
    )
    .unwrap();
    let tx = conn.transaction().unwrap();
    put_key(
        &tx,
        "u",
        &PutSyncKey {
            expected_key_id: None,
            key_id: "k".into(),
        },
    )
    .unwrap();
    // Fill the account to one byte under the default quota by faking its usage counter.
    tx.execute(
        "UPDATE sync_accounts SET used_bytes = ?1 WHERE user_id = 'u'",
        [i64::try_from(DEFAULT_QUOTA_BYTES).unwrap() - 1],
    )
    .unwrap();
    let batch = SyncWriteBatch {
        records: vec![SyncWrite {
            collection: "history".into(),
            id: "h".into(),
            expected_version: 0,
            ciphertext: blob(b"two"),
        }],
    };
    let error = write_batch(&tx, "u", Some("k"), &batch, 1).unwrap_err();
    assert_eq!(error.code, "SYNC_QUOTA_EXCEEDED");
    assert_eq!(error.status, StatusCode::PAYLOAD_TOO_LARGE);
    tx.execute(
        "UPDATE sync_accounts SET used_bytes = 0 WHERE user_id = 'u'",
        [],
    )
    .unwrap();
    write_batch(&tx, "u", Some("k"), &batch, 1).unwrap();
    let meta = read_meta(&tx, "u").unwrap();
    assert_eq!((meta.used_bytes, meta.record_count), (3, 1));
    // Rewriting the same record with a smaller blob shrinks usage instead of adding to it.
    let smaller = SyncWriteBatch {
        records: vec![SyncWrite {
            expected_version: 1,
            ciphertext: blob(b"1"),
            ..batch.records[0].clone()
        }],
    };
    write_batch(&tx, "u", Some("k"), &smaller, 2).unwrap();
    let meta = read_meta(&tx, "u").unwrap();
    assert_eq!((meta.used_bytes, meta.record_count), (1, 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn devices_register_list_and_removal_drops_the_sealed_key() {
    let fixture = Fixture::new().await;
    let token = fixture.user("u1");
    fixture.set_key(&token, None, "k1").await;
    let (status, device) = fixture
        .call(
            reqwest::Method::PUT,
            "/api/account/v1/sync/devices/dev-a",
            Some(&token),
            None,
            Some(json!({ "name": "Laptop" })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(device["name"], "Laptop");
    fixture
        .write(&token, "k1", json!([record("keys", "dev-a", 0, b"sealed")]))
        .await;
    let (_, meta) = fixture
        .call(
            reqwest::Method::GET,
            "/api/account/v1/sync/meta",
            Some(&token),
            None,
            None,
        )
        .await;
    assert_eq!(meta["devices"][0]["deviceId"], "dev-a");
    assert_eq!(meta["recordCount"], 1);
    let (status, sealed) = fixture
        .call(
            reqwest::Method::GET,
            "/api/account/v1/sync/records/keys/dev-a",
            Some(&token),
            None,
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        BASE64
            .decode(sealed["ciphertext"].as_str().unwrap())
            .unwrap(),
        b"sealed"
    );

    let (status, _) = fixture
        .call(
            reqwest::Method::DELETE,
            "/api/account/v1/sync/devices/dev-a",
            Some(&token),
            None,
            None,
        )
        .await;
    assert_eq!(status, 204);
    let (_, meta) = fixture
        .call(
            reqwest::Method::GET,
            "/api/account/v1/sync/meta",
            Some(&token),
            None,
            None,
        )
        .await;
    assert!(meta["devices"].as_array().unwrap().is_empty());
    assert_eq!(meta["recordCount"], 0);
    let (status, _) = fixture
        .call(
            reqwest::Method::DELETE,
            "/api/account/v1/sync/devices/dev-a",
            Some(&token),
            None,
            None,
        )
        .await;
    assert_eq!(status, 404);
    let (status, body) = fixture
        .call(
            reqwest::Method::GET,
            "/api/account/v1/sync/records/keys/dev-a",
            Some(&token),
            None,
            None,
        )
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (404, Some("SYNC_RECORD_NOT_FOUND"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn turning_sync_off_for_the_account_removes_everything() {
    let fixture = Fixture::new().await;
    let token = fixture.user("u1");
    fixture.set_key(&token, None, "k1").await;
    fixture
        .call(
            reqwest::Method::PUT,
            "/api/account/v1/sync/devices/dev-a",
            Some(&token),
            None,
            Some(json!({ "name": "Laptop" })),
        )
        .await;
    fixture
        .write(
            &token,
            "k1",
            json!([record("settings", "homePage", 0, b"x")]),
        )
        .await;
    let (status, _) = fixture
        .call(
            reqwest::Method::DELETE,
            "/api/account/v1/sync",
            Some(&token),
            None,
            None,
        )
        .await;
    assert_eq!(status, 204);
    let (_, meta) = fixture
        .call(
            reqwest::Method::GET,
            "/api/account/v1/sync/meta",
            Some(&token),
            None,
            None,
        )
        .await;
    assert_eq!(meta["keyId"], Value::Null);
    assert_eq!(meta["recordCount"], 0);
    assert!(meta["devices"].as_array().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_batch_fits_the_route_body_limit() {
    let fixture = Fixture::new().await;
    let token = fixture.user("u1");
    fixture.set_key(&token, None, "k1").await;
    let records: Vec<Value> = (0..50)
        .map(|index| record("history", &format!("h{index}"), 0, &vec![7u8; 8 * 1024]))
        .collect();
    let (status, body) = fixture.write(&token, "k1", Value::Array(records)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["written"].as_array().unwrap().len(), 50);
}
