#!/usr/bin/env bash
# Claim file: $FERRYX_BUILD_LOCKDIR/<host>, default /tmp/ferryx-build-host-locks.
#   pid <pid>       the only claim this code writes: held exactly while <pid> lives
#   until <epoch>   written only by an older picker; read as held until it runs out
# A claim always names the live process driving the build, so whether a host is in use
# is answered by the claim itself, never by asking whoever took it. What outlives that
# process - a remote command still running after its driver died - is seen on the host
# instead: every command build-remote.sh starts keeps a heartbeat there (see
# fx_remote_run_script), and the picker skips a slot whose heartbeat is fresh.
# A host with `slots=<n>` in the roster takes up to n claims: slot 1 keeps the bare
# <host> name an older picker reads, slot k>1 is <host>@<k>. Every slot is its own
# claim with its own guard, so each guarantee below holds per slot.
# Two atomic operations carry every guarantee here: ln(1) installs a claim only
# when the name is free, and mv(1) takes an existing claim out of the way in one
# step. Neither makes a host exclusive; both keep this code from deleting a claim
# it did not compare against.
# Host exclusivity against an older picker is NOT established and is not claimed
# here: that picker checks the lock then writes it with a truncating redirect and
# releases it with an unconditional rm, so it can replace or remove a claim
# written here at any moment. This file only bounds the damage from its own side.

FX_CLAIM_DIR_DEFAULT=/tmp/ferryx-build-host-locks

fx_lockdir() {
  printf '%s\n' "${FERRYX_BUILD_LOCKDIR:-$FX_CLAIM_DIR_DEFAULT}"
}

fx_pid_alive() {
  local p=${1:-}
  case "$p" in ''|*[!0-9]*) return 1 ;; esac
  [ "$p" -gt 0 ] 2>/dev/null || return 1
  kill -0 "$p" 2>/dev/null
}

# The host name becomes a path component and an rm target, so it is restricted to
# one lowercase filename with no traversal. The allowed set is spelled out rather 
# than written as a range: in a UTF-8 collation `[a-z]` also accepts upper case,
# which would make this check depend on the caller's locale.

# Roster field parsing shared by the picker. A roster line is
#   <name> <transport> <target> [<free-disk-gb> [<free-ram-gb>]] [priority=<n>]
# Bare numbers take the two floors positionally; `priority=<n>` and `slots=<n>`
# may appear anywhere in the tail. fx_roster_fields sets MD/MR/PRIO/SLOTS/FLOORS/OS in
# the caller. SLOTS is how many builds the host takes at once, 1 unless set to n>=1.
# OS is the line's `os=<linux|darwin|windows>` field (win32 names windows), empty when absent or invalid.
fx_roster_fields() {
  local tok
  MD=${MIN_DISK_GB:-15}; MR=${MIN_FREE_GB:-8}; PRIO=0; SLOTS=1; FLOORS=0; OS=
  for tok in "$@"; do
    case "$tok" in
      '')
        ;;
      os=linux|os=darwin|os=windows)
        OS=${tok#os=}
        ;;
      os=win32)
        OS=windows
        ;;
      priority=*)
        PRIO=${tok#priority=}
        case "$PRIO" in ''|*[!0-9]*) PRIO=0 ;; esac
        ;;
      slots=*)
        SLOTS=${tok#slots=}
        case "$SLOTS" in ''|0*|*[!0-9]*) SLOTS=1 ;; esac
        ;;
      *[!0-9]*)
        ;;
      *)
        FLOORS=$((FLOORS+1))
        if [ "$FLOORS" = 1 ]; then MD=$tok; else MR=$tok; fi
        ;;
    esac
  done
}

# fx_transport_os <transport>: the OS a roster line without `os=` runs, from its transport.
# Prints nothing when the transport does not fix it: a relay host can be any OS (the
# picker asks it), and an unknown transport (salad, sbx, ...) is no OS at all.
fx_transport_os() {
  case "${1:-}" in
    ssh-darwin) echo darwin ;;
    ssh-win32) echo windows ;;
    ssh-unix|instabox|cloud|codespace) echo linux ;;
  esac
}

