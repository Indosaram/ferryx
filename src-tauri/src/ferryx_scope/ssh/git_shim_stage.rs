//! Renders and stages Ferryx's managed `git` PATH shim.
//!
//! A Ferryx pane puts `<data>/shims` first on `PATH` through the spawn environment
//! (`terminal/spawn_env.rs`), so an agent's bare `git` resolves here before the system git. No user
//! shell rc or profile file is ever written; a login profile that reorders `PATH` is reported by
//! the daemon's PATH-order self-check instead of being edited.
//!
//! The shim is a second safety layer behind the agents' PreToolUse hook. Its contract is the same
//! on every platform:
//!
//! 1. A recursion counter (`FERRYX_GIT_SHIM_DEPTH`) above [`RECURSION_LIMIT`] exits 126. The real
//!    git is `FERRYX_REAL_GIT` when it is an existing file that is not the shim itself, else the
//!    first `git` on `PATH` outside the shim's own directory; with none, the shim exits 127.
//! 2. Every subcommand other than `reset`, `stash`, `clean`, `checkout` and `restore` runs the real
//!    git at once, without any extra git process.
//! 3. `FERRYX_GIT_GUARD=off` runs the real git after one breadcrumb line (timestamp and subcommand
//!    only) in the runtime directory's `git-guard-bypass.log`.
//! 4. Only the destructive forms are checked (`reset --hard`, `stash` other than
//!    `list`/`show`/`create`/`store`/`branch`, `clean -f` without `-n`, `checkout --`, `checkout -f`,
//!    `restore`), and only for an agent (`FERRYX_AGENT_TOOL=1`) or a non-terminal stdin. A `stash`
//!    run from inside a git hook (`FERRYX_GIT_HOOK_ACTIVE=1`) is exempt so hook tools that keep a
//!    backup stash still work.
//! 5. The command is refused with exit 126 only in a primary checkout (`--git-dir` equal to
//!    `--git-common-dir`) that has uncommitted or untracked changes. Linked worktrees and clean
//!    checkouts always pass. `-C`, `--git-dir` and `--work-tree` are honored when locating it.
//!
//! The POSIX `sh` shim runs on macOS and Linux; `git.cmd` and `git.ps1` serve Windows. This module
//! is compiled into the standalone remote helper as well, so it depends on `std` only.

// The desktop daemon and the remote helper wire these in a later integration step; until then
// their binaries do not call them.
#![cfg_attr(not(test), allow(dead_code))]

use std::path::Path;

pub use super::git_hook_stage::SCRIPT_MARKER;

/// `<data>/shims`, the directory a pane puts first on `PATH`.
pub const SHIMS_DIR_NAME: &str = "shims";
/// The file in the runtime directory that records `FERRYX_GIT_GUARD=off` bypasses.
pub const BYPASS_LOG_NAME: &str = "git-guard-bypass.log";
/// Nested shim invocations allowed before the shim refuses to run.
pub const RECURSION_LIMIT: u32 = 8;
/// Exit status of a refused command and of the recursion limit.
pub const BLOCKED_EXIT_CODE: i32 = 126;
/// Exit status when no real git can be found.
pub const NO_GIT_EXIT_CODE: i32 = 127;

pub const POSIX_SHIM_NAME: &str = "git";
pub const WINDOWS_CMD_SHIM_NAME: &str = "git.cmd";
pub const WINDOWS_PS1_SHIM_NAME: &str = "git.ps1";

/// The POSIX shim. `@LOG@` is the single-quoted bypass log path (`''` for none).
const POSIX_BODY: &str = r#"unset CDPATH
ferryx_log=@LOG@
ferryx_depth=${FERRYX_GIT_SHIM_DEPTH:-0}
case $ferryx_depth in
  ''|*[!0-9]*) ferryx_depth=0 ;;
  ????*) ferryx_depth=99 ;;
esac
while :; do
  case $ferryx_depth in
    0?*) ferryx_depth=${ferryx_depth#0} ;;
    *) break ;;
  esac
done
ferryx_depth=$((ferryx_depth + 1))
if [ "$ferryx_depth" -gt 8 ]; then
  printf '%s\n' 'ferryx git shim: recursion depth limit (8) exceeded' >&2
  exit 126
