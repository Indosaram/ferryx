//! Crate-root names the moved tests resolve through `crate::`, mirroring the facades `ferryx_lib`
//! gave them when they were inline. Every `remote_*` target uses its own subset.
#![allow(unused_imports, dead_code)]

/// Every test runs under a throwaway home and, on macOS, a raised descriptor limit.
#[path = "../support/hermetic_home.rs"]
pub mod hermetic_home;

#[path = "../../../../src-tauri/tests/support/machine_input_fixture.rs"]
pub mod machine_input_fixture;

#[path = "../support/test_e2e_relay.rs"]
pub mod test_e2e_relay;
// `test_e2e_relay` reaches its `paired_host` siblings through `super::`.
use ferryx_paired_host_runtime::{inventory, secure_http, service};

pub mod test_support {
    pub use super::hermetic_home;

    /// Stands for the first reading of `session_id`: an idle agent, as its own report would say.
    /// A pane whose agent the caller names (`registryId`) but this host sees no process of is
    /// typed into only once it has been read at all (`PaneOccupant::Named`), and these fixtures
    /// run no observer loop to read their shell panes.
    pub fn read_as_idle_agent(bus: &ferryx_agent_control::events::AgentEventBus, session_id: &str) {
        bus.publish(ferryx_agent_control::events::ObservationDraft {
            session_id: session_id.to_string(),
            state: ferryx_agent_control::AgentControlState::Idle,
            state_source: ferryx_agent_control::AgentStateSource::Provider,
            tier: ferryx_agent_control::AgentTier::Native,
            prompt_id: None,
            kind: None,
            screen_revision: None,
            workspace_id: None,
            outcome: None,
            interrupted: false,
            lease_expires_at_ms: None,
        });
    }
    #[cfg(unix)]
    pub use ferryx_foundation::private_file::file_modes_are_enforced;

    /// What the phones and this machine's windows hear about layout documents.
    pub struct LayoutNews {
        phones: tokio::sync::broadcast::Receiver<serde_json::Value>,
        windows:
            tokio::sync::broadcast::Receiver<ferryx_daemon::daemon::protocol::DaemonRemoteEvent>,
    }

    impl LayoutNews {
        pub fn of(service: &ferryx_daemon::daemon::session_service::DaemonSessionService) -> Self {
            Self {
                phones: service.workspace_service.machine_events.subscribe(),
                windows: service.remote_event_tx.subscribe(),
            }
        }

        /// One document at `revision`.
        pub fn change(
            workspace_id: &str,
            worktree_key: Option<&str>,
            revision: u64,
        ) -> serde_json::Value {
            serde_json::json!({
                "workspaceId": workspace_id,
                "worktreeKey": worktree_key,
                "revision": revision.to_string(),
            })
        }

        /// Every document may have changed.
        pub fn read_again() -> serde_json::Value {
            serde_json::json!({ "workspaceId": null })
        }

        /// What both heard since the last call. A write of its own marks the end, so nothing is
        /// waited for that may never come.
        pub async fn heard(
            &mut self,
            service: &ferryx_daemon::daemon::session_service::DaemonSessionService,
        ) -> Vec<serde_json::Value> {
            let base = service.layout_for("end-of-news", None).revision;
            service
                .put_layout_for("end-of-news", None, base, Vec::new())
                .await
                .expect("the marker is stored");
            let end = Self::change("end-of-news", None, base + 1);
            let phones = async {
                let mut heard = Vec::new();
                loop {
                    let event = self.phones.recv().await.expect("a phone missed nothing");
                    let change = match event["type"].as_str() {
                        Some("workspaceLayoutChanged") => serde_json::json!({
                            "workspaceId": event["workspaceId"],
                            "worktreeKey": event["payload"]["worktreeKey"],
                            "revision": event["payload"]["revision"],
                        }),
                        Some("inventoryInvalidated") if event["workspaceId"].is_null() => {
                            Self::read_again()
                        }
                        _ => continue,
                    };
                    if change == end {
                        return heard;
                    }
                    heard.push(change);
                }
            };
            let windows = async {
                let mut heard = Vec::new();
                loop {
                    let event = self.windows.recv().await.expect("a window missed nothing");
                    if event.event != "workspace_layout_changed" {
                        continue;
                    }
                    if event.payload == end {
                        return heard;
                    }
                    heard.push(event.payload);
                }
            };
            let (phones, windows) =
                tokio::time::timeout(std::time::Duration::from_secs(30), async {
                    tokio::join!(phones, windows)
                })
                .await
                .expect("phones and windows hear of the marker");
            assert_eq!(phones, windows, "phones and windows hear the same");
            phones
        }
    }