# A `codespace` roster line is `<name> codespace <owner/repo> [machine=<type>] [idle=<dur>]
# [retention=<dur>]`: one reused GitHub codespace on <owner/repo> whose display name is <name>.
# build-remote.sh creates it on first use, provisions it once and stops it after every run;
# GitHub stops it after `idle` without activity and deletes it `retention` after it stopped.
# fx_line_field <key> <default> <tokens...> -> the last <key>=<value> among the tokens, or <default>.
fx_line_field() {
  local key=$1 val=$2 tok
  shift 2
  for tok in "$@"; do
    case "$tok" in "$key"=?*) val=${tok#"$key"=} ;; esac
  done
  printf '%s\n' "$val"
}
FX_CODESPACE_MACHINE=premiumLinux

# fx_codespace_lookup <owner/repo> <display-name> -> "<codespace-name> <state>", nothing when absent.
fx_codespace_lookup() {
  gh codespace list -R "$1" --json name,displayName,state \
    -q ".[] | select(.displayName == \"$2\") | \"\(.name) \(.state)\"" 2>/dev/null | head -1
}

# fx_uname_os <uname -s output>: linux, darwin or windows; nothing for anything else.
fx_uname_os() {
  case "${1:-}" in
    Linux) echo linux ;;
    Darwin) echo darwin ;;
    MINGW*|MSYS*|CYGWIN*|Windows_NT) echo windows ;;
  esac
}

# fx_roster_better <candidate-priority> <candidate-score> <best-priority> <best-score>
# A higher priority wins over a lower load; equal priorities compare load.
fx_roster_better() {
  [ "$1" -gt "$3" ] || { [ "$1" -eq "$3" ] && [ "$2" -lt "$4" ]; }
}

fx_valid_host() {
  local h=${1:-}
  [ -n "$h" ] || return 1
  case "$h" in
    -*) return 1 ;;
    .*) return 1 ;;
    *..*) return 1 ;;
    */*) return 1 ;;
    *[!abcdefghijklmnopqrstuvwxyz0123456789.-]*) return 1 ;;
    *.) return 1 ;;
  esac
  return 0
}

# A claim name is a valid host for slot 1 or <host>@<k> for slot k>1. The slot is
# plain decimal with no leading zero and never 1, so every slot has exactly one
# name; `@` is outside the host alphabet, so a host part cannot smuggle a second one.
fx_valid_claim() {
  local n=${1:-} slot
  case "$n" in
    *@*)
      slot=${n##*@}; n=${n%@*}
      case "$slot" in ''|0*|1|*[!0-9]*) return 1 ;; esac
      ;;
  esac
  fx_valid_host "$n"
}

# fx_claim_slot_name <host> <k> -> the claim name of slot k.
fx_claim_slot_name() {
  if [ "${2:-1}" = 1 ]; then printf '%s\n' "$1"; else printf '%s@%s\n' "$1" "$2"; fi
}

# fx_claim_names <host> -> the claim names present for that host, slot 1 first. Read
# from the lock directory rather than the roster, so a release finds a slot whatever
# the roster says now.
fx_claim_names() {
  local host=${1:-} dir f n
  fx_valid_host "$host" || return 1
  dir=$(fx_lockdir)
  for f in "$dir/$host" "$dir/$host"@*; do
    [ -e "$f" ] || continue
    n=${f##*/}
    fx_valid_claim "$n" && printf '%s\n' "$n"
  done
  return 0
}

# fx_claim_find_owned <host> <pid> -> the name of the slot that pid's claim holds.
fx_claim_find_owned() {
  local host=${1:-} owner=${2:-} n dir
  dir=$(fx_lockdir)
  for n in $(fx_claim_names "$host"); do
    fx_claim_owned_file "$dir/$n" "$owner" && { printf '%s\n' "$n"; return 0; }
  done
  return 1
}

