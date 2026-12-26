//! The owner's agent memory (`~/.omo/memory`) as an owner-memory source. Only Markdown files
//! under `agents/*/repo` are read, never written; `.git`, `transient-runs` and `runtime`
//! directories and symlinks are skipped. Two classes:
//!
//! - core memory (`system/**/*.md`, `people/**/card.md`, `people/**/observations.md`) is
//!   mirrored paragraph by paragraph into the hub's owner memory
//!   ([`owner_memory::mirror_agent_memory`]): frontmatter, heading-only and credential-shaped
//!   paragraphs dropped, identical paragraphs of several agents stored once. It is already
//!   distilled memory, so no engine call is ever made for it, and a pass whose files did not
//!   change writes nothing. (Until 2026-12-10 every paragraph was one owner-ingest engine turn:
//!   up to 200 an hour, thousands of failed calls a day.)
//! - notes and reference files (`notes/**`, `reference/**`) are never sent to the engine: they
//!   are indexed for retrieval ([`ferryx_hub::supervisor::reference_docs`]).
//!
//! A pass runs at start and hourly while the generation runs, only when an owner exists. The mirror runs when the owner turned memory import on; the same pass
//! then lets the owner-memory digest learn the queued owner messages when one is due
//! ([`owner_memory::digest_if_due`]: nothing queued or not due makes no engine call).
use std::path::{Path, PathBuf};
use std::time::Duration;

use ferryx_hub::supervisor::memory_import::{self, ImportReport};
use ferryx_hub::supervisor::owner_memory::{self, MemoryKind, MirrorFile, MirrorReport};
use ferryx_hub::supervisor::reference_docs::{self, IndexReport, ReferenceDoc};
use ferryx_hub::supervisor::SupervisorError;
use ferryx_hub::supervisor_home::SupervisorId;
use serde_json::json;

/// Leading body bytes a reference doc's keywords are drawn from.
const INDEX_BODY_BYTES: usize = 2 * 1024;

/// Directory names never entered.
const SKIPPED_DIRS: [&str; 3] = [".git", "transient-runs", "runtime"];

/// Time between passes.
const PASS_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Most characters of one stored memory; longer text is stored as several.
const MAX_PARAGRAPH_CHARS: usize = owner_memory::MAX_TEXT_CHARS;

/// What a line of the seeded memory templates holds where a date belongs.
const TEMPLATE_DATE: &str = "[YYYY-MM-DD]";

/// What one scan of the memory tree found.
#[derive(Debug, Default)]
struct Scan {
    files: Vec<MirrorFile>,
    docs: Vec<ReferenceDoc>,
    /// Paragraphs of the reference files, for the one-time engine import.
    notes: Vec<MirrorFile>,
    /// Core files read, before identical contents were merged.
    core_files: usize,
}

/// What one pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct OmoMemoryReport {
    pub mirror: MirrorReport,
    pub index: IndexReport,
}

/// Where a file under `agents/<agent>/repo` belongs, by its path relative to the repo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Core,
    Reference,
}

fn class_of(relative: &Path) -> Option<Class> {
    if relative.extension().and_then(|ext| ext.to_str()) != Some("md") {
        return None;
    }
    let first = relative.components().next()?.as_os_str().to_str()?;
    let name = relative.file_name()?.to_str()?;
    match first {
        "system" => Some(Class::Core),
        "people" if name == "card.md" || name == "observations.md" => Some(Class::Core),
        "notes" | "reference" => Some(Class::Reference),
        _ => None,
    }
}

/// Every regular `.md` file under `dir`, depth first in name order, skipping [`SKIPPED_DIRS`]
/// and symlinks (a link could lead outside the repo).
fn markdown_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            let name = entry.file_name();
            if !SKIPPED_DIRS.iter().any(|skip| name.to_str() == Some(*skip)) {
                markdown_files(&path, out);
            }
        } else if kind.is_file() && path.extension().and_then(|ext| ext.to_str()) == Some("md") {
            out.push(path);
        }
    }
}

