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

    fn enroll_machine(&self, owner_user_id: &str, identity: &crate::remote::auth::MachineIdentity) {
        self.state
            .mutate(|store| {
                store.machines.insert(
                    format!("rec-{}", identity.machine_id),
                    crate::account::store::MachineRecord {
                        machine_record_id: format!("rec-{}", identity.machine_id),
                        owner_user_id: owner_user_id.into(),
                        machine_id: identity.machine_id.clone(),
                        display_name: identity.display_name.clone(),
                        public_key: identity.public_key.clone(),
                        attach_public_key: String::new(),
                        relay_origin: "https://relay.test".into(),
                        platform: "test".into(),
                        enrollment_epoch: 1,
                        enrolled_at: 1,
                        last_seen_at: 0,
                        device_key: None,
                    },
                );
                Ok(())
            })
            .unwrap();
    }

    async fn call_with_headers(
        &self,
        method: reqwest::Method,
        path: &str,
        headers: HeaderMap,
        body: Option<Value>,
    ) -> (u16, Value) {
        tokio::time::timeout(Duration::from_secs(10), async {
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let mut request = client.request(method, format!("{}{path}", self.url));
            for (name, value) in &headers {
                request = request.header(name.as_str(), value.to_str().unwrap());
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
}

fn bearer_headers(token: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::AUTHORIZATION,
        format!("Bearer {token}").parse().unwrap(),
    );
    headers
}

fn machine_identity(machine_id: &str, seed: u8) -> crate::remote::auth::MachineIdentity {
    let key = ed25519_dalek::SigningKey::from_bytes(&[seed; 32]);
    crate::remote::auth::MachineIdentity {
        machine_id: machine_id.to_string(),
        display_name: format!("{machine_id}-box"),
        public_key: BASE64.encode(key.verifying_key().as_bytes()),
        private_key: BASE64.encode(key.to_bytes()),
    }
}

fn machine_auth_headers(
    identity: &crate::remote::auth::MachineIdentity,
    method: &str,
    path: &str,
    timestamp: u64,
    key_id: Option<&str>,
) -> HeaderMap {
    use crate::account::peer_record as pr;
    let nonce = format!(
        "ferryx-account-machine-v1:{}:{method}:{path}",
        identity.machine_id
    );
    let signature =
        crate::remote::auth::sign_challenge(identity, &nonce, timestamp).expect("sign nonce");
    let mut headers = HeaderMap::new();
    headers.insert(
        pr::PEER_AUTH_MACHINE_HEADER,
        axum::http::HeaderValue::from_str(&identity.machine_id).unwrap(),
    );
    headers.insert(
        pr::PEER_AUTH_TS_HEADER,
        axum::http::HeaderValue::from_str(&timestamp.to_string()).unwrap(),
    );
    headers.insert(
        pr::PEER_AUTH_SIG_HEADER,
        axum::http::HeaderValue::from_str(&signature).unwrap(),
    );
    if let Some(key_id) = key_id {
        headers.insert(
            SYNC_KEY_HEADER,
            axum::http::HeaderValue::from_str(key_id).unwrap(),
        );
    }
    headers
}

struct DirectFixture {
    dir: tempfile::TempDir,
    state: Arc<AccountState>,
}

impl DirectFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mailer = Arc::new(crate::account::mailer::FileMailer::with_dir(
            dir.path().join("mail"),
        ));
        let state = Arc::new(AccountState::new(dir.path(), "https://relay.test", mailer));
        Self { dir, state }
    }

    fn user(&self, id: &str) -> String {
        let token = random_token();
        self.state
            .mutate(|store| {
                store.users.entry(id.into()).or_insert(UserRecord {
                    user_id: id.into(),
                    email: format!("{id}@test.local"),
                    created_at: 1,
                });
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

    fn standby(&self) {
        std::fs::write(
            self.dir.path().join(store_sqlite::STANDBY_MARKER_FILENAME),
            b"",
        )
        .unwrap();
    }

    /// Stands in for Litestream advancing a standby replica: a direct SQL write.
    fn replicate(&self, user_id: &str, collection: &str, id: &str, seq: i64, bytes: &[u8]) {
        let conn = store_sqlite::open_sqlite_connection(self.dir.path()).unwrap();
        conn.execute(
            "INSERT INTO sync_accounts (user_id, key_id, seq) VALUES (?1, 'k1', ?2)
             ON CONFLICT(user_id) DO UPDATE SET seq = MAX(seq, excluded.seq)",
            params![user_id, seq],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sync_records (user_id, collection, record_id, version, seq, ciphertext, updated_at)
             VALUES (?1, ?2, ?3, 1, ?4, ?5, 1)
             ON CONFLICT(user_id, collection, record_id)
             DO UPDATE SET version = version + 1, seq = excluded.seq, ciphertext = excluded.ciphertext",
            params![user_id, collection, id, seq, bytes],
        )
        .unwrap();
    }

    async fn get_changes_direct(
        &self,
        token: &str,
        since: i64,
        limit: Option<usize>,
        wait_ms: Option<u64>,
    ) -> Result<SyncChanges, ApiError> {
        get_changes(
            State(self.state.clone()),
            Query(ChangesQuery {
                since,
                limit,
                wait_ms,
            }),
            bearer_headers(token),
        )
        .await
        .map(|Json(changes)| changes)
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

#[tokio::test(flavor = "multi_thread")]
async fn meta_reports_server_features() {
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
    assert_eq!(meta["features"], json!(["longPoll", "sharedTabs", "vault"]));

    // Older servers omit `features`; deserializing SyncMeta must default to an empty list.
    let legacy: SyncMeta = serde_json::from_value(json!({
        "accountId": "u1",
        "keyId": null,
        "cursor": 0,
        "usedBytes": 0,
        "recordCount": 0,
        "quotaBytes": DEFAULT_QUOTA_BYTES,
        "quotaRecords": DEFAULT_QUOTA_RECORDS,
        "devices": []
    }))
    .unwrap();
    assert!(legacy.features.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn new_collections_are_accepted_and_unknown_collections_are_refused() {
    let fixture = Fixture::new().await;
    let token = fixture.user("u1");
    fixture.set_key(&token, None, "k1").await;
    let new_collections = ["profiles", "spaces", "folders", "sharedTabs", "vault"];
    let records: Vec<Value> = new_collections
        .iter()
        .map(|collection| record(collection, "rec-1", 0, collection.as_bytes()))
        .collect();
    let (status, body) = fixture.write(&token, "k1", Value::Array(records)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["written"].as_array().unwrap().len(), 5);

    let (status, feed) = fixture.changes(&token, 0, 100).await;
    assert_eq!(status, 200);
    let returned: Vec<&str> = feed["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|change| change["collection"].as_str().unwrap())
        .collect();
    assert_eq!(returned, new_collections);

    let (status, refusal) = fixture
        .write(
            &token,
            "k1",
            json!([record("extensions", "ext-1", 0, b"nope")]),
        )
        .await;
    assert_eq!(status, 400);
    assert_eq!(refusal["code"], "INVALID_SYNC_COLLECTION");
}

#[tokio::test(flavor = "multi_thread")]
async fn vault_requires_key_id_and_uses_independent_32_mib_quota() {
    assert_eq!(DEFAULT_VAULT_QUOTA_BYTES, 32 * 1024 * 1024);

    // HTTP check: vault writes require the matching X-Ferryx-Sync-Key-Id header.
    let fixture = Fixture::new().await;
    let token = fixture.user("u1");
    fixture.set_key(&token, None, "k1").await;
    let (status, missing_key) = fixture
        .call(
            reqwest::Method::POST,
            "/api/account/v1/sync/records",
            Some(&token),
            None,
            Some(json!({ "records": [record("vault", "v1", 0, b"secret")] })),
        )
        .await;
    assert_eq!(
        (status, missing_key["code"].as_str()),
        (409, Some("SYNC_KEY_MISMATCH"))
    );
    let (status, wrong_key) = fixture
        .write(&token, "wrong", json!([record("vault", "v1", 0, b"secret")]))
        .await;
    assert_eq!(
        (status, wrong_key["code"].as_str()),
        (409, Some("SYNC_KEY_MISMATCH"))
    );
    let (status, ok) = fixture
        .write(&token, "k1", json!([record("vault", "v1", 0, b"secret")]))
        .await;
    assert_eq!(status, 200, "{ok}");

    // Independent quota check: a full browser quota never blocks vault, and vault has its own 32 MiB cap.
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
    let browser_limit = quota_bytes();
    let vault_limit = vault_quota_bytes();
    tx.execute(
        "UPDATE sync_accounts SET used_bytes = ?1 WHERE user_id = 'u'",
        [i64::try_from(browser_limit).unwrap()],
    )
    .unwrap();

    let history_batch = SyncWriteBatch {
        records: vec![SyncWrite {
            collection: "history".into(),
            id: "h1".into(),
            expected_version: 0,
            ciphertext: blob(b"his"),
        }],
    };
    let error = write_batch(&tx, "u", Some("k"), &history_batch, 1).unwrap_err();
    assert_eq!(error.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(error.code, "SYNC_QUOTA_EXCEEDED");

    let vault_batch = SyncWriteBatch {
        records: vec![SyncWrite {
            collection: VAULT_COLLECTION.into(),
            id: "v0".into(),
            expected_version: 0,
            ciphertext: blob(b"vlt0"),
        }],
    };
    let written = write_batch(&tx, "u", Some("k"), &vault_batch, 2).unwrap();
    assert_eq!(written.written.len(), 1);
    let meta = read_meta(&tx, "u").unwrap();
    assert_eq!(meta.used_bytes, browser_limit);
    assert_eq!(meta.record_count, 0);

    // Fill the vault collection to 1 byte below its 32 MiB quota.
    tx.execute(
        "INSERT INTO sync_records (user_id, collection, record_id, version, seq, ciphertext, updated_at)
         VALUES ('u', 'vault', 'vfill', 1, 99, zeroblob(?1), 2)",
        [i64::try_from(vault_limit).unwrap() - 5],
    )
    .unwrap();
    let over_vault = SyncWriteBatch {
        records: vec![SyncWrite {
            collection: VAULT_COLLECTION.into(),
            id: "v1".into(),
            expected_version: 0,
            ciphertext: blob(b"xx"),
        }],
    };
    let error = write_batch(&tx, "u", Some("k"), &over_vault, 3).unwrap_err();
    assert_eq!(error.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(error.code, "SYNC_QUOTA_EXCEEDED");
    assert_eq!(
        error.details,
        Some(json!({
            "collection": "vault",
            "usedBytes": vault_limit - 1,
            "quotaBytes": vault_limit,
            "recordCount": 2,
            "quotaRecords": quota_records(),
        }))
    );

    // Writing the exact last byte fits, and shrinking an existing vault record succeeds at quota.
    let exact_vault = SyncWriteBatch {
        records: vec![SyncWrite {
            collection: VAULT_COLLECTION.into(),
            id: "v1".into(),
            expected_version: 0,
            ciphertext: blob(b"x"),
        }],
    };
    write_batch(&tx, "u", Some("k"), &exact_vault, 4).unwrap();
    let shrink_vault = SyncWriteBatch {
        records: vec![SyncWrite {
            collection: VAULT_COLLECTION.into(),
            id: "v0".into(),
            expected_version: 1,
            ciphertext: blob(b"v"),
        }],
    };
    write_batch(&tx, "u", Some("k"), &shrink_vault, 5).unwrap();

    // Vault usage does not count against browser history quota either.
    tx.execute(
        "UPDATE sync_accounts SET used_bytes = 0 WHERE user_id = 'u'",
        [],
    )
    .unwrap();
    write_batch(&tx, "u", Some("k"), &history_batch, 6).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn parked_long_poll_wakes_immediately_on_a_committed_write() {
    let fixture = Arc::new(Fixture::new().await);
    let token = fixture.user("u1");
    fixture.set_key(&token, None, "k1").await;

    let parked = {
        let fixture = Arc::clone(&fixture);
        let token = token.clone();
        tokio::spawn(async move {
            fixture
                .call(
                    reqwest::Method::GET,
                    "/api/account/v1/sync/changes?since=0&waitMs=25000",
                    Some(&token),
                    None,
                    None,
                )
                .await
        })
    };

    tokio::time::timeout(
        Duration::from_secs(5),
        fixture.state.wait_browser_sync_sleeping("u1", 1),
    )
    .await
    .expect("long-poll parked on watch");
    assert_eq!(fixture.state.browser_sync_receivers("u1"), 1);

    let (write_status, write_body) = fixture
        .write(&token, "k1", json!([record("vault", "v1", 0, b"hello")]))
        .await;
    assert_eq!(write_status, 200, "{write_body}");

    let (status, body) = tokio::time::timeout(Duration::from_secs(5), parked)
        .await
        .expect("parked GET must wake promptly after commit")
        .unwrap();
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["changes"].as_array().unwrap().len(), 1);
    assert_eq!(body["changes"][0]["collection"], "vault");
    assert_eq!(body["changes"][0]["id"], "v1");
    assert_eq!(body["changes"][0]["version"], 1);
    assert_eq!(body["cursor"], 1);
    assert_eq!(body["more"], false);
    assert_eq!(fixture.state.browser_sync_watch_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn omitting_wait_ms_returns_immediately_with_existing_shape() {
    let fx = DirectFixture::new();
    let token = fx.user("u1");

    let started = Instant::now();
    let empty = fx.get_changes_direct(&token, 0, None, None).await.unwrap();
    assert_eq!(started.elapsed(), Duration::ZERO);
    assert_eq!(
        serde_json::to_value(&empty).unwrap(),
        json!({ "changes": [], "cursor": 0, "more": false })
    );
    assert_eq!(fx.state.browser_sync_watch_count(), 0);

    let started = Instant::now();
    let zero_wait = fx
        .get_changes_direct(&token, 0, None, Some(0))
        .await
        .unwrap();
    assert_eq!(started.elapsed(), Duration::ZERO);
    assert_eq!(zero_wait, empty);
    assert_eq!(fx.state.browser_sync_watch_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn long_poll_returns_immediately_when_rows_already_exist() {
    let fx = DirectFixture::new();
    let token = fx.user("u1");
    fx.replicate("u1", "bookmarks", "b1", 1, b"bm");

    let started = Instant::now();
    let page = fx
        .get_changes_direct(&token, 0, None, Some(MAX_LONG_POLL_MS))
        .await
        .unwrap();
    assert_eq!(started.elapsed(), Duration::ZERO);
    assert_eq!(page.changes.len(), 1);
    assert_eq!(page.changes[0].id, "b1");
    assert_eq!(page.cursor, 1);
    assert_eq!(fx.state.browser_sync_watch_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn quiet_long_poll_returns_empty_page_at_deadline_and_clamps_wait_ms() {
    let fx = DirectFixture::new();
    let token = fx.user("u1");

    let started = Instant::now();
    let empty = fx
        .get_changes_direct(&token, 0, None, Some(MAX_LONG_POLL_MS))
        .await
        .unwrap();
    assert!(empty.changes.is_empty());
    assert_eq!(empty.cursor, 0);
    assert!(!empty.more);
    assert_eq!(started.elapsed(), Duration::from_millis(MAX_LONG_POLL_MS));
    assert_eq!(fx.state.browser_sync_watch_count(), 0);

    // Requests asking for more than 25 s are clamped to MAX_LONG_POLL_MS.
    let started = Instant::now();
    let clamped = fx
        .get_changes_direct(&token, 0, None, Some(MAX_LONG_POLL_MS * 4))
        .await
        .unwrap();
    assert!(clamped.changes.is_empty());
    assert_eq!(started.elapsed(), Duration::from_millis(MAX_LONG_POLL_MS));
    assert_eq!(fx.state.browser_sync_watch_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn standby_long_poll_rechecks_every_5_s_for_replicated_writes() {
    let fx = Arc::new(DirectFixture::new());
    let token = fx.user("u1");
    let _ = store_sqlite::open_sqlite_connection(fx.dir.path()).unwrap();
    fx.standby();

    // Quiet standby waits until the deadline without creating a watch receiver.
    let started = Instant::now();
    let quiet = fx
        .get_changes_direct(&token, 0, None, Some(MAX_LONG_POLL_MS))
        .await
        .unwrap();
    assert!(quiet.changes.is_empty());
    assert_eq!(quiet.cursor, 0);
    assert_eq!(started.elapsed(), Duration::from_millis(MAX_LONG_POLL_MS));
    assert_eq!(fx.state.browser_sync_receivers("u1"), 0);
    assert_eq!(fx.state.browser_sync_watch_count(), 0);

    // A row replicated while parked is picked up on the 5 s standby recheck.
    let started = Instant::now();
    let parked = {
        let fx = Arc::clone(&fx);
        let token = token.clone();
        tokio::spawn(async move {
            fx.get_changes_direct(&token, 0, None, Some(MAX_LONG_POLL_MS))
                .await
        })
    };
    fx.state.wait_browser_sync_sleeping("u1", 1).await;
    assert_eq!(fx.state.browser_sync_receivers("u1"), 0);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!parked.is_finished());
    fx.replicate("u1", "vault", "v1", 1, b"replicated");
    let page = parked.await.unwrap().unwrap();
    assert_eq!(page.changes.len(), 1);
    assert_eq!(page.changes[0].collection, "vault");
    assert_eq!(page.changes[0].id, "v1");
    assert_eq!(page.cursor, 1);
    assert_eq!(started.elapsed(), STANDBY_RECHECK);
    assert_eq!(fx.state.browser_sync_watch_count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn account_deletion_wakes_a_parked_sync_long_poll() {
    let fx = Arc::new(DirectFixture::new());
    let token = fx.user("u1");
    let parked = {
        let fx = Arc::clone(&fx);
        let token = token.clone();
        tokio::spawn(async move {
            fx.get_changes_direct(&token, 0, None, Some(MAX_LONG_POLL_MS))
                .await
        })
    };
    tokio::time::timeout(
        Duration::from_secs(5),
        fx.state.wait_browser_sync_sleeping("u1", 1),
    )
    .await
    .expect("long-poll parked");

    let deleted = crate::account::deletion::delete_account(
        State(fx.state.clone()),
        bearer_headers(&token),
        Bytes::from(r#"{"confirmEmail":"u1@test.local"}"#),
    )
    .await
    .expect("delete account");
    assert!(deleted.0.deleted);

    let page = tokio::time::timeout(Duration::from_secs(5), parked)
        .await
        .expect("account deletion must wake parked long-poll")
        .unwrap()
        .unwrap();
    assert!(page.changes.is_empty());
    assert_eq!(fx.state.browser_sync_watch_count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn parked_long_polls_are_capped_at_40_per_user_and_drop_releases_slots() {
    let fixture = Arc::new(Fixture::new().await);
    let token = fixture.user("u1");
    let other_token = fixture.user("u2");
    fixture.set_key(&token, None, "k1").await;

    let mut parked = Vec::with_capacity(MAX_SYNC_PARKED_WAITERS_PER_USER);
    for _ in 0..MAX_SYNC_PARKED_WAITERS_PER_USER {
        let state = fixture.state.clone();
        let headers = bearer_headers(&token);
        parked.push(tokio::spawn(async move {
            get_changes(
                State(state),
                Query(ChangesQuery {
                    since: 0,
                    limit: None,
                    wait_ms: Some(MAX_LONG_POLL_MS),
                }),
                headers,
            )
            .await
        }));
    }
    tokio::time::timeout(
        Duration::from_secs(10),
        fixture
            .state
            .wait_browser_sync_sleeping("u1", MAX_SYNC_PARKED_WAITERS_PER_USER),
    )
    .await
    .expect("40 long-polls parked");

    // 41st parked long-poll for u1 receives HTTP 429.
    let (status, body) = fixture
        .call(
            reqwest::Method::GET,
            "/api/account/v1/sync/changes?since=0&waitMs=25000",
            Some(&token),
            None,
            None,
        )
        .await;
    assert_eq!(status, 429, "{body}");
    assert_eq!(body["code"], "SYNC_TOO_MANY_WAITERS");
    assert_eq!(body["details"]["limit"], MAX_SYNC_PARKED_WAITERS_PER_USER);

    // Non-long-poll GET /changes is never blocked by the parked cap.
    let (status, immediate) = fixture.changes(&token, 0, 100).await;
    assert_eq!(status, 200, "{immediate}");

    // Another account has its own independent 40-waiter cap.
    let other_parked = {
        let state = fixture.state.clone();
        let headers = bearer_headers(&other_token);
        tokio::spawn(async move {
            get_changes(
                State(state),
                Query(ChangesQuery {
                    since: 0,
                    limit: None,
                    wait_ms: Some(MAX_LONG_POLL_MS),
                }),
                headers,
            )
            .await
        })
    };
    tokio::time::timeout(
        Duration::from_secs(5),
        fixture.state.wait_browser_sync_sleeping("u2", 1),
    )
    .await
    .expect("other account parked cleanly");

    // Dropping one parked waiter releases its slot so the next parks cleanly.
    let dropped = parked.pop().unwrap();
    dropped.abort();
    assert!(dropped.await.unwrap_err().is_cancelled());
    assert_eq!(
        fixture.state.browser_sync_parked("u1"),
        MAX_SYNC_PARKED_WAITERS_PER_USER - 1
    );

    let state = fixture.state.clone();
    let headers = bearer_headers(&token);
    parked.push(tokio::spawn(async move {
        get_changes(
            State(state),
            Query(ChangesQuery {
                since: 0,
                limit: None,
                wait_ms: Some(MAX_LONG_POLL_MS),
            }),
            headers,
        )
        .await
    }));
    tokio::time::timeout(
        Duration::from_secs(5),
        fixture
            .state
            .wait_browser_sync_sleeping("u1", MAX_SYNC_PARKED_WAITERS_PER_USER),
    )
    .await
    .expect("replacement long-poll parked cleanly");

    // Writing wakes all 40 parked requests for u1 and leaves zero watch state once u2 drops.
    let (write_status, _) = fixture
        .write(&token, "k1", json!([record("sharedTabs", "t1", 0, b"tab")]))
        .await;
    assert_eq!(write_status, 200);

    for handle in parked {
        let Json(page) = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("parked waiter woke on write")
            .unwrap()
            .unwrap();
        assert_eq!(page.changes.len(), 1);
        assert_eq!(page.changes[0].collection, "sharedTabs");
        assert_eq!(page.changes[0].id, "t1");
    }
    other_parked.abort();
    assert!(other_parked.await.unwrap_err().is_cancelled());
    assert_eq!(fixture.state.browser_sync_watch_count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn delete_collection_removes_only_that_collection_and_enforces_auth_and_key_id() {
    let fixture = Fixture::new().await;
    let alice = fixture.user("alice");
    let bob = fixture.user("bob");
    let alice_machine = machine_identity("alice-mac", 7);
    let bob_machine = machine_identity("bob-mac", 9);
    fixture.enroll_machine("alice", &alice_machine);
    fixture.enroll_machine("bob", &bob_machine);

    let vault_path = "/api/account/v1/sync/collections/vault";

    // Unauthenticated and invalid bearer requests are refused with 401 UNAUTHORIZED.
    let (status, body) = fixture
        .call(reqwest::Method::DELETE, vault_path, None, Some("ka"), None)
        .await;
    assert_eq!((status, body["code"].as_str()), (401, Some("UNAUTHORIZED")));
    let (status, body) = fixture
        .call(
            reqwest::Method::DELETE,
            vault_path,
            Some("bad-token"),
            Some("ka"),
            None,
        )
        .await;
    assert_eq!((status, body["code"].as_str()), (401, Some("UNAUTHORIZED")));

    // Bad machine signature (wrong method / wrong path / unknown machine) is refused with 401 MACHINE_AUTH_REQUIRED.
    let now = now_secs();
    for (label, headers) in [
        (
            "wrong method",
            machine_auth_headers(&alice_machine, "POST", vault_path, now, Some("ka")),
        ),
        (
            "wrong path",
            machine_auth_headers(
                &alice_machine,
                "DELETE",
                "/api/account/v1/sync/collections/bookmarks",
                now,
                Some("ka"),
            ),
        ),
        (
            "unknown machine",
            machine_auth_headers(
                &machine_identity("stranger", 11),
                "DELETE",
                vault_path,
                now,
                Some("ka"),
            ),
        ),
    ] {
        let (status, body) = fixture
            .call_with_headers(reqwest::Method::DELETE, vault_path, headers, None)
            .await;
        assert_eq!(
            (status, body["code"].as_str()),
            (401, Some("MACHINE_AUTH_REQUIRED")),
            "{label}: {body}"
        );
    }

    // Before a sync key is set, delete-collection refuses with 409 SYNC_KEY_UNSET.
    let (status, body) = fixture
        .call(
            reqwest::Method::DELETE,
            vault_path,
            Some(&alice),
            Some("ka"),
            None,
        )
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (409, Some("SYNC_KEY_UNSET"))
    );

    fixture.set_key(&alice, None, "ka").await;
    fixture.set_key(&bob, None, "kb").await;
    fixture
        .write(
            &alice,
            "ka",
            json!([
                record("vault", "v1", 0, b"secret-1"),
                record("vault", "v2", 0, b"secret-2"),
                record("bookmarks", "b1", 0, b"mark-1"),
            ]),
        )
        .await;
    fixture
        .write(&bob, "kb", json!([record("vault", "bv1", 0, b"bob-vault")]))
        .await;

    // Missing or mismatched key id is refused and deletes nothing.
    for (label, key_id) in [("missing key", None), ("wrong key", Some("old-key"))] {
        let (status, body) = fixture
            .call(
                reqwest::Method::DELETE,
                vault_path,
                Some(&alice),
                key_id,
                None,
            )
            .await;
        assert_eq!(
            (status, body["code"].as_str()),
            (409, Some("SYNC_KEY_MISMATCH")),
            "{label}: {body}"
        );
        assert_eq!(body["details"]["currentKeyId"], "ka");
    }

    // Unknown collection and protected `keys` collection are refused with 400 INVALID_SYNC_COLLECTION.
    for bad in ["cookies", "keys"] {
        let (status, body) = fixture
            .call(
                reqwest::Method::DELETE,
                &format!("/api/account/v1/sync/collections/{bad}"),
                Some(&alice),
                Some("ka"),
                None,
            )
            .await;
        assert_eq!(
            (status, body["code"].as_str()),
            (400, Some("INVALID_SYNC_COLLECTION")),
            "{bad}: {body}"
        );
    }

    // Bearer session + matching key id deletes alice's vault rows while leaving bookmarks and bob's vault intact.
    let (status, deleted) = fixture
        .call(
            reqwest::Method::DELETE,
            vault_path,
            Some(&alice),
            Some("ka"),
            None,
        )
        .await;
    assert_eq!(status, 200, "{deleted}");
    assert_eq!(deleted["deleted"], 2);
    assert_eq!(deleted["cursor"], 3);

    let (_, alice_feed) = fixture.changes(&alice, 0, 100).await;
    let alice_remaining: Vec<(&str, &str)> = alice_feed["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["collection"].as_str().unwrap(), c["id"].as_str().unwrap()))
        .collect();
    assert_eq!(alice_remaining, vec![("bookmarks", "b1")]);

    let (_, bob_feed) = fixture.changes(&bob, 0, 100).await;
    assert_eq!(bob_feed["changes"].as_array().unwrap().len(), 1);
    assert_eq!(bob_feed["changes"][0]["id"], "bv1");

    // Browser usage counters were not affected by vault write or vault delete.
    let (_, meta) = fixture
        .call(
            reqwest::Method::GET,
            "/api/account/v1/sync/meta",
            Some(&alice),
            None,
            None,
        )
        .await;
    assert_eq!(meta["usedBytes"], 6);
    assert_eq!(meta["recordCount"], 1);

    // Enrolled-machine Ed25519 signature + matching key id also deletes a collection, and
    // another account's enrolled machine only addresses its own account.
    fixture
        .write(&alice, "ka", json!([record("vault", "v3", 0, b"again")]))
        .await;
    let (status, wrong_owner) = fixture
        .call_with_headers(
            reqwest::Method::DELETE,
            vault_path,
            machine_auth_headers(&bob_machine, "DELETE", vault_path, now_secs(), Some("ka")),
            None,
        )
        .await;
    assert_eq!(
        (status, wrong_owner["code"].as_str()),
        (409, Some("SYNC_KEY_MISMATCH"))
    );
    assert_eq!(wrong_owner["details"]["currentKeyId"], "kb");
    let (status, deleted) = fixture
        .call_with_headers(
            reqwest::Method::DELETE,
            vault_path,
            machine_auth_headers(&alice_machine, "DELETE", vault_path, now_secs(), Some("ka")),
            None,
        )
        .await;
    assert_eq!(status, 200, "{deleted}");
    assert_eq!(deleted["deleted"], 1);
    assert_eq!(deleted["cursor"], 4);

    // Deleting a non-vault collection decrements browser usage counters.
    let (status, deleted_bm) = fixture
        .call(
            reqwest::Method::DELETE,
            "/api/account/v1/sync/collections/bookmarks",
            Some(&alice),
            Some("ka"),
            None,
        )
        .await;
    assert_eq!(status, 200, "{deleted_bm}");
    assert_eq!(deleted_bm["deleted"], 1);
    let (_, meta) = fixture
        .call(
            reqwest::Method::GET,
            "/api/account/v1/sync/meta",
            Some(&alice),
            None,
            None,
        )
        .await;
    assert_eq!(meta["usedBytes"], 0);
    assert_eq!(meta["recordCount"], 0);
}
