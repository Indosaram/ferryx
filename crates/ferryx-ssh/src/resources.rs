//! Machine-wide resource sample for an SSH host, which has no remote gateway to ask.

use std::time::Duration;

use super::runtime::{parse_fields, parse_fields_lossy, RemoteEnvironment, RemotePlatform};
use super::{direct, SshHost};
use ferryx_daemon_client::daemon::resource_usage::{
    sanitize_process_name, truncate_process_list, HostResourceSnapshot, ProcessListSnapshot,
    ProcessResourceInfo, ProcessResourceUsage, MAX_REPORTED_PROCESSES,
};
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};

const PROBE_DEADLINE: Duration = Duration::from_secs(12);
const FIELD_COUNT: usize = 10;
const MAX_SSH_TOP_PROCESSES: usize = 12;
const PROCESS_OUTPUT_LIMIT: usize = 512 * 1024;
const PROCESS_FIELD_COUNT: usize = 3;
const KILL_FIELD_COUNT: usize = 2;

pub async fn sample(
    host: &SshHost,
    environment: &RemoteEnvironment,
) -> Result<HostResourceSnapshot, IpcError> {
    let marker = format!("FERRYX_RESOURCES_V1_{}", uuid::Uuid::new_v4().simple());
    let script = probe_script(environment.platform, &marker);
    let plan = direct::ssh_plan(host, environment.executor.command(&script), false)?;
    let output = direct::bounded_output(&plan, PROBE_DEADLINE)
        .await
        .map_err(|mut err| {
            let details = err.details.get_or_insert_with(|| serde_json::json!({}));
            details["stage"] = "resources".into();
            err
        })?;
    let fields = parse_fields(&output, &marker, FIELD_COUNT)?;
    Ok(snapshot_from_fields(environment.platform, &fields))
}

pub async fn sample_processes(
    host: &SshHost,
    environment: &RemoteEnvironment,
) -> Result<ProcessListSnapshot, IpcError> {
    let marker = format!("FERRYX_PROCS_V1_{}", uuid::Uuid::new_v4().simple());
    let script = process_probe_script(environment.platform, &marker);
    let plan = direct::ssh_plan(host, environment.executor.command(&script), false)?;
    let output = direct::bounded_output_with_limit(&plan, PROBE_DEADLINE, PROCESS_OUTPUT_LIMIT)
        .await
        .map_err(|mut err| {
            let details = err.details.get_or_insert_with(|| serde_json::json!({}));
            details["stage"] = "processes".into();
            err
        })?;
    let fields = parse_fields_lossy(&output, &marker, PROCESS_FIELD_COUNT)?;
    let remote_total = fields[1].trim().parse::<u32>().ok();
    Ok(parse_process_list(
        environment.platform,
        &fields[0],
        remote_total,
        &fields[2],
    ))
}

pub async fn kill_process(
    host: &SshHost,
    environment: &RemoteEnvironment,
    pid: u32,
    started_at: Option<u64>,
) -> Result<(), IpcError> {
    validate_ssh_kill_pid(environment.platform, pid)?;
    let marker = format!("FERRYX_KILL_V1_{}", uuid::Uuid::new_v4().simple());
    let script = kill_process_script(environment.platform, &marker, pid, started_at);
    let plan = direct::ssh_plan(host, environment.executor.command(&script), false)?;
    let output = direct::bounded_output(&plan, PROBE_DEADLINE)
        .await
        .map_err(|mut err| {
            let details = err.details.get_or_insert_with(|| serde_json::json!({}));
            details["stage"] = "kill_process".into();
            err
        })?;
    let fields = parse_fields(&output, &marker, KILL_FIELD_COUNT)?;
    map_kill_status(pid, fields[0], fields[1])
}

fn validate_ssh_kill_pid(platform: RemotePlatform, pid: u32) -> Result<(), IpcError> {
    if pid == 0 || pid > i32::MAX as u32 {
        return Err(IpcError::new(
            IpcErrorCode::InvalidArgument,
            format!("Invalid process id {pid}"),
        ));
    }
    let protected = match platform {
        RemotePlatform::Posix => pid <= 1,
        RemotePlatform::Windows => pid <= 4,
    };
    if protected {
        return Err(IpcError::new(
            IpcErrorCode::ProcessProtected,
            format!("Process {pid} is a protected system process"),
        ));
    }
    Ok(())
}