    /// A menu as an agent's TUI redraws it while arrow keys move its highlight: entry `k` is `screen`
    /// with its `marker` moved `k + 1` rows down `rows`, the drawn labels of its options in order.
    /// `screen` must draw the marker, one column wide, on `rows[0]`.
    pub fn highlight_moved_down(screen: &str, marker: char, rows: &[&str]) -> Vec<String> {
        let blank = "  ";
        let mut frame = screen.to_string();
        rows.windows(2)
            .map(|pair| {
                let (from, to) = (pair[0], pair[1]);
                let left =
                    frame.replacen(&format!("{marker} {from}"), &format!("{blank}{from}"), 1);
                assert_ne!(left, frame, "the highlight is drawn on {from:?}");
                let landed = left.replacen(&format!("{blank}{to}"), &format!("{marker} {to}"), 1);
                assert_ne!(landed, left, "the row {to:?} is drawn unhighlighted");
                frame = landed;
                frame.clone()
            })
            .collect()
    }

    /// The screen a pane shows once `writes` reached it: each Down moves the highlight one frame on,
    /// each Up one back, within the frames `moved` draws (see [highlight_moved_down]).
    pub fn screen_after_moves(screen: &[u8], moved: &[Vec<u8>], writes: &[Vec<u8>]) -> Vec<u8> {
        let row = writes
            .iter()
            .fold(0usize, |row, write| match write.as_slice() {
                b"\x1b[B" => (row + 1).min(moved.len()),
                b"\x1b[A" => row.saturating_sub(1),
                _ => row,
            });
        row.checked_sub(1)
            .map_or_else(|| screen.to_vec(), |index| moved[index].clone())
    }

    /// The hub sequence a fake pane's history ends at once `writes` reached it. A live pane's output
    /// advances its sequence every time it redraws for a key, and the reference screen cache trusts an
    /// unchanged sequence to mean an unchanged screen, so a fake that redraws must advance it too.
    pub fn pane_end_sequence(writes: &[Vec<u8>]) -> u64 {
        1 + writes.len() as u64
    }

    /// Removes a fixture root. A dropped owner's background writers can still add a file while the
    /// tree is being removed, so a directory found non-empty again is removed again, for up to 10 s.
    pub fn remove_root(root: tempfile::TempDir) -> std::io::Result<()> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            match std::fs::remove_dir_all(root.path()) {
                Err(error)
                    if error.kind() == std::io::ErrorKind::DirectoryNotEmpty
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::yield_now();
                }
                result => return result,
            }
        }
    }

    /// Leaves a socket node at `path` that nobody listens on, as an exited daemon leaves behind.
    #[cfg(unix)]
    pub fn stale_unix_socket(path: &std::path::Path) {
        use std::os::unix::ffi::OsStrExt;
        // SAFETY: `sockaddr_un` is plain old data; all-zero bytes are a valid (empty) address.
        let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        let bytes = path.as_os_str().as_bytes();
        assert!(
            bytes.len() < address.sun_path.len(),
            "socket path too long: {}",
            path.display()
        );
        address.sun_family = libc::AF_UNIX as libc::sa_family_t;
        for (slot, byte) in address.sun_path.iter_mut().zip(bytes) {
            *slot = *byte as libc::c_char;
        }
        // SAFETY: a plain syscall with constant arguments; the result is checked before use.
        let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
        assert!(fd >= 0, "socket: {}", std::io::Error::last_os_error());
        // SAFETY: `address` is a valid, NUL-terminated `sockaddr_un` that outlives the call, and the
        // length passed is its size.
        let bound = unsafe {
            libc::bind(
                fd,
                std::ptr::addr_of!(address).cast::<libc::sockaddr>(),
                std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
            )
        };
        let error = std::io::Error::last_os_error();
        // SAFETY: `fd` is the descriptor `socket` returned above and nothing else owns it.
        unsafe { libc::close(fd) };
        assert_eq!(bound, 0, "bind {}: {error}", path.display());
    }

    /// A pane program that runs as `mhc`, prints a marker and then echoes its input.
    #[cfg(unix)]
    pub fn mhc_command(bin: &std::path::Path) -> portable_pty::CommandBuilder {
        let mhc = bin.join("mhc");
        // Linux may ship `/bin/cat` as one multi-call binary that dispatches on its own name and
        // exits under this one, so a shell plays the part there. macOS `/bin/sh` re-executes
        // another binary and would lose the name.
        let program = if cfg!(target_os = "macos") {
            "/bin/cat"
        } else {
            "/bin/sh"
        };
        std::os::unix::fs::symlink(program, &mhc).unwrap();
        let mut command = portable_pty::CommandBuilder::new(&mhc);
        if cfg!(target_os = "macos") {
            let marker = bin.join("running");
            std::fs::write(&marker, MHC_RUNNING).unwrap();
            command.arg(&marker);
            command.arg("-");
        } else {
            command.arg("-c");
            command.arg(format!(
                "printf %s {MHC_RUNNING}; while IFS= read -r line; do printf '%s\\n' \"$line\"; done"
            ));
        }
        command
    }

    #[cfg(unix)]
    const MHC_RUNNING: &str = "mhc-pane-running";

    #[cfg(unix)]
    pub async fn await_mhc_running(server: &crate::daemon::DaemonServer, session_id: &str) {
        let (mut output, mut live) = server
            .terminal_service()
            .output_hub()
            .observe_for_test(session_id)
            .expect("the pane publishes output");
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while !output
                .windows(MHC_RUNNING.len())
                .any(|window| window == MHC_RUNNING.as_bytes())
            {
                let chunk = live.recv().await.expect("the pane stays open");
                output.extend_from_slice(&chunk.bytes);
            }
        })
        .await
        .expect("the pane runs mhc");
    }
}

