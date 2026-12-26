//! Paired-daemon terminal WebSocket transport handle and descriptor re-export.
//!
//! Kept decoupled from `TerminalOutputHub` and `Proxy` so `client::MachineClient::attach_terminal`
//! can construct and return a [`Transport`] without depending on the terminal runtime.

use crate::client::ClientError;
use crate::inventory::CredentialLease;
use crate::path_select::AttachPath;
use crate::relay_mux::DialedVia;
use crate::secure_http::{PairedSocket, PairedStream};
pub use ferryx_daemon_client::terminal::paired_daemon::Descriptor;
#[cfg(feature = "local-split-qa")]
pub use ferryx_daemon_client::terminal::paired_daemon::PairedRouteReceipt;
use ferryx_remote_core::resume_pipe::ResumeState;
use ferryx_ssh::bridge::RemotePid;
use futures_util::{SinkExt, StreamExt};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::MaybeTlsStream;

type Result<T> = std::result::Result<T, ClientError>;

pub struct Transport {
    pub socket: PairedSocket,
    pub lease: CredentialLease,
    /// Direct-route epoch this socket was opened on; `None` on the relay. A resumable mux can
    /// leave that route: [`Transport::current_direct_epoch`].
    pub direct_epoch: Option<u64>,
    /// Host-scoped pid the host reported for the attached session.
    pub remote_pid: Option<RemotePid>,
}

impl std::fmt::Debug for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Transport").finish()
    }
}

impl Transport {
    pub fn is_mux(&self) -> bool {
        matches!(
            self.socket.get_ref(),
            MaybeTlsStream::Plain(PairedStream::Mux(_))
        )
    }

    /// The state of the resumable mux stream this socket rides, if it rides one.
    pub fn mux_state(&self) -> Option<tokio::sync::watch::Receiver<ResumeState>> {
        match self.socket.get_ref() {
            MaybeTlsStream::Plain(PairedStream::Mux(stream)) => stream.resume_state(),
            _ => None,
        }
    }

    /// The route of the resumable mux stream this socket rides, if it rides one.
    pub fn mux_route(&self) -> Option<tokio::sync::watch::Receiver<DialedVia>> {
        match self.socket.get_ref() {
            MaybeTlsStream::Plain(PairedStream::Mux(stream)) => stream.attached_via(),
            _ => None,
        }
    }

    /// Direct-route epoch this socket rides now; `None` on the relay.
    pub fn current_direct_epoch(&self) -> Option<u64> {
        let Some(route) = self.mux_route() else {
            return self.direct_epoch;
        };
        let via = route.borrow();
        match via.path {
            AttachPath::Direct => via.direct_epoch.or(self.direct_epoch),
            _ => None,
        }
    }

    pub async fn receive(&mut self) -> Result<Message> {
        self.lease.token()?;
        let mut cancelled = self.lease.cancellation();
        tokio::select! { biased;
            _ = cancelled.changed() => Err(ClientError::local("PAIRED_HOST_STALE_GENERATION")),
            result = tokio::time::timeout(Duration::from_secs(60), self.socket.next()) =>
                result
                    .map_err(|_| ClientError::local("TIMEOUT"))?
                    .ok_or_else(|| ClientError::local("HOST_UNAVAILABLE"))?
                    .map_err(|_| ClientError::local("HOST_UNAVAILABLE")),
        }
    }

    pub async fn send(&mut self, message: Message) -> Result<()> {
        self.lease.token()?;
        let mut cancelled = self.lease.cancellation();
        tokio::select! { biased;
            _ = cancelled.changed() => Err(ClientError::local("PAIRED_HOST_STALE_GENERATION")),
            result = tokio::time::timeout(Duration::from_secs(30), self.socket.send(message)) =>
                result
                    .map_err(|_| ClientError::local("TIMEOUT"))?
                    .map_err(|_| ClientError::local("HOST_UNAVAILABLE")),
        }
    }
}
