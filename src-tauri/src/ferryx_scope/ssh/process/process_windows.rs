use super::*;
use base64::Engine as _;
use std::os::windows::io::AsRawHandle as _;
use std::os::windows::process::CommandExt as _;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
};

/// How often readiness is re-probed while the new helper is still starting.
const READY_PROBE: Duration = Duration::from_millis(20);

/// Waits until `process` exits or `timeout` passes; true when it exited.
fn wait_for_exit(process: HANDLE, timeout: Duration) -> bool {
    let millis = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
    // SAFETY: `process` is a live handle with SYNCHRONIZE access for the whole call.
    unsafe { WaitForSingleObject(process, millis) == WAIT_OBJECT_0 }
}

/// Also compiled into the standalone helper, which has no `crate::util`.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub(super) fn start(root: &Path, host: &str) -> Result<(), String> {
    let executable = std::env::current_exe().map_err(|e| e.to_string())?;
    let executable = executable
        .to_str()
        .ok_or("INVALID_REQUEST: executable path is not UTF-8")?;
    let root_text = root
        .to_str()
        .ok_or("INVALID_REQUEST: helper path is not UTF-8")?;
    let quote = |arg: &str| {
        let mut result = String::from("\"");
        let mut slashes = 0;
        for ch in arg.chars() {
            if ch == '\\' {
                slashes += 1;
                continue;
            }
            result.extend(std::iter::repeat_n(
                '\\',
                if ch == '"' { slashes * 2 + 1 } else { slashes },
            ));
            result.push(ch);
            slashes = 0;
        }
        result.extend(std::iter::repeat_n('\\', slashes * 2));
        result.push('"');
        result
    };
    let command_line = [executable, "daemon", "--root", root_text, "--host-id", host]
        .map(quote)
        .join(" ");
    let encoded = base64::engine::general_purpose::STANDARD.encode(command_line.as_bytes());
    // CIM owns this process outside the SSH job; console detachment alone does not.
    let script = format!(
        "$ErrorActionPreference='Stop';$ProgressPreference='SilentlyContinue';\
         $command=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{encoded}'));\
         $startup=New-CimInstance -ClassName Win32_ProcessStartup -ClientOnly -Property @{{CreateFlags=[uint32]8}};\
         $r=Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{{CommandLine=$command;ProcessStartupInformation=$startup}};\
         $r|Select-Object ReturnValue,ProcessId|ConvertTo-Json -Compress"
    );
    let output = run(&script)?;
    let result: Value =
        serde_json::from_slice(&output).map_err(|e| format!("REMOTE_RUNTIME_SPAWN_FAILED: {e}"))?;
    if result["ReturnValue"].as_u64() != Some(0) {
        return Err(format!(
            "REMOTE_RUNTIME_SPAWN_FAILED: Windows process creation returned {}",
            result["ReturnValue"]
        ));
    }
    let pid = result["ProcessId"]
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok())
        .filter(|pid| *pid != 0)
        .ok_or("REMOTE_RUNTIME_SPAWN_FAILED: missing Windows process ID")?;
    let ready = || -> Result<(), String> {
        println!("{}", json!({"event":"ready","protocol":1}));
        std::io::stdout().flush().map_err(|e| e.to_string())
    };
    // SAFETY: OpenProcess takes no pointers; a null handle is handled below.
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if process.is_null() {
        // The new helper is already gone; it may have lost the runtime lock to a helper that is
        // serving this root.
        return if is_live(root, host) {
            ready()
        } else {
            Err("REMOTE_RUNTIME_EXITED: helper daemon exited before it became ready".into())
        };
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut exited = false;
    while Instant::now() < deadline {
        if is_live(root, host) {
            // SAFETY: `process` came from OpenProcess and is closed exactly once.
            unsafe { CloseHandle(process) };
            return ready();
        }
        // Sleeps between probes, but wakes at once if the helper exits instead.
        let slice = READY_PROBE.min(deadline.saturating_duration_since(Instant::now()));
        if wait_for_exit(process, slice) {
            exited = true;
            break;
        }
    }
    // SAFETY: `process` came from OpenProcess and is closed exactly once.
    unsafe { CloseHandle(process) };
    if exited {
        return if is_live(root, host) {
            ready()
        } else {
            Err("REMOTE_RUNTIME_EXITED: helper daemon exited before it became ready".into())
        };
    }
    run(&format!(
        "$ErrorActionPreference='Stop';$p=Get-CimInstance Win32_Process -Filter 'ProcessId={pid}';\
         if($p -and $p.CommandLine -eq [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{encoded}')))\
         {{Stop-Process -Id {pid} -Force;Wait-Process -Id {pid} -Timeout 5 -ErrorAction SilentlyContinue}}"
    ))?;
    Err("REMOTE_RUNTIME_START_TIMEOUT: helper did not become ready".into())
}

fn run(script: &str) -> Result<Vec<u8>, String> {
    let mut child = Command::new("powershell.exe")
        .creation_flags(CREATE_NO_WINDOW)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            script,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("REMOTE_RUNTIME_SPAWN_FAILED: {e}"))?;
    if !wait_for_exit(child.as_raw_handle() as HANDLE, Duration::from_secs(6)) {
        let _ = child.kill();
        let _ = child.wait();
        return Err("REMOTE_RUNTIME_START_TIMEOUT: Windows process command did not return".into());
    }
    let output = child.wait_with_output().map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "REMOTE_RUNTIME_SPAWN_FAILED: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(output.stdout)
}