fn process_probe_script(platform: RemotePlatform, marker: &str) -> String {
    match platform {
        RemotePlatform::Posix => format!(
            concat!(
                "TZ=UTC0; LC_ALL=C; export TZ LC_ALL; ",
                "if [ -r /proc/1/stat ] && ps -p $$ -o pid=,ppid=,pcpu=,rss=,comm= >/dev/null 2>&1; then ",
                "rows=$(ps -eo pid=,ppid=,pcpu=,rss=,comm= 2>/dev/null | tr -d '\\000'); ",
                "if [ -n \"$rows\" ]; then ",
                "total=$(printf '%s\\n' \"$rows\" | awk 'NF>=5{{n++}} END{{print n+0}}'); ",
                "printf '{marker}\\000proc\\000%s\\000' \"$total\"; ",
                "printf '%s\\n' \"$rows\" | sort -k4,4nr | ",
                "awk 'NF>=5 {{ if (NR<=1000 || ($3+0)>=0.5) {{ if (++emitted<=1200) {{ ",
                "pid=$1; ppid=$2; cpu=$3; rss=$4; ",
                "st=\"\"; sf=\"/proc/\" pid \"/stat\"; ",
                "if ((getline line < sf) > 0) {{ ",
                "close(sf); idx=0; for(i=length(line);i>=1;i--) if (substr(line,i,1)==\")\") {{ idx=i; break; }} ",
                "if (idx>0) {{ split(substr(line,idx+2),f,\" \"); st=f[20]; }} ",
                "}} else {{ close(sf); }} ",
                "sub(/^[[:space:]]*[^[:space:]]+[[:space:]]+[^[:space:]]+[[:space:]]+[^[:space:]]+[[:space:]]+[^[:space:]]+[[:space:]]+/, \"\"); ",
                "printf \"%s\\t%s\\t%s\\t%s\\t%s\\t%s\\n\", pid, ppid, cpu, rss, st, $0; ",
                "}} }} }}'; ",
                "printf '\\000'; ",
                "else printf '{marker}\\000unavailable\\0000\\000\\000'; fi; ",
                "elif ps -p $$ -o pid=,ppid=,pcpu=,rss=,lstart=,comm= >/dev/null 2>&1; then ",
                "rows=$(ps -eo pid=,ppid=,pcpu=,rss=,lstart=,comm= 2>/dev/null | tr -d '\\000'); ",
                "if [ -n \"$rows\" ]; then ",
                "total=$(printf '%s\\n' \"$rows\" | awk 'NF>=10{{n++}} END{{print n+0}}'); ",
                "printf '{marker}\\000lstart\\000%s\\000' \"$total\"; ",
                "printf '%s\\n' \"$rows\" | sort -k4,4nr | awk 'NF>=10 && (NR<=1000 || ($3+0)>=0.5) {{ if (++emitted<=1200) print }}'; ",
                "printf '\\000'; ",
                "else printf '{marker}\\000unavailable\\0000\\000\\000'; fi; ",
                "elif ps -eo pid=,ppid=,pcpu=,rss=,comm= >/dev/null 2>&1; then ",
                "rows=$(ps -eo pid=,ppid=,pcpu=,rss=,comm= 2>/dev/null | tr -d '\\000'); ",
                "if [ -n \"$rows\" ]; then ",
                "total=$(printf '%s\\n' \"$rows\" | awk 'NF>=5{{n++}} END{{print n+0}}'); ",
                "printf '{marker}\\000basic\\000%s\\000' \"$total\"; ",
                "printf '%s\\n' \"$rows\" | sort -k4,4nr | awk 'NF>=5 && (NR<=1000 || ($3+0)>=0.5) {{ if (++emitted<=1200) print }}'; ",
                "printf '\\000'; ",
                "else printf '{marker}\\000unavailable\\0000\\000\\000'; fi; ",
                "elif [ -r /proc/1/stat ]; then ",
                "pg=$(getconf PAGESIZE 2>/dev/null || echo 4096); ",
                "rows=$(awk -v pg=\"$pg\" '{{ ",
                "idx=0; for(i=length($0);i>=1;i--) if (substr($0,i,1)==\")\") {{ idx=i; break; }} ",
                "lp=index($0,\"(\"); ",
                "if (lp>0 && idx>lp) {{ ",
                "pid=substr($0,1,lp-2)+0; comm=substr($0,lp+1,idx-lp-1); ",
                "split(substr($0,idx+2),f,\" \"); ",
                "rss_kb=int((f[22]+0)*pg/1024); ",
                "printf \"%d\\t%d\\t\\t%d\\t%s\\t%s\\n\", pid, f[2]+0, rss_kb, f[20], comm; ",
                "}} }}' /proc/[0-9]*/stat 2>/dev/null | tr -d '\\000'); ",
                "if [ -n \"$rows\" ]; then ",
                "total=$(printf '%s\\n' \"$rows\" | awk 'END{{print NR+0}}'); ",
                "printf '{marker}\\000proc\\000%s\\000' \"$total\"; ",
                "printf '%s\\n' \"$rows\" | sort -t \"$(printf '\\t')\" -k4,4nr | head -n 1200; ",
                "printf '\\000'; ",
                "else printf '{marker}\\000unavailable\\0000\\000\\000'; fi; ",
                "else ",
                "printf '{marker}\\000unavailable\\0000\\000\\000'; ",
                "fi"
            ),
            marker = marker
        ),
        RemotePlatform::Windows => format!(
            concat!(
                "try {{ ",
                "$all=@(Get-CimInstance Win32_Process -ErrorAction Stop); ",
                "$total=$all.Count; ",
                "[Console]::Write(('{}','cim',[string]$total,'' -join [char]0)); ",
                "$all | Sort-Object -Property WorkingSetSize -Descending | Select-Object -First 1000 | ForEach-Object {{ ",
                "$ct=''; ",
                "if ($null -ne $_.CreationDate) {{ try {{ $us=[int64][Math]::Floor(([decimal]$_.CreationDate.ToFileTimeUtc() - 116444736000000000) / 10); if ($us -lt 0) {{ $us=0 }}; $ct=[string]$us }} catch {{}} }}; ",
                "$n=if ($null -ne $_.Name) {{ [string]$_.Name -replace \"[\\r\\n\\t\\0]\",' ' }} else {{ '' }}; ",
                "[Console]::WriteLine(('' + $_.ProcessId + \"`t\" + $_.ParentProcessId + \"`t\" + $_.WorkingSetSize + \"`t\" + $ct + \"`t\" + $n)) ",
                "}}; ",
                "[Console]::Write([char]0) ",
                "}} catch {{ ",
                "[Console]::Write(('{}','unavailable','0','' -join [char]0)); ",
                "[Console]::Write([char]0) ",
                "}}"
            ),
            marker, marker
        ),
    }
}