pub use ferryx_browser_host::browser;
pub use ferryx_daemon::{daemon, terminal, DAEMON_WORKER_STACK_BYTES};
pub use ferryx_foundation::paste_storage as clipboard_image;
pub use ferryx_foundation::{host_boot, scoped_contracts, util};
pub use ferryx_hub_runtime::{hub_runtime, supervisor_checkpoint, supervisor_move};
pub use ferryx_notify as notification;
pub use ferryx_notify::permissions;
pub use ferryx_reference_chat::agent_transcript;
pub use ferryx_remote_core::install_crypto_provider;
pub use ferryx_worktree as worktree;
pub use ferryx_worktree::attribution;
pub use {
    ferryx_agent_accounts as agent_accounts, ferryx_session as session, ferryx_theme as theme,
};
pub use {ferryx_agent_detect as agent_detect, ferryx_dag as dag, ferryx_vault as vault};

pub mod cli {
    pub use ferryx_daemon::DAEMON_WORKER_STACK_BYTES;
}

pub mod agent_history {
    pub use ferryx_scope::history;
}

pub mod account {
    pub use ferryx_remote_core::{enroll_client, offer_sink};
}

pub mod agent_control {
    pub use ferryx_agent_control::*;
    pub use ferryx_remote_gateway::agent_control::{outcome, pending_input};

    pub mod delivery {
        pub use ferryx_hub_runtime::agent_control_fence::supervisor_fence;
        pub use ferryx_remote_gateway::agent_control::delivery::*;
    }

    pub mod fence {
        pub use ferryx_agent_control::fence::*;
        pub use ferryx_hub_runtime::agent_control_fence::{
            admit_stamped, dispatcher_fence_gate, DaemonFencePush,
        };
    }
}

pub mod paired_host {
    pub use super::test_e2e_relay;
    pub use ferryx_paired_host::{
        direct, direct_connect, direct_metrics, direct_route, direct_wire, local_route,
        path_select, relay_mux, resume_link, route_view,
    };
    pub use ferryx_paired_host_runtime::{
        account_reconcile, attach, client, direct_autotrust, direct_client, direct_trust,
        file_read, file_tree, file_write, fleet_watcher, home_route, inventory, platform_view,
        projects, reachability, secure_http, service, socket_forward, ssh_config, ssh_forward,
        upload,
    };
}

pub mod ssh {
    pub use ferryx_paired_host_runtime::daemon_route;
    pub use ferryx_scope::ssh as helper_runtime;
    #[cfg(windows)]
    pub use ferryx_ssh::transport_windows;
    pub use ferryx_ssh::{
        bridge, browse, config, daemon_probe, direct, exec, helper_setup, manual, master,
        mux_client, operations, password, projects, remote_hooks, resources, runtime, state_bridge,
        tunnel, tunnel_store, worktree, SshAuthMethod, SshHost, SshHostSource,
    };
    #[cfg(unix)]
    pub use ferryx_ssh::{socket_forward, transport_unix};
}

pub mod ipc {
    pub use ferryx_foundation::blocking::run_blocking;
    pub use ferryx_foundation::file_preview_text;
    pub use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};

    pub mod ssh {
        pub use ferryx_ssh::ipc_ssh::*;
    }

    pub mod worktree {
        pub use ferryx_worktree::ipc_worktree::worktree_response;
    }
}

