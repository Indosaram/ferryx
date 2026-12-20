//! Renders and stages Ferryx's managed git hook wrappers.
//!
//! A Ferryx pane points git at a Ferryx-owned hooks directory through the command-scope
//! `GIT_CONFIG_COUNT` entries the spawn environment appends (`core.hooksPath` plus
//! `notes.rewriteRef`, advertised by `FERRYX_GIT_CONFIG_START` / `FERRYX_GIT_CONFIG_LEN`). No user
//! repository's `.git/hooks/*` or `.git/config` is ever written. Every wrapper here therefore has
//! to chain the hook git would have run without Ferryx: it strips only Ferryx's config slice, asks
//! git for the repository's own hooks path, and runs that hook once with the original argv, stdin,
//! cwd and exit status. Only `prepare-commit-msg` and `post-commit` add Ferryx attribution, and
//! only after the chained hook succeeded inside a pane (`FERRYX_SESSION_ID` set).
//!
//! The wrappers are portable POSIX `sh`: native on macOS and Linux, and run by Git for Windows'
//! bundled `sh.exe` on Windows.

// Parts of this module are reached only from tests until a later integration step wires them.
#![cfg_attr(not(test), allow(dead_code))]

use std::path::Path;

/// Every client-side hook in `githooks(5)`. A wrapper exists for each, so a repository's own hook
/// of any kind keeps running while Ferryx's hooks path is in effect.
pub const CLIENT_HOOKS: [&str; 22] = [
    "applypatch-msg",
    "pre-applypatch",
    "post-applypatch",
    "pre-commit",
    "pre-merge-commit",
    "prepare-commit-msg",
    "commit-msg",
    "post-commit",
    "pre-rebase",
    "post-checkout",
    "post-merge",
    "pre-push",
    "pre-auto-gc",
    "post-rewrite",
    "sendemail-validate",
    "fsmonitor-watchman",
    "p4-changelist",
    "p4-prepare-changelist",
    "p4-post-changelist",
    "p4-pre-submit",
    "post-index-change",
    "reference-transaction",
];

/// The two lines that mark a wrapper as Ferryx's. A file without them in the managed directory is
/// someone else's and is never overwritten.
pub const SCRIPT_MARKER: &str =
    "# installed by ferryx\n# managed by ferryx; reinstalling or updating the integration overwrites this file.\n";

/// Quotes an executable path for the shell that runs the hook on a host of the given platform,
/// exactly as `daemon/agent_hook_install.rs` does for agent hook commands.
pub fn quote_executable_for(path: &str, windows: bool) -> String {
    if windows {
        format!("\"{path}\"")
    } else {
        format!("'{}'", path.replace('\'', "'\\''"))
    }
}

/// Shared prelude: recursion guard, saved stdin, and the config scrub used for the chained hook.
const PRELUDE: &str = r#"if [ "${FERRYX_GIT_HOOK_ACTIVE:-0}" = "1" ]; then exit 0; fi
export FERRYX_GIT_HOOK_ACTIVE=1
unset CDPATH
ferryx_git=${FERRYX_REAL_GIT:-git}
ferryx_bin=${FERRYX_ATTRIBUTION_BIN:-}
if [ -z "$ferryx_bin" ]; then ferryx_bin=@EXE@; fi
ferryx_stdin=
ferryx_cleanup() {
  if [ -n "$ferryx_stdin" ]; then rm -f "$ferryx_stdin"; fi
}
trap ferryx_cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
if [ ! -t 0 ]; then
  ferryx_stdin=$(mktemp "${TMPDIR:-/tmp}/ferryx-git-hook.XXXXXX" 2>/dev/null) || ferryx_stdin=
  if [ -n "$ferryx_stdin" ]; then
    cat > "$ferryx_stdin" || exit 1
  fi