# fx_claim_release_host <host> <owner-pid|-> [lease-epoch] -> as fx_claim_release.
# Finds the caller's own slot - the pid claim naming <owner>, or the exact lease
# <lease-epoch> - and releases that one through fx_claim_release, which re-checks it
# under its guard. When no slot is the caller's, every present slot goes through
# the ownerless rules instead (only an expired lease is cleared), and a held slot
# makes the result 5. On a single-slot host that is exactly fx_claim_release <host>.
fx_claim_release_host() {
  local host=${1:-} owner=${2:-} lease=${3:-} dir names n r rc=0
  fx_valid_host "$host" || return 1
  case "$owner" in -) owner= ;; esac
  case "$lease" in ''|*[!0-9]*) lease= ;; esac
  names=$(fx_claim_names "$host")
  dir=$(fx_lockdir)
  for n in $names; do
    if [ -n "$owner" ]; then
      fx_claim_owned_file "$dir/$n" "$owner" || continue
    else
      [ -n "$lease" ] && fx_claim_lease_is "$dir/$n" "$lease" || continue
    fi
    fx_claim_release "$n" "${owner:--}" "$lease"
    return
  done
  for n in $names; do
    r=0; fx_claim_release "$n" "${owner:--}" "$lease" || r=$?
    case "$r" in
      0) ;;
      5) [ "$rc" = 1 ] || rc=5 ;;
      *) rc=1 ;;
    esac
  done
  return "$rc"
}

# fx_claim_age <path> -> seconds since the claim was last written; 1 if unknown.
fx_claim_age() {
  local m
  m=$(stat -f %m "$1" 2>/dev/null)
  case "$m" in ''|*[!0-9]*) m=$(stat -c %Y "$1" 2>/dev/null) ;; esac
  case "$m" in ''|*[!0-9]*) return 1 ;; esac
  printf '%s\n' $(( $(date +%s) - m ))
}

# fx_claim_aged <path> <grace> [held] [reapable] -> held | reapable
# A claim nobody can vouch for is still held while it is young: a remote command
# can outlive a locally killed client, and SIGKILL leaves no chance to convert the
# lease. Past FERRYX_BUILD_CLAIM_GRACE (default 120) it becomes reapable, so an
# unreadable claim cannot wedge a host for ever. The window is bounded and does not
# prevent overlap - a remote command still running when it expires is overlapped by
# the next claim. An age that cannot be established keeps the claim held.
fx_claim_aged() {
  local f=${1:-} grace=${2:-} held=${3:-malformed} reapable=${4:-stale} age
  case "$grace" in ''|*[!0-9]*) grace=120 ;; esac
  if [ "$grace" -gt 0 ]; then
    age=$(fx_claim_age "$f") || { printf '%s\n' "$held"; return 0; }
    [ "$age" -lt "$grace" ] && { printf '%s\n' "$held"; return 0; }
  fi
  printf '%s\n' "$reapable"
}

# fx_claim_state <path> -> free | live | stale | malformed
# live and malformed are held; stale is the only state another run may take away.
# A path that is not a readable regular file is malformed for good: this code did
# not write it, so no timer here may delete it.
fx_claim_state() {
  local f=${1:-} kind val grace
  [ -e "$f" ] || { printf 'free\n'; return 0; }
  [ -f "$f" ] && [ -r "$f" ] || { printf 'malformed\n'; return 0; }
  grace=${FERRYX_BUILD_CLAIM_GRACE:-120}
  read -r kind val 2>/dev/null <"$f" || :
  case "${kind:-}" in
    pid)
      case "${val:-}" in ''|*[!0-9]*) fx_claim_aged "$f" "$grace"; return 0 ;; esac
      [ "$val" -gt 0 ] 2>/dev/null || { fx_claim_aged "$f" "$grace"; return 0; }
      fx_pid_alive "$val" && { printf 'live\n'; return 0; }
      fx_claim_aged "$f" "$grace" live stale ;;
    until)
      case "${val:-}" in ''|*[!0-9]*) fx_claim_aged "$f" "$grace"; return 0 ;; esac
      if [ "$(date +%s)" -lt "$val" ]; then printf 'live\n'; else printf 'stale\n'; fi ;;
    *) fx_claim_aged "$f" "$grace" ;;
  esac
}