pub mod remote {
    pub use super::machine_input_fixture;
    pub use super::server;
    pub use ferryx_daemon::remote::*;
    pub use ferryx_remote_core::push_seal;

    /// A test WebSocket handshake callback that only inspects the request and accepts it.
    pub struct InspectHandshake<F>(pub F);

    impl<F> tokio_tungstenite::tungstenite::handshake::server::Callback for InspectHandshake<F>
    where
        F: FnOnce(&tokio_tungstenite::tungstenite::handshake::server::Request),
    {
        fn on_request(
            self,
            request: &tokio_tungstenite::tungstenite::handshake::server::Request,
            response: tokio_tungstenite::tungstenite::handshake::server::Response,
        ) -> Result<
            tokio_tungstenite::tungstenite::handshake::server::Response,
            tokio_tungstenite::tungstenite::handshake::server::ErrorResponse,
        > {
            (self.0)(request);
            Ok(response)
        }
    }
}

/// `remote::server` and the imports its inline test modules saw through `use super::*`.
pub mod server {
    pub use super::machine_input_fixture;
    pub use ferryx_daemon::remote::server::*;

    pub use crate::remote::auth::{AuthError, DeviceAccessScope, DeviceInfo, DevicePermission};
    pub use crate::remote::backend::{
        RecoveryStream, RemoteRecoveryStatus, RemoteSessionBackend, RemoteSessionDetails,
    };
    pub use crate::remote::browser_admission::AdmissionController;
    pub use crate::remote::browser_backend::{
        DesktopScope, RemoteBrowserBackend, RemoteBrowserError,
    };
    pub use crate::remote::browser_protocol::ServerMessage;
    pub use crate::remote::browser_security::sanitize_public_string;
    pub use crate::remote::browser_ws::BrowserWsSession;
    pub use crate::remote::mirror::{GridSource, RemoteTerminalMirror, SharedGridMirror};
    pub use crate::remote::protocol::RemoteGridFrame;
    pub use crate::remote::protocol::{
        ClientControlMessage, RemoteActiveDesktopSelection, RemoteCreateWorktreeRequest,
        RemoteDeleteWorktreeRequest, RemoteEventMessage, RemoteProjectInfo,
        RemoteSelectWorkspaceRequest, RemoteSelectionRequestPayload, RemoteTerminalSession,
        RemoteTerminalTabInfo, RemoteWorkspaceState, RemoteWorktreeInfo,
    };
    pub use crate::remote::reference_chat::control as reference_control;
    pub use crate::remote::reference_chat::files as reference_files;
    pub use crate::remote::reference_chat::history as reference_history;
    pub use crate::remote::reference_chat::input::{self as reference_input, ReferenceInputClock};
    pub use crate::remote::reference_chat::payload as reference_payload;
    pub use crate::remote::reference_chat::prompts as reference_prompts;
    pub use crate::remote::reference_chat::screen_cache as reference_screen_cache;
    pub use crate::remote::reference_chat::types as reference_types;
    pub use crate::remote::reference_chat::watch as reference_watch;
    pub use crate::remote::state::{
        RemoteGatewayState, RemoteNetworkMode, REMOTE_ACTIVE_SELECTION_CHANGED_EVENT,
    };
    pub use crate::scoped_contracts::{
        AttachmentReceipt, ScopeError, ScopeErrorCode, ATTACHMENT_MAX_FILE_BYTES,
    };
    pub use crate::terminal::{AttachmentSnapshot, OutputChunk, SessionAttachment, TerminalSignal};
    pub use crate::worktree::{
        parse_host_scoped_session_id, CreateWorktreeOptions, WorktreeIdentity,
    };
    pub use axum::{
        extract::{
            rejection::QueryRejection,
            ws::{Message, WebSocket, WebSocketUpgrade},
            Path as AxumPath, Query, State,
        },
        http::{header, HeaderMap, StatusCode},
        response::{IntoResponse, Response},
        routing::{delete, get, post},
        Json, Router,
    };
    pub use futures_util::future::BoxFuture;
    pub use futures_util::{SinkExt, StreamExt};
    pub use serde::{Deserialize, Serialize};
    pub use std::net::SocketAddr;
    pub use std::path::{Path, PathBuf};
    pub use std::sync::Arc;
    pub use std::time::{Duration, Instant};
    pub use tokio::sync::broadcast;
    pub use tokio::sync::mpsc;
}