fi
ferryx_is_count() {
  case "$1" in
    ''|*[!0-9]*|0?*) return 1 ;;
  esac
  return 0
}
ferryx_scrub() {
  ferryx_start=${FERRYX_GIT_CONFIG_START-}
  ferryx_len=${FERRYX_GIT_CONFIG_LEN-}
  ferryx_count=${GIT_CONFIG_COUNT-}
  unset FERRYX_GIT_CONFIG_START FERRYX_GIT_CONFIG_LEN
  ferryx_is_count "$ferryx_start" || return 0
  ferryx_is_count "$ferryx_len" || return 0
  ferryx_is_count "$ferryx_count" || return 0
  ferryx_end=$((ferryx_start + ferryx_len))
  if [ "$ferryx_end" -gt "$ferryx_count" ]; then return 0; fi
  ferryx_src=$ferryx_end
  ferryx_dst=$ferryx_start
  while [ "$ferryx_src" -lt "$ferryx_count" ]; do
    eval "GIT_CONFIG_KEY_$ferryx_dst=\${GIT_CONFIG_KEY_$ferryx_src-}"
    eval "GIT_CONFIG_VALUE_$ferryx_dst=\${GIT_CONFIG_VALUE_$ferryx_src-}"
    export "GIT_CONFIG_KEY_$ferryx_dst" "GIT_CONFIG_VALUE_$ferryx_dst"
    ferryx_src=$((ferryx_src + 1))
    ferryx_dst=$((ferryx_dst + 1))
  done
  while [ "$ferryx_dst" -lt "$ferryx_count" ]; do
    unset "GIT_CONFIG_KEY_$ferryx_dst" "GIT_CONFIG_VALUE_$ferryx_dst"
    ferryx_dst=$((ferryx_dst + 1))
  done
  ferryx_count=$((ferryx_count - ferryx_len))
  if [ "$ferryx_count" -eq 0 ]; then
    unset GIT_CONFIG_COUNT
  else
    GIT_CONFIG_COUNT=$ferryx_count
    export GIT_CONFIG_COUNT
  fi
}
ferryx_orig_dir=$(ferryx_scrub; "$ferryx_git" rev-parse --git-path hooks 2>/dev/null) || ferryx_orig_dir=
if [ -n "$ferryx_orig_dir" ]; then
  case "$ferryx_orig_dir" in
    /*|[A-Za-z]:[/\\]*) ;;
    *) ferryx_orig_dir="$(pwd)/$ferryx_orig_dir" ;;
  esac
  ferryx_orig="$ferryx_orig_dir/@HOOK@"
  ferryx_self_dir=$(cd "$(dirname "$0")" 2>/dev/null && pwd -P) || ferryx_self_dir=
  ferryx_orig_real=$(cd "$ferryx_orig_dir" 2>/dev/null && pwd -P) || ferryx_orig_real=
  if [ -f "$ferryx_orig" ] && [ -x "$ferryx_orig" ] && ! [ "$ferryx_orig" -ef "$0" ] \
    && { [ -z "$ferryx_self_dir" ] || [ "$ferryx_self_dir" != "$ferryx_orig_real" ]; }; then
    if [ -n "$ferryx_stdin" ]; then
      (ferryx_scrub; exec "$ferryx_orig" "$@") < "$ferryx_stdin"
    else
      (ferryx_scrub; exec "$ferryx_orig" "$@")
    fi
    ferryx_status=$?
    if [ "$ferryx_status" -ne 0 ]; then exit "$ferryx_status"; fi
  fi
fi
"#;

/// Reads the owner the attribution executable reports for this pane, or exits 0 so a commit is
/// never blocked by Ferryx. The token must be exactly 32 lowercase hex digits.
const OWNER: &str = r#"if [ -z "${FERRYX_SESSION_ID:-}" ]; then exit 0; fi
ferryx_owner=$("$ferryx_bin" _commit-owner --json 2>/dev/null </dev/null) || exit 0
ferryx_token=$(printf '%s\n' "$ferryx_owner" | sed -n 's|.*"token":"\([0-9a-f]*\)".*|\1|p')
case "$ferryx_token" in
  ''|*[!0-9a-f]*) exit 0 ;;
esac
if [ "${#ferryx_token}" -ne 32 ]; then exit 0; fi
"#;

/// Stamps the opaque token (and the model, only when the owner reported one) as trailers. A
/// message that already carries a `Ferryx-Attribution` trailer (amend, rebase, cherry-pick of an
/// attributed commit) keeps it and gains nothing. A message with no content yet is left alone, so
/// quitting an empty editor still aborts.
const PREPARE_COMMIT_MSG: &str = r#"ferryx_msg=${1:-}
if [ -z "$ferryx_msg" ] || [ ! -f "$ferryx_msg" ]; then exit 0; fi
if ! grep -v '^#' "$ferryx_msg" | grep -q '[^[:space:]]'; then exit 0; fi
# `git merge -m` leaves the message without a final newline, and older interpret-trailers (seen
# with git 2.43) then puts the trailer straight under the subject, outside a trailer paragraph.
if [ -n "$(tail -c 1 "$ferryx_msg")" ]; then printf '\n' >> "$ferryx_msg"; fi
if "$ferryx_git" interpret-trailers --parse "$ferryx_msg" 2>/dev/null </dev/null \
  | grep -q '^Ferryx-Attribution: *[0-9a-f]'; then exit 0; fi
@OWNER@ferryx_model=$(printf '%s\n' "$ferryx_owner" | sed -n 's|.*"public_model":"\([A-Za-z0-9._:/@+-]*\)".*|\1|p')
if [ -n "$ferryx_model" ]; then
  "$ferryx_git" interpret-trailers --in-place --if-exists doNothing \
    --trailer "Ferryx-Attribution: $ferryx_token" --trailer "Ferryx-Model: $ferryx_model" \
    "$ferryx_msg" >/dev/null 2>&1 </dev/null || exit 0
else
  "$ferryx_git" interpret-trailers --in-place --if-exists doNothing \
    --trailer "Ferryx-Attribution: $ferryx_token" \
    "$ferryx_msg" >/dev/null 2>&1 </dev/null || exit 0
fi
exit 0
"#;

/// Records the commit in the local `refs/notes/ferryx` (never pushed): opaque token, commit time,
/// agent name and a workspace hash only. A commit whose trailer names another session (amend
/// without edit, rebase, cherry-pick) keeps the note `notes.rewriteRef` carried over. Retries a
/// bounded three times on `.lock` contention.
const POST_COMMIT: &str = r#"@OWNER@GIT_NO_LAZY_FETCH=1
export GIT_NO_LAZY_FETCH
ferryx_head=$("$ferryx_git" rev-parse --verify -q HEAD 2>/dev/null </dev/null) || exit 0
ferryx_existing=$("$ferryx_git" log -1 --format=%B "$ferryx_head" 2>/dev/null </dev/null \
  | "$ferryx_git" interpret-trailers --parse 2>/dev/null \
  | sed -n 's|^Ferryx-Attribution: *\([0-9a-f]*\).*|\1|p' | head -n 1)
if [ -n "$ferryx_existing" ] && [ "$ferryx_existing" != "$ferryx_token" ]; then exit 0; fi
ferryx_agent=$(printf '%s\n' "$ferryx_owner" | sed -n 's|.*"agent":"\([A-Za-z0-9._-]*\)".*|\1|p')
ferryx_workspace=$(printf '%s\n' "$ferryx_owner" | sed -n 's|.*"workspace_hash":"\([0-9a-f]*\)".*|\1|p')
ferryx_time=$("$ferryx_git" show -s --format=%ct "$ferryx_head" 2>/dev/null </dev/null) || ferryx_time=0
case "$ferryx_time" in
  ''|*[!0-9]*) ferryx_time=0 ;;
esac
ferryx_note="{\"v\":1,\"token\":\"$ferryx_token\",\"committed_at\":$ferryx_time,\"agent\":\"$ferryx_agent\",\"workspace\":\"$ferryx_workspace\"}"
ferryx_try=1
while :; do
  ferryx_err=$("$ferryx_git" notes --ref=ferryx add -f -m "$ferryx_note" "$ferryx_head" 2>&1 >/dev/null </dev/null) && break
  case "$ferryx_err" in
    *.lock*) ;;
    *) break ;;
  esac
  if [ "$ferryx_try" -ge 3 ]; then break; fi
  ferryx_try=$((ferryx_try + 1))
  sleep 1
done
exit 0
"#;

/// The wrapper Ferryx installs for `hook`. `exe` is the attribution executable used when the pane
/// environment names none (`FERRYX_ATTRIBUTION_BIN`), quoted for a host of the given platform.
pub fn render_hook_script(hook: &str, exe: &str, windows: bool) -> String {
    let tail = match hook {
        "prepare-commit-msg" => PREPARE_COMMIT_MSG.replace("@OWNER@", OWNER),
        "post-commit" => POST_COMMIT.replace("@OWNER@", OWNER),
        _ => "exit 0\n".to_string(),
    };
    let prelude = PRELUDE
        .replace("@HOOK@", hook)
        .replace("@EXE@", &quote_executable_for(exe, windows));
    format!("#!/bin/sh\n{SCRIPT_MARKER}# ferryx-git-hook: {hook}\n{prelude}{tail}")
}

/// Whether `body` is a wrapper Ferryx wrote, and so may be replaced.
pub fn is_ferryx_hook(body: &str) -> bool {
    body.contains(SCRIPT_MARKER)
}

/// Writes every [`CLIENT_HOOKS`] wrapper into `dir` and returns how many files changed. A file
/// that is already current is skipped, and one without [`SCRIPT_MARKER`] (or anything that is not
/// a regular file) is left untouched. Blocking: performs disk I/O, so the desktop's async callers
/// go through its `run_blocking`.
pub fn stage_git_hooks(dir: &Path, exe: &str, windows: bool) -> std::io::Result<usize> {
    std::fs::create_dir_all(dir)?;
    let mut written = 0;
    for hook in CLIENT_HOOKS {
        let path = dir.join(hook);
        let body = render_hook_script(hook, exe, windows);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if !metadata.file_type().is_file() => continue,
            Ok(_) => match std::fs::read_to_string(&path) {
                Ok(existing) if existing == body || !is_ferryx_hook(&existing) => continue,
                Ok(_) => {}
                // Not UTF-8, so not a wrapper Ferryx wrote.
                Err(error) if error.kind() == std::io::ErrorKind::InvalidData => continue,
                Err(error) => return Err(error),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        write_executable(&path, &body)?;
        written += 1;
    }
    Ok(written)
}

/// Replaces `path` atomically with an executable `body` (`0755` on Unix; git skips a hook that
/// is not executable).
fn write_executable(path: &Path, body: &str) -> std::io::Result<()> {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "hook".into());
    let tmp = path.with_file_name(format!(".{name}.ferryx.tmp"));
    std::fs::write(&tmp, body)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
    }
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_names_are_the_22_distinct_githooks_client_hooks() {
        let mut names = CLIENT_HOOKS.to_vec();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), 22);
    }

    #[test]
    fn executable_quoting_matches_both_platforms() {
        assert_eq!(
            quote_executable_for(r"C:\Program Files\Ferryx\ferryx.exe", true),
            r#""C:\Program Files\Ferryx\ferryx.exe""#
        );
        assert_eq!(
            quote_executable_for("/opt/fer'ryx/ferryx", false),
            r"'/opt/fer'\''ryx/ferryx'"
        );
    }

    #[test]
    fn only_the_two_attribution_hooks_carry_attribution_steps() {
        for hook in CLIENT_HOOKS {
            let script = render_hook_script(hook, "/bin/ferryx", false);
            assert!(script.starts_with("#!/bin/sh\n"), "{hook}");
            assert!(is_ferryx_hook(&script), "{hook}");
            assert!(script.contains("if [ \"${FERRYX_GIT_HOOK_ACTIVE:-0}\" = \"1\" ]; then exit 0; fi\nexport FERRYX_GIT_HOOK_ACTIVE=1\n"), "{hook}");
            assert!(
                script.contains(&format!("ferryx_orig=\"$ferryx_orig_dir/{hook}\"")),
                "{hook}"
            );
            assert!(script.contains("ferryx_bin='/bin/ferryx'"), "{hook}");
            let attributes = matches!(hook, "prepare-commit-msg" | "post-commit");
            assert_eq!(script.contains("_commit-owner"), attributes, "{hook}");
            assert_eq!(
                script.contains("interpret-trailers --in-place"),
                hook == "prepare-commit-msg",
                "{hook}"
            );
            assert_eq!(
                script.contains("notes --ref=ferryx add"),
                hook == "post-commit",
                "{hook}"
            );
            // POSIX sh only: no bash arrays, `[[`, or `local`.
            for bashism in ["[[", "declare ", "local ", "=("] {
                assert!(!script.contains(bashism), "{hook} uses {bashism}");
            }
        }
    }

    #[test]
    fn windows_wrappers_quote_the_fallback_executable_with_double_quotes() {
        let script = render_hook_script("post-commit", r"C:\Ferryx\ferryx.exe", true);
        assert!(script.contains(r#"ferryx_bin="C:\Ferryx\ferryx.exe""#));
    }
}
