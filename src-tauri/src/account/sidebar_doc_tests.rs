use super::*;
use crate::account::service::router;
use crate::account::store::{random_token, token_hash, SessionRecord, UserRecord};
use serde_json::{json, Value};

const HTTP_LIMIT: Duration = Duration::from_secs(10);

struct Fixture {
    dir: tempfile::TempDir,
    state: Arc<AccountState>,
}

impl Fixture {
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
    fn replicate(&self, user_id: &str, revision: i64) {
        let conn = store_sqlite::open_sqlite_connection(self.dir.path()).unwrap();
        conn.execute(
            "INSERT INTO account_sidebar_docs (user_id, revision, body, updated_at)
             VALUES (?1, ?2, ?3, 1)
             ON CONFLICT(user_id) DO UPDATE SET revision = excluded.revision, body = excluded.body",
            params![
                user_id,
                revision,
                serde_json::to_string(&doc(&["repo"])).unwrap()
            ],
        )
        .unwrap();
    }

    async fn serve(&self) -> Server {
        let app = router(self.state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Server { url, task }
    }

    /// Calls the GET handler directly, for tests that run on paused tokio time.
    async fn get(&self, token: &str, query: Option<&str>) -> (u16, Option<String>, Value) {
        decode(
            get(
                State(self.state.clone()),
                bearer(token),
                RawQuery(query.map(str::to_string)),
            )
            .await,
        )
        .await
    }

    async fn put(&self, token: &str, body: Value) -> (u16, Option<String>, Value) {
        decode(
            put(
                State(self.state.clone()),
                bearer(token),
                Bytes::from(serde_json::to_vec(&body).unwrap()),
            )
            .await,
        )
        .await
    }

    /// Returns once `count` GETs are parked on the account's watch. The watch exposes no event
    /// for a new subscriber, so this yields until the count holds, bounded by wall-clock time.
    /// Yielding keeps the runtime busy, so the paused clock cannot move while it waits.
    async fn parked(&self, user_id: &str, count: usize) {
        let limit = std::time::Instant::now() + HTTP_LIMIT;
        while self.state.sidebar_receivers(user_id) != count {
            assert!(
                std::time::Instant::now() < limit,
                "{count} long-poll(s) never subscribed for {user_id}"
            );
            tokio::task::yield_now().await;
        }
    }
}

struct Server {
    url: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    async fn send(
        &self,
        token: Option<&str>,
        query: &str,
        body: Option<Vec<u8>>,
    ) -> (u16, Option<String>, Value) {
        tokio::time::timeout(HTTP_LIMIT, async {
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let url = format!("{}/api/account/v1/sidebar{query}", self.url);
            let mut request = match body {
                Some(body) => client
                    .put(url)
                    .header("content-type", "application/json")
                    .body(body),
                None => client.get(url),
            };
            if let Some(token) = token {
                request = request.bearer_auth(token);
            }
            let response = request.send().await.unwrap();
            let status = response.status().as_u16();
            let cache = response
                .headers()
                .get(header::CACHE_CONTROL)
                .map(|value| value.to_str().unwrap().to_string());
            let bytes = response.bytes().await.unwrap();
            // The route's own body limit answers in plain text; every handler answer is JSON.
            let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            (status, cache, value)
        })
        .await
        .expect("bounded HTTP request")
    }

    async fn get(&self, token: Option<&str>) -> (u16, Option<String>, Value) {
        self.send(token, "", None).await
    }

    async fn put(&self, token: &str, body: &Value) -> (u16, Option<String>, Value) {
        self.send(Some(token), "", Some(serde_json::to_vec(body).unwrap()))
            .await
    }
}

fn bearer(token: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        format!("Bearer {token}").parse().unwrap(),
    );
    headers
}

async fn decode(response: Response) -> (u16, Option<String>, Value) {
    let status = response.status().as_u16();
    let cache = response
        .headers()
        .get(header::CACHE_CONTROL)
        .map(|value| value.to_str().unwrap().to_string());
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, cache, serde_json::from_slice(&bytes).unwrap())
}