# The pid inside either guard layout: a file whose contents are the pid, or the
# directory the pre-repair code wrote, whose `pid` child holds it.
fx_guard_pid() {
  local g=${1:-}
  if [ -d "$g" ]; then sed -n 1p "$g/pid" 2>/dev/null; return 0; fi
  sed -n 1p "$g" 2>/dev/null
  return 0
}

# fx_claim_guard <host> -> 0 mutex held, 1 not taken (caller must not mutate).
# A hard link is the mutex: exactly one caller installs the guard name, and its pid
# travels inside the same atomic step, so the guard never exists without an owner.
# The guard serialises this file's compare-and-remove steps, so a guard held by a
# live pid is never broken - a caller that cannot take it reports failure instead -
# while a guard left by a dead pid is taken over so a crash cannot wedge the host.
fx_claim_guard() {
  local host=${1:-} dir g tmp pid age i=0
  fx_valid_claim "$host" || return 1
  dir=$(fx_lockdir); g=$dir/.$host.guard
  mkdir -p "$dir" 2>/dev/null || return 1
  while [ "$i" -lt 4 ]; do
    i=$((i + 1))
    # The pre-repair code made the guard a directory. It is honoured while its writer
    # lives, so an upgrade cannot ignore a guard an older run still holds, and it is
    # cleared once plainly abandoned so that a crash cannot wedge the host. A link is
    # never attempted here: ln(1) happily puts a link *inside* an existing directory
    # and reports success, which would read as holding a guard this call does not own.
    if [ -d "$g" ]; then
      pid=$(fx_guard_pid "$g")
      case "${pid:-}" in
        ''|*[!0-9]*) ;;
        *) fx_pid_alive "$pid" && return 1 ;;
      esac
      if [ -z "$pid" ]; then
        age=$(fx_claim_age "$g") || return 1
        [ "$age" -ge 5 ] || return 1
      fi
      tmp=$(mktemp -d "$dir/.$host.guard.XXXXXX" 2>/dev/null) || return 1
      rmdir "$tmp" 2>/dev/null
      mv -f "$g" "$tmp" 2>/dev/null || return 1
      pid=$(fx_guard_pid "$tmp")
      case "${pid:-}" in
        ''|*[!0-9]*) rm -rf "$tmp" ;;
        *) if fx_pid_alive "$pid"; then
             # Alive after all, so it keeps its guard. If the copy cannot be put
             # back, leave it and fail: deleting it would drop a live holder's
             # guard and let a second run mutate the same claim. Litter is the
             # lesser fault, and the guard name still holds a live pid anyway.
             mv -f "$tmp" "$g" 2>/dev/null || return 1
           else
             rm -rf "$tmp"
           fi ;;
      esac
      continue
    fi
    tmp=$(mktemp "$dir/.$host.guard.XXXXXX" 2>/dev/null) || return 1
    printf '%s\n' "$$" >"$tmp" 2>/dev/null || { rm -f "$tmp"; return 1; }
    if ln "$tmp" "$g" 2>/dev/null; then rm -f "$tmp"; return 0; fi
    rm -f "$tmp"
    pid=$(fx_guard_pid "$g")
    case "${pid:-}" in
      ''|*[!0-9]*) ;;
      *) fx_pid_alive "$pid" && return 1 ;;
    esac
    # Abandoned: take the guard away by rename and put it back when the copy that
    # landed turns out to belong to a live pid after all, so a guard reinstalled in
    # this instant survives. The destination must not exist - mv(1) will not replace
    # a file with a directory, and this path has to handle both layouts.
    tmp=$(mktemp -d "$dir/.$host.guard.XXXXXX" 2>/dev/null) || return 1
    rmdir "$tmp" 2>/dev/null
    mv -f "$g" "$tmp" 2>/dev/null || return 1
    pid=$(fx_guard_pid "$tmp")
    case "${pid:-}" in
      ''|*[!0-9]*) rm -rf "$tmp" ;;
      *) if fx_pid_alive "$pid"; then
           # Same rule as above: restore or fail, never delete a live guard. The
           # directory case is reachable here because $g may have become one
           # between the layout test and the rename.
           if [ -d "$tmp" ]; then
             mv -f "$tmp" "$g" 2>/dev/null || return 1
           else
             [ -e "$g" ] && return 1
             ln "$tmp" "$g" 2>/dev/null || return 1
             rm -f "$tmp"
           fi
         else
           rm -rf "$tmp"
         fi ;;
    esac
  done
  return 1
}