fi
FERRYX_GIT_SHIM_DEPTH=$ferryx_depth
export FERRYX_GIT_SHIM_DEPTH
case $0 in
  */*) ferryx_self_dir=${0%/*} ;;
  *) ferryx_self_dir=. ;;
esac
ferryx_git=
ferryx_real=${FERRYX_REAL_GIT:-}
if [ -n "$ferryx_real" ] && [ -f "$ferryx_real" ] && [ -x "$ferryx_real" ] && ! [ "$ferryx_real" -ef "$0" ]; then
  case $ferryx_real in
    */*) ferryx_real_dir=${ferryx_real%/*} ;;
    *) ferryx_real_dir=. ;;
  esac
  if ! [ "$ferryx_real_dir" -ef "$ferryx_self_dir" ]; then
    ferryx_git=$ferryx_real
  fi
fi
if [ -z "$ferryx_git" ]; then
  ferryx_ifs=$IFS
  IFS=:
  set -f
  for ferryx_dir in $PATH; do
    if [ -z "$ferryx_dir" ]; then ferryx_dir=.; fi
    if [ -f "$ferryx_dir/git" ] && [ -x "$ferryx_dir/git" ] && ! [ "$ferryx_dir/git" -ef "$0" ] \
      && ! [ "$ferryx_dir" -ef "$ferryx_self_dir" ]; then
      ferryx_git=$ferryx_dir/git
      break
    fi
  done
  set +f
  IFS=$ferryx_ifs
fi
if [ -z "$ferryx_git" ]; then
  printf '%s\n' 'ferryx git shim: no real git found on PATH' >&2
  exit 127
fi
ferryx_target=.
ferryx_gitdir=
ferryx_worktree=
ferryx_sub=
ferryx_index=0
ferryx_want=
for ferryx_arg in "$@"; do
  ferryx_index=$((ferryx_index + 1))
  if [ -n "$ferryx_want" ]; then
    case $ferryx_want in
      C)
        case $ferryx_arg in
          '') ;;
          /*|[A-Za-z]:[/\\]*) ferryx_target=$ferryx_arg ;;
          *) ferryx_target=$ferryx_target/$ferryx_arg ;;
        esac
        ;;
      gitdir) ferryx_gitdir=$ferryx_arg ;;
      worktree) ferryx_worktree=$ferryx_arg ;;
    esac
    ferryx_want=
    continue
  fi
  case $ferryx_arg in
    -C) ferryx_want=C ;;
    --git-dir) ferryx_want=gitdir ;;
    --git-dir=*) ferryx_gitdir=${ferryx_arg#--git-dir=} ;;
    --work-tree) ferryx_want=worktree ;;
    --work-tree=*) ferryx_worktree=${ferryx_arg#--work-tree=} ;;
    -c|--namespace|--config-env|--super-prefix) ferryx_want=skip ;;
    -*) ;;
    *)
      ferryx_sub=$ferryx_arg
      break
      ;;
  esac
done
if [ "${FERRYX_GIT_GUARD:-}" = off ]; then
  if [ -n "$ferryx_log" ] && [ -d "${ferryx_log%/*}" ]; then
    case $ferryx_sub in
      ''|*[!A-Za-z0-9-]*) ferryx_crumb=- ;;
      *) ferryx_crumb=$ferryx_sub ;;
    esac
    (exec 2>/dev/null; printf '%s %s\n' "$(date -u '+%Y-%m-%dT%H:%M:%SZ')" "$ferryx_crumb" >> "$ferryx_log") || :
  fi
  exec "$ferryx_git" "$@"
fi
case $ferryx_sub in
  reset|stash|clean|checkout|restore) ;;
  *) exec "$ferryx_git" "$@" ;;
esac
ferryx_hard=
ferryx_force=
ferryx_dry=
ferryx_dashdash=
ferryx_help=
ferryx_first=
ferryx_has_first=
ferryx_i=0
for ferryx_arg in "$@"; do
  ferryx_i=$((ferryx_i + 1))
  if [ "$ferryx_i" -le "$ferryx_index" ]; then continue; fi
  if [ -z "$ferryx_has_first" ]; then
    ferryx_has_first=1
    ferryx_first=$ferryx_arg
  fi
  case $ferryx_arg in
    --hard|--hard=*) ferryx_hard=1 ;;
    --force) ferryx_force=1 ;;
    --dry-run) ferryx_dry=1 ;;
    --) ferryx_dashdash=1 ;;
    --help) ferryx_help=1 ;;
    --*) ;;
    -h) ferryx_help=1 ;;
    -*)
      case $ferryx_arg in *f*) ferryx_force=1 ;; esac
      case $ferryx_arg in *n*) ferryx_dry=1 ;; esac
      ;;
  esac
done
ferryx_destructive=
case $ferryx_sub in
  reset)
    if [ -n "$ferryx_hard" ]; then ferryx_destructive=1; fi
    ;;
  clean)
    if [ -n "$ferryx_force" ] && [ -z "$ferryx_dry" ]; then ferryx_destructive=1; fi
    ;;
  checkout)
    if [ -n "$ferryx_dashdash" ] || [ -n "$ferryx_force" ]; then ferryx_destructive=1; fi
    ;;
  restore)
    if [ -z "$ferryx_help" ]; then ferryx_destructive=1; fi
    ;;
  stash)
    if [ "${FERRYX_GIT_HOOK_ACTIVE:-0}" != 1 ]; then
      case $ferryx_first in
        ''|push|save|pop|apply|drop|clear) ferryx_destructive=1 ;;
        --help|-h) ;;
        -*) ferryx_destructive=1 ;;
      esac
    fi
    ;;
esac
if [ -z "$ferryx_destructive" ]; then exec "$ferryx_git" "$@"; fi
if [ "${FERRYX_AGENT_TOOL:-}" != 1 ] && [ -t 0 ]; then exec "$ferryx_git" "$@"; fi
case $ferryx_target in
  /*|[A-Za-z]:[/\\]*) ;;
  *) ferryx_target=${PWD:-$(pwd)}/$ferryx_target ;;
esac
case $ferryx_gitdir in
  ''|/*|[A-Za-z]:[/\\]*) ;;
  *) ferryx_gitdir=$ferryx_target/$ferryx_gitdir ;;
esac
case $ferryx_worktree in
  ''|/*|[A-Za-z]:[/\\]*) ;;
  *) ferryx_worktree=$ferryx_target/$ferryx_worktree ;;
esac
ferryx_probe() {
  if [ -n "$ferryx_gitdir" ] && [ -n "$ferryx_worktree" ]; then
    "$ferryx_git" -C "$ferryx_target" --git-dir="$ferryx_gitdir" --work-tree="$ferryx_worktree" "$@"
  elif [ -n "$ferryx_gitdir" ]; then
    "$ferryx_git" -C "$ferryx_target" --git-dir="$ferryx_gitdir" "$@"
  elif [ -n "$ferryx_worktree" ]; then
    "$ferryx_git" -C "$ferryx_target" --work-tree="$ferryx_worktree" "$@"
  else
    "$ferryx_git" -C "$ferryx_target" "$@"
  fi
}
ferryx_abs() {
  case $1 in
    /*|[A-Za-z]:[/\\]*) ferryx_p=$1 ;;
    *) ferryx_p=$ferryx_target/$1 ;;
  esac
  (cd "$ferryx_p" 2>/dev/null && pwd -P)
}
ferryx_nl='
'
ferryx_info=$(GIT_OPTIONAL_LOCKS=0; export GIT_OPTIONAL_LOCKS; ferryx_probe rev-parse --absolute-git-dir --git-common-dir --show-toplevel 2>/dev/null </dev/null) \
  || exec "$ferryx_git" "$@"
ferryx_gd=${ferryx_info%%"$ferryx_nl"*}
ferryx_rest=${ferryx_info#*"$ferryx_nl"}
ferryx_cd=${ferryx_rest%%"$ferryx_nl"*}
ferryx_top=${ferryx_rest#*"$ferryx_nl"}
ferryx_gd_real=$(ferryx_abs "$ferryx_gd") || ferryx_gd_real=
ferryx_cd_real=$(ferryx_abs "$ferryx_cd") || ferryx_cd_real=
if [ -z "$ferryx_gd_real" ] || [ -f "$ferryx_gd_real/commondir" ]; then exec "$ferryx_git" "$@"; fi
if [ -n "$ferryx_cd_real" ] && [ "$ferryx_gd_real" != "$ferryx_cd_real" ]; then exec "$ferryx_git" "$@"; fi
ferryx_dirty=$(GIT_OPTIONAL_LOCKS=0; export GIT_OPTIONAL_LOCKS; ferryx_probe status --porcelain --untracked-files=normal 2>/dev/null </dev/null) \
  || exec "$ferryx_git" "$@"
if [ -z "$ferryx_dirty" ]; then exec "$ferryx_git" "$@"; fi
ferryx_show=$(printf '%s' "$ferryx_top" | tr -d '\000-\037\177')
printf 'ferryx git shim: refused "git %s" in the primary checkout %s because it has uncommitted or untracked changes that other sessions or agents may still need. Run destructive git commands in a linked worktree instead (for example a Ferryx worktree under .ferryx-worktrees/, or "git worktree add"), or commit the changes first. To bypass this guard for one command, set FERRYX_GIT_GUARD=off. Agents that allocate their own terminal are covered by the Ferryx PreToolUse hook instead.\n' "$ferryx_sub" "$ferryx_show" >&2
exit 126
"#;

/// The Windows `cmd` shim. It runs the real git directly unless an argument names one of the
/// guarded subcommands, and then asks `git.ps1` for the decision only (`FERRYX_GIT_SHIM_HANDOFF`),
/// so the real git always receives the original, unmodified command line. Every variable it sets
/// stays inside `setlocal`, so an interactive `cmd` session never accumulates shim depth.
/// `@LOG@` is the bypass log path with `%` doubled.
const CMD_BODY: &str = r#"setlocal EnableExtensions DisableDelayedExpansion
set "FERRYX_SHIM_SELF=%~dp0"
set "FERRYX_SHIM_LOG=@LOG@"
if not defined FERRYX_GIT_SHIM_DEPTH set "FERRYX_GIT_SHIM_DEPTH=0"
set /a "FERRYX_GIT_SHIM_DEPTH=FERRYX_GIT_SHIM_DEPTH+1" >nul 2>&1 || set "FERRYX_GIT_SHIM_DEPTH=99"
if %FERRYX_GIT_SHIM_DEPTH% GTR 8 (
  echo ferryx git shim: recursion depth limit ^(8^) exceeded 1>&2
  exit /b 126
)
set "FERRYX_SHIM_GIT="
if defined FERRYX_REAL_GIT call :ferryx_real "%FERRYX_REAL_GIT%"
if not defined FERRYX_SHIM_GIT for %%G in (git.exe) do set "FERRYX_SHIM_GIT=%%~$PATH:G"
if not defined FERRYX_SHIM_GIT (
  echo ferryx git shim: no real git found on PATH 1>&2
  exit /b 127
)
set "FERRYX_SHIM_VERB="
set "FERRYX_GIT_SHIM_DASHDASH="
for %%A in (%*) do (
  if "%%~A"=="--" set "FERRYX_GIT_SHIM_DASHDASH=1"
  if not defined FERRYX_SHIM_VERB for %%V in (reset stash clean checkout restore) do if "%%~A"=="%%V" set "FERRYX_SHIM_VERB=%%V"
)
if /i "%FERRYX_GIT_GUARD%"=="off" goto ferryx_bypass
if not defined FERRYX_SHIM_VERB goto ferryx_exec
set "FERRYX_GIT_SHIM_HANDOFF=1"
powershell.exe -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "%FERRYX_SHIM_SELF%git.ps1" %*
set "FERRYX_SHIM_DECISION=%ERRORLEVEL%"
set "FERRYX_GIT_SHIM_HANDOFF="
if not "%FERRYX_SHIM_DECISION%"=="0" exit /b %FERRYX_SHIM_DECISION%
goto ferryx_exec
:ferryx_bypass
if not defined FERRYX_SHIM_VERB set "FERRYX_SHIM_VERB=-"
if defined FERRYX_SHIM_LOG (>>"%FERRYX_SHIM_LOG%" echo %DATE% %TIME% %FERRYX_SHIM_VERB%) 2>nul
:ferryx_exec
set "FERRYX_GIT_SHIM_DASHDASH="
"%FERRYX_SHIM_GIT%" %*
exit /b %ERRORLEVEL%
:ferryx_real
if not exist "%~f1" exit /b 0
if exist "%~f1\" exit /b 0
if /i "%~dp1"=="%FERRYX_SHIM_SELF%" exit /b 0
if /i not "%~x1"==".exe" exit /b 0
set "FERRYX_SHIM_GIT=%~f1"
exit /b 0
"#;

/// The PowerShell shim. Run in-process when PowerShell resolves `git` to it, or as the decision
/// helper of `git.cmd` (`FERRYX_GIT_SHIM_HANDOFF=1`, exit 0 means allow). Environment variables it
/// changes are restored before it returns, because an in-process script shares the user's session.
/// `@LOG@` is the single-quoted bypass log path (`''` for none).
const PS1_BODY: &str = r#"$ErrorActionPreference = 'Continue'
$ferryxLog = @LOG@
$ferryxPipeline = $MyInvocation.ExpectingInput
$ferryxInput = if ($ferryxPipeline) { @($input) } else { @() }
$ferryxSelfDir = [System.IO.Path]::GetFullPath($PSScriptRoot).TrimEnd('\', '/')
$ferryxHandoff = $env:FERRYX_GIT_SHIM_HANDOFF -ceq '1'
$ferryxDashDash = $env:FERRYX_GIT_SHIM_DASHDASH -ceq '1'
$env:FERRYX_GIT_SHIM_HANDOFF = $null
$env:FERRYX_GIT_SHIM_DASHDASH = $null
$ferryxArgv = New-Object System.Collections.Generic.List[string]
foreach ($ferryxItem in $args) { $ferryxArgv.Add([string]$ferryxItem) }
if (-not $ferryxHandoff -and -not $ferryxArgv.Contains('--')) {
  # PowerShell drops the first `--` it passes to a script; put it back where the caller typed it.
  $ferryxLine = [string]$MyInvocation.Line
  $ferryxStart = [Math]::Max(0, $MyInvocation.OffsetInLine - 1)
  if ($ferryxStart -lt $ferryxLine.Length) { $ferryxLine = $ferryxLine.Substring($ferryxStart) }
  $ferryxLine = ($ferryxLine -split '[;|]', 2)[0]
  $ferryxMatch = [regex]::Match($ferryxLine, '(?<=\s)--(?=\s|$)')
  if ($ferryxMatch.Success) {
    $ferryxPos = 0
    $ferryxInsert = $ferryxArgv.Count
    for ($ferryxK = 0; $ferryxK -lt $ferryxArgv.Count; $ferryxK++) {
      $ferryxHit = $ferryxLine.IndexOf($ferryxArgv[$ferryxK], $ferryxPos, [System.StringComparison]::Ordinal)
      if ($ferryxHit -lt 0) { break }
      if ($ferryxHit -gt $ferryxMatch.Index) { $ferryxInsert = $ferryxK; break }
      $ferryxPos = $ferryxHit + $ferryxArgv[$ferryxK].Length
    }
    $ferryxArgv.Insert($ferryxInsert, '--')
  }
}
function Ferryx-Fail([int]$code, [string]$message) {
  [Console]::Error.WriteLine($message)
  exit $code
}
function Ferryx-InShimDir([string]$path) {
  try { $dir = [System.IO.Path]::GetDirectoryName([System.IO.Path]::GetFullPath($path)) } catch { return $true }
  if ($null -eq $dir) { return $true }
  return [string]::Equals($dir.TrimEnd('\', '/'), $ferryxSelfDir, [System.StringComparison]::OrdinalIgnoreCase)
}
$ferryxDepthText = [string]$env:FERRYX_GIT_SHIM_DEPTH
$ferryxDepth = 0
if ($ferryxDepthText -match '^[0-9]{4,}$') { $ferryxDepth = 99 }
elseif ($ferryxDepthText -match '^[0-9]+$') { $ferryxDepth = [int]$ferryxDepthText }
if (-not $ferryxHandoff) { $ferryxDepth++ }
if ($ferryxDepth -gt 8) { Ferryx-Fail 126 'ferryx git shim: recursion depth limit (8) exceeded' }
$ferryxGit = $null
$ferryxReal = [string]$env:FERRYX_REAL_GIT
if ($ferryxReal -and (Test-Path -LiteralPath $ferryxReal -PathType Leaf) -and -not (Ferryx-InShimDir $ferryxReal)) {
  $ferryxGit = $ferryxReal
}
if (-not $ferryxGit) {
  foreach ($ferryxCandidate in @(Get-Command -Name 'git' -CommandType Application -All -ErrorAction SilentlyContinue)) {
    if (-not (Ferryx-InShimDir $ferryxCandidate.Path)) { $ferryxGit = $ferryxCandidate.Path; break }
  }
}
if (-not $ferryxGit) { Ferryx-Fail 127 'ferryx git shim: no real git found on PATH' }
function Ferryx-Allow {
  if ($ferryxHandoff) { exit 0 }
  $ferryxPrevious = $env:FERRYX_GIT_SHIM_DEPTH
  $env:FERRYX_GIT_SHIM_DEPTH = [string]$ferryxDepth
  $ferryxCode = 1
  try {
    if ($ferryxPipeline) { $ferryxInput | & $ferryxGit @ferryxArgv } else { & $ferryxGit @ferryxArgv }
    $ferryxCode = $LASTEXITCODE
  } finally {
    $env:FERRYX_GIT_SHIM_DEPTH = $ferryxPrevious
  }
  exit $ferryxCode
}
$ferryxCwd = (Get-Location).ProviderPath
$ferryxGitDir = $null
$ferryxWorkTree = $null
$ferryxSub = $null
$ferryxIndex = -1
try {
  for ($ferryxI = 0; $ferryxI -lt $ferryxArgv.Count; $ferryxI++) {
    $ferryxA = $ferryxArgv[$ferryxI]
    if ($ferryxA -ceq '-C') {
      $ferryxI++
      if ($ferryxI -lt $ferryxArgv.Count -and $ferryxArgv[$ferryxI]) {
        $ferryxCwd = [System.IO.Path]::GetFullPath([System.IO.Path]::Combine($ferryxCwd, $ferryxArgv[$ferryxI]))
      }
      continue
    }
    if ($ferryxA -ceq '--git-dir') { $ferryxI++; if ($ferryxI -lt $ferryxArgv.Count) { $ferryxGitDir = $ferryxArgv[$ferryxI] }; continue }
    if ($ferryxA -ceq '--work-tree') { $ferryxI++; if ($ferryxI -lt $ferryxArgv.Count) { $ferryxWorkTree = $ferryxArgv[$ferryxI] }; continue }
    if ($ferryxA.StartsWith('--git-dir=', [System.StringComparison]::Ordinal)) { $ferryxGitDir = $ferryxA.Substring(10); continue }
    if ($ferryxA.StartsWith('--work-tree=', [System.StringComparison]::Ordinal)) { $ferryxWorkTree = $ferryxA.Substring(12); continue }
    if ($ferryxA -ceq '-c' -or $ferryxA -ceq '--namespace' -or $ferryxA -ceq '--config-env' -or $ferryxA -ceq '--super-prefix') { $ferryxI++; continue }
    if ($ferryxA.StartsWith('-', [System.StringComparison]::Ordinal)) { continue }
    $ferryxSub = $ferryxA
    $ferryxIndex = $ferryxI
    break
  }
} catch {
  Ferryx-Allow
}
if ($env:FERRYX_GIT_GUARD -ceq 'off') {
  if ($ferryxLog) {
    try {
      $ferryxCrumb = if ($ferryxSub -cmatch '^[A-Za-z0-9-]+$') { $ferryxSub } else { '-' }
      [System.IO.File]::AppendAllText($ferryxLog, ('{0} {1}' -f [DateTime]::UtcNow.ToString('yyyy-MM-ddTHH:mm:ssZ'), $ferryxCrumb) + "`n")
    } catch { }
  }
  Ferryx-Allow
}
if (@('reset', 'stash', 'clean', 'checkout', 'restore') -cnotcontains $ferryxSub) { Ferryx-Allow }
$ferryxHard = $false
$ferryxForce = $false
$ferryxDry = $false
$ferryxDd = $ferryxDashDash
$ferryxHelp = $false
$ferryxFirst = ''
if ($ferryxIndex + 1 -lt $ferryxArgv.Count) { $ferryxFirst = $ferryxArgv[$ferryxIndex + 1] }
for ($ferryxJ = $ferryxIndex + 1; $ferryxJ -lt $ferryxArgv.Count; $ferryxJ++) {
  $ferryxA = $ferryxArgv[$ferryxJ]
  if ($ferryxA -ceq '--hard' -or $ferryxA.StartsWith('--hard=', [System.StringComparison]::Ordinal)) { $ferryxHard = $true }
  elseif ($ferryxA -ceq '--force') { $ferryxForce = $true }
  elseif ($ferryxA -ceq '--dry-run') { $ferryxDry = $true }
  elseif ($ferryxA -ceq '--') { $ferryxDd = $true }
  elseif ($ferryxA -ceq '--help') { $ferryxHelp = $true }
  elseif ($ferryxA.StartsWith('--', [System.StringComparison]::Ordinal)) { }
  elseif ($ferryxA -ceq '-h') { $ferryxHelp = $true }
  elseif ($ferryxA.StartsWith('-', [System.StringComparison]::Ordinal)) {
    if ($ferryxA.Contains('f')) { $ferryxForce = $true }
    if ($ferryxA.Contains('n')) { $ferryxDry = $true }
  }
}
$ferryxDestructive = $false
switch -CaseSensitive ($ferryxSub) {
  'reset' { $ferryxDestructive = $ferryxHard }
  'clean' { $ferryxDestructive = $ferryxForce -and -not $ferryxDry }
  'checkout' { $ferryxDestructive = $ferryxDd -or $ferryxForce }
  'restore' { $ferryxDestructive = -not $ferryxHelp }
  'stash' {
    if ($env:FERRYX_GIT_HOOK_ACTIVE -cne '1') {
      if (@('', 'push', 'save', 'pop', 'apply', 'drop', 'clear') -ccontains $ferryxFirst) { $ferryxDestructive = $true }
      elseif ($ferryxFirst -ceq '--help' -or $ferryxFirst -ceq '-h') { }
      elseif ($ferryxFirst.StartsWith('-', [System.StringComparison]::Ordinal)) { $ferryxDestructive = $true }
      elseif ($ferryxDashDash -and @('list', 'show', 'create', 'store', 'branch') -cnotcontains $ferryxFirst) { $ferryxDestructive = $true }
    }
  }
}
if (-not $ferryxDestructive) { Ferryx-Allow }
if ($env:FERRYX_AGENT_TOOL -cne '1' -and -not [Console]::IsInputRedirected) { Ferryx-Allow }
$ferryxOpts = @('-C', $ferryxCwd)
try {
  if ($ferryxGitDir) { $ferryxOpts += '--git-dir=' + [System.IO.Path]::GetFullPath([System.IO.Path]::Combine($ferryxCwd, $ferryxGitDir)) }
  if ($ferryxWorkTree) { $ferryxOpts += '--work-tree=' + [System.IO.Path]::GetFullPath([System.IO.Path]::Combine($ferryxCwd, $ferryxWorkTree)) }
} catch {
  Ferryx-Allow
}
$ferryxPreviousLocks = $env:GIT_OPTIONAL_LOCKS
$ferryxPrimary = $false
$ferryxInfoOk = $false
$env:GIT_OPTIONAL_LOCKS = '0'
try {
  $ferryxInfo = @(& $ferryxGit @ferryxOpts rev-parse --absolute-git-dir --git-common-dir --show-toplevel 2>$null)
  $ferryxInfoOk = $LASTEXITCODE -eq 0 -and $ferryxInfo.Count -ge 3
  $ferryxDirty = $null
  $ferryxStatusOk = $false
  if ($ferryxInfoOk) {
    $ferryxFull = {
      param([string]$p)
      [System.IO.Path]::GetFullPath([System.IO.Path]::Combine($ferryxCwd, $p.Replace('/', '\'))).TrimEnd('\')
    }
    $ferryxGd = & $ferryxFull $ferryxInfo[0]
    $ferryxPrimary = -not (Test-Path -LiteralPath (Join-Path $ferryxGd 'commondir') -PathType Leaf) -and [string]::Equals($ferryxGd, (& $ferryxFull $ferryxInfo[1]), [System.StringComparison]::OrdinalIgnoreCase)
    if ($ferryxPrimary) {
      $ferryxDirty = @(& $ferryxGit @ferryxOpts status --porcelain --untracked-files=normal 2>$null)
      $ferryxStatusOk = $LASTEXITCODE -eq 0
    }
  }
} catch {
  $ferryxInfoOk = $false
} finally {
  $env:GIT_OPTIONAL_LOCKS = $ferryxPreviousLocks
}
if (-not $ferryxInfoOk -or -not $ferryxPrimary -or -not $ferryxStatusOk -or $ferryxDirty.Count -eq 0) { Ferryx-Allow }
$ferryxShow = [string]$ferryxInfo[2] -replace '[\x00-\x1f\x7f]', ''
Ferryx-Fail 126 ('ferryx git shim: refused "git {0}" in the primary checkout {1} because it has uncommitted or untracked changes that other sessions or agents may still need. Run destructive git commands in a linked worktree instead (for example a Ferryx worktree under .ferryx-worktrees/, or "git worktree add"), or commit the changes first. To bypass this guard for one command, set FERRYX_GIT_GUARD=off. Agents that allocate their own terminal are covered by the Ferryx PreToolUse hook instead.' -f $ferryxSub, $ferryxShow)
"#;

/// Single-quotes `text` for POSIX `sh`.
fn sh_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Single-quotes `text` for PowerShell.
fn ps_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// [`SCRIPT_MARKER`] as `cmd` comment lines, with the CRLF endings `git.cmd` uses.
fn cmd_marker() -> String {
    SCRIPT_MARKER
        .lines()
        .map(|line| format!("rem {}\r\n", line.trim_start_matches("# ")))
        .collect()
}

/// The POSIX `sh` shim (`<data>/shims/git`). `bypass_log` is the absolute path of the bypass log,
/// or empty to record nothing.
pub fn render_posix_shim(bypass_log: &str) -> String {
    let body = POSIX_BODY.replace("@LOG@", &sh_quote(bypass_log));
    format!("#!/bin/sh\n{SCRIPT_MARKER}# ferryx-git-shim: {POSIX_SHIM_NAME}\n{body}")
}

/// The Windows `cmd` shim (`<data>/shims/git.cmd`), with CRLF line endings.
pub fn render_windows_cmd_shim(bypass_log: &str) -> String {
    let body = CMD_BODY.replace("@LOG@", &bypass_log.replace('%', "%%"));
    let text = format!(
        "@echo off\n{}rem ferryx-git-shim: {WINDOWS_CMD_SHIM_NAME}\n{body}",
        cmd_marker().replace("\r\n", "\n")
    );
    text.lines().map(|line| format!("{line}\r\n")).collect()
}

/// The Windows PowerShell shim (`<data>/shims/git.ps1`).
pub fn render_windows_ps1_shim(bypass_log: &str) -> String {
    let body = PS1_BODY.replace("@LOG@", &ps_quote(bypass_log));
    format!("{SCRIPT_MARKER}# ferryx-git-shim: {WINDOWS_PS1_SHIM_NAME}\n{body}")
}

/// Every shim file for a host of the given platform, by file name.
pub fn render_git_shims(bypass_log: &str, windows: bool) -> Vec<(&'static str, String)> {
    if windows {
        vec![
            (WINDOWS_CMD_SHIM_NAME, render_windows_cmd_shim(bypass_log)),
            (WINDOWS_PS1_SHIM_NAME, render_windows_ps1_shim(bypass_log)),
        ]
    } else {
        vec![(POSIX_SHIM_NAME, render_posix_shim(bypass_log))]
    }
}

/// Whether `body` is a shim Ferryx wrote, and so may be replaced.
pub fn is_ferryx_shim(body: &str) -> bool {
    body.contains(SCRIPT_MARKER) || body.contains(&cmd_marker())
}

/// Writes the shim files for a host of the given platform into `dir` and returns how many files
/// changed. A file that is already current is skipped, and one without the Ferryx marker (or
/// anything that is not a regular file) is left untouched. Blocking: performs disk I/O, so the
/// desktop's async callers go through its `run_blocking`.
pub fn stage_git_shims(dir: &Path, bypass_log: &str, windows: bool) -> std::io::Result<usize> {
    std::fs::create_dir_all(dir)?;
    let mut written = 0;
    for (name, body) in render_git_shims(bypass_log, windows) {
        let path = dir.join(name);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if !metadata.file_type().is_file() => continue,
            Ok(_) => match std::fs::read_to_string(&path) {
                Ok(existing) if existing == body || !is_ferryx_shim(&existing) => continue,
                Ok(_) => {}
                // Not UTF-8, so not a shim Ferryx wrote.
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

/// Replaces `path` atomically with an executable `body` (`0755` on Unix).
fn write_executable(path: &Path, body: &str) -> std::io::Result<()> {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "git".into());
    let tmp = path.with_file_name(format!(".{name}.ferryx.tmp"));
    std::fs::write(&tmp, body)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(error) = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)) {
            let _ = std::fs::remove_file(&tmp);
            return Err(error);
        }
    }
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posix_shim_is_marked_portable_sh() {
        let script = render_posix_shim("/run/ferryx/git-guard-bypass.log");
        assert!(script.starts_with(&format!("#!/bin/sh\n{SCRIPT_MARKER}")));
        assert!(is_ferryx_shim(&script));
        assert!(script.contains("ferryx_log='/run/ferryx/git-guard-bypass.log'\n"));
        for bashism in [
            "[[",
            "declare ",
            "local ",
            "=(",
            "BASH_SOURCE",
            "$'",
            "function ",
        ] {
            assert!(!script.contains(bashism), "uses {bashism}");
        }
    }

    #[test]
    fn log_paths_are_quoted_for_each_shell() {
        assert!(render_posix_shim("/tmp/it's/log").contains(r"ferryx_log='/tmp/it'\''s/log'"));
        assert!(render_windows_ps1_shim(r"C:\it's\log").contains(r"$ferryxLog = 'C:\it''s\log'"));
        assert!(render_windows_cmd_shim(r"C:\100%\log")
            .contains(r#"set "FERRYX_SHIM_LOG=C:\100%%\log""#));
        assert!(render_posix_shim("").contains("ferryx_log=''\n"));
    }

    #[test]
    fn windows_shims_are_marked_and_cmd_uses_crlf() {
        let cmd = render_windows_cmd_shim(r"C:\Ferryx\git-guard-bypass.log");
        assert!(cmd.starts_with("@echo off\r\nrem installed by ferryx\r\n"));
        assert!(
            !cmd.replace("\r\n", "").contains('\n'),
            "bare LF in git.cmd"
        );
        assert!(is_ferryx_shim(&cmd));
        let ps1 = render_windows_ps1_shim(r"C:\Ferryx\git-guard-bypass.log");
        assert!(ps1.starts_with(SCRIPT_MARKER));
        assert!(is_ferryx_shim(&ps1));
        assert!(!is_ferryx_shim("@echo off\r\ngit.exe %*\r\n"));
    }

    #[test]
    fn each_platform_gets_its_own_files() {
        let names = |windows| {
            render_git_shims("", windows)
                .into_iter()
                .map(|(name, _)| name)
                .collect::<Vec<_>>()
        };
        assert_eq!(names(false), vec!["git"]);
        assert_eq!(names(true), vec!["git.cmd", "git.ps1"]);
    }
}
