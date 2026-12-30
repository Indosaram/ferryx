use super::*;

fn input(id: &str, content: &str, origin: &str, edited_by_user: bool) -> MemoryWriteInput {
    MemoryWriteInput {
        memory_id: Some(id.to_owned()),
        scope: MemoryScope::AllProjects,
        project_binding: None,
        thread_id: None,
        content: content.to_owned(),
        origin_host_id: origin.to_owned(),
        edited_by_user,
    }
}

async fn all_rows(store: &MemoryStore) -> Vec<SyncedMemory> {
    query_memories(
        store,
        &MemoryQuery {
            include_deleted: true,
            limit: Some(500),
            ..Default::default()
        },
    )
    .await
    .unwrap()
}

/// A row as every machine must agree on it: everything but the store-local `revision`.
fn visible(memory: &SyncedMemory) -> SyncedMemory {
    SyncedMemory {
        revision: 0,
        ..memory.clone()
    }
}

async fn visible_rows(store: &MemoryStore) -> std::collections::BTreeMap<String, SyncedMemory> {
    all_rows(store)
        .await
        .iter()
        .map(|m| (m.memory_id.clone(), visible(m)))
        .collect()
}

async fn round(
    requester: &MemoryStore,
    requester_id: &str,
    responder: &MemoryStore,
    responder_id: &str,
    limit: Option<usize>,
) -> ExchangeOutcome {
    let prepared = prepare_exchange(requester, requester_id, responder_id, limit)
        .await
        .unwrap();
    let response = apply_exchange(responder, prepared.request.clone())
        .await
        .unwrap();
    complete_exchange(requester, prepared, response)
        .await
        .unwrap()
}

async fn sync_until_quiet(spoke: &MemoryStore, spoke_id: &str, holder: &MemoryStore) {
    for _ in 0..100 {
        let outcome = round(spoke, spoke_id, holder, "holder", None).await;
        if !outcome.more && !outcome.changed() {
            return;
        }
    }
    panic!("exchange did not settle");
}

#[tokio::test]
async fn an_echoed_version_is_skipped_without_a_revision_bump() {
    let a = MemoryStore::in_memory().await.unwrap();
    let b = MemoryStore::in_memory().await.unwrap();
    let written = put_memory(&a, input("m1", "prefer short reviews", "alpha", false))
        .await
        .unwrap();
    let first = merge_memories(&b, "alpha", std::slice::from_ref(&written))
        .await
        .unwrap();
    assert_eq!(first.applied, 1);
    let stored = get_memory(&b, "m1").await.unwrap().unwrap();
    assert_eq!(first.max_revision, stored.revision);

    let again = merge_memories(&b, "alpha", std::slice::from_ref(&written))
        .await
        .unwrap();
    assert_eq!(
        (again.applied, again.skipped, again.max_revision),
        (0, 1, 0)
    );
    let echoed = apply_exchange(
        &b,
        MemoryExchangeRequest {
            from_machine_id: "gamma".into(),
            pushed: vec![stored.clone()],
            pull_since: stored.revision,
            limit: None,
            supervisor_id: None,
            agent_memory: None,
        },
    )
    .await
    .unwrap();
    assert_eq!((echoed.applied, echoed.skipped), (0, 1));
    assert_eq!(
        get_memory(&b, "m1").await.unwrap().unwrap().revision,
        stored.revision
    );
}

#[tokio::test]
async fn rows_never_go_back_to_the_machine_they_came_from() {
    let holder = MemoryStore::in_memory().await.unwrap();
    let alpha = MemoryStore::in_memory().await.unwrap();
    put_memory(&alpha, input("from-alpha", "alpha note", "alpha", false))
        .await
        .unwrap();
    put_memory(
        &holder,
        input("from-holder", "holder note", "holder", false),
    )
    .await
    .unwrap();

    let first = round(&alpha, "alpha", &holder, "holder", None).await;
    assert_eq!((first.pushed, first.peer_applied), (1, 1));
    assert_eq!(
        (first.pulled, first.applied),
        (1, 1),
        "alpha's own row is not pulled back"
    );

    let second = round(&alpha, "alpha", &holder, "holder", None).await;
    assert_eq!(
        second.transferred(),
        0,
        "the pulled row is not pushed back: {second:?}"
    );
}