fn doc(workspaces: &[&str]) -> Value {
    let projects: Vec<Value> = workspaces
        .iter()
        .map(|ws| {
            json!({ "key": format!("machine-a/{ws}"), "machineId": "machine-a",
                "workspaceId": ws, "label": ws })
        })
        .collect();
    json!({ "schemaVersion": 1, "projects": projects, "collapsedKeys": [],
        "showWorktrees": null, "importedMachines": ["machine-a"] })
}

fn write_body(revision: i64, document: Value) -> Value {
    json!({ "expectedRevision": revision, "machineId": "machine-a", "document": document })
}

fn no_store(cache: &Option<String>) {
    assert_eq!(cache.as_deref(), Some("no-store"));
}

#[tokio::test]
async fn first_write_is_revision_one_and_a_stale_write_is_409_with_current() {
    let fx = Fixture::new();
    let server = fx.serve().await;
    let token = fx.user("a");
    let (status, cache, empty) = server.get(Some(&token)).await;
    assert_eq!(
        (status, &empty),
        (200, &json!({ "revision": 0, "document": null }))
    );
    no_store(&cache);

    let (status, cache, first) = server.put(&token, &write_body(0, doc(&["repo"]))).await;
    assert_eq!(status, 200, "{first}");
    no_store(&cache);
    assert_eq!(first["revision"], 1);
    assert_eq!(first["document"], doc(&["repo"]));

    let (status, cache, conflict) = server.put(&token, &write_body(0, doc(&["other"]))).await;
    assert_eq!(status, 409, "{conflict}");
    no_store(&cache);
    assert_eq!(conflict["code"], "SIDEBAR_CONFLICT");
    assert_eq!(conflict["details"]["current"], first);
    assert_eq!(server.get(Some(&token)).await.2, first);

    let (status, _, second) = server
        .put(&token, &write_body(1, doc(&["repo", "two"])))
        .await;
    assert_eq!((status, second["revision"].clone()), (200, json!(2)));
}