fn read_text(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// `(frontmatter, body)`: the leading `---` block, when the text opens with one.
fn split_frontmatter(text: &str) -> (Option<&str>, &str) {
    let Some(rest) = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))
    else {
        return (None, text);
    };
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end() == "---" {
            return (Some(&rest[..offset]), &rest[offset + line.len()..]);
        }
        offset += line.len();
    }
    (None, text)
}

fn description(frontmatter: Option<&str>) -> String {
    frontmatter
        .into_iter()
        .flat_map(str::lines)
        .find_map(|line| line.strip_prefix("description:"))
        .map(|value| {
            value
                .trim()
                .trim_matches(|c| c == '"' || c == '\'')
                .to_owned()
        })
        .unwrap_or_default()
}

/// `text` without the lines that look like a credential.
fn without_secret_lines(text: &str) -> String {
    text.lines()
        .filter(|line| !memory_import::looks_like_secret(line))
        .collect::<Vec<_>>()
        .join("\n")
}

fn head(text: &str, max_bytes: usize) -> &str {
    let mut end = text.len().min(max_bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// The memories a file's body holds: one per top-level list item, one per other paragraph
/// ([`memory_import::owner_turn_text`]: no wrappers, no credential-shaped text). A bare heading
/// and a line of an unfilled template are not memories. Nothing is cut: a memory longer than one
/// row holds becomes several.
fn core_paragraphs(body: &str) -> Vec<String> {
    let mut items: Vec<String> = Vec::new();
    for paragraph in super::seed::paragraphs(body, usize::MAX) {
        let mut open = false;
        for line in paragraph.text.lines() {
            let starts_item = line.starts_with("- ") || line.starts_with("* ");
            match items.last_mut().filter(|_| open && !starts_item) {
                Some(item) => {
                    item.push('\n');
                    item.push_str(line);
                }
                None => items.push(line.to_owned()),
            }
            open = true;
        }
    }
    items
        .iter()
        .filter(|item| {
            !item.contains(TEMPLATE_DATE)
                && !item.lines().all(|line| line.trim_start().starts_with('#'))
        })
        .filter_map(|item| memory_import::owner_turn_text(item, usize::MAX))
        .flat_map(|item| rows_of(&item))
        .collect()
}

/// `text` in pieces of at most [`MAX_PARAGRAPH_CHARS`], broken between words where there are any.
fn rows_of(text: &str) -> Vec<String> {
    let mut rows = Vec::new();
    let mut rest = text;
    while let Some((limit, _)) = rest.char_indices().nth(MAX_PARAGRAPH_CHARS) {
        let end = rest[..limit]
            .rfind(char::is_whitespace)
            .filter(|end| *end > 0)
            .unwrap_or(limit);
        rows.push(rest[..end].to_owned());
        rest = rest[end..].trim_start();
    }
    if !rest.is_empty() {
        rows.push(rest.to_owned());
    }
    rows
}

/// Which agent memory directories one scan reads (plan `per-supervisor-lease` D17/D23).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OmoMemoryScope {
    /// The bot whose own memory identity repo is mirrored here.
    pub bot: SupervisorId,
    /// Project repos are mirrored only into the store of this machine's `memorySyncGroup`.
    pub include_projects: bool,
}

impl OmoMemoryScope {
    #[cfg(test)]
    pub(crate) fn for_group(bot: SupervisorId) -> Self {
        Self {
            bot,
            include_projects: true,
        }
    }

    pub(crate) fn for_bot(bot: SupervisorId, include_projects: bool) -> Self {
        Self {
            bot,
            include_projects,
        }
    }
}

/// Whether `agent_name` belongs to the reserved supervisor memory identity namespace
/// (`ferryx-supervisor` or `ferryx-supervisor-*`), so another bot's repo is never read as a
/// project repo.
fn is_supervisor_agent_dir(agent_name: &str) -> bool {
    let base = ferryx_hub::supervisor::MEMORY_NAME;
    agent_name == base
        || agent_name
            .strip_prefix(base)
            .is_some_and(|rest| rest.starts_with('-'))
}

/// Whether `agent_name` is `bot`'s own memory identity dir (bare or hash-suffixed as written by
/// omo and [`ferryx_hub::checkpoint::memory_agent_dir`]).
fn is_bot_own_agent_dir(agent_name: &str, bot: &SupervisorId) -> bool {
    let own_name = ferryx_hub::supervisor::memory_name_for(bot);
    let own_hashed = ferryx_hub::checkpoint::memory_agent_dir(Path::new(""), &own_name)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned());
    agent_name == own_name || own_hashed.as_deref() == Some(agent_name)
}