# Drops only the guard this pid holds: a guard broken as abandoned and taken by
# another run must survive this call, so its pid is checked first and the guard is
# removed only while it still names this process. The check and the removal are not
# atomic, so the removal is a rename and the copy is inspected once more - a guard
# reinstalled in between keeps its own name and is left alone.
fx_claim_unguard() {
  local dir g tmp pid
  dir=$(fx_lockdir); g=$dir/.${1:-}.guard
  [ "${1:-}" ] || return 0
  pid=$(fx_guard_pid "$g")
  [ "${pid:-}" = "$$" ] || return 0
  if [ -d "$g" ]; then
    rm -f "$g/pid" 2>/dev/null
    rmdir "$g" 2>/dev/null
    return 0
  fi
  tmp=$(mktemp "$dir/.${1}.guard.XXXXXX" 2>/dev/null) || return 1
  if mv -f "$g" "$tmp" 2>/dev/null; then
    pid=$(fx_guard_pid "$tmp")
    [ "${pid:-}" = "$$" ] || ln "$tmp" "$g" 2>/dev/null
  fi
  rm -f "$tmp" 2>/dev/null
  return 0
}

# fx_claim_detach <host> <check> [arg] -> 0 claim removed, 1 left in place, 2 error.
# The one way this file removes a claim, and the caller must hold fx_claim_guard for
# the host. The rename takes the name away in a single step, so a run hard-linking
# its own claim either lost that link (the name was taken) or wins a name that is
# already free - never the claim this call is about to delete. The file that lands
# under the temporary name is judged again by <check> and put back when it no longer
# qualifies, so a lost race leaves the lock directory as it was rather than
# discarding a claim installed in the same instant. There is no unconditional rm on
# a claim name anywhere in this file.
fx_claim_detach() {
  local host=${1:-} check=${2:-} arg=${3:-} dir f tomb
  fx_valid_claim "$host" || return 2
  [ -n "$check" ] || return 2
  dir=$(fx_lockdir); f=$dir/$host
  [ -f "$f" ] || return 1
  tomb=$(mktemp "$dir/.$host.tomb.XXXXXX" 2>/dev/null) || return 2
  if ! mv -f "$f" "$tomb" 2>/dev/null; then
    rm -f "$tomb" 2>/dev/null
    [ -e "$f" ] || return 1
    return 2
  fi
  if "$check" "$tomb" "$arg"; then
    rm -f "$tomb" 2>/dev/null
    return 0
  fi
  ln "$tomb" "$f" 2>/dev/null
  rm -f "$tomb" 2>/dev/null
  return 1
}

# The only claim state another run may take over.
fx_claim_reapable() {
  [ "$(fx_claim_state "${1:-}")" = stale ]
}

# A wall-clock lease whose window has closed. The one claim a release may clear
# without an owner: the reservation this code made has run out, and an expired
# lease is the only claim whose end is a fact rather than an assumption. A `pid`
# claim is never in this class - its owner dying says nothing about the remote
# command it covered, which is why only an acquire may reap that one.
fx_claim_lease_expired() {
  local f=${1:-} kind val
  [ -f "$f" ] && [ -r "$f" ] || return 1
  read -r kind val 2>/dev/null <"$f" || :
  [ "${kind:-}" = until ] || return 1
  case "${val:-}" in ''|*[!0-9]*) return 1 ;; esac
  [ "$(date +%s)" -lt "$val" ] && return 1
  return 0
}

# fx_claim_owned_file <path> <pid> -> true when <path> is exactly that pid's claim.
fx_claim_owned_file() {
  local f=${1:-} want=${2:-} kind val
  [ -n "$want" ] || return 1
  [ -f "$f" ] && [ -r "$f" ] || return 1
  read -r kind val 2>/dev/null <"$f" || :
  [ "${kind:-}" = pid ] && [ "${val:-}" = "$want" ]
}