#[tokio::test]
async fn invalid_documents_are_400_and_do_not_mutate() {
    let fx = Fixture::new();
    let server = fx.serve().await;
    let token = fx.user("a");

    let mut repo_root = doc(&["repo"]);
    repo_root["projects"][0]["repoRoot"] = json!("/Users/me/repo");
    let mut top_level_path = write_body(0, doc(&["repo"]));
    top_level_path["gitRemote"] = json!("git@github.com:me/repo.git");
    let mut slash = doc(&["repo"]);
    slash["projects"][0]["machineId"] = json!("machine/a");
    slash["projects"][0]["key"] = json!("machine/a/repo");
    let mut tilde = write_body(0, doc(&["repo"]));
    tilde["machineId"] = json!("~machine");
    let mut tilde_ws = doc(&["~repo"]);
    tilde_ws["projects"][0]["key"] = json!("machine-a/~repo");
    let mut bad_key = doc(&["repo"]);
    bad_key["projects"][0]["key"] = json!("machine-b/repo");
    let mut bad_hash = doc(&["repo"]);
    bad_hash["projects"][0]["remoteHash"] = json!("ABC");
    let mut long_label = doc(&["repo"]);
    long_label["projects"][0]["label"] = json!("x".repeat(MAX_LABEL_BYTES + 1));
    let mut stray_collapse = doc(&["repo"]);
    stray_collapse["collapsedKeys"] = json!(["machine-a/missing"]);
    let mut schema = doc(&["repo"]);
    schema["schemaVersion"] = json!(2);
    let many: Vec<String> = (0..=MAX_PROJECTS).map(|i| format!("p{i}")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    let long_id = "x".repeat(MAX_ID_BYTES + 1);

    let cases = [
        ("unknown field repoRoot", write_body(0, repo_root)),
        ("unknown top-level field", top_level_path),
        ("slash in machineId", write_body(0, slash)),
        ("tilde in request machineId", tilde),
        ("tilde in workspaceId", write_body(0, tilde_ws)),
        ("whitespace id", write_body(0, doc(&["has space"]))),
        ("leading dash", write_body(0, doc(&["-repo"]))),
        ("oversize id", write_body(0, doc(&[long_id.as_str()]))),
        ("key mismatch", write_body(0, bad_key)),
        ("duplicate key", write_body(0, doc(&["repo", "repo"]))),
        ("bad remoteHash", write_body(0, bad_hash)),
        ("long label", write_body(0, long_label)),
        ("collapsed key not listed", write_body(0, stray_collapse)),
        ("schema version", write_body(0, schema)),
        ("too many projects", write_body(0, doc(&many))),
        ("negative revision", write_body(-1, doc(&["repo"]))),
        ("empty body", json!({})),
    ];
    for (label, body) in cases {
        let (status, cache, refusal) = server.put(&token, &body).await;
        assert_eq!(status, 400, "{label}: {refusal}");
        no_store(&cache);
        assert!(
            matches!(
                refusal["code"].as_str(),
                Some("INVALID_SIDEBAR" | "BAD_REQUEST")
            ),
            "{label}: {refusal}"
        );
        assert_eq!(server.get(Some(&token)).await.2["revision"], 0, "{label}");
    }
    let (status, _, bad_query) = server.send(Some(&token), "?afterRevision=-1", None).await;
    assert_eq!(
        (status, bad_query["code"].clone()),
        (400, json!("INVALID_SIDEBAR"))
    );
}

#[tokio::test]
async fn a_korean_workspace_id_and_a_remote_hash_are_accepted() {
    let fx = Fixture::new();
    let server = fx.serve().await;
    let token = fx.user("a");
    let mut document = doc(&["프로젝트", "repo"]);
    document["projects"][0]["remoteHash"] = json!("ab".repeat(32));
    document["collapsedKeys"] = json!(["machine-a/프로젝트"]);
    document["showWorktrees"] = json!(true);
    let (status, _, saved) = server.put(&token, &write_body(0, document.clone())).await;
    assert_eq!(status, 200, "{saved}");
    assert_eq!(saved["document"], document);
    assert_eq!(server.get(Some(&token)).await.2["document"], document);
}

#[tokio::test]
async fn an_oversize_document_is_a_typed_413_and_past_the_route_limit_still_413() {
    let fx = Fixture::new();
    let server = fx.serve().await;
    let token = fx.user("a");
    let mut document = doc(&["repo"]);
    document["importedMachines"] = json!(vec!["m".repeat(1000); 70]);
    let body = serde_json::to_vec(&write_body(0, document)).unwrap();
    assert!(body.len() > MAX_DOCUMENT_BYTES && body.len() < MAX_BODY_BYTES);
    let (status, cache, refusal) = server.send(Some(&token), "", Some(body)).await;
    assert_eq!(status, 413, "{refusal}");
    no_store(&cache);
    assert_eq!(refusal["code"], "SIDEBAR_TOO_LARGE");
    assert_eq!(refusal["details"]["limit"], MAX_DOCUMENT_BYTES);
    let huge = vec![b' '; MAX_BODY_BYTES + 1];
    assert_eq!(server.send(Some(&token), "", Some(huge)).await.0, 413);
    assert_eq!(server.get(Some(&token)).await.2["revision"], 0);
}

#[tokio::test]
async fn another_account_cannot_read_or_overwrite_the_document() {
    let fx = Fixture::new();
    let server = fx.serve().await;
    let a = fx.user("a");
    let b = fx.user("b");
    assert_eq!(server.get(None).await.0, 401);
    assert_eq!(server.get(Some("invalid")).await.0, 401);
    no_store(&server.get(None).await.1);
    let (_, _, a_doc) = server.put(&a, &write_body(0, doc(&["secret"]))).await;
    assert_eq!(a_doc["revision"], 1);
    assert_eq!(
        server.get(Some(&b)).await.2,
        json!({ "revision": 0, "document": null })
    );
    let (status, _, b_doc) = server.put(&b, &write_body(0, doc(&["mine"]))).await;
    assert_eq!((status, b_doc["revision"].clone()), (200, json!(1)));
    assert_eq!(server.get(Some(&a)).await.2, a_doc);
}

#[tokio::test(start_paused = true)]
async fn a_parked_long_poll_wakes_on_a_write_from_another_session() {
    let fx = Fixture::new();
    let reader = fx.user("a");
    let writer = fx.user("a");
    let (_, _, first) = fx.put(&writer, write_body(0, doc(&["repo"]))).await;
    assert_eq!(first["revision"], 1);

    let started = Instant::now();
    let fx = Arc::new(fx);
    let parked = {
        let fx = Arc::clone(&fx);
        tokio::spawn(async move { fx.get(&reader, Some("afterRevision=1")).await })
    };
    fx.parked("a", 1).await;
    let (status, _, saved) = fx.put(&writer, write_body(1, doc(&["repo", "new"]))).await;
    assert_eq!((status, saved["revision"].clone()), (200, json!(2)));

    let (status, cache, woken) = parked.await.unwrap();
    assert_eq!(status, 200);
    no_store(&cache);
    assert_eq!(woken, saved);
    assert!(started.elapsed() < LONG_POLL, "{:?}", started.elapsed());
    assert_eq!(fx.state.sidebar_watch_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_long_poll_answers_at_once_when_the_revision_already_differs() {
    let fx = Fixture::new();
    let token = fx.user("a");
    fx.put(&token, write_body(0, doc(&["repo"]))).await;
    let started = Instant::now();
    let (status, _, body) = fx.get(&token, Some("afterRevision=0")).await;
    assert_eq!((status, body["revision"].clone()), (200, json!(1)));
    assert_eq!(started.elapsed(), Duration::ZERO);
    assert_eq!(fx.state.sidebar_watch_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_quiet_long_poll_answers_unchanged_with_no_store_after_25_s() {
    let fx = Fixture::new();
    let token = fx.user("a");
    fx.put(&token, write_body(0, doc(&["repo"]))).await;
    let started = Instant::now();
    let (status, cache, body) = fx.get(&token, Some("afterRevision=1")).await;
    assert_eq!(status, 200);
    no_store(&cache);
    assert_eq!(body, json!({ "unchanged": true, "revision": 1 }));
    assert_eq!(started.elapsed(), LONG_POLL);
    assert_eq!(fx.state.sidebar_watch_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_client_disconnect_during_a_park_leaves_no_watch_entry() {
    let fx = Arc::new(Fixture::new());
    let token = fx.user("a");
    let parked = {
        let fx = Arc::clone(&fx);
        tokio::spawn(async move { fx.get(&token, Some("afterRevision=0")).await })
    };
    fx.parked("a", 1).await;
    assert_eq!(fx.state.sidebar_watch_count(), 1);
    parked.abort();
    assert!(parked.await.unwrap_err().is_cancelled());
    assert_eq!(fx.state.sidebar_watch_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn account_deletion_wakes_a_parked_long_poll() {
    let fx = Arc::new(Fixture::new());
    let token = fx.user("a");
    fx.put(&token, write_body(0, doc(&["repo"]))).await;
    let started = Instant::now();
    let parked = {
        let fx = Arc::clone(&fx);
        let token = token.clone();
        tokio::spawn(async move { fx.get(&token, Some("afterRevision=1")).await })
    };
    fx.parked("a", 1).await;
    let deleted = crate::account::deletion::delete_account(
        State(fx.state.clone()),
        bearer(&token),
        Bytes::from(r#"{"confirmEmail":"a@test.local"}"#),
    )
    .await
    .expect("delete account");
    assert!(deleted.0.deleted);

    let (status, _, body) = parked.await.unwrap();
    assert_eq!(status, 200);
    assert_eq!(body, json!({ "revision": 0, "document": null }));
    assert!(started.elapsed() < LONG_POLL, "{:?}", started.elapsed());
    assert_eq!(fx.state.sidebar_watch_count(), 0);
    let conn = store_sqlite::open_sqlite_connection(fx.dir.path()).unwrap();
    let rows: i64 = conn
        .query_row("SELECT count(*) FROM account_sidebar_docs", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 0, "the document cascades with the user");
}

#[tokio::test(start_paused = true)]
async fn a_quiet_standby_long_poll_answers_unchanged_only_after_25_s() {
    let fx = Fixture::new();
    let token = fx.user("a");
    fx.put(&token, write_body(0, doc(&["repo"]))).await;
    fx.standby();
    let started = Instant::now();
    let (status, cache, body) = fx.get(&token, Some("afterRevision=1")).await;
    assert_eq!(status, 200);
    no_store(&cache);
    assert_eq!(body, json!({ "unchanged": true, "revision": 1 }));
    assert_eq!(started.elapsed(), LONG_POLL);
    assert_eq!(
        fx.state.sidebar_watch_count(),
        0,
        "a standby never parks on the watch"
    );
}

#[tokio::test(start_paused = true)]
async fn a_standby_long_poll_sees_a_replicated_revision_within_5_s() {
    let fx = Arc::new(Fixture::new());
    let token = fx.user("a");
    fx.put(&token, write_body(0, doc(&["repo"]))).await;
    fx.standby();
    let started = Instant::now();
    let parked = {
        let fx = Arc::clone(&fx);
        tokio::spawn(async move { fx.get(&token, Some("afterRevision=1")).await })
    };
    // Time is the behavior under test: the replica changes 1 s into the park, between rechecks.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!parked.is_finished());
    fx.replicate("a", 7);
    let (status, _, body) = parked.await.unwrap();
    assert_eq!((status, body["revision"].clone()), (200, json!(7)));
    assert_eq!(started.elapsed(), STANDBY_RECHECK);
}

#[tokio::test]
async fn a_standby_refuses_writes_with_the_read_only_contract() {
    let fx = Fixture::new();
    let server = fx.serve().await;
    let token = fx.user("a");
    let (_, _, first) = server.put(&token, &write_body(0, doc(&["repo"]))).await;
    fx.standby();
    let (status, _, refusal) = server.put(&token, &write_body(1, doc(&["x"]))).await;
    assert_eq!(status, 503, "{refusal}");
    assert_eq!(refusal["code"], "ACCOUNT_STORE_READ_ONLY");
    assert_eq!(server.get(Some(&token)).await.2, first);
}

#[tokio::test]
async fn a_standby_without_the_v6_table_answers_sidebar_unavailable() {
    let fx = Fixture::new();
    let server = fx.serve().await;
    let token = fx.user("a");
    {
        let conn = store_sqlite::open_sqlite_connection(fx.dir.path()).unwrap();
        conn.execute_batch("DROP TABLE account_sidebar_docs; PRAGMA user_version = 5;")
            .unwrap();
    }
    fx.standby();
    let (status, cache, refusal) = server.get(Some(&token)).await;
    assert_eq!(status, 503, "{refusal}");
    no_store(&cache);
    assert_eq!(refusal["code"], "SIDEBAR_UNAVAILABLE");
    let conn = store_sqlite::open_sqlite_connection(fx.dir.path()).unwrap();
    assert!(!store_sqlite::codec::table_exists(&conn, TABLE).unwrap());
    let version: u32 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 5, "a standby never migrates");
}

#[tokio::test]
async fn a_v5_store_migrates_to_v6_and_keeps_continuity_rows() {
    let fx = Fixture::new();
    fx.user("a");
    {
        let conn = store_sqlite::open_sqlite_connection(fx.dir.path()).unwrap();
        conn.execute_batch(
            "DROP TABLE account_sidebar_docs;
             PRAGMA user_version = 5;
             INSERT INTO continuity_pointers
               (user_id, machine_id, workspace_id, worktree_slug, session_id, revision, updated_at)
               VALUES ('a', 'm', 'w', NULL, 's', 3, 1);",
        )
        .unwrap();
    }
    let conn = store_sqlite::open_sqlite_connection(fx.dir.path()).unwrap();
    let version: u32 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, store_sqlite::schema::CURRENT_SCHEMA_VERSION);
    assert_eq!(version, 12);
    assert!(store_sqlite::codec::table_exists(&conn, TABLE).unwrap());
    let continuity: (String, i64) = conn
        .query_row(
            "SELECT session_id, revision FROM continuity_pointers WHERE user_id = 'a'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(continuity, ("s".to_string(), 3));
}