pub(super) fn scope_includes_agent(scope: &OmoMemoryScope, agent_name: &str) -> bool {
    if is_bot_own_agent_dir(agent_name, &scope.bot) {
        true
    } else if is_supervisor_agent_dir(agent_name) {
        false
    } else {
        scope.include_projects
    }
}

/// Reads `<home>/.omo/memory/agents/*/repo` filtered by `scope`: only `scope.bot`'s own memory
/// identity repo, plus project repos when `scope.include_projects` is true (D17/D23). Core files
/// are merged by content; the first path in name order keeps a shared content.
fn scan_for(home: &Path, scope: &OmoMemoryScope) -> Scan {
    let root = home.join(".omo").join("memory");
    // The stored reference is `/`-separated on every OS: it is an identifier shared by every
    // host's mirror and index, not a local path.
    fn memory_ref(agent: &str, relative: &Path) -> String {
        let mut shown = format!("agents/{agent}/repo");
        for part in relative.components() {
            shown.push('/');
            shown.push_str(&part.as_os_str().to_string_lossy());
        }
        shown
    }
    let mut scan = Scan::default();
    let Ok(agents) = std::fs::read_dir(root.join("agents")) else {
        return scan;
    };
    let mut agents: Vec<_> = agents.flatten().collect();
    agents.sort_by_key(|entry| entry.file_name());
    let mut seen = std::collections::HashSet::new();
    for agent in agents {
        let repo = agent.path().join("repo");
        let is_dir = agent.file_type().is_ok_and(|kind| kind.is_dir())
            && std::fs::symlink_metadata(&repo).is_ok_and(|meta| meta.is_dir());
        if !is_dir {
            continue;
        }
        let agent_name = agent.file_name().to_string_lossy().into_owned();
        if !scope_includes_agent(scope, &agent_name) {
            continue;
        }
        let mut files = Vec::new();
        markdown_files(&repo, &mut files);
        for path in files {
            let Ok(relative) = path.strip_prefix(&repo) else {
                continue;
            };
            let Some(class) = class_of(relative) else {
                continue;
            };
            let Some(text) = read_text(&path) else {
                continue;
            };
            let text = text.replace("\r\n", "\n");
            match class {
                Class::Core => {
                    scan.core_files += 1;
                    let sha = ferryx_hub::usage::sha256_hex(&text);
                    if !seen.insert(sha.clone()) {
                        continue;
                    }
                    let (_, body) = split_frontmatter(&text);
                    let paragraphs = core_paragraphs(body);
                    if paragraphs.is_empty() {
                        continue;
                    }
                    let first = relative
                        .components()
                        .next()
                        .and_then(|part| part.as_os_str().to_str());
                    let kind = if first == Some("people") {
                        MemoryKind::Person
                    } else {
                        MemoryKind::System
                    };
                    scan.files.push(MirrorFile {
                        path: memory_ref(&agent_name, relative),
                        kind,
                        paragraphs,
                    });
                }
                Class::Reference => {
                    let (frontmatter, body) = split_frontmatter(&text);
                    let description = without_secret_lines(&description(frontmatter));
                    let shown = memory_ref(&agent_name, relative);
                    let keyed = without_secret_lines(&format!(
                        "{shown}\n{description}\n{}",
                        head(body, INDEX_BODY_BYTES)
                    ));
                    let paragraphs = core_paragraphs(body);
                    if !paragraphs.is_empty() {
                        scan.notes.push(MirrorFile {
                            path: shown.clone(),
                            kind: MemoryKind::Fact,
                            paragraphs,
                        });
                    }
                    scan.docs.push(ReferenceDoc {
                        path: shown,
                        agent: agent_name.clone(),
                        description,
                        body_sha256: ferryx_hub::usage::sha256_hex(&text),
                        keywords: reference_docs::keywords(&keyed),
                    });
                }
            }
        }
    }
    scan
}