fn kill_process_script(
    platform: RemotePlatform,
    marker: &str,
    pid: u32,
    started_at: Option<u64>,
) -> String {
    match platform {
        RemotePlatform::Posix => {
            let kill_block = format!(
                concat!(
                    "err=$(kill -KILL {pid} 2>&1); rc=$?; ",
                    "if [ \"$rc\" -eq 0 ]; then printf '{marker}\\000OK\\000\\000'; ",
                    "else ",
                    "case \"$err\" in ",
                    "*[Nn]o\\ such\\ process*|*ESRCH*) printf '{marker}\\000NOT_FOUND\\000\\000' ;; ",
                    "*[Oo]peration\\ not\\ permitted*|*[Pp]ermission\\ denied*|*EPERM*) printf '{marker}\\000PERMISSION_DENIED\\000\\000' ;; ",
                    "*) printf '{marker}\\000ERROR\\000%s\\000' \"$(printf '%s' \"$err\" | tr -d '\\000\\r\\n')\" ;; ",
                    "esac; ",
                    "fi"
                ),
                pid = pid,
                marker = marker,
            );
            let body = if let Some(expected) = started_at {
                format!(
                    concat!(
                        "if [ -r /proc/1/stat ]; then ",
                        "if [ -r /proc/{pid}/stat ]; then ",
                        "st=$(awk '{{ idx=0; for(i=length($0);i>=1;i--) if (substr($0,i,1)==\")\") {{ idx=i; break; }} ",
                        "if (idx>0) {{ split(substr($0,idx+2),f,\" \"); print f[20]; }} }}' /proc/{pid}/stat 2>/dev/null); ",
                        "if [ \"$st\" = \"{expected}\" ]; then {kill_block}; ",
                        "else printf '{marker}\\000IDENTITY_MISMATCH\\000\\000'; fi; ",
                        "else ",
                        "err=$(kill -0 {pid} 2>&1); rc=$?; ",
                        "if [ \"$rc\" -eq 0 ]; then printf '{marker}\\000IDENTITY_MISMATCH\\000\\000'; ",
                        "else case \"$err\" in ",
                        "*[Oo]peration\\ not\\ permitted*|*[Pp]ermission\\ denied*|*EPERM*) printf '{marker}\\000PERMISSION_DENIED\\000\\000' ;; ",
                        "*) printf '{marker}\\000NOT_FOUND\\000\\000' ;; ",
                        "esac; fi; ",
                        "fi; ",
                        "else ",
                        "ls=$(TZ=UTC0 LC_ALL=C ps -p {pid} -o lstart= 2>/dev/null | ",
                        "awk 'NR==1 && NF>=5 {{ m=index(\"JanFebMarAprMayJunJulAugSepOctNovDec\",$2); ",
                        "if(m>0 && (m-1)%3==0) {{ split($4,t,\":\"); ",
                        "printf \"%04d%02d%02d%02d%02d%02d\", $5, (m-1)/3+1, $3, t[1], t[2], t[3]; }} }}'); ",
                        "if [ -z \"$ls\" ]; then ",
                        "err=$(kill -0 {pid} 2>&1); rc=$?; ",
                        "if [ \"$rc\" -eq 0 ]; then printf '{marker}\\000IDENTITY_MISMATCH\\000\\000'; ",
                        "else case \"$err\" in ",
                        "*[Oo]peration\\ not\\ permitted*|*[Pp]ermission\\ denied*|*EPERM*) printf '{marker}\\000PERMISSION_DENIED\\000\\000' ;; ",
                        "*) printf '{marker}\\000NOT_FOUND\\000\\000' ;; ",
                        "esac; fi; ",
                        "elif [ \"$ls\" != \"{expected}\" ]; then ",
                        "printf '{marker}\\000IDENTITY_MISMATCH\\000\\000'; ",
                        "else ",
                        "{kill_block}; ",
                        "fi; ",
                        "fi"
                    ),
                    pid = pid,
                    marker = marker,
                    expected = expected,
                    kill_block = kill_block,
                )
            } else {
                kill_block
            };
            format!(
                concat!(
                    "TZ=UTC0; LC_ALL=C; export TZ LC_ALL; ",
                    "if [ \"{pid}\" -eq \"$$\" ] || [ \"{pid}\" -eq \"$PPID\" ]; then ",
                    "printf '{marker}\\000PROTECTED\\000shell\\000'; ",
                    "else ",
                    "{body}; ",
                    "fi"
                ),
                pid = pid,
                marker = marker,
                body = body,
            )
        }
        RemotePlatform::Windows => {
            let stop_block = format!(
                concat!(
                    "try {{ Stop-Process -Id {pid} -Force -ErrorAction Stop; $status='OK' }} ",
                    "catch {{ ",
                    "$msg=[string]$_.Exception.Message; ",
                    "if (($_.Exception -is [System.ComponentModel.Win32Exception] -and $_.Exception.NativeErrorCode -eq 5) -or $_.Exception -is [System.UnauthorizedAccessException] -or $_.CategoryInfo.Category -eq 'PermissionDenied' -or $msg -match 'Access is denied') {{ $status='PERMISSION_DENIED' }} ",
                    "elseif ($_.FullyQualifiedErrorId -like 'NoProcessFoundForGivenId*' -or $_.CategoryInfo.Category -eq 'ObjectNotFound' -or $msg -match 'Cannot find a process') {{ $status='NOT_FOUND' }} ",
                    "else {{ $status='ERROR'; $detail=($msg -replace \"[\\r\\n\\0]\",' ') }} ",
                    "}}"
                ),
                pid = pid,
            );
            let inner_block = if let Some(expected) = started_at {
                format!(
                    concat!(
                        "$ct=''; if ($null -ne $p.CreationDate) {{ try {{ $us=[int64][Math]::Floor(([decimal]$p.CreationDate.ToFileTimeUtc() - 116444736000000000) / 10); if ($us -lt 0) {{ $us=0 }}; $ct=[string]$us }} catch {{}} }}; ",
                        "if ($ct -ne '{expected}') {{ $status='IDENTITY_MISMATCH' }} else {{ {stop_block} }}"
                    ),
                    expected = expected,
                    stop_block = stop_block,
                )
            } else {
                stop_block
            };
            format!(
                concat!(
                    "$status='ERROR'; $detail=''; ",
                    "if ({pid} -eq $PID) {{ $status='PROTECTED'; $detail='shell' }} else {{ ",
                    "$p=Get-CimInstance Win32_Process -Filter 'ProcessId={pid}' -ErrorAction SilentlyContinue; ",
                    "if ($null -eq $p) {{ $status='NOT_FOUND' }} else {{ {inner_block} }} ",
                    "}}; ",
                    "[Console]::Write(('{marker}',$status,$detail,'' -join [char]0))"
                ),
                pid = pid,
                marker = marker,
                inner_block = inner_block,
            )
        }
    }
}

fn map_kill_status(pid: u32, status: &str, detail: &str) -> Result<(), IpcError> {
    let pid_details = || serde_json::json!({ "pid": pid });
    match status.trim() {
        "OK" => Ok(()),
        "NOT_FOUND" => Err(IpcError::new(
            IpcErrorCode::ProcessNotFound,
            format!("Process {pid} is no longer running"),
        )
        .with_details(pid_details())),
        "PROTECTED" => Err(IpcError::new(
            IpcErrorCode::ProcessProtected,
            format!("Process {pid} is protected"),
        )
        .with_details(pid_details())),
        "IDENTITY_MISMATCH" => Err(IpcError::new(
            IpcErrorCode::ProcessIdentityMismatch,
            format!("Process {pid} identity changed since it was sampled"),
        )
        .with_details(pid_details())),
        "PERMISSION_DENIED" => Err(IpcError::new(
            IpcErrorCode::PermissionDenied,
            format!("Permission denied to terminate process {pid}"),
        )
        .with_details(pid_details())),
        other => {
            let msg = if detail.trim().is_empty() {
                format!("Failed to terminate process {pid} ({other})")
            } else {
                format!("Failed to terminate process {pid}: {}", detail.trim())
            };
            Err(IpcError::new(IpcErrorCode::IoError, msg).with_details(pid_details()))
        }
    }
}

fn parse_process_list(
    platform: RemotePlatform,
    mode: &str,
    remote_total: Option<u32>,
    raw: &str,
) -> ProcessListSnapshot {
    let mode = mode.trim();
    if mode == "unavailable" {
        return ProcessListSnapshot {
            sampled_at_ms: now_millis(),
            platform: platform_name(platform).to_string(),
            total_count: 0,
            truncated: false,
            processes: Vec::new(),
            unavailable: vec!["processTable".to_string()],
        };
    }
    let mut processes = match platform {
        RemotePlatform::Posix if mode == "proc" => parse_posix_proc_processes(raw),
        RemotePlatform::Posix => parse_posix_processes(mode == "lstart", raw),
        RemotePlatform::Windows => parse_windows_processes(raw),
    };
    let parsed_count = u32::try_from(processes.len()).unwrap_or(u32::MAX);
    let total_count = remote_total.unwrap_or(parsed_count).max(parsed_count);
    let truncated_locally = truncate_process_list(&mut processes, MAX_REPORTED_PROCESSES);
    let truncated = truncated_locally || (total_count as usize > processes.len());
    let mut unavailable = Vec::new();
    if platform == RemotePlatform::Windows {
        unavailable.push("processCpuPercent".to_string());
    }
    ProcessListSnapshot {
        sampled_at_ms: now_millis(),
        platform: platform_name(platform).to_string(),
        total_count,
        truncated,
        processes,
        unavailable,
    }
}

