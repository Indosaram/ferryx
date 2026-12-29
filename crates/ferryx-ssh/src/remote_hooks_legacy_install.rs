//! The install half of `remote_hooks`, kept only to write the files an earlier release installed
//! so the removal tests have something to remove.

use super::*;

/// The change an install makes to one file it found, or `None` to leave it.
pub(super) fn install_change(
    file: &RemoteHookFile,
    reporter: &Reporter,
    found: Found,
) -> Option<(Expect, Change)> {
    let (expect, existing) = match found {
        Found::NoDir | Found::NotFile => return None,
        Found::Absent => (Expect::Absent, None),
        Found::File(bytes) => {
            let text = String::from_utf8(bytes.clone()).ok()?;
            (Expect::Bytes(bytes), Some(text))
        }
    };
    match file.kind {
        Kind::Settings(shape, events) => {
            match merged_settings_text(shape, file.agent, events, reporter, existing.as_deref()) {
                Ok(Some(text)) => Some((
                    expect,
                    Change::Write {
                        bytes: text.into_bytes(),
                        executable: false,
                    },
                )),
                Ok(None) => None,
                Err(error) => {
                    tracing::warn!(agent = file.agent, file = %file.rel, %error, "Remote agent hook file left as is");
                    None
                }
            }
        }
        Kind::Script(event) => {
            let body = hook_script_for(reporter, file.agent, event);
            match existing.as_deref() {
                Some(text) if text == body => None,
                // Cline runs one script per event: a script Ferryx did not write is the user's own.
                Some(text) if ferryx_script_event(text, file.agent).is_none() => None,
                _ => Some((
                    expect,
                    Change::Write {
                        bytes: body.into_bytes(),
                        executable: true,
                    },
                )),
            }
        }
        Kind::Skill => {
            let source = managed_skill_source_for_rel(&file.rel).unwrap_or(SKILL_SOURCE);
            match existing.as_deref() {
                Some(text) if text == source || !is_ferryx_skill(text) => None,
                _ => Some((
                    expect,
                    Change::Write {
                        bytes: source.as_bytes().to_vec(),
                        executable: false,
                    },
                )),
            }
        }
    }
}

/// Installs every agent's hooks through `exec`. Returns how many files were written.
///
/// Runs all independent `Step::Read` probes concurrently (bounded by [`HOOK_CONCURRENCY`]),
/// computes changes locally, then executes only the needed `Step::Write` steps concurrently
/// while preserving deterministic ordering and error propagation.
pub(super) async fn install_with<F, Fut>(
    platform: RemotePlatform,
    reporter: &Reporter,
    exec: F,
) -> Result<usize, IpcError>
where
    F: Fn(Step) -> Fut,
    Fut: Future<Output = Result<Vec<u8>, IpcError>>,
{
    use futures_util::stream::{self, StreamExt};

    let exec_ref = &exec;
    let mut reads = stream::iter(hook_files(platform))
        .map(|file| async move {
            let output = exec_ref(Step::Read(read_script(platform, &file))).await?;
            let found = parse_found(&output)?;
            Ok::<_, IpcError>((file, found))
        })
        .buffered(HOOK_CONCURRENCY);

    let mut pending_writes = Vec::new();
    while let Some(item) = reads.next().await {
        let (file, found) = item?;
        if let Some((expect, change)) = install_change(&file, reporter, found) {
            pending_writes.push((file, expect, change));
        }
    }

    let mut writes = stream::iter(pending_writes)
        .map(|(file, expect, change)| async move {
            let output = exec_ref(write_step(platform, &file, expect, change)).await?;
            let status = write_result(&output)?;
            Ok::<_, IpcError>((file, status))
        })
        .buffered(HOOK_CONCURRENCY);

    let mut written = 0;
    while let Some(item) = writes.next().await {
        let (file, status) = item?;
        match status {
            "written" => written += 1,
            "changed" => tracing::warn!(
                agent = file.agent,
                file = %file.rel,
                "Remote agent hook file changed while installing; left as is"
            ),
            _ => {}
        }
    }
    Ok(written)
}