/// One pass for the `default` bot group (including project repos).
#[cfg(test)]
pub(crate) async fn seed_omo_memory(
    pool: &ferryx_hub::goals::SqlitePool,
    home: PathBuf,
) -> Result<OmoMemoryReport, SupervisorError> {
    seed_omo_memory_for(
        pool,
        home,
        OmoMemoryScope::for_group(SupervisorId::default()),
    )
    .await
}

/// One pass filtered by `scope`: indexes the reference files and mirrors the core files into
/// owner memory, with no engine call; the pass summary (mirror and index counts) is recorded in
/// `hub_meta`. Only counts are logged.
pub(crate) async fn seed_omo_memory_for(
    pool: &ferryx_hub::goals::SqlitePool,
    home: PathBuf,
    scope: OmoMemoryScope,
) -> Result<OmoMemoryReport, SupervisorError> {
    let started_at = ferryx_hub::storage::now_rfc3339();
    let scan_scope = scope.clone();
    let scan = ferryx_foundation::blocking::run_blocking(move || Ok(scan_for(&home, &scan_scope)))
        .await
        .map_err(|error| {
            tracing::warn!(%error, "reading the agent memory failed");
            SupervisorError::Invalid(format!("reading the agent memory failed: {error}"))
        })?;
    let index = reference_docs::index_reference_docs(pool, &scan.docs).await?;
    let distinct = scan.files.len();
    let mirror = owner_memory::mirror_agent_memory(pool, &scan.files).await?;
    let extra = json!({
        "coreFiles": scan.core_files,
        "distinctCoreFiles": distinct,
        "referenceDocs": scan.docs.len(),
        "indexed": index,
        "mirror": mirror,
    });
    memory_import::record_pass(
        pool,
        memory_import::OMO_MEMORY_PASS_KEY,
        memory_import::OMO_MEMORY_CAUSE,
        &started_at,
        &ImportReport::default(),
        extra,
    )
    .await?;
    tracing::info!(
        core_files = scan.core_files,
        distinct,
        added = mirror.added,
        removed = mirror.removed,
        unchanged = mirror.unchanged,
        indexed = index.indexed,
        "agent memory pass"
    );
    Ok(OmoMemoryReport { mirror, index })
}

async fn resolve_scope(
    home: PathBuf,
    launched: &ferryx_hub::supervisor_home::SupervisorId,
) -> Option<OmoMemoryScope> {
    let settings = ferryx_foundation::blocking::run_blocking(move || {
        Ok(ferryx_hub::supervisor_home::load_supervisors_in(&home))
    })
    .await;
    match settings {
        Ok(Ok(settings)) => {
            let bot = settings.hosts(launched).then(|| launched.clone())?;
            let include_projects = settings
                .effective_memory_sync_group()
                .is_some_and(|g| g == &bot);
            Some(OmoMemoryScope::for_bot(bot, include_projects))
        }
        Ok(Err(error)) => {
            tracing::warn!(%error, "supervisors.json cannot be used; skipping agent memory pass");
            None
        }
        Err(error) => {
            tracing::warn!(%error, "supervisors.json was not read; skipping agent memory pass");
            None
        }
    }
}