fn parse_lstart_tokens(tokens: &[&str]) -> Option<u64> {
    if tokens.len() < 5 {
        return None;
    }
    let month: u64 = match tokens[1] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let day: u64 = tokens[2].parse().ok()?;
    let mut hms = tokens[3].split(':');
    let hour: u64 = hms.next()?.parse().ok()?;
    let min: u64 = hms.next()?.parse().ok()?;
    let sec: u64 = hms.next()?.parse().ok()?;
    let year: u64 = tokens[4].parse().ok()?;
    if !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    Some(
        year * 10_000_000_000
            + month * 100_000_000
            + day * 1_000_000
            + hour * 10_000
            + min * 100
            + sec,
    )
}

fn split_n_ws_tokens(line: &str, count: usize) -> Option<(Vec<&str>, &str)> {
    let mut tokens = Vec::with_capacity(count);
    let mut rest = line.trim_start();
    for _ in 0..count {
        if rest.is_empty() {
            return None;
        }
        let end = rest.find(char::is_whitespace)?;
        tokens.push(&rest[..end]);
        rest = rest[end..].trim_start();
    }
    Some((tokens, rest))
}

fn parse_posix_proc_processes(raw: &str) -> Vec<ProcessResourceInfo> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.trim().is_empty() {
            continue;
        }
        let mut cols = trimmed.splitn(6, '\t');
        let Some(pid_raw) = cols.next() else { continue };
        let Some(ppid_raw) = cols.next() else {
            continue;
        };
        let Some(cpu_raw) = cols.next() else { continue };
        let Some(rss_raw) = cols.next() else { continue };
        let Some(started_raw) = cols.next() else {
            continue;
        };
        let Some(comm_raw) = cols.next() else {
            continue;
        };
        let Ok(pid) = pid_raw.trim().parse::<u32>() else {
            continue;
        };
        let parent_pid = ppid_raw.trim().parse::<u32>().unwrap_or(0);
        let cpu_percent = parse_f32(cpu_raw);
        let resident_bytes = rss_raw
            .trim()
            .parse::<u64>()
            .ok()
            .map(|kb| kb.saturating_mul(1024));
        let started_at = started_raw.trim().parse::<u64>().ok();
        let cleaned = sanitize_process_name(comm_raw);
        let name = if cleaned.is_empty() {
            format!("pid-{pid}")
        } else {
            cleaned
        };
        out.push(ProcessResourceInfo {
            pid,
            parent_pid,
            name,
            started_at,
            cpu_percent,
            resident_bytes,
            session_id: None,
            protected: pid <= 1,
        });
    }
    out
}

fn parse_posix_processes(has_lstart: bool, raw: &str) -> Vec<ProcessResourceInfo> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let token_count = if has_lstart { 9 } else { 4 };
        let Some((tokens, comm_rest)) = split_n_ws_tokens(trimmed, token_count) else {
            continue;
        };
        let Ok(pid) = tokens[0].parse::<u32>() else {
            continue;
        };
        let parent_pid = tokens[1].parse::<u32>().unwrap_or(0);
        let cpu_percent = parse_f32(tokens[2]);
        let resident_bytes = tokens[3]
            .parse::<u64>()
            .ok()
            .map(|kb| kb.saturating_mul(1024));
        let started_at = if has_lstart {
            parse_lstart_tokens(&tokens[4..9])
        } else {
            None
        };
        let cleaned = sanitize_process_name(comm_rest);
        let name = if cleaned.is_empty() {
            format!("pid-{pid}")
        } else {
            cleaned
        };
        out.push(ProcessResourceInfo {
            pid,
            parent_pid,
            name,
            started_at,
            cpu_percent,
            resident_bytes,
            session_id: None,
            protected: pid <= 1,
        });
    }
    out
}

fn parse_windows_processes(raw: &str) -> Vec<ProcessResourceInfo> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.trim().is_empty() {
            continue;
        }
        let mut cols = trimmed.splitn(5, '\t');
        let Some(pid_raw) = cols.next() else { continue };
        let Some(ppid_raw) = cols.next() else {
            continue;
        };
        let Some(rss_raw) = cols.next() else { continue };
        let Some(started_raw) = cols.next() else {
            continue;
        };
        let Some(name_raw) = cols.next() else {
            continue;
        };
        let Ok(pid) = pid_raw.trim().parse::<u32>() else {
            continue;
        };
        let parent_pid = ppid_raw.trim().parse::<u32>().unwrap_or(0);
        let resident_bytes = parse_u64(rss_raw);
        let started_at = started_raw.trim().parse::<u64>().ok();
        let cleaned = sanitize_process_name(name_raw);
        let name = if cleaned.is_empty() {
            format!("pid-{pid}")
        } else {
            cleaned
        };
        out.push(ProcessResourceInfo {
            pid,
            parent_pid,
            name,
            started_at,
            cpu_percent: None,
            resident_bytes,
            session_id: None,
            protected: pid <= 4,
        });
    }
    out
}

