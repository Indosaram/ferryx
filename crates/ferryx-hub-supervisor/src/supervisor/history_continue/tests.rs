use std::sync::Arc;

use sqlx::SqlitePool;

use super::*;
use crate::supervisor::pane_host::tests::{FakeHost, TempDir};

const NOW: &str = "2026-12-20T10:00:00Z";

async fn harness(pool: &SqlitePool, id: &str, kind: &str) {
    sqlx::query(
        "INSERT INTO supervisor_harnesses (id, name, kind, command, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(id)
    .bind(kind)
    .bind(kind)
    .bind(NOW)
    .bind(NOW)
    .execute(pool)
    .await
    .unwrap();
}

async fn thread(
    pool: &SqlitePool,
    id: &str,
    parent: Option<&str>,
    harness: &str,
    folder: Option<&str>,
) {
    sqlx::query(
        "INSERT INTO supervisor_chat_threads
            (thread_id, parent_thread_id, title, workspace_path, host_id, harness_id, model_override,
             created_at, updated_at)
         VALUES (?, ?, 'Fix the login', ?, 'local', ?, 'sonnet', ?, ?)",
    )
    .bind(id)
    .bind(parent)
    .bind(folder)
    .bind(harness)
    .bind(NOW)
    .bind(NOW)
    .execute(pool)
    .await
    .unwrap();
}

async fn turn(pool: &SqlitePool, thread: &str, n: usize, role: &str, content: &str, failure: bool) {
    sqlx::query(
        "INSERT INTO supervisor_chat_turns (turn_id, thread_id, role, content, status, created_at, failure_note)
         VALUES (?, ?, ?, ?, 'completed', ?, ?)",
    )
    .bind(format!("{thread}-{n}"))
    .bind(thread)
    .bind(role)
    .bind(content)
    .bind(format!("2026-12-20T10:{:02}:{:02}Z", n / 60, n % 60))
    .bind(failure)
    .execute(pool)
    .await
    .unwrap();
}

struct Fixture {
    pool: SqlitePool,
    host: Arc<FakeHost>,
    dir: TempDir,
}

impl Fixture {
    async fn new() -> Self {
        let pool = crate::storage::memory().await.unwrap();
        harness(&pool, "claude-h", "claude_code").await;
        harness(&pool, "custom-h", "custom").await;
        Self {
            pool,
            host: Arc::new(FakeHost::default()),
            dir: TempDir::new("history-continue"),
        }
    }

    fn folder(&self) -> String {
        self.dir.0.to_string_lossy().into_owned()
    }

    async fn press(&self, thread: &str) -> Result<Continued, PaneError> {
        continue_thread(&self.pool, self.host.as_ref(), thread, &self.folder()).await
    }
}

#[tokio::test]
async fn a_direct_harness_thread_continues_in_an_ordinary_pane_of_its_agent_in_its_folder() {
    let fx = Fixture::new().await;
    let image = fx.dir.0.join("shot.png");
    std::fs::write(&image, b"PNG").unwrap();
    let gone = fx.dir.0.join("gone.jpg");
    thread(&fx.pool, "t1", None, "claude-h", Some(&fx.folder())).await;
    turn(
        &fx.pool,
        "t1",
        1,
        "user",
        &format!("look at {} and {}.", image.display(), gone.display()),
        false,
    )
    .await;
    turn(
        &fx.pool,
        "t1",
        2,
        "assistant",
        "the button is off by one",
        false,
    )
    .await;
    turn(&fx.pool, "t1", 3, "assistant", "harness failed", true).await;

    let continued = fx.press("t1").await.unwrap();

    let launches = fx.host.state().launches.clone();
    assert_eq!(launches.len(), 1);
    let launch = &launches[0];
    assert_eq!(launch.role, PaneRole::Ordinary);
    assert_eq!(
        (launch.agent.as_str(), launch.cwd.as_str()),
        ("claude", fx.folder().as_str())
    );
    assert_eq!(launch.model.as_deref(), Some("sonnet"));
    assert!(launch.resume.is_none() && !launch.vault && launch.mcp_servers.is_empty());
    assert_eq!(launch.memory, AgentMemory::Folder);
    let seed = launch.prompt.as_deref().unwrap();
    assert!(seed.contains("[owner] look at"));
    assert!(seed.contains("[claude] the button is off by one"));
    assert!(!seed.contains("harness failed"));
    assert!(continued.opened);
    assert_eq!(continued.images, vec![image.to_string_lossy().into_owned()]);
    assert_eq!(
        continued.missing_images,
        vec![gone.to_string_lossy().into_owned()]
    );
    assert!(seed.contains("no longer on this computer"));
    assert_eq!((continued.left_out, continued.cut), (0, 0));
}

#[tokio::test]
async fn pressing_twice_opens_one_pane_and_a_closed_pane_is_opened_again() {
    let fx = Fixture::new().await;
    thread(&fx.pool, "t1", None, "claude-h", Some(&fx.folder())).await;
    turn(&fx.pool, "t1", 1, "user", "hello", false).await;

    let first = fx.press("t1").await.unwrap();
    let second = fx.press("t1").await.unwrap();

    assert_eq!(first.session_id, second.session_id);
    assert!(first.opened && !second.opened);
    assert_eq!(fx.host.state().launches.len(), 1);

    fx.host.set_reading(&first.session_id, None);
    let third = fx.press("t1").await.unwrap();
    assert!(third.opened);
    assert_ne!(third.session_id, first.session_id);
    let launches = fx.host.state().launches.clone();
    assert_ne!(launches[0].launch_request, launches[1].launch_request);
}

#[tokio::test]
async fn a_press_cut_off_before_its_pane_was_kept_asks_for_the_same_launch() {
    let fx = Fixture::new().await;
    thread(&fx.pool, "t1", None, "claude-h", Some(&fx.folder())).await;
    sqlx::query("INSERT INTO hub_meta (key, value) VALUES ('supervisor_history_continue:t1', ?)")
        .bind(r#"{"launch":"history-continue:t1:earlier"}"#)
        .execute(&fx.pool)
        .await
        .unwrap();
    fx.host.state().by_request.insert(
        "history-continue:t1:earlier".to_owned(),
        "pane-earlier".to_owned(),
    );

    let continued = fx.press("t1").await.unwrap();

    assert_eq!(continued.session_id, "pane-earlier");
    assert_eq!(
        fx.host.state().launches[0].launch_request,
        "history-continue:t1:earlier"
    );
}

#[tokio::test]
async fn a_long_thread_is_seeded_within_its_budget_saying_what_was_left_out_and_cut() {
    let fx = Fixture::new().await;
    thread(&fx.pool, "t1", None, "claude-h", Some(&fx.folder())).await;
    for n in 0..40 {
        turn(
            &fx.pool,
            "t1",
            n,
            "user",
            &format!("message {n} {}", "x".repeat(3_000)),
            false,
        )
        .await;
    }

    let continued = fx.press("t1").await.unwrap();

    let seed = fx.host.state().launches[0].prompt.clone().unwrap();
    assert!(seed.chars().count() < SEED_CHARS + 2_000, "{}", seed.len());
    assert!(continued.left_out > 0 && continued.cut > 0);
    assert!(seed.contains(&format!("The first {} messages", continued.left_out)));
    assert!(seed.contains("message 39"));
    assert!(!seed.contains("message 0 "));
}

#[tokio::test]
async fn only_the_owners_own_thread_with_an_agent_and_a_folder_continues() {
    let fx = Fixture::new().await;
    thread(&fx.pool, "top", None, "claude-h", Some(&fx.folder())).await;
    thread(
        &fx.pool,
        "child",
        Some("top"),
        "claude-h",
        Some(&fx.folder()),
    )
    .await;
    thread(&fx.pool, "hooked", None, "claude-h", Some(&fx.folder())).await;
    thread(&fx.pool, "custom", None, "custom-h", Some(&fx.folder())).await;
    let missing = fx.dir.0.join("deleted");
    thread(
        &fx.pool,
        "moved",
        None,
        "claude-h",
        Some(&missing.to_string_lossy()),
    )
    .await;
    let root = fx
        .dir
        .0
        .ancestors()
        .last()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    thread(&fx.pool, "rooted", None, "claude-h", Some(&root)).await;
    sqlx::query(
        "INSERT INTO inbound_webhooks (id, name, secret_ciphertext, provider, target_kind, target_id, created_at)
         VALUES ('wh', 'ci', x'00', 'generic', 'supervisor_thread', 'hooked', ?)",
    )
    .bind(NOW)
    .execute(&fx.pool)
    .await
    .unwrap();

    let code = |result: Result<Continued, PaneError>| result.unwrap_err().code;
    assert_eq!(code(fx.press("child").await), NOT_CONTINUABLE);
    assert_eq!(code(fx.press("hooked").await), NOT_CONTINUABLE);
    assert_eq!(code(fx.press("custom").await), AGENT_UNSUPPORTED);
    assert_eq!(code(fx.press("moved").await), FOLDER_GONE);
    assert_eq!(code(fx.press("rooted").await), FOLDER_UNSHOWABLE);
    assert_eq!(code(fx.press("nope").await), THREAD_NOT_FOUND);
    assert!(fx.host.state().launches.is_empty());

    let owned: Vec<(String, bool)> = sqlx::query_as(&format!(
        "SELECT t.thread_id, {} FROM supervisor_chat_threads t ORDER BY t.thread_id",
        owner_thread_sql("t")
    ))
    .fetch_all(&fx.pool)
    .await
    .unwrap();
    let owned: Vec<&str> = owned
        .iter()
        .filter(|(_, own)| *own)
        .map(|(id, _)| id.as_str())
        .collect();
    assert_eq!(owned, ["custom", "moved", "rooted", "top"]);
}

#[tokio::test]
async fn a_thread_on_the_core_continues_in_the_supervisors_agent_in_home() {
    let fx = Fixture::new().await;
    let core: String = sqlx::query_scalar("SELECT id FROM supervisor_harnesses WHERE kind = 'mhc'")
        .fetch_one(&fx.pool)
        .await
        .unwrap();
    thread(&fx.pool, "t1", None, &core, None).await;

    let continued = fx.press("t1").await.unwrap();

    assert_eq!(
        (continued.agent.as_str(), continued.cwd.as_str()),
        (DEFAULT_AGENT, fx.folder().as_str())
    );
    assert!(fx.host.state().launches[0].model.is_none());
}