#[tokio::test]
async fn cursors_move_only_with_an_answer() {
    let holder = MemoryStore::in_memory().await.unwrap();
    let alpha = MemoryStore::in_memory().await.unwrap();
    for id in ["m1", "m2"] {
        put_memory(&alpha, input(id, "a plain note", "alpha", false))
            .await
            .unwrap();
    }
    let lost = prepare_exchange(&alpha, "alpha", "holder", None)
        .await
        .unwrap();
    assert_eq!(lost.request.pushed.len(), 2);
    record_exchange_failure(&alpha, "holder", "link down")
        .await
        .unwrap();
    let peers = list_sync_peers(&alpha).await.unwrap();
    assert_eq!(peers[0].last_error.as_deref(), Some("link down"));
    assert_eq!((peers[0].pushed_through, peers[0].pulled_through), (0, 0));

    let retried = prepare_exchange(&alpha, "alpha", "holder", None)
        .await
        .unwrap();
    assert_eq!(retried.request.pushed, lost.request.pushed);
    let response = apply_exchange(&holder, retried.request.clone())
        .await
        .unwrap();
    complete_exchange(&alpha, retried, response).await.unwrap();
    let peers = list_sync_peers(&alpha).await.unwrap();
    assert_eq!(peers[0].last_error, None);
    assert!(peers[0].pushed_through > 0);
    let after = prepare_exchange(&alpha, "alpha", "holder", None)
        .await
        .unwrap();
    assert!(after.request.pushed.is_empty());
}

#[tokio::test]
async fn pages_hold_at_most_500_rows_and_one_mebibyte() {
    let holder = MemoryStore::in_memory().await.unwrap();
    let alpha = MemoryStore::in_memory().await.unwrap();
    for n in 0..1001 {
        put_memory(
            &holder,
            input(&format!("m{n}"), "short note", "holder", false),
        )
        .await
        .unwrap();
    }
    let mut pages = Vec::new();
    loop {
        let outcome = round(&alpha, "alpha", &holder, "holder", None).await;
        pages.push((outcome.pulled, outcome.more));
        if !outcome.more {
            break;
        }
    }
    assert_eq!(pages, vec![(500, true), (500, true), (1, false)]);

    let big = MemoryStore::in_memory().await.unwrap();
    let beta = MemoryStore::in_memory().await.unwrap();
    let content = "memory note ".repeat(5_000);
    for n in 0..20 {
        put_memory(&big, input(&format!("big{n}"), &content, "holder", false))
            .await
            .unwrap();
    }
    let first = round(&beta, "beta", &big, "holder", None).await;
    assert!(first.more && first.pulled < 20, "{first:?}");
    let rows_bytes: usize = all_rows(&beta)
        .await
        .iter()
        .map(|m| serde_json::to_vec(m).unwrap().len())
        .sum();
    assert!(rows_bytes <= EXCHANGE_PAGE_BYTES);
    sync_until_quiet(&beta, "beta", &big).await;
    assert_eq!(all_rows(&beta).await.len(), 20);
}

#[tokio::test]
async fn a_full_page_in_either_direction_fits_the_route_body_limit() {
    // JSON escapes a control character to six bytes, the most a byte can grow.
    let content = format!("note {}", "\u{1}".repeat(20_000));
    let alpha = MemoryStore::in_memory().await.unwrap();
    let holder = MemoryStore::in_memory().await.unwrap();
    for n in 0..10 {
        put_memory(&alpha, input(&format!("a{n}"), &content, "alpha", false))
            .await
            .unwrap();
        put_memory(&holder, input(&format!("h{n}"), &content, "holder", false))
            .await
            .unwrap();
    }
    let prepared = prepare_exchange(&alpha, "alpha", "holder", None)
        .await
        .unwrap();
    let page_bytes = |rows: &[SyncedMemory]| -> usize {
        rows.iter()
            .map(|m| serde_json::to_vec(m).unwrap().len())
            .sum()
    };
    let pushed = page_bytes(&prepared.request.pushed);
    assert!(pushed > EXCHANGE_PAGE_BYTES * 9 / 10 && pushed <= EXCHANGE_PAGE_BYTES);
    let request_body = serde_json::to_vec(&prepared.request).unwrap().len();
    assert!(request_body <= EXCHANGE_BODY_MAX, "{request_body}");

    let response = apply_exchange(&holder, prepared.request.clone())
        .await
        .unwrap();
    let pulled = page_bytes(&response.rows);
    assert!(pulled > EXCHANGE_PAGE_BYTES * 9 / 10 && pulled <= EXCHANGE_PAGE_BYTES);
    let response_body = serde_json::to_vec(&response).unwrap().len();
    assert!(response_body <= EXCHANGE_BODY_MAX, "{response_body}");

    // The largest memory a machine can write, fully escaped, still fits one page.
    let widest = format!("x{}", "\u{1}".repeat(MEMORY_CONTENT_MAX_BYTES - 1));
    let row = put_memory(&alpha, input("widest", &widest, "alpha", false))
        .await
        .unwrap();
    assert!(serde_json::to_vec(&row).unwrap().len() <= EXCHANGE_PAGE_BYTES);
    // The relay forwards at most 8 MiB, after end-to-end encoding (base64, 4/3).
    const { assert!(EXCHANGE_BODY_MAX / 3 * 4 < 8 * 1024 * 1024) };
}