fn probe_script(platform: RemotePlatform, marker: &str) -> String {
    match platform {
        RemotePlatform::Posix => format!(
            concat!(
                "LC_ALL=C; export LC_ALL; ",
                "cpu=$( {{ getconf _NPROCESSORS_ONLN 2>/dev/null || nproc 2>/dev/null; }} | head -n1 ); \
                 load=$( awk '{{print $1}}' /proc/loadavg 2>/dev/null || sysctl -n vm.loadavg 2>/dev/null | awk '{{print $2}}' 2>/dev/null ); ",
                "mem_total=$( {{ awk '/^MemTotal:/ {{print $2*1024; exit}}' /proc/meminfo 2>/dev/null || \
                     sysctl -n hw.memsize 2>/dev/null; }} | head -n1 ); ",
                "mem_avail=$( awk '/^MemAvailable:/ {{print $2*1024; exit}}' /proc/meminfo 2>/dev/null ); ",
                "swap_total=$( {{ awk '/^SwapTotal:/ {{print $2*1024; exit}}' /proc/meminfo 2>/dev/null || \
                     sysctl -n vm.swapusage 2>/dev/null | sed -n 's/.*total = \\([0-9.]*\\)M.*/\\1/p' | \
                     awk '{{if ($1 != \"\") printf \"%.0f\", $1*1048576}}'; }} | head -n1 ); ",
                "swap_used=$( {{ awk '/^SwapFree:/ {{print $2*1024; exit}}' /proc/meminfo 2>/dev/null || \
                     sysctl -n vm.swapusage 2>/dev/null | sed -n 's/.*used = \\([0-9.]*\\)M.*/\\1/p' | \
                     awk '{{if ($1 != \"\") printf \"%.0f\", $1*1048576}}'; }} | head -n1 ); ",
                "procs=$( ps -A 2>/dev/null | wc -l | tr -d ' ' ); ",
                "disk=$( df -kP . 2>/dev/null | awk 'NR==2 {{print $2*1024\" \"$4*1024}}' ); ",
                "top_procs=$( ps -axo pid=,pcpu=,rss=,comm= 2>/dev/null | awk '\
                 NF >= 4 {{ n++; line[n]=$0; pid[n]=$1; cpu[n]=$2+0; rss[n]=$3+0 }} \
                 END {{ \
                   out=0; \
                   for (k=1; k<=6; k++) {{ \
                     best=0; \
                     for (i=1; i<=n; i++) {{ \
                       if (used[pid[i]] || cpu[i] < 0.5) continue; \
                       if (!best || cpu[i] > cpu[best] || (cpu[i] == cpu[best] && rss[i] > rss[best])) best=i; \
                     }} \
                     if (!best) break; \
                     used[pid[best]]=1; print line[best]; out++; \
                   }} \
                   while (out < 12) {{ \
                     best=0; \
                     for (i=1; i<=n; i++) {{ \
                       if (used[pid[i]]) continue; \
                       if (!best || rss[i] > rss[best] || (rss[i] == rss[best] && cpu[i] > cpu[best])) best=i; \
                     }} \
                     if (!best) break; \
                     used[pid[best]]=1; print line[best]; out++; \
                   }} \
                 }}' ); ",
                "printf '{}\\000%s\\000%s\\000%s\\000%s\\000%s\\000%s\\000%s\\000%s\\000%s\\000%s\\000' \
                 \"$cpu\" \"$load\" \"$mem_total\" \"$mem_avail\" \"$swap_total\" \"$swap_used\" \"$procs\" \"$disk\" \"posix\" \"$top_procs\""
            ),
            marker
        ),
        RemotePlatform::Windows => format!(
            concat!(
                "$cpu=''; $load=''; $mt=''; $ma=''; $st=''; $su=''; $pc=''; $disk=''; $tp=''; ",
                "try {{ $cpu=[string][Environment]::ProcessorCount }} catch {{}}; ",
                "try {{ $ma=[string][math]::Round((Get-CimInstance Win32_OperatingSystem).FreePhysicalMemory*1024) }} catch {{}}; ",
                "try {{ $mt=[string][math]::Round((Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory) }} catch {{}}; ",
                "try {{
                     $page=(Get-CimInstance Win32_PageFileUsage -ErrorAction Stop | Measure-Object -Property AllocatedBaseSize -Sum).Sum;
                     if ($null -ne $page) {{ $st=[string]([double]$page*1048576) }}
                 }} catch {{}}; ",
                "try {{
                     $procs=@(Get-Process -ErrorAction Stop);
                     $pc=[string]$procs.Count;
                     $tp=(($procs | Sort-Object WorkingSet64 -Descending | Select-Object -First 12 | ForEach-Object {{ \"$($_.Id) $($_.WorkingSet64) $($_.ProcessName)\" }}) -join \"`n\")
                 }} catch {{}}; ",
                "try {{
                     $d=Get-CimInstance Win32_LogicalDisk -Filter \"DriveType=3\" -ErrorAction Stop |
                        Sort-Object -Property FreeSpace -Descending | Select-Object -First 1;
                     if ($d) {{ $disk=('' + [math]::Round($d.Size) + ' ' + [math]::Round($d.FreeSpace)) }}
                 }} catch {{}}; ",
                "[Console]::Write(('{}',$cpu,$load,$mt,$ma,$st,$su,$pc,$disk,'windows',$tp,'' -join [char]0))"
            ),
            marker
        ),
    }
}

fn snapshot_from_fields(platform: RemotePlatform, fields: &[&str]) -> HostResourceSnapshot {
    let cpu_count = parse_u32(fields[0]);
    let load_average_1m = parse_f32(fields[1]);
    let memory_total_bytes = parse_u64(fields[2]);
    let memory_available_bytes = parse_u64(fields[3]);
    let swap_total_bytes = parse_u64(fields[4]);
    let swap_used_bytes = parse_u64(fields[5]);
    let process_count = parse_u32(fields[6]);
    let disk = parse_disk(fields[7]);
    let top_processes = parse_top_processes(platform, fields.get(9).copied().unwrap_or(""));

    let memory_used_bytes = match (memory_total_bytes, memory_available_bytes) {
        (Some(total), Some(available)) => Some(total.saturating_sub(available)),
        _ => None,
    };

    let mut unavailable = Vec::new();
    let missing = [
        ("cpuCount", cpu_count.is_none()),
        ("loadAverage1m", load_average_1m.is_none()),
        ("memoryTotalBytes", memory_total_bytes.is_none()),
        ("memoryUsedBytes", memory_used_bytes.is_none()),
        ("swapTotalBytes", swap_total_bytes.is_none()),
        ("swapUsedBytes", swap_used_bytes.is_none()),
        ("processCount", process_count.is_none()),
        // The daemon's own sampler names the pair once, so both sources report the same metric.
        ("disk", disk.0.is_none() || disk.1.is_none()),
    ];
    for (name, absent) in missing {
        if absent {
            unavailable.push(name.to_string());
        }
    }
    unavailable.push("cpuUtilization".to_string());
    unavailable.push("uptimeSeconds".to_string());
    unavailable.push("memory_pressure".to_string());

    HostResourceSnapshot {
        sampled_at_ms: now_millis(),
        platform: platform_name(platform).to_string(),
        cpu_count: cpu_count.unwrap_or(0),
        cpu_utilization: None,
        cpu_idle_ratio: None,
        load_average_1m,
        memory_total_bytes,
        memory_used_bytes,
        memory_pressure: None,
        swap_total_bytes,
        swap_used_bytes,
        uptime_seconds: None,
        disk_total_bytes: disk.0,
        disk_free_bytes: disk.1,
        process_count,
        sessions: Vec::new(),
        top_processes,
        host_addresses: Vec::new(),
        host_name: None,
        unavailable,
    }
}

fn parse_top_processes(platform: RemotePlatform, raw: &str) -> Vec<ProcessResourceUsage> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed = match platform {
            RemotePlatform::Posix => parse_posix_process_line(trimmed),
            RemotePlatform::Windows => parse_windows_process_line(trimmed),
        };
        if let Some(entry) = parsed {
            out.push(entry);
            if out.len() >= MAX_SSH_TOP_PROCESSES {
                break;
            }
        }
    }
    out
}

fn parse_posix_process_line(line: &str) -> Option<ProcessResourceUsage> {
    let (pid_str, rest) = split_first_token(line)?;
    let (cpu_str, rest) = split_first_token(rest)?;
    let (rss_str, name_str) = split_first_token(rest)?;
    let pid = parse_u32(pid_str)?;
    let name = sanitize_process_name(name_str);
    if name.is_empty() {
        return None;
    }
    let cpu_percent = parse_f32(cpu_str);
    let resident_bytes = parse_u64(rss_str)
        .filter(|&kib| kib > 0)
        .map(|kib| kib.saturating_mul(1024));
    Some(ProcessResourceUsage {
        pid,
        name,
        cpu_percent,
        resident_bytes,
    })
}

