use crate::daemon::protocol::DaemonStreamMessage;
use crate::terminal::output_hub::ReplayGap;
use bytes::Bytes;
use tokio::sync::mpsc;

/// A daemon grid stream: its frames and the sender for resizes on the same connection.
pub type GridSubscription = (
    mpsc::Receiver<crate::remote::protocol::RemoteGridFrame>,
    mpsc::Sender<(u16, u16)>,
);

pub struct DaemonAttachment {
    pub session_id: String,
    pub epoch: u64,
    pub start_sequence: Option<u64>,
    pub end_sequence: Option<u64>,
    pub gap: Option<ReplayGap>,
    pub history: Bytes,
    pub history_segments: Vec<crate::terminal::output_hub::HistorySegment>,
    pub pty_cols: Option<u16>,
    pub pty_rows: Option<u16>,
    pub remote_generation: Option<u64>,
    pub vt_query_ownership: crate::daemon::protocol::VtQueryOwnership,
    pub messages: mpsc::Receiver<DaemonStreamMessage<'static>>,
    pub stream_task: tokio::task::JoinHandle<()>,
}