/// Runs a pass when an owner exists: the one-time import of the retired engine's memory, the
/// agent-memory mirror when memory import is on, then the owner-memory digest when one is due.
pub(crate) async fn pass_if_wanted(
    pool: &ferryx_hub::goals::SqlitePool,
    home: PathBuf,
    launched: &ferryx_hub::supervisor_home::SupervisorId,
) {
    let Some(scope) = resolve_scope(home.clone(), launched).await else {
        return;
    };
    let status = match ferryx_hub::supervisor::setup::setup_status(pool, Default::default()).await {
        Ok(status) => status,
        Err(error) => {
            tracing::warn!(
                code = error.code(),
                "setup status was not read for the agent memory pass"
            );
            return;
        }
    };
    if status.owner.is_none() {
        return;
    }
    match import_engine_memory(pool, home.clone(), scope.bot.clone()).await {
        Ok(Some(rows)) => tracing::info!(rows, "the retired engine's memory was imported"),
        Ok(None) => {}
        Err(error) => tracing::warn!(code = error.code(), "engine memory import failed"),
    }
    if status.memory_import.enabled {
        match seed_omo_memory_for(pool, home, scope).await {
            Ok(report) => tracing::debug!(
                added = report.mirror.added,
                unchanged = report.mirror.unchanged,
                indexed = report.index.indexed,
                "agent memory pass finished"
            ),
            Err(error) => tracing::warn!(code = error.code(), "agent memory pass failed"),
        }
    }
    // Without a core the queued messages wait; an attempt would only spend the day's turns.
    if ferryx_hub::supervisor::core_agent::installed().is_none() {
        return;
    }
    let memory = ferryx_hub::supervisor::memory::HubMemory::new(pool.clone());
    match owner_memory::digest_now(pool, &memory).await {
        Ok(report) if report.ran => tracing::info!(
            items = report.items,
            stored = report.stored,
            error = ?report.error,
            "owner-memory digest"
        ),
        Ok(_) => {}
        Err(error) => tracing::warn!(code = error.code(), "owner-memory digest failed"),
    }
}

/// Takes over what the retired engine kept in its own memory identity, once. Its files are only
/// read.
async fn import_engine_memory(
    pool: &ferryx_hub::goals::SqlitePool,
    home: PathBuf,
    bot: SupervisorId,
) -> Result<Option<usize>, SupervisorError> {
    let scope = OmoMemoryScope::for_bot(bot, false);
    let scan = ferryx_foundation::blocking::run_blocking(move || Ok(scan_for(&home, &scope)))
        .await
        .map_err(|error| {
            SupervisorError::Invalid(format!("reading the engine memory failed: {error}"))
        })?;
    let mut files = scan.files;
    files.extend(scan.notes);
    owner_memory::import_engine_memory(pool, &files).await
}