fn parse_windows_process_line(line: &str) -> Option<ProcessResourceUsage> {
    let (pid_str, rest) = split_first_token(line)?;
    let (rss_str, name_str) = split_first_token(rest)?;
    let pid = parse_u32(pid_str)?;
    let name = sanitize_process_name(name_str);
    if name.is_empty() {
        return None;
    }
    let resident_bytes = parse_u64(rss_str).filter(|&bytes| bytes > 0);
    Some(ProcessResourceUsage {
        pid,
        name,
        cpu_percent: None,
        resident_bytes,
    })
}

fn split_first_token(input: &str) -> Option<(&str, &str)> {
    let trimmed = input.trim_start();
    let idx = trimmed.find(char::is_whitespace)?;
    Some((&trimmed[..idx], trimmed[idx..].trim_start()))
}

fn platform_name(platform: RemotePlatform) -> &'static str {
    match platform {
        RemotePlatform::Posix => "posix",
        RemotePlatform::Windows => "windows",
    }
}

fn parse_u64(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    trimmed
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| v.round() as u64)
}

fn parse_u32(raw: &str) -> Option<u32> {
    parse_u64(raw).and_then(|v| u32::try_from(v).ok())
}

fn parse_f32(raw: &str) -> Option<f32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    trimmed
        .parse::<f32>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
}