# fx_claim_lease_is <path> <epoch> -> true when <path> is exactly the `until <epoch>` lease
# the picker issued. The epoch is that lease's token: the picker prints it when it claims,
# so only a caller that was handed it can end the lease before it runs out.
fx_claim_lease_is() {
  local f=${1:-} want=${2:-} kind val
  case "$want" in ''|*[!0-9]*) return 1 ;; esac
  [ -f "$f" ] && [ -r "$f" ] || return 1
  read -r kind val 2>/dev/null <"$f" || :
  [ "${kind:-}" = until ] && [ "${val:-}" = "$want" ]
}

# fx_claim_install <host> <payload> -> 0 installed, 2 already held, 1 error.
# The link is only attempted when the name is absent. ln(1) reports success when its
# second argument is an existing directory, putting the link *inside* it, so this
# check is what stops a stray directory from reading as a host this run now owns.
fx_claim_install() {
  local host=${1:-} payload=${2:-} dir f tmp
  dir=$(fx_lockdir); f=$dir/$host
  [ -e "$f" ] && return 2
  tmp=$(mktemp "$dir/.$host.new.XXXXXX" 2>/dev/null) || return 1
  printf '%s\n' "$payload" >"$tmp" 2>/dev/null || { rm -f "$tmp"; return 1; }
  if ln "$tmp" "$f" 2>/dev/null; then rm -f "$tmp"; return 0; fi
  rm -f "$tmp"
  return 2
}

# fx_claim_acquire <host> <payload> -> 0 acquired, 2 held, 1 error.
# The hard link is the mutual exclusion: it fails atomically when the claim exists,
# so a burst of acquirers resolves on the link alone and only a stale claim ever
# needs the guard. A reap is a compare-and-remove under that guard, never a bare rm,
# so it cannot drop a claim a concurrent acquirer installed in the same instant.
fx_claim_acquire() {
  local host=${1:-} payload=${2:-} dir f attempt=0 drc=0 irc=0
  fx_valid_claim "$host" || return 1
  dir=$(fx_lockdir); mkdir -p "$dir" 2>/dev/null || return 1
  f=$dir/$host
  while [ "$attempt" -lt 4 ]; do
    attempt=$((attempt + 1))
    irc=0
    fx_claim_install "$host" "$payload" || irc=$?
    [ "$irc" = 0 ] && return 0
    [ "$irc" = 2 ] || return 1
    case $(fx_claim_state "$f") in
      live|malformed) return 2 ;;
    esac
    fx_claim_guard "$host" || return 2
    [ "$(fx_claim_state "$f")" = stale ] || { fx_claim_unguard "$host"; continue; }
    drc=0
    fx_claim_detach "$host" fx_claim_reapable || drc=$?
    fx_claim_unguard "$host"
    [ "$drc" = 0 ] || { [ "$drc" = 1 ] && continue; return 1; }
  done
  return 2
}

# fx_claim_release <host> <owner-pid|-> [lease-epoch] -> 0 released or nothing to release,
# 5 refused, 1 error.
# Only the pid named in a claim may release it, and the compare plus the rename
# happen under the guard, so a release cannot discard a claim another run installed
# in that instant. A live `until` lease is released by the epoch the picker printed
# when it issued it, the only thing that ties a lease to the caller that took it.
# Otherwise an ownerless call (`-`) clears an expired `until` lease and nothing
# else - a `pid` claim whose owner died, and a claim that cannot be parsed, both
# stay: a release is the optional path, so it is the narrow one, and only an acquire
# that actually wants the host may reap those. `--force` is accepted for callers that
# still pass it and changes nothing; this function never removes a claim it does not
# own.
fx_claim_release() {
  local host=${1:-} owner=${2:-} lease=${3:-} dir f drc=0
  fx_valid_claim "$host" || return 1
  dir=$(fx_lockdir); f=$dir/$host
  case "$owner" in -|'') owner= ;; esac
  case "$lease" in ''|*[!0-9]*) lease= ;; esac
  fx_claim_guard "$host" || return 1
  # Re-read under the guard: another run may have taken the claim away, or replaced
  # it with one of its own, since this call was made.
  if [ ! -e "$f" ]; then
    fx_claim_unguard "$host"; return 0
  fi
  if [ -n "$owner" ]; then
    fx_claim_detach "$host" fx_claim_owned_file "$owner" || drc=$?
  elif [ -n "$lease" ] && fx_claim_lease_is "$f" "$lease"; then
    fx_claim_detach "$host" fx_claim_lease_is "$lease" || drc=$?
  elif fx_claim_lease_expired "$f"; then
    fx_claim_detach "$host" fx_claim_lease_expired || drc=$?
  else
    fx_claim_unguard "$host"; return 5
  fi
  fx_claim_unguard "$host"
  case "$drc" in
    0) return 0 ;;
    1) return 5 ;;
    *) return 1 ;;
  esac
}

