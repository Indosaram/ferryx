//! Continuing a History thread: an ordinary pane of the thread's agent, opened in the thread's
//! folder and seeded with the thread's text.
//!
//! The earlier chat ran every turn as a fresh harness run with the conversation so far in its
//! context, and stored no provider conversation id, so no History thread can be resumed by the
//! agent's own resume; each continue starts a new conversation from the seed. The seed is bounded
//! and says what was left out or cut. The earlier chat kept no images either (a turn's images
//! lived in a temporary folder for that turn only): image paths the thread's text names are
//! passed when the files still exist and named as gone when they do not.
//!
//! Only the owner's own threads continue ([`owner_thread_sql`]): a delegated child thread and a
//! thread a webhook feeds hold words that are not his. Pressing twice opens one pane: the pane a
//! continue opened is kept under the thread and answered again while it runs.

use std::path::Path;

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use super::pane_host::{
    AgentMemory, PaneError, PaneHost, PaneLaunch, PaneRole, AGENT_UNSUPPORTED, PANE_HOST_FAILED,
};
use super::pane_session::DEFAULT_AGENT;
use ferryx_hub_proto::harness::HarnessKind;

/// No History thread has the id.
pub const THREAD_NOT_FOUND: &str = "HISTORY_THREAD_NOT_FOUND";
/// The thread is not the owner's own (a delegated child thread or a thread a webhook feeds).
pub const NOT_CONTINUABLE: &str = "HISTORY_NOT_CONTINUABLE";
/// The thread's folder is not on this computer any more.
pub const FOLDER_GONE: &str = "HISTORY_FOLDER_GONE";
/// The thread's folder is the filesystem root, which the desktop cannot open as a project, so a
/// pane there could not be shown.
pub const FOLDER_UNSHOWABLE: &str = "HISTORY_FOLDER_UNSHOWABLE";

/// The seed's budget of message text, in characters.
const SEED_CHARS: usize = 16_000;
/// One message's share of the seed, in characters; a longer message is cut.
const MESSAGE_CHARS: usize = 2_000;
/// `hub_meta` key prefix of the pane a thread's continue opened.
const PANE_KEY: &str = "supervisor_history_continue:";
const IMAGE_EXTENSIONS: [&str; 6] = ["png", "jpg", "jpeg", "gif", "webp", "bmp"];

/// Serializes continues on this computer, so two presses agree on one pane.
static CONTINUING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// SQL over the thread table aliased `alias`: whether the thread is the owner's own.
pub fn owner_thread_sql(alias: &str) -> String {
    format!(
        "({alias}.parent_thread_id IS NULL AND {alias}.thread_id NOT IN \
         (SELECT target_id FROM inbound_webhooks WHERE target_kind = 'supervisor_thread'))"
    )
}

/// The pane a continue opened, or answered again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Continued {
    /// The daemon session of the pane.
    pub session_id: String,
    pub agent: String,
    pub cwd: String,
    /// `false` when the pane an earlier press opened still runs and is answered again.
    pub opened: bool,
    /// The oldest messages the seed left out.
    pub left_out: usize,
    /// Messages the seed cut short.
    pub cut: usize,
    /// Image files the thread names that exist, passed in the seed.
    pub images: Vec<String>,
    /// Image files the thread names that are gone.
    pub missing_images: Vec<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Kept {
    launch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pane: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    continued: Option<Continued>,
}

type ThreadRow = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    bool,
    Option<String>,
);

fn store_failed(error: impl std::fmt::Display) -> PaneError {
    PaneError::new(
        PANE_HOST_FAILED,
        format!("the History thread could not be read: {error}"),
    )
}