/// Runs `pass` now and every [`PASS_INTERVAL`] after it, until the generation ends the task.
pub(crate) async fn hourly<F, Fut>(mut pass: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut due = tokio::time::interval(PASS_INTERVAL);
    due.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        due.tick().await;
        pass().await;
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn the_pass_scope_is_the_launched_non_default_bot_or_nothing() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".ferryx")).unwrap();
        std::fs::write(
            ferryx_hub::supervisor_home::supervisors_file_in(home.path()),
            r#"{"hostedBot":"alpha"}"#,
        )
        .unwrap();
        let alpha = ferryx_hub::supervisor_home::SupervisorId::parse("alpha").unwrap();
        let beta = ferryx_hub::supervisor_home::SupervisorId::parse("beta").unwrap();

        let scope = super::resolve_scope(home.path().to_path_buf(), &alpha).await;
        assert_eq!(scope.map(|scope| scope.bot), Some(alpha));
        assert!(super::resolve_scope(home.path().to_path_buf(), &beta)
            .await
            .is_none());
    }

    use super::*;

    /// The owner-memory rows: `(kind, text, source_ref)`, by text.
    async fn rows(pool: &ferryx_hub::goals::SqlitePool) -> Vec<(String, String, String)> {
        owner_memory::list(pool, 10_000).await.unwrap()
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    async fn store() -> ferryx_hub::goals::SqlitePool {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        ferryx_hub::supervisor::provision_identity(&pool, "local:tester")
            .await
            .unwrap();
        pool
    }

    /// A memory tree in a temp home, never the real one.
    fn tree() -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        let memory = home.path().join(".omo").join("memory");
        let a = memory.join("agents").join("alpha").join("repo");
        let b = memory.join("agents").join("beta").join("repo");
        write(
            &a.join("system").join("human.md"),
            "---\ndescription: Person - Human\n---\nPrefer small focused commits.\n\nOPENAI_API_KEY=sk-test-0123456789abcdef\n",
        );
        // The same content under another agent is sent once.
        write(
            &b.join("system").join("human.md"),
            "---\ndescription: Person - Human\n---\nPrefer small focused commits.\n\nOPENAI_API_KEY=sk-test-0123456789abcdef\n",
        );
        write(
            &a.join("system").join("human").join("preferences.md"),
            "Answer in Korean when I write Korean.\n",
        );
        write(
            &a.join("people").join("kim").join("card.md"),
            "Kim reviews the mobile builds.\n",
        );
        write(
            &a.join("people").join("kim").join("misc.md"),
            "never read: not a card or observations\n",
        );
        write(&a.join("skills").join("x.md"), "never read: skills\n");
        write(
            &a.join("notes").join("ferryx").join("build-host.md"),
            "---\ndescription: Ferryx builds run on maho-mac\n---\ncargo test only on maho-mac.\nGITHUB_TOKEN=ghp_abcdefghijklmnop\n",
        );
        write(
            &b.join("reference").join("cooking.md"),
            "---\ndescription: Recipes\n---\npasta\n",
        );
        write(
            &a.join(".git").join("notes").join("x.md"),
            "never read: git\n",
        );
        write(
            &a.join("transient-runs").join("system").join("t.md"),
            "never read: transient\n",
        );
        write(
            &a.join("runtime").join("system").join("r.md"),
            "never read: runtime\n",
        );
        // Outside agents/*/repo.
        write(
            &memory.join("reference").join("root.md"),
            "never read: outside agents\n",
        );
        write(
            &memory
                .join("agents")
                .join("alpha")
                .join("system")
                .join("x.md"),
            "never read: outside repo\n",
        );
        home
    }

    #[tokio::test]
    async fn core_memory_is_mirrored_without_an_engine_call_and_notes_are_only_indexed() {
        let home = tree();
        let pool = store().await;
        let first = seed_omo_memory(&pool, home.path().to_path_buf())
            .await
            .unwrap();
        assert_eq!(
            (
                first.mirror.files,
                first.mirror.added,
                first.mirror.unchanged
            ),
            (3, 3, false),
            "{first:?}"
        );
        assert_eq!(
            first.index,
            IndexReport {
                indexed: 2,
                unchanged: 0
            }
        );
        assert_eq!(
            rows(&pool).await,
            [
                (
                    "system".to_owned(),
                    "Answer in Korean when I write Korean.".to_owned(),
                    "agents/alpha/repo/system/human/preferences.md".to_owned()
                ),
                (
                    "person".to_owned(),
                    "Kim reviews the mobile builds.".to_owned(),
                    "agents/alpha/repo/people/kim/card.md".to_owned()
                ),
                (
                    "system".to_owned(),
                    "Prefer small focused commits.".to_owned(),
                    "agents/alpha/repo/system/human.md".to_owned()
                ),
            ]
        );
        let stored = format!("{:?}", rows(&pool).await);
        for unwanted in [
            "never read",
            "sk-test",
            "ghp_",
            "description:",
            "maho-mac",
            "pasta",
        ] {
            assert!(
                !stored.contains(unwanted),
                "{unwanted} was stored: {stored}"
            );
        }
        // The mirror queues nothing for an engine turn (and makes none: `engineCalls` below).
        assert!(ferryx_hub::supervisor::memory::queued_owner_text(&pool)
            .await
            .unwrap()
            .is_empty());

        let hits = reference_docs::search_reference(&pool, "maho-mac build", 5)
            .await
            .unwrap();
        assert_eq!(hits[0].path, "agents/alpha/repo/notes/ferryx/build-host.md");
        assert_eq!(hits[0].description, "Ferryx builds run on maho-mac");
        assert!(
            reference_docs::search_reference(&pool, "ghp_abcdefghijklmnop", 5)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(reference_docs::search_reference(&pool, "never", 5)
            .await
            .unwrap()
            .is_empty());

        // Unchanged: nothing is rewritten.
        let again = seed_omo_memory(&pool, home.path().to_path_buf())
            .await
            .unwrap();
        assert!(again.mirror.unchanged, "{again:?}");
        assert_eq!(
            again.index,
            IndexReport {
                indexed: 0,
                unchanged: 2
            }
        );

        // A changed card adds its new paragraph; a changed note is re-indexed.
        let repo = home.path().join(".omo/memory/agents/alpha/repo");
        write(
            &repo.join("people/kim/card.md"),
            "# Kim\n\nKim reviews the mobile builds.\n\nKim prefers Slack threads.\n",
        );
        write(
            &repo.join("notes/ferryx/build-host.md"),
            "---\ndescription: Builds\n---\nmaho-mac only\n",
        );
        let changed = seed_omo_memory(&pool, home.path().to_path_buf())
            .await
            .unwrap();
        assert_eq!(
            (changed.mirror.added, changed.mirror.removed),
            (1, 0),
            "{changed:?}"
        );
        assert_eq!(
            changed.index,
            IndexReport {
                indexed: 1,
                unchanged: 1
            }
        );
        let texts: Vec<String> = rows(&pool)
            .await
            .into_iter()
            .map(|(_, text, _)| text)
            .collect();
        assert!(
            texts.contains(&"Kim prefers Slack threads.".to_owned()),
            "{texts:?}"
        );
        assert!(
            !texts.contains(&"# Kim".to_owned()),
            "a heading alone is not memory: {texts:?}"
        );

        // The agent-memory pass never counts as the session seed having run.
        assert_eq!(
            memory_import::import_totals(&pool).await.unwrap().last_at,
            None
        );

        let pass = memory_import::last_pass(&pool, memory_import::OMO_MEMORY_PASS_KEY)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pass["mirror"]["added"], 1);
        assert_eq!(pass["engineCalls"], 0);
        assert_eq!(pass["coreFiles"], 4);
        assert_eq!(pass["distinctCoreFiles"], 3);
    }

    #[test]
    fn frontmatter_is_split_off() {
        let (frontmatter, body) =
            split_frontmatter("---\ndescription: \"Explicit facts\"\nkind: x\n---\nbody\n");
        assert_eq!(description(frontmatter), "Explicit facts");
        assert_eq!(body, "body\n");
        assert_eq!(
            split_frontmatter("no frontmatter\n"),
            (None, "no frontmatter\n")
        );
        assert_eq!(
            split_frontmatter("---\nunterminated\n"),
            (None, "---\nunterminated\n")
        );
    }

    #[tokio::test]
    async fn the_engine_memory_is_imported_once_and_its_files_stay() {
        let home = tempfile::tempdir().unwrap();
        let agents = home.path().join(".omo").join("memory").join("agents");
        let bot = SupervisorId::default();
        let repo = ferryx_hub::checkpoint::memory_agent_dir(
            &agents,
            &ferryx_hub::supervisor::memory_name_for(&bot),
        )
        .join("repo");
        // A year of facts is one long list; every item of it is kept.
        let facts: Vec<String> = (0..2000)
            .map(|n| format!("- [2026-11-01] fact number {n} about the build hosts"))
            .collect();
        let long = format!("- {}", "word ".repeat(1000));
        let human = &format!(
            "---\ndescription: Owner\n---\n# Owner\n\nKim reviews the mobile builds.\n\n\
             - [YYYY-MM-DD] <what you observed>\n{}\n{long}\n",
            facts.join("\n")
        );
        write(&repo.join("system/human.md"), human);
        write(
            &repo.join("notes/build-host.md"),
            "---\ndescription: Builds\n---\nmaho-mac only\n",
        );
        let pool = store().await;

        let first = import_engine_memory(&pool, home.path().to_path_buf(), bot.clone())
            .await
            .unwrap();
        let again = import_engine_memory(&pool, home.path().to_path_buf(), bot)
            .await
            .unwrap();
        // A later mirror pass with no files never removes what was imported.
        owner_memory::mirror_agent_memory(&pool, &[]).await.unwrap();

        let stored: Vec<String> = rows(&pool)
            .await
            .into_iter()
            .map(|(_, text, _)| text)
            .collect();
        assert!(facts.iter().all(|fact| stored.contains(fact)));
        let words: usize = stored.iter().map(|text| text.matches("word").count()).sum();
        assert_eq!(words, 1000);
        assert!(!stored.iter().any(|text| text.contains("YYYY")));
        assert_eq!((first, again), (Some(stored.len()), None));
        assert_eq!(
            std::fs::read_to_string(repo.join("system/human.md")).unwrap(),
            *human
        );
    }

    #[tokio::test]
    async fn scan_scopes_own_bot_identity_and_group_projects_without_other_bots() {
        let home = tempfile::tempdir().unwrap();
        let agents = home.path().join(".omo").join("memory").join("agents");
        let default_bot = SupervisorId::default();
        let work_bot = SupervisorId::parse("work").unwrap();
        let home_bot = SupervisorId::parse("home").unwrap();

        let dir_for = |bot: &SupervisorId| {
            let name = ferryx_hub::supervisor::memory_name_for(bot);
            ferryx_hub::checkpoint::memory_agent_dir(&agents, &name)
        };
        write(
            &dir_for(&default_bot).join("repo/system/human.md"),
            "default identity fact\n",
        );
        write(
            &dir_for(&work_bot).join("repo/system/human.md"),
            "work identity fact\n",
        );
        write(
            &dir_for(&home_bot).join("repo/system/human.md"),
            "home identity fact\n",
        );
        write(
            &agents.join("ferryx-f3088a01/repo/system/human.md"),
            "shared project fact\n",
        );
        write(
            &agents.join("ferryx-f3088a01/repo/notes/proj.md"),
            "---\ndescription: Project note\n---\nproject detail\n",
        );

        let work_pool = store().await;
        let report = seed_omo_memory_for(
            &work_pool,
            home.path().to_path_buf(),
            OmoMemoryScope::for_group(work_bot.clone()),
        )
        .await
        .unwrap();
        let work_rows = rows(&work_pool).await;
        let work_texts: Vec<String> = work_rows.into_iter().map(|(_, t, _)| t).collect();
        assert!(
            work_texts.contains(&"work identity fact".to_owned()),
            "{work_texts:?}"
        );
        assert!(
            work_texts.contains(&"shared project fact".to_owned()),
            "{work_texts:?}"
        );
        assert!(
            !work_texts.contains(&"default identity fact".to_owned()),
            "{work_texts:?}"
        );
        assert!(
            !work_texts.contains(&"home identity fact".to_owned()),
            "{work_texts:?}"
        );
        assert_eq!(report.index.indexed, 1);

        let work_only_pool = store().await;
        let work_only_report = seed_omo_memory_for(
            &work_only_pool,
            home.path().to_path_buf(),
            OmoMemoryScope::for_bot(work_bot.clone(), false),
        )
        .await
        .unwrap();
        let work_only_texts: Vec<String> = rows(&work_only_pool)
            .await
            .into_iter()
            .map(|(_, t, _)| t)
            .collect();
        assert_eq!(work_only_texts, ["work identity fact"]);
        assert_eq!(work_only_report.index.indexed, 0);

        let default_pool = store().await;
        seed_omo_memory_for(
            &default_pool,
            home.path().to_path_buf(),
            OmoMemoryScope::for_group(default_bot.clone()),
        )
        .await
        .unwrap();
        let default_texts: Vec<String> = rows(&default_pool)
            .await
            .into_iter()
            .map(|(_, t, _)| t)
            .collect();
        assert!(
            default_texts.contains(&"default identity fact".to_owned()),
            "{default_texts:?}"
        );
        assert!(
            default_texts.contains(&"shared project fact".to_owned()),
            "{default_texts:?}"
        );
        assert!(
            !default_texts.contains(&"work identity fact".to_owned()),
            "{default_texts:?}"
        );
        assert!(
            !default_texts.contains(&"home identity fact".to_owned()),
            "{default_texts:?}"
        );

        // Corrupt supervisors.json refuses to fall back to `default`.
        let cfg = ferryx_hub::supervisor_home::supervisors_file_in(home.path());
        std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        std::fs::write(&cfg, "{bad json").unwrap();
        let default = ferryx_hub::supervisor_home::SupervisorId::default();
        assert_eq!(
            resolve_scope(home.path().to_path_buf(), &default).await,
            None
        );
    }
}