fn parse_disk(raw: &str) -> (Option<u64>, Option<u64>) {
    let mut parts = raw.split_whitespace();
    let total = parts.next().and_then(parse_u64);
    let free = parts.next().and_then(parse_u64);
    (total, free)
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn posix_fields() -> Vec<&'static str> {
        vec![
            "10",
            "1.25",
            "17179869184",
            "8589934592",
            "2147483648",
            "1073741824",
            "412",
            "500000 250000",
            "posix",
            "1234 42.5 524288 /usr/bin/rustc\n5678 1.2 102400 Google Chrome Helper",
        ]
    }

    #[test]
    fn a_complete_probe_reports_every_metric_it_can_prove() {
        let snapshot = snapshot_from_fields(RemotePlatform::Posix, &posix_fields());
        assert_eq!(snapshot.cpu_count, 10);
        assert_eq!(snapshot.load_average_1m, Some(1.25));
        assert_eq!(snapshot.memory_total_bytes, Some(17_179_869_184));
        assert_eq!(
            snapshot.memory_used_bytes,
            Some(17_179_869_184 - 8_589_934_592)
        );
        assert_eq!(snapshot.swap_total_bytes, Some(2_147_483_648));
        assert_eq!(snapshot.swap_used_bytes, Some(1_073_741_824));
        assert_eq!(snapshot.process_count, Some(412));
        assert_eq!(snapshot.disk_total_bytes, Some(500_000));
        assert_eq!(snapshot.disk_free_bytes, Some(250_000));
        assert_eq!(snapshot.platform, "posix");
        assert!(snapshot.sessions.is_empty());
        assert_eq!(snapshot.top_processes.len(), 2);
        assert_eq!(snapshot.top_processes[0].pid, 1234);
        assert_eq!(snapshot.top_processes[0].name, "rustc");
        assert_eq!(snapshot.top_processes[0].cpu_percent, Some(42.5));
        assert_eq!(
            snapshot.top_processes[0].resident_bytes,
            Some(524288 * 1024)
        );
        assert_eq!(snapshot.top_processes[1].name, "Google Chrome Helper");
    }

    #[test]
    fn windows_probe_parses_top_processes_without_inventing_cpu() {
        let fields = vec![
            "8",
            "",
            "",
            "",
            "",
            "",
            "",
            "",
            "windows",
            "404 1073741824 rustc\nbad line\n909 536870912 Code Helper",
        ];
        let snapshot = snapshot_from_fields(RemotePlatform::Windows, &fields);
        assert_eq!(snapshot.top_processes.len(), 2);
        assert_eq!(snapshot.top_processes[0].pid, 404);
        assert_eq!(snapshot.top_processes[0].name, "rustc");
        assert_eq!(snapshot.top_processes[0].cpu_percent, None);
        assert_eq!(
            snapshot.top_processes[0].resident_bytes,
            Some(1_073_741_824)
        );
        assert_eq!(snapshot.top_processes[1].name, "Code Helper");
    }

    #[test]
    fn a_single_probe_names_the_metrics_it_cannot_measure() {
        let snapshot = snapshot_from_fields(RemotePlatform::Posix, &posix_fields());
        assert_eq!(snapshot.cpu_utilization, None);
        assert_eq!(snapshot.uptime_seconds, None);
        assert!(snapshot.unavailable.contains(&"cpuUtilization".to_string()));
        assert!(snapshot.unavailable.contains(&"uptimeSeconds".to_string()));
        for measured in [
            "cpuCount",
            "loadAverage1m",
            "memoryTotalBytes",
            "memoryUsedBytes",
            "swapTotalBytes",
            "swapUsedBytes",
            "processCount",
            "disk",
        ] {
            assert!(
                !snapshot.unavailable.contains(&measured.to_string()),
                "{measured} was read but reported as unavailable"
            );
        }
    }

    #[test]
    fn an_empty_field_is_absent_and_named_rather_than_zero() {
        let fields = vec!["", "", "", "", "", "", "", "", "posix"];
        let snapshot = snapshot_from_fields(RemotePlatform::Posix, &fields);
        assert_eq!(
            snapshot.cpu_count, 0,
            "a missing processor count is not one core"
        );
        assert_eq!(snapshot.load_average_1m, None);
        assert_eq!(snapshot.memory_total_bytes, None);
        assert_eq!(snapshot.memory_used_bytes, None);
        assert_eq!(snapshot.swap_total_bytes, None);
        assert_eq!(snapshot.swap_used_bytes, None);
        assert_eq!(snapshot.process_count, None);
        assert_eq!(snapshot.disk_total_bytes, None);
        assert_eq!(snapshot.disk_free_bytes, None);
        for name in [
            "cpuCount",
            "loadAverage1m",
            "memoryTotalBytes",
            "memoryUsedBytes",
            "swapTotalBytes",
            "swapUsedBytes",
            "processCount",
            "disk",
        ] {
            assert!(
                snapshot.unavailable.contains(&name.to_string()),
                "{name} was not named missing"
            );
        }
    }

    #[test]
    fn memory_without_an_available_figure_does_not_invent_a_used_figure() {
        let fields = vec!["8", "", "8589934592", "", "", "", "", "", "posix"];
        let snapshot = snapshot_from_fields(RemotePlatform::Posix, &fields);
        assert_eq!(snapshot.memory_total_bytes, Some(8_589_934_592));
        assert_eq!(snapshot.memory_used_bytes, None);
        assert!(snapshot
            .unavailable
            .contains(&"memoryUsedBytes".to_string()));
    }

    #[test]
    fn swap_reports_each_half_independently() {
        let fields = vec!["4", "", "", "", "2147483648", "", "100", "", "posix"];
        let snapshot = snapshot_from_fields(RemotePlatform::Posix, &fields);
        assert_eq!(snapshot.swap_total_bytes, Some(2_147_483_648));
        assert_eq!(snapshot.swap_used_bytes, None);
        assert!(snapshot.unavailable.contains(&"swapUsedBytes".to_string()));
        assert!(!snapshot.unavailable.contains(&"swapTotalBytes".to_string()));
    }

    #[test]
    fn a_disk_pair_missing_its_free_half_still_reports_the_total() {
        let fields = vec!["2", "", "", "", "", "", "", "1000", "posix"];
        let snapshot = snapshot_from_fields(RemotePlatform::Posix, &fields);
        assert_eq!(snapshot.disk_total_bytes, Some(1000));
        assert_eq!(snapshot.disk_free_bytes, None);
        // One half of the pair is unusable, and the metric is named the same way by both samplers.
        assert!(snapshot.unavailable.contains(&"disk".to_string()));
    }

    #[test]
    fn windows_platform_is_reported_as_windows() {
        let fields = vec!["8", "", "", "", "", "", "", "", "windows"];
        assert_eq!(
            snapshot_from_fields(RemotePlatform::Windows, &fields).platform,
            "windows"
        );
    }

    #[test]
    fn garbage_numbers_are_treated_as_absent() {
        let fields = vec![
            "abc", "NaN", "12abc", "-", "Infinity", "x", "y", "z", "posix",
        ];
        let snapshot = snapshot_from_fields(RemotePlatform::Posix, &fields);
        assert_eq!(snapshot.cpu_count, 0);
        assert_eq!(snapshot.load_average_1m, None);
        assert_eq!(snapshot.memory_total_bytes, None);
        assert_eq!(snapshot.swap_total_bytes, None);
        assert_eq!(snapshot.process_count, None);
        assert_eq!(snapshot.disk_total_bytes, None);
    }

    #[test]
    fn the_posix_script_emits_the_marker_and_every_field() {
        let script = probe_script(RemotePlatform::Posix, "MARKER_X");
        assert!(script.contains("LC_ALL=C; export LC_ALL;"));
        assert!(script.contains("MARKER_X"));
        assert!(script.contains(
            "\\000%s\\000%s\\000%s\\000%s\\000%s\\000%s\\000%s\\000%s\\000%s\\000%s\\000"
        ));
        assert!(script.contains("getconf _NPROCESSORS_ONLN"));
        assert!(script.contains("/proc/meminfo"));
        assert!(script.contains("hw.memsize"));
    }

    #[cfg(unix)]
    #[test]
    fn posix_probe_script_executes_and_keeps_busy_cpu_workers() {
        let script = probe_script(RemotePlatform::Posix, "MARKER_LIVE");
        let output = std::process::Command::new("sh")
            .args(["-c", &script])
            .output()
            .expect("sh executes probe script");
        assert!(
            output.status.success(),
            "probe exited with {:?}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let fields =
            parse_fields(&output.stdout, "MARKER_LIVE", FIELD_COUNT).expect("probe output parses");
        let snap = snapshot_from_fields(RemotePlatform::Posix, &fields);
        assert!(snap.cpu_count >= 1);
        assert!(!snap.top_processes.is_empty());
        assert!(snap.top_processes.len() <= MAX_SSH_TOP_PROCESSES);
    }

    #[test]
    fn the_windows_script_emits_the_marker_and_every_field() {
        let script = probe_script(RemotePlatform::Windows, "MARKER_W");
        assert!(script.contains("MARKER_W"));
        assert!(script.contains("Environment]::ProcessorCount"));
        // `parse_fields` reads count+1 fields and requires the last one empty, so the join must
        // carry a trailing separator: without it the frame is rejected as malformed.
        assert!(
            script.contains("'windows',$tp,'' -join [char]0)"),
            "the Windows frame needs its trailing empty field: {script}"
        );
    }

    #[test]
    fn every_field_the_probes_emit_lines_up_with_the_declared_count() {
        // `parse_fields` wants FIELD_COUNT values after the marker plus a trailing empty one, so
        // a probe that drifts from FIELD_COUNT would fail every sample at parse time instead.
        assert_eq!(
            probe_script(RemotePlatform::Posix, "M")
                .matches("%s")
                .count(),
            FIELD_COUNT
        );

        let windows = probe_script(RemotePlatform::Windows, "M");
        let start = windows
            .find("::Write((")
            .expect("the Windows script writes a frame")
            + "::Write((".len();
        let frame = &windows[start..];
        let frame = &frame[..frame
            .find("-join")
            .expect("the Windows frame is null-joined")];
        // marker + FIELD_COUNT values + the trailing empty field.
        assert_eq!(
            frame.matches(',').count() + 1,
            FIELD_COUNT + 2,
            "frame: {frame}"
        );
    }

    #[test]
    fn posix_process_list_parses_lstart_paths_spaces_and_protects_pid_1() {
        let raw = "\
    1     0   0.2  26672 Sun Dec 20 23:29:15 2026     /sbin/launchd
  512     1  14.5 102400 Wed Dec 23 14:05:12 2026     /Applications/Foo.app/Contents/MacOS/Foo Bar
  900   512   0.0   2048 Wed Dec 23 14:06:00 2026     kworker/u16:2
";
        let snapshot = parse_process_list(RemotePlatform::Posix, "lstart", None, raw);
        assert_eq!(snapshot.platform, "posix");
        assert_eq!(snapshot.total_count, 3);
        assert!(!snapshot.truncated);
        assert!(snapshot.unavailable.is_empty());
        assert_eq!(snapshot.processes[0].pid, 512);
        assert_eq!(snapshot.processes[0].name, "Foo Bar");
        assert_eq!(snapshot.processes[0].resident_bytes, Some(102400 * 1024));
        assert_eq!(snapshot.processes[0].cpu_percent, Some(14.5));
        assert_eq!(snapshot.processes[0].started_at, Some(20261223140512));
        assert!(!snapshot.processes[0].protected);

        assert_eq!(snapshot.processes[1].pid, 1);
        assert_eq!(snapshot.processes[1].name, "launchd");
        assert_eq!(snapshot.processes[1].started_at, Some(20261220232915));
        assert!(snapshot.processes[1].protected);

        assert_eq!(snapshot.processes[2].pid, 900);
        assert_eq!(snapshot.processes[2].name, "kworker/u16:2");
    }

    #[test]
    fn posix_basic_fallback_leaves_started_at_absent() {
        let raw = "  42 1 3.5 4096 Web Content\n";
        let snapshot = parse_process_list(RemotePlatform::Posix, "basic", None, raw);
        assert_eq!(snapshot.processes.len(), 1);
        assert_eq!(snapshot.processes[0].pid, 42);
        assert_eq!(snapshot.processes[0].name, "Web Content");
        assert_eq!(snapshot.processes[0].started_at, None);
        assert_eq!(snapshot.processes[0].resident_bytes, Some(4096 * 1024));
    }

    #[test]
    fn posix_proc_mode_parses_monotonic_starttime_and_unavailable_mode() {
        let raw = "1\t0\t0.0\t2048\t42\tsystemd\n777\t1\t99.2\t8192\t123456\t/usr/bin/cargo\n";
        let snapshot = parse_process_list(RemotePlatform::Posix, "proc", Some(1500), raw);
        assert_eq!(snapshot.total_count, 1500);
        assert!(snapshot.truncated);
        assert_eq!(snapshot.processes[0].pid, 777);
        assert_eq!(snapshot.processes[0].name, "cargo");
        assert_eq!(snapshot.processes[0].started_at, Some(123456));
        assert_eq!(snapshot.processes[1].pid, 1);
        assert!(snapshot.processes[1].protected);

        let missing = parse_process_list(RemotePlatform::Posix, "unavailable", Some(0), "");
        assert_eq!(missing.unavailable, vec!["processTable".to_string()]);
        assert!(missing.processes.is_empty());
    }

    #[test]
    fn windows_process_list_parses_cim_rows_and_marks_cpu_unavailable() {
        // Unix-epoch microseconds (51-bit, JS Number.MAX_SAFE_INTEGER safe).
        let raw = "4\t0\t1048576\t1735526400000000\tSystem\r\n\
                   1200\t4\t52428800\t1735527634567890\tCode Helper.exe\r\n";
        let snapshot = parse_process_list(RemotePlatform::Windows, "cim", Some(2), raw);
        assert_eq!(snapshot.platform, "windows");
        assert_eq!(snapshot.total_count, 2);
        assert!(snapshot
            .unavailable
            .contains(&"processCpuPercent".to_string()));
        assert_eq!(snapshot.processes[0].pid, 1200);
        assert_eq!(snapshot.processes[0].name, "Code Helper.exe");
        assert_eq!(snapshot.processes[0].cpu_percent, None);
        assert_eq!(snapshot.processes[0].resident_bytes, Some(52_428_800));
        assert_eq!(
            snapshot.processes[0].started_at,
            Some(1_735_527_634_567_890)
        );
        assert!(snapshot.processes[0].started_at.unwrap() <= 9_007_199_254_740_991);
        assert!(!snapshot.processes[0].protected);

        assert_eq!(snapshot.processes[1].pid, 4);
        assert!(snapshot.processes[1].protected);
    }

    #[test]
    fn process_list_truncates_above_cap() {
        let mut raw = String::new();
        for pid in 10..(10 + MAX_REPORTED_PROCESSES as u32 + 25) {
            raw.push_str(&format!("{pid} 1 0.0 100 worker\n"));
        }
        let snapshot = parse_process_list(RemotePlatform::Posix, "basic", None, &raw);
        assert_eq!(snapshot.total_count as usize, MAX_REPORTED_PROCESSES + 25);
        assert!(snapshot.truncated);
        assert_eq!(snapshot.processes.len(), MAX_REPORTED_PROCESSES);
    }

    #[test]
    fn ssh_kill_validation_and_status_mapping_enforce_guards() {
        assert_eq!(
            validate_ssh_kill_pid(RemotePlatform::Posix, 0)
                .unwrap_err()
                .code,
            IpcErrorCode::InvalidArgument
        );
        assert_eq!(
            validate_ssh_kill_pid(RemotePlatform::Posix, 1)
                .unwrap_err()
                .code,
            IpcErrorCode::ProcessProtected
        );
        assert!(validate_ssh_kill_pid(RemotePlatform::Posix, 2).is_ok());
        assert_eq!(
            validate_ssh_kill_pid(RemotePlatform::Windows, 4)
                .unwrap_err()
                .code,
            IpcErrorCode::ProcessProtected
        );
        assert!(validate_ssh_kill_pid(RemotePlatform::Windows, 5).is_ok());

        assert!(map_kill_status(50, "OK", "").is_ok());
        let nf = map_kill_status(50, "NOT_FOUND", "").unwrap_err();
        assert_eq!(nf.code, IpcErrorCode::ProcessNotFound);
        assert_eq!(nf.details.unwrap()["pid"], 50);
        assert_eq!(
            map_kill_status(50, "PROTECTED", "shell").unwrap_err().code,
            IpcErrorCode::ProcessProtected
        );
        assert_eq!(
            map_kill_status(50, "IDENTITY_MISMATCH", "")
                .unwrap_err()
                .code,
            IpcErrorCode::ProcessIdentityMismatch
        );
        assert_eq!(
            map_kill_status(50, "PERMISSION_DENIED", "")
                .unwrap_err()
                .code,
            IpcErrorCode::PermissionDenied
        );
        assert_eq!(
            map_kill_status(50, "ERROR", "boom").unwrap_err().code,
            IpcErrorCode::IoError
        );
    }

    #[test]
    fn kill_scripts_guard_self_and_emit_marker() {
        let posix = kill_process_script(RemotePlatform::Posix, "M_K", 1234, Some(20261223140512));
        assert!(posix.contains("M_K"));
        assert!(posix.contains("TZ=UTC0; LC_ALL=C; export TZ LC_ALL"));
        assert!(posix.contains("-eq \"$$\""));
        assert!(posix.contains("-eq \"$PPID\""));
        assert!(posix.contains("20261223140512"));
        assert!(posix.contains("kill -KILL 1234"));

        let posix_none = kill_process_script(RemotePlatform::Posix, "M_KN", 1234, None);
        assert!(posix_none.contains("kill -KILL 1234"));
        assert!(!posix_none.contains("IDENTITY_MISMATCH"));

        let win = kill_process_script(RemotePlatform::Windows, "M_W", 4321, Some(1735527634567890));
        assert!(win.contains("M_W"));
        assert!(win.contains("4321 -eq $PID"));
        assert!(win.contains("1735527634567890"));
        assert!(win.contains("Win32Exception"));
        assert!(win.contains("NoProcessFoundForGivenId*"));
        assert!(win.contains("Stop-Process -Id 4321 -Force"));
        assert!(win.contains("$status,$detail,'' -join [char]0"));

        // started_at == None must execute Stop-Process directly (never wrap in a bare `{ ... }` ScriptBlock literal).
        let win_none = kill_process_script(RemotePlatform::Windows, "M_WN", 4321, None);
        assert!(win_none.contains("else { try { Stop-Process -Id 4321 -Force"));
        assert!(!win_none.contains("else { { "));
    }
}