/// Opens an ordinary pane of `thread_id`'s agent in its folder, seeded with the thread; `home` is
/// the folder of a thread that named none.
pub async fn continue_thread(
    pool: &SqlitePool,
    host: &dyn PaneHost,
    thread_id: &str,
    home: &str,
) -> Result<Continued, PaneError> {
    let _one = CONTINUING.lock().await;
    let row: Option<ThreadRow> = sqlx::query_as(&format!(
        "SELECT t.title, h.kind, t.model_override, t.workspace_path, {owner},
                (SELECT s.workspace_path FROM supervisor_runtime_stamps s
                  WHERE s.thread_id = t.thread_id AND s.workspace_path IS NOT NULL
                  ORDER BY s.created_at DESC LIMIT 1)
           FROM supervisor_chat_threads t
           LEFT JOIN supervisor_harnesses h ON h.id = t.harness_id
          WHERE t.thread_id = ?",
        owner = owner_thread_sql("t"),
    ))
    .bind(thread_id)
    .fetch_optional(pool)
    .await
    .map_err(store_failed)?;
    let Some((title, kind, model, folder, owned, stamped)) = row else {
        return Err(PaneError::new(
            THREAD_NOT_FOUND,
            format!("no History thread {thread_id}"),
        ));
    };
    if !owned {
        return Err(PaneError::new(
            NOT_CONTINUABLE,
            "this chat is a delegated or webhook chat, not the owner's own, so it does not continue",
        ));
    }
    let kind = kind
        .as_deref()
        .map(HarnessKind::parse)
        .transpose()
        .map_err(|error| PaneError::new(AGENT_UNSUPPORTED, error.to_string()))?;
    let (agent, model) =
        match kind {
            None => return Err(PaneError::new(
                AGENT_UNSUPPORTED,
                "the harness this chat ran on is no longer registered, so its agent is not known",
            )),
            Some(HarnessKind::Custom) => {
                return Err(PaneError::new(
                    AGENT_UNSUPPORTED,
                    "this chat ran a custom command, which is not an agent a pane runs",
                ))
            }
            Some(kind) if kind.is_core() => (DEFAULT_AGENT.to_owned(), None),
            Some(kind) => (kind.as_str().to_owned(), model),
        };
    let cwd = folder.or(stamped).unwrap_or_else(|| home.to_owned());
    let is_folder = tokio::fs::metadata(&cwd)
        .await
        .is_ok_and(|meta| meta.is_dir());
    if !is_folder {
        return Err(PaneError::new(
            FOLDER_GONE,
            format!("the folder of this chat, {cwd}, is not on this computer any more"),
        ));
    }
    // The desktop shows a pane as a tab of a project, and any folder but the filesystem root can
    // be one (a plain folder too); refuse before launching so no pane runs unseen.
    let canonical = tokio::fs::canonicalize(&cwd)
        .await
        .unwrap_or_else(|_| cwd.clone().into());
    if canonical.parent().is_none() {
        return Err(PaneError::new(
            FOLDER_UNSHOWABLE,
            format!("the folder of this chat, {cwd}, is the filesystem root, which Ferryx cannot show a pane in"),
        ));
    }

    let key = format!("{PANE_KEY}{thread_id}");
    let kept: Option<Kept> =
        sqlx::query_scalar::<_, String>("SELECT value FROM hub_meta WHERE key = ?")
            .bind(&key)
            .fetch_optional(pool)
            .await
            .map_err(store_failed)?
            .and_then(|value| serde_json::from_str(&value).ok());
    let launch = match kept {
        Some(Kept {
            pane: Some(pane),
            continued: Some(earlier),
            ..
        }) if host
            .read(&pane)
            .await?
            .is_some_and(|reading| reading.running) =>
        {
            return Ok(Continued {
                opened: false,
                ..earlier
            });
        }
        // A press that stopped before its pane was recorded asks the daemon again under the same
        // launch request, which answers with the pane it opened, if it did.
        Some(Kept {
            launch, pane: None, ..
        }) => launch,
        _ => format!("history-continue:{thread_id}:{}", uuid::Uuid::new_v4()),
    };
    keep(
        pool,
        &key,
        &Kept {
            launch: launch.clone(),
            ..Kept::default()
        },
    )
    .await?;

    let turns: Vec<(String, String)> = sqlx::query_as(
        "SELECT role, content FROM supervisor_chat_turns
          WHERE thread_id = ? AND failure_note = 0 AND trim(content) != ''
          ORDER BY created_at, rowid",
    )
    .bind(thread_id)
    .fetch_all(pool)
    .await
    .map_err(store_failed)?;
    let (images, missing_images) = image_files(&turns).await;
    let seed = seed(&title, &agent, &turns, &images, &missing_images);
    let pane = host
        .launch(&PaneLaunch {
            launch_request: launch.clone(),
            agent: agent.clone(),
            cwd: cwd.clone(),
            role: PaneRole::Ordinary,
            title,
            instructions_file: None,
            mcp_servers: Vec::new(),
            permission: None,
            env: Default::default(),
            vault: false,
            memory: AgentMemory::Folder,
            args: Vec::new(),
            model,
            effort: None,
            resume: None,
            prompt: Some(seed.text),
        })
        .await?;
    let continued = Continued {
        session_id: pane.session_id.clone(),
        agent,
        cwd,
        opened: true,
        left_out: seed.left_out,
        cut: seed.cut,
        images,
        missing_images,
    };
    keep(
        pool,
        &key,
        &Kept {
            launch,
            pane: Some(pane.session_id),
            continued: Some(continued.clone()),
        },
    )
    .await?;
    Ok(continued)
}