# Single-quote one argv word for sh, bash, zsh and Git Bash alike; the escaped
# quote is what keeps a word whole through the remote shell.
fx_shquote() {
  local s=${1//\'/\'\\\'\'}
  printf "'%s'" "$s"
}

fx_quote_argv() {
  local out="" a
  for a in "$@"; do out="$out$(fx_shquote "$a") "; done
  printf '%s' "${out% }"
}

# Remote run heartbeats. A command build-remote.sh starts on a host writes the current
# epoch to $FX_RUN_DIR/<claim> every FX_RUN_BEAT seconds for exactly as long as the
# command runs, and removes the file when it ends. The picker reads these on the host
# itself, so a command that outlives its local driver (killed client, dropped link)
# keeps its slot busy for every picker on every machine until it really ends, and no
# wall-clock lease has to guess how long that is. A heartbeat older than FX_RUN_FRESH
# belongs to a run that died without cleaning up, and the picker deletes it.
# /tmp is the same directory for Git Bash and PowerShell on Windows (%TEMP%).
# FERRYX_BUILD_RUN_DIR moves it for tests; the Windows probe always reads %TEMP%.
FX_RUN_DIR=${FERRYX_BUILD_RUN_DIR:-/tmp/ferryx-build-runs}
FX_RUN_BEAT=20
FX_RUN_FRESH=90

# fx_remote_run_script <claim> <command> -> a bash script that runs <command> under
# that claim's heartbeat and exits with <command>'s status. The command gets /dev/null
# as stdin: transports feed the script itself on stdin, which the command must not eat.
fx_remote_run_script() {
  local claim=$1 cmd=$2
  cat <<SCRIPT
fx_rd=$FX_RUN_DIR; fx_m=\$fx_rd/$claim
mkdir -p "\$fx_rd" 2>/dev/null
date +%s >"\$fx_m" 2>/dev/null
(
$cmd
) </dev/null &
fx_p=\$!
( while kill -0 "\$fx_p" 2>/dev/null; do date +%s >"\$fx_rd/.$claim.\$\$" 2>/dev/null && mv -f "\$fx_rd/.$claim.\$\$" "\$fx_m" 2>/dev/null; sleep $FX_RUN_BEAT; done ) </dev/null >/dev/null 2>&1 &
fx_h=\$!
wait "\$fx_p"; fx_s=\$?
kill "\$fx_h" 2>/dev/null; rm -f "\$fx_m" "\$fx_rd/.$claim."*
exit "\$fx_s"
SCRIPT
}

fx_marker_status() {
  sed -n 's/^__FERRYX_EXIT__\([0-9][0-9]*\)$/\1/p' "${1:-/dev/null}" 2>/dev/null | tail -1
}

# A legacy picker can overwrite a claim between acquisition and first use.
fx_claim_owned_by() {
  local host=${1:-} owner=${2:-} f kind val
  fx_valid_claim "$host" || return 1
  [ -n "$owner" ] || return 1
  f=$(fx_lockdir)/$host
  [ -f "$f" ] && [ -r "$f" ] || return 1
  read -r kind val 2>/dev/null <"$f"
  [ "${kind:-}" = pid ] && [ "${val:-}" = "$owner" ]
}