#[tokio::test]
async fn a_memory_over_the_text_cap_is_refused_with_a_typed_code() {
    let store = MemoryStore::in_memory().await.unwrap();
    let refused = put_memory(
        &store,
        input(
            "huge",
            &"a".repeat(MEMORY_CONTENT_MAX_BYTES + 1),
            "alpha",
            false,
        ),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code(), Some(MEMORY_TOO_LARGE));
    assert!(get_memory(&store, "huge").await.unwrap().is_none());
    put_memory(
        &store,
        input(
            "edge",
            &"a".repeat(MEMORY_CONTENT_MAX_BYTES),
            "alpha",
            false,
        ),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn an_oversize_row_never_holds_up_the_stream() {
    let holder = MemoryStore::in_memory().await.unwrap();
    // A row written before the cap existed, larger than a whole page.
    sqlx::query(
        "INSERT INTO synced_memories
            (memory_id, scope, content, origin_host_id, edited_by_user, deleted, revision,
             content_sha256, updated_at)
         VALUES ('stored-huge', 'all_projects', ?, 'holder', 0, 0, 1, '', ?)",
    )
    .bind("a".repeat(EXCHANGE_PAGE_BYTES + 1))
    .bind(now_rfc3339())
    .execute(holder.pool())
    .await
    .unwrap();
    for n in 0..2 {
        put_memory(
            &holder,
            input(&format!("m{n}"), "plain note", "holder", false),
        )
        .await
        .unwrap();
    }
    let beta = MemoryStore::in_memory().await.unwrap();
    sync_until_quiet(&beta, "beta", &holder).await;
    assert!(get_memory(&beta, "stored-huge").await.unwrap().is_none());
    assert_eq!(all_rows(&beta).await.len(), 2);
    assert_eq!(list_sync_peers(&beta).await.unwrap()[0].pulled_through, 3);

    // Pushed the other way, it is passed over too.
    let mut huge = get_memory(&holder, "m0").await.unwrap().unwrap();
    huge.memory_id = "pushed-huge".into();
    huge.content = "b".repeat(EXCHANGE_PAGE_BYTES + 1);
    let answer = apply_exchange(
        &holder,
        MemoryExchangeRequest {
            from_machine_id: "gamma".into(),
            pushed: vec![huge],
            pull_since: 0,
            limit: None,
            supervisor_id: None,
            agent_memory: None,
        },
    )
    .await
    .unwrap();
    assert_eq!((answer.applied, answer.skipped), (0, 1));
    assert!(get_memory(&holder, "pushed-huge").await.unwrap().is_none());
}

#[tokio::test]
async fn an_answer_lost_before_a_takeover_still_delivers_the_rows() {
    let first_holder = MemoryStore::in_memory().await.unwrap();
    let standby = MemoryStore::in_memory().await.unwrap();
    for n in 0..3 {
        put_memory(
            &first_holder,
            input(&format!("h{n}"), "written before failover", "first", false),
        )
        .await
        .unwrap();
    }
    // The standby asks; the holder answers, but the answer never arrives.
    let lost = prepare_exchange(&standby, "standby", "first", None)
        .await
        .unwrap();
    let answer = apply_exchange(&first_holder, lost.request.clone())
        .await
        .unwrap();
    assert_eq!(answer.rows.len(), 3);
    record_exchange_failure(&standby, "first", "link down")
        .await
        .unwrap();

    // Takeover: the standby holds the lease, so the old holder is the one that asks now.
    for _ in 0..100 {
        let outcome = round(&first_holder, "first", &standby, "standby", None).await;
        if !outcome.more && !outcome.changed() {
            break;
        }
    }
    assert_eq!(
        visible_rows(&standby).await,
        visible_rows(&first_holder).await
    );
    assert_eq!(all_rows(&standby).await.len(), 3);
}

#[tokio::test]
async fn a_replaced_holder_is_detected_even_when_the_round_pushes_rows() {
    let alpha = MemoryStore::in_memory().await.unwrap();
    let old_holder = MemoryStore::in_memory().await.unwrap();
    for n in 0..2 {
        put_memory(
            &old_holder,
            input(&format!("h{n}"), "holder note", "holder", false),
        )
        .await
        .unwrap();
    }
    sync_until_quiet(&alpha, "alpha", &old_holder).await;
    // More new rows than the pull cursor counts, all sent in the first round to the new store.
    for n in 0..3 {
        put_memory(
            &alpha,
            input(&format!("a{n}"), "alpha note", "alpha", false),
        )
        .await
        .unwrap();
    }

    let new_holder = MemoryStore::in_memory().await.unwrap();
    let reset = round(&alpha, "alpha", &new_holder, "holder", None).await;
    assert!(reset.more, "a replaced peer asks for another round");
    sync_until_quiet(&alpha, "alpha", &new_holder).await;
    assert_eq!(visible_rows(&new_holder).await, visible_rows(&alpha).await);
    assert_eq!(all_rows(&new_holder).await.len(), 5);
}

#[tokio::test]
async fn secrets_are_blocked_on_push_and_on_pull() {
    let holder = MemoryStore::in_memory().await.unwrap();
    let secret = "deploy with ghp_1234567890abcdefghijklmnopqrstuvwx";
    let mut smuggled = put_memory(&holder, input("plain", "plain note", "alpha", false))
        .await
        .unwrap();
    smuggled.memory_id = "pushed-secret".into();
    smuggled.content = secret.into();
    let pushed = apply_exchange(
        &holder,
        MemoryExchangeRequest {
            from_machine_id: "alpha".into(),
            pushed: vec![smuggled],
            pull_since: 0,
            limit: None,
            supervisor_id: None,
            agent_memory: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(pushed.rejected_secrets, 1);
    assert!(get_memory(&holder, "pushed-secret")
        .await
        .unwrap()
        .is_none());

    sqlx::query(
        "INSERT INTO synced_memories
            (memory_id, scope, content, origin_host_id, edited_by_user, deleted, revision,
             content_sha256, updated_at)
         VALUES ('stored-secret', 'all_projects', ?, 'holder', 0, 1, 99, '', ?)",
    )
    .bind(secret)
    .bind(now_rfc3339())
    .execute(holder.pool())
    .await
    .unwrap();
    let beta = MemoryStore::in_memory().await.unwrap();
    let pulled = round(&beta, "beta", &holder, "holder", None).await;
    assert_eq!(pulled.pulled, 1, "only the plain row: {pulled:?}");
    assert!(get_memory(&beta, "stored-secret").await.unwrap().is_none());
    assert_eq!(list_sync_peers(&beta).await.unwrap()[0].pulled_through, 99);
}

#[tokio::test]
async fn a_replaced_peer_store_is_sent_everything_again() {
    let alpha = MemoryStore::in_memory().await.unwrap();
    let old_holder = MemoryStore::in_memory().await.unwrap();
    for n in 0..3 {
        put_memory(
            &old_holder,
            input(&format!("h{n}"), "holder note", "holder", false),
        )
        .await
        .unwrap();
    }
    put_memory(&alpha, input("a1", "alpha note", "alpha", false))
        .await
        .unwrap();
    sync_until_quiet(&alpha, "alpha", &old_holder).await;

    let new_holder = MemoryStore::in_memory().await.unwrap();
    let reset = round(&alpha, "alpha", &new_holder, "holder", None).await;
    assert!(reset.more, "a replaced peer asks for another round");
    sync_until_quiet(&alpha, "alpha", &new_holder).await;
    assert_eq!(visible_rows(&new_holder).await, visible_rows(&alpha).await);
    assert_eq!(all_rows(&new_holder).await.len(), 4);
}

#[tokio::test]
async fn a_local_edit_outranks_a_version_stamped_ahead_of_this_clock() {
    let ahead = MemoryStore::in_memory().await.unwrap();
    let behind = MemoryStore::in_memory().await.unwrap();
    let now = chrono::Utc::now();
    let future = put_memory_at(
        &ahead,
        input("m", "from a fast clock", "ahead", false),
        now + chrono::Duration::hours(1),
    )
    .await
    .unwrap();
    merge_memories(&behind, "ahead", &[future]).await.unwrap();
    let edit = put_memory_at(&behind, input("m", "edited later", "behind", false), now)
        .await
        .unwrap();
    let merged = merge_memories(&ahead, "behind", &[edit]).await.unwrap();
    assert_eq!(merged.applied, 1);
    assert_eq!(
        get_memory(&ahead, "m").await.unwrap().unwrap().content,
        "edited later"
    );
}

#[tokio::test]
async fn an_automated_tombstone_never_removes_a_user_edit() {
    let a = MemoryStore::in_memory().await.unwrap();
    let b = MemoryStore::in_memory().await.unwrap();
    let auto = put_memory(&a, input("m", "automated summary", "a", false))
        .await
        .unwrap();
    merge_memories(&b, "a", &[auto]).await.unwrap();
    let user = put_memory(&b, input("m", "user wording", "b", true))
        .await
        .unwrap();
    assert!(forget_memory(&a, "m", "a").await.unwrap());
    let tombstone = get_memory(&a, "m").await.unwrap().unwrap();

    merge_memories(&b, "a", &[tombstone]).await.unwrap();
    merge_memories(&a, "b", &[user]).await.unwrap();
    for store in [&a, &b] {
        let row = get_memory(store, "m").await.unwrap().unwrap();
        assert!(!row.deleted && row.edited_by_user && row.content == "user wording");
    }

    assert!(forget_memory(&b, "m", "b").await.unwrap());
    let user_tombstone = get_memory(&b, "m").await.unwrap().unwrap();
    assert!(user_tombstone.edited_by_user);
    merge_memories(&a, "b", &[user_tombstone]).await.unwrap();
    assert!(get_memory(&a, "m").await.unwrap().unwrap().deleted);
}

#[tokio::test]
async fn open_keeps_its_own_schema_in_its_own_file() {
    let dir = std::env::temp_dir().join(format!("ferryx-memory-store-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("memory.sqlite");
    let store = MemoryStore::open(&path).await.unwrap();
    put_memory(&store, input("kept", "kept across opens", "alpha", true))
        .await
        .unwrap();
    store.pool().close().await;

    let reopened = MemoryStore::open(&path).await.unwrap();
    assert_eq!(
        get_memory(&reopened, "kept")
            .await
            .unwrap()
            .unwrap()
            .content,
        "kept across opens"
    );
    let tables: Vec<String> =
        sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .fetch_all(reopened.pool())
            .await
            .unwrap();
    assert!(tables.contains(&"memory_sync_peers".to_owned()));
    assert!(
        !tables.contains(&"supervisor_goals".to_owned()),
        "{tables:?}"
    );
    assert!(!tables.contains(&"synced_session_events".to_owned()));
    reopened.pool().close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn import_from_hub_moves_rows_and_empties_the_hub_table() {
    let hub = crate::storage::memory().await.unwrap();
    for (id, content) in [
        ("legacy", "legacy hub memory"),
        (
            "legacy-secret",
            "token: ghp_1234567890abcdefghijklmnopqrstuvwx",
        ),
    ] {
        sqlx::query(
            "INSERT INTO synced_memories
                (memory_id, scope, content, origin_host_id, edited_by_user, deleted, revision,
                 content_sha256, updated_at)
             VALUES (?, 'all_projects', ?, 'old-host', 1, 0, 7, '', ?)",
        )
        .bind(id)
        .bind(content)
        .bind(now_rfc3339())
        .execute(&hub)
        .await
        .unwrap();
        sqlx::query("INSERT INTO synced_memories_fts (memory_id, content) VALUES (?, ?)")
            .bind(id)
            .bind(content)
            .execute(&hub)
            .await
            .unwrap();
    }
    let store = MemoryStore::in_memory().await.unwrap();
    let moved = import_from_hub(&hub, &store).await.unwrap();
    assert_eq!((moved.applied, moved.rejected_secrets), (1, 1));
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM synced_memories")
        .fetch_one(&hub)
        .await
        .unwrap();
    let left_fts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM synced_memories_fts")
        .fetch_one(&hub)
        .await
        .unwrap();
    assert_eq!((left, left_fts), (0, 0));
    let found = query_memories(
        &store,
        &MemoryQuery {
            q: Some("legacy".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(found.len(), 1);
    let outgoing = prepare_exchange(&store, "alpha", "holder", None)
        .await
        .unwrap();
    assert_eq!(
        outgoing.request.pushed.len(),
        1,
        "imported rows are this machine's own"
    );
    assert_eq!(import_from_hub(&hub, &store).await.unwrap().applied, 0);
}

/// xorshift64*: a reproducible stream per seed, no crate needed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

const MACHINES: [&str; 3] = ["holder", "alpha", "beta"];
const IDS: [&str; 5] = ["m-a", "m-b", "m-c", "m-d", "m-e"];
const CONTENTS: [&str; 4] = [
    "prefer concise handoffs",
    "run hub checks remotely",
    "keep reviews short",
    "prefer concise handoffs",
];

fn user_edited(rows: &std::collections::BTreeMap<String, SyncedMemory>) -> Vec<String> {
    rows.values()
        .filter(|m| m.edited_by_user)
        .map(|m| m.memory_id.clone())
        .collect()
}

/// Three stores (the holder and two standbys) take random interleaved puts, user edits, automated
/// overwrites and forgets, with skewed clocks, while standbys exchange with the holder in random
/// order with random page sizes and lost answers. After the writes stop and rounds run until one
/// moves nothing: all three hold the same rows, each the greatest version ever written for it; no
/// exchange ever turned a user-edited row back into an automated one; one more round transfers
/// nothing.
#[tokio::test]
async fn three_stores_converge_under_random_interleavings() {
    for seed in 1..=48_u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let stores = [
            MemoryStore::in_memory().await.unwrap(),
            MemoryStore::in_memory().await.unwrap(),
            MemoryStore::in_memory().await.unwrap(),
        ];
        let skew_ms = [0_i64, 7, -9];
        let base = chrono::Utc::now();
        let mut clock_ms = 0_i64;
        let mut written: Vec<SyncedMemory> = Vec::new();

        for _ in 0..90 {
            clock_ms += rng.below(3) as i64;
            let at = rng.below(3) as usize;
            let now = base + chrono::Duration::milliseconds(clock_ms + skew_ms[at]);
            let id = IDS[rng.below(IDS.len() as u64) as usize];
            match rng.below(10) {
                0..=5 => {
                    let edited_by_user = rng.below(10) >= 6;
                    let content = CONTENTS[rng.below(CONTENTS.len() as u64) as usize];
                    let before = get_memory(&stores[at], id).await.unwrap();
                    match put_memory_at(
                        &stores[at],
                        input(id, content, MACHINES[at], edited_by_user),
                        now,
                    )
                    .await
                    {
                        Ok(memory) => written.push(memory),
                        Err(_) => assert!(
                            !edited_by_user && before.is_some_and(|m| m.edited_by_user),
                            "seed {seed}: only an automated write over a user edit is refused"
                        ),
                    }
                }
                6 => {
                    if forget_memory_at(&stores[at], id, MACHINES[at], now)
                        .await
                        .unwrap()
                    {
                        written.push(get_memory(&stores[at], id).await.unwrap().unwrap());
                    }
                }
                _ => {
                    let spoke = 1 + rng.below(2) as usize;
                    let limit = Some(1 + rng.below(4) as usize);
                    let before = [
                        visible_rows(&stores[0]).await,
                        visible_rows(&stores[spoke]).await,
                    ];
                    let prepared =
                        prepare_exchange(&stores[spoke], MACHINES[spoke], "holder", limit)
                            .await
                            .unwrap();
                    match rng.below(10) {
                        0 => record_exchange_failure(&stores[spoke], "holder", "request lost")
                            .await
                            .unwrap(),
                        1 => {
                            apply_exchange(&stores[0], prepared.request).await.unwrap();
                            record_exchange_failure(&stores[spoke], "holder", "answer lost")
                                .await
                                .unwrap();
                        }
                        _ => {
                            let response = apply_exchange(&stores[0], prepared.request.clone())
                                .await
                                .unwrap();
                            complete_exchange(&stores[spoke], prepared, response)
                                .await
                                .unwrap();
                        }
                    }
                    let after = [
                        visible_rows(&stores[0]).await,
                        visible_rows(&stores[spoke]).await,
                    ];
                    for (b, a) in before.iter().zip(after.iter()) {
                        let kept = user_edited(a);
                        for id in user_edited(b) {
                            assert!(
                                kept.contains(&id),
                                "seed {seed}: an exchange replaced user-edited {id}"
                            );
                        }
                    }
                }
            }
        }

        let mut quiet = false;
        for _ in 0..200 {
            let mut moved = false;
            let order = if rng.below(2) == 0 { [1, 2] } else { [2, 1] };
            for spoke in order {
                let limit = Some(1 + rng.below(4) as usize);
                let outcome =
                    round(&stores[spoke], MACHINES[spoke], &stores[0], "holder", limit).await;
                moved |= outcome.changed() || outcome.more;
            }
            if !moved {
                quiet = true;
                break;
            }
        }
        assert!(quiet, "seed {seed}: exchanges never settled");

        let holder = visible_rows(&stores[0]).await;
        assert_eq!(holder, visible_rows(&stores[1]).await, "seed {seed}: alpha");
        assert_eq!(holder, visible_rows(&stores[2]).await, "seed {seed}: beta");

        let mut expected: std::collections::BTreeMap<String, SyncedMemory> = Default::default();
        for version in &written {
            let replace = expected.get(&version.memory_id).is_none_or(|current| {
                exchange::VersionKey::of(version) > exchange::VersionKey::of(current)
            });
            if replace {
                expected.insert(version.memory_id.clone(), visible(version));
            }
        }
        assert_eq!(
            holder, expected,
            "seed {seed}: every store holds the greatest version"
        );

        for spoke in [1, 2] {
            let extra = round(&stores[spoke], MACHINES[spoke], &stores[0], "holder", None).await;
            assert_eq!(extra.transferred(), 0, "seed {seed}: {extra:?}");
        }
    }
}

#[tokio::test]
async fn prepare_exchange_for_omits_default_and_tags_named_bots() {
    let store = MemoryStore::in_memory().await.unwrap();
    let default_bot = crate::supervisor_home::SupervisorId::default();
    let work_bot = crate::supervisor_home::SupervisorId::parse("work").unwrap();

    let default_req = prepare_exchange_for(&store, &default_bot, "alpha", "holder", None, &[])
        .await
        .unwrap()
        .request;
    assert_eq!(default_req.supervisor_id, None);
    assert_eq!(default_req.parse_supervisor_id().unwrap(), default_bot);
    assert!(serde_json::to_value(&default_req)
        .unwrap()
        .get("supervisorId")
        .is_none());

    let work_req = prepare_exchange_for(&store, &work_bot, "alpha", "holder", None, &[])
        .await
        .unwrap()
        .request;
    assert_eq!(work_req.supervisor_id.as_deref(), Some("work"));
    assert_eq!(work_req.parse_supervisor_id().unwrap(), work_bot);
    assert_eq!(
        serde_json::to_value(&work_req).unwrap()["supervisorId"],
        "work"
    );

    let bad = MemoryExchangeRequest {
        from_machine_id: "alpha".into(),
        pushed: Vec::new(),
        pull_since: 0,
        limit: None,
        supervisor_id: Some("../escape".into()),
        agent_memory: None,
    };
    assert!(bad.parse_supervisor_id().is_err());

    let answer = apply_exchange(&store, work_req).await.unwrap();
    assert!(answer.matches_supervisor_id(&work_bot));
    assert!(!answer.matches_supervisor_id(&default_bot));
}

#[test]
fn memory_exchange_request_and_response_reject_null_non_string_malformed_and_overlong_ids() {
    let overlong = "a".repeat(crate::supervisor_home::MAX_SUPERVISOR_ID_LEN + 1);
    let req_cases = [
        serde_json::json!(null),
        serde_json::json!(42),
        serde_json::json!(true),
        serde_json::json!(["work"]),
        serde_json::json!({"id": "work"}),
        serde_json::json!("../escape"),
        serde_json::json!(""),
        serde_json::json!(overlong),
    ];
    for bad in &req_cases {
        let req_json = serde_json::json!({
            "fromMachineId": "mach-a",
            "pushed": [],
            "pullSince": 0,
            "supervisorId": bad,
        });
        assert!(
            serde_json::from_value::<MemoryExchangeRequest>(req_json).is_err(),
            "request must reject supervisorId={bad}"
        );

        let resp_json = serde_json::json!({
            "applied": 0,
            "skipped": 0,
            "rejectedSecrets": 0,
            "rows": [],
            "rowsThrough": 0,
            "more": false,
            "supervisorId": bad,
        });
        assert!(
            serde_json::from_value::<MemoryExchangeResponse>(resp_json).is_err(),
            "response must reject supervisorId={bad}"
        );
    }

    // Absent supervisorId still means `default`.
    let absent_req: MemoryExchangeRequest = serde_json::from_value(serde_json::json!({
        "fromMachineId": "mach-a",
        "pushed": [],
        "pullSince": 0,
    }))
    .unwrap();
    assert_eq!(
        absent_req.parse_supervisor_id().unwrap(),
        crate::supervisor_home::SupervisorId::default()
    );

    let absent_resp: MemoryExchangeResponse = serde_json::from_value(serde_json::json!({
        "applied": 0,
        "skipped": 0,
        "rejectedSecrets": 0,
        "rows": [],
        "rowsThrough": 0,
        "more": false,
    }))
    .unwrap();
    assert_eq!(
        absent_resp.parse_supervisor_id().unwrap(),
        crate::supervisor_home::SupervisorId::default()
    );
    assert!(absent_resp.matches_supervisor_id(&crate::supervisor_home::SupervisorId::default()));

    // Manually constructed overlong/malformed response is also refused.
    let manual_overlong = MemoryExchangeResponse {
        applied: 0,
        skipped: 0,
        rejected_secrets: 0,
        rows: Vec::new(),
        rows_through: 0,
        more: false,
        supervisor_id: Some(overlong),
        agent_memory: None,
    };
    assert!(manual_overlong.parse_supervisor_id().is_err());
    assert!(
        !manual_overlong.matches_supervisor_id(&crate::supervisor_home::SupervisorId::default())
    );
}

#[tokio::test]
async fn fts_rowid_stays_aligned_across_put_update_forget_and_merge() {
    let store = MemoryStore::in_memory().await.unwrap();
    let created = put_memory(
        &store,
        MemoryWriteInput {
            memory_id: Some("mem-align-1".into()),
            scope: MemoryScope::AllProjects,
            project_binding: None,
            thread_id: None,
            content: "initial cobalt nebula note".into(),
            origin_host_id: "host-a".into(),
            edited_by_user: false,
        },
    )
    .await
    .unwrap();

    // Verify FTS rowid matches synced_memories.rowid and DELETE WHERE rowid = ? uses INDEX 0:=.
    let (mem_rowid, fts_rowid): (i64, i64) = sqlx::query_as(
        "SELECT m.rowid, f.rowid FROM synced_memories m
           JOIN synced_memories_fts f ON f.memory_id = m.memory_id
          WHERE m.memory_id = ?",
    )
    .bind(&created.memory_id)
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(mem_rowid, fts_rowid);

    let eqp: Vec<String> = sqlx::query_as::<_, (i64, i64, i64, String)>(
        "EXPLAIN QUERY PLAN DELETE FROM synced_memories_fts WHERE rowid = 1",
    )
    .fetch_all(store.pool())
    .await
    .unwrap()
    .into_iter()
    .map(|(_, _, _, detail)| detail)
    .collect();
    assert!(
        eqp.iter().any(|line| line.contains("INDEX 0:=")),
        "expected FTS5 rowid seek (INDEX 0:=), got: {eqp:?}"
    );

    // Update the same memory and confirm old token disappears and new token is searchable.
    put_memory(
        &store,
        MemoryWriteInput {
            memory_id: Some(created.memory_id.clone()),
            scope: MemoryScope::AllProjects,
            project_binding: None,
            thread_id: None,
            content: "updated crimson comet note".into(),
            origin_host_id: "host-a".into(),
            edited_by_user: false,
        },
    )
    .await
    .unwrap();
    let old_hits = query_memories(
        &store,
        &MemoryQuery {
            q: Some("cobalt".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(old_hits.is_empty());
    let new_hits = query_memories(
        &store,
        &MemoryQuery {
            q: Some("crimson".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(new_hits.len(), 1);

    // Forget removes the FTS row cleanly.
    assert!(forget_memory(&store, &created.memory_id, "host-a")
        .await
        .unwrap());
    let fts_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM synced_memories_fts")
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(fts_count, 0);
}

#[tokio::test]
#[ignore = "10WH benchmark"]
#[allow(clippy::print_stdout)]
async fn bench_10wh_synced_memories_fts_merge() {
    let store = MemoryStore::in_memory().await.unwrap();
    let stamp = now_rfc3339();
    let mut initial = Vec::with_capacity(5_000);
    for i in 0..5_000_usize {
        initial.push(SyncedMemory {
            memory_id: format!("mem-{i:05}"),
            scope: MemoryScope::AllProjects,
            project_binding: None,
            thread_id: None,
            content: format!("project guideline entry {i} alpha beta gamma"),
            origin_host_id: "host-a".into(),
            edited_by_user: false,
            deleted: false,
            revision: (i + 1) as i64,
            content_sha256: String::new(),
            updated_at: stamp.clone(),
        });
    }
    let mut tx = store.pool().begin_write().await.unwrap();
    let _ = exchange::merge_in(&mut tx, Some("host-a"), &initial)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let later = (chrono::Utc::now() + chrono::Duration::seconds(60)).to_rfc3339();
    let updates: Vec<SyncedMemory> = (0..200_usize)
        .map(|i| SyncedMemory {
            memory_id: format!("mem-{i:05}"),
            scope: MemoryScope::AllProjects,
            project_binding: None,
            thread_id: None,
            content: format!("updated guideline entry {i} delta epsilon"),
            origin_host_id: "host-b".into(),
            edited_by_user: false,
            deleted: false,
            revision: 10_000 + i as i64,
            content_sha256: String::new(),
            updated_at: later.clone(),
        })
        .collect();

    let t0 = std::time::Instant::now();
    let mut tx = store.pool().begin_write().await.unwrap();
    let counts = exchange::merge_in(&mut tx, Some("host-b"), &updates)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let merge_ms = t0.elapsed().as_secs_f64() * 1000.0;

    assert_eq!(counts.applied, 200);
    println!("10WH_BENCH hub_sync fts_merge_200_at_5k_ms={merge_ms:.2}");
}