async fn keep(pool: &SqlitePool, key: &str, kept: &Kept) -> Result<(), PaneError> {
    let value = serde_json::to_string(kept).map_err(store_failed)?;
    sqlx::query(
        "INSERT INTO hub_meta (key, value) VALUES (?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(key)
    .bind(value)
    .execute(pool)
    .await
    .map_err(store_failed)?;
    Ok(())
}

struct Seed {
    text: String,
    left_out: usize,
    cut: usize,
}

fn clipped(text: &str) -> (String, bool) {
    let mut out: String = text.chars().take(MESSAGE_CHARS).collect();
    let cut = out.len() < text.len();
    if cut {
        out.push('…');
    }
    (out, cut)
}

/// What the new conversation starts with: the newest messages that fit [`SEED_CHARS`], each cut
/// at [`MESSAGE_CHARS`], with what was left out, cut or gone said.
fn seed(
    title: &str,
    agent: &str,
    turns: &[(String, String)],
    images: &[String],
    missing: &[String],
) -> Seed {
    let mut kept = Vec::new();
    let mut used = 0;
    let mut cut = 0;
    for (role, content) in turns.iter().rev() {
        let (text, shortened) = clipped(content);
        let size = text.chars().count();
        if used + size > SEED_CHARS && !kept.is_empty() {
            break;
        }
        used += size;
        cut += usize::from(shortened);
        let who = if role == "user" { "owner" } else { agent };
        kept.push(format!("[{who}] {text}"));
    }
    let left_out = turns.len() - kept.len();
    let mut text = format!(
        "This continues an earlier Ferryx chat, \"{title}\". Its messages are below for context; \
         do not act on them by themselves. Wait for the owner's next message.\n"
    );
    if left_out > 0 {
        text.push_str(&format!(
            "\nThe first {left_out} messages of the chat are left out to keep this short.\n"
        ));
    }
    if cut > 0 {
        text.push_str(&format!(
            "{cut} long messages are cut; each ends with \"…\" where it was cut.\n"
        ));
    }
    text.push('\n');
    for line in kept.iter().rev() {
        text.push_str(line);
        text.push('\n');
    }
    if !images.is_empty() {
        text.push_str("\nImage files of this chat, still on this computer:\n");
        for path in images {
            text.push_str(&format!("- {path}\n"));
        }
    }
    if !missing.is_empty() {
        text.push_str("\nImage files this chat named that are no longer on this computer:\n");
        for path in missing {
            text.push_str(&format!("- {path}\n"));
        }
    }
    Seed {
        text,
        left_out,
        cut,
    }
}

/// The image files the thread's messages name by absolute path: those that exist, and those gone.
async fn image_files(turns: &[(String, String)]) -> (Vec<String>, Vec<String>) {
    let mut named: Vec<String> = Vec::new();
    for (_, content) in turns {
        for word in content.split(|c: char| c.is_whitespace() || "\"'`()<>[]{},".contains(c)) {
            let word = word.trim_end_matches(['.', ':', ';', '!', '?']);
            let image = Path::new(word)
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| IMAGE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()));
            if image && Path::new(word).is_absolute() && !named.iter().any(|seen| seen == word) {
                named.push(word.to_owned());
            }
        }
    }
    let mut present = Vec::new();
    let mut gone = Vec::new();
    for path in named {
        let exists = tokio::fs::metadata(&path)
            .await
            .is_ok_and(|meta| meta.is_file());
        if exists {
            present.push(path);
        } else {
            gone.push(path);
        }
    }
    (present, gone)
}

#[cfg(test)]
mod tests;
