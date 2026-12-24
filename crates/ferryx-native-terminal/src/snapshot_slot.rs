use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use super::composition::{LogicalBounds, SurfaceCompositionLayout};
use super::composition::CellMetrics;
use super::renderer::SelectionSnapshot;
use super::scroll::ScrollbarOverlayState;
use ferryx_native_vt::snapshot::RenderSnapshot;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NativeTerminalSurfaceReceipt {
    pub presented: bool,
    pub render_deferred: bool,
    /// The surface is not visible; no retry may be armed until visibility returns.
    pub render_suspended: bool,
    /// The GPU renderer (pipelines, glyph atlas, image textures) was dropped because the surface
    /// is suspended; it is rebuilt lazily on the next frame.
    pub renderer_released: bool,
    pub cols: u16,
    pub rows: u16,
    pub rebuilt_rows: u16,
    pub reused_rows: u16,
    pub cursor_col: u16,
    pub cursor_row: u16,
    pub cell_width_px: u32,
    pub cell_height_px: u32,
    pub effective_scale_factor: Option<f64>,
}

impl NativeTerminalSurfaceReceipt {
    pub fn from_snapshot(
        layout: SurfaceCompositionLayout,
        snapshot: &RenderSnapshot,
        rebuilt_rows: u16,
        reused_rows: u16,
        cell_metrics: CellMetrics,
        logical_bounds: Option<LogicalBounds>,
    ) -> Self {
        Self {
            presented: false,
            render_deferred: false,
            render_suspended: false,
            renderer_released: false,
            cols: layout.cols,
            rows: layout.rows,
            rebuilt_rows,
            reused_rows,
            cursor_col: snapshot.cursor.x,
            cursor_row: snapshot.cursor.y,
            cell_width_px: cell_metrics.width_px,
            cell_height_px: cell_metrics.height_px,
            effective_scale_factor: logical_bounds.map(|bounds| bounds.scale_factor),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionRenderInput {
    pub snapshot: Arc<RenderSnapshot>,
    pub selection: Option<SelectionSnapshot>,
    pub scrollbar_overlay: Option<ScrollbarOverlayState>,
    pub attention_frame: bool,
    pub synchronized_output: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PublishedFrame {
    pub generation: u64,
    pub attachment_epoch: u64,
    pub layout: SurfaceCompositionLayout,
    pub logical_bounds: LogicalBounds,
    pub input: SessionRenderInput,
    pub attach_tuple: Option<ferryx_terminal_types::protocol::PaneAttachTuple>,
    /// Last daemon sequence the session's grid had already applied when this
    /// frame was built, i.e. the output the frame really covers. `None` until the
    /// session has applied a sequence; the private QA frame-submission evidence is
    /// written only for real, non-empty coverage.
    pub covered_sequence: Option<u64>,
}

/// Receipt of a frame the GPU actually presented, tagged with the frame and attachment it
/// belongs to.
///
/// The native host defers every frame, so a bounds IPC cannot learn from its own return value
/// whether the surface was painted. This is the completion signal it waits on instead, and the
/// tags are what keep a late or detached completion from acknowledging a different attachment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PresentedFrame {
    pub generation: u64,
    pub attachment_epoch: u64,
    pub receipt: NativeTerminalSurfaceReceipt,
}

struct FrameBuilder(Arc<dyn Fn() -> bool + Send + Sync>);

impl std::fmt::Debug for FrameBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FrameBuilder")
    }
}

#[derive(Debug)]
pub struct SnapshotSlot {
    ready: Mutex<Option<Arc<PublishedFrame>>>,
    presented: tokio::sync::watch::Sender<Option<PresentedFrame>>,
    generation: AtomicU64,
    attached: AtomicBool,
    attachment_epoch: AtomicU64,
    /// Whether the last completed frame found the surface occluded. Kitty animations are not
    /// ticked and arm no pump deadline while this holds.
    render_suspended: AtomicBool,
    /// Whether the webview still waits for a presentation receipt: set by every attachment change,
    /// every bounds or render request from the pane and the surface turning visible again, and
    /// taken by the presented frame that emits the receipt. Output frames emit nothing.
    receipt_wanted: AtomicBool,
    /// Set when output advanced the grid and no frame was built for it yet: the pump only marks
    /// the slot and schedules a render, and the render builds the frame when it actually runs, so
    /// a burst of output batches between two renders costs one snapshot. While set, the ready
    /// frame is older than the grid and must not be acknowledged as presented.
    stale: AtomicBool,
    /// Builds the current frame from the session for a render that finds the slot stale.
    frame_builder: Mutex<Option<FrameBuilder>>,
    /// Wakes the session pump to re-read its Kitty animation deadline after a frame prepared
    /// outside the pump armed one, or after the surface became visible again.
    animation_wake: tokio::sync::Notify,
    /// Wakes the session pump after a request read scrollback (search, select-all, copy), which
    /// restores compressed pages, so the pump re-arms idle compression.
    history_read: tokio::sync::Notify,
    /// Test hook: every idle wait the session pump armed, in order.
    #[cfg(any(test, feature = "test-support"))]
    idle_wakeups: Mutex<Vec<std::time::Duration>>,
}

impl Default for SnapshotSlot {
    fn default() -> Self {
        Self::new()
    }
}

impl SnapshotSlot {
    pub fn new() -> Self {
        Self {
            ready: Mutex::new(None),
            presented: tokio::sync::watch::channel(None).0,
            generation: AtomicU64::new(0),
            attached: AtomicBool::new(false),
            attachment_epoch: AtomicU64::new(1),
            render_suspended: AtomicBool::new(false),
            receipt_wanted: AtomicBool::new(true),
            stale: AtomicBool::new(false),
            frame_builder: Mutex::new(None),
            animation_wake: tokio::sync::Notify::new(),
            history_read: tokio::sync::Notify::new(),
            #[cfg(any(test, feature = "test-support"))]
            idle_wakeups: Mutex::new(Vec::new()),
        }
    }

    /// Records an idle wait the session pump armed (test hook).
    #[cfg(any(test, feature = "test-support"))]
    pub fn note_idle_wakeup(&self, wakeup: std::time::Duration) {
        self.idle_wakeups.lock().push(wakeup);
    }

    /// The idle waits the session pump armed so far (test hook).
    #[cfg(any(test, feature = "test-support"))]
    pub fn idle_wakeups(&self) -> Vec<std::time::Duration> {
        self.idle_wakeups.lock().clone()
    }

    pub fn set_attached(&self, attached: bool) -> u64 {
        // Held across the whole transition so a presentation cannot be validated against the old
        // epoch and then land in the channel after this attachment is gone.
        let mut ready = self.ready.lock();
        let epoch = self.attachment_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        self.attached.store(attached, Ordering::SeqCst);
        // A new attachment owns a new surface; its visibility is unknown until it renders.
        self.render_suspended.store(false, Ordering::Release);
        self.receipt_wanted.store(true, Ordering::Release);
        if !attached {
            *ready = None;
        }
        // The previous attachment's presentation must never satisfy a waiter that belongs to this
        // one, and clearing it also wakes anybody parked on the old attachment.
        self.presented.send_replace(None);
        epoch
    }

    pub fn is_attached(&self) -> bool {
        self.attached.load(Ordering::Acquire)
    }

    pub fn current_epoch(&self) -> u64 {
        self.attachment_epoch.load(Ordering::Acquire)
    }

    pub fn is_attached_with_epoch(&self, expected_epoch: u64) -> bool {
        self.is_attached() && self.current_epoch() == expected_epoch
    }

    pub fn publish(
        &self,
        layout: SurfaceCompositionLayout,
        logical_bounds: LogicalBounds,
        input: SessionRenderInput,
        attach_tuple: Option<ferryx_terminal_types::protocol::PaneAttachTuple>,
        covered_sequence: Option<u64>,
    ) -> u64 {
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let attachment_epoch = self.current_epoch();
        let frame = Arc::new(PublishedFrame {
            generation,
            attachment_epoch,
            layout,
            logical_bounds,
            input,
            attach_tuple,
            covered_sequence,
        });
        let mut ready = self.ready.lock();
        *ready = Some(frame);
        self.stale.store(false, Ordering::Release);
        generation
    }

    /// Records that the grid moved past the ready frame without a new frame being built. Cleared
    /// by the next [`Self::publish`]. Callers hold the session lock, which serializes this with the
    /// frame build in [`Self::build_stale_frame`].
    pub fn mark_stale(&self) {
        let _ready = self.ready.lock();
        self.stale.store(true, Ordering::Release);
    }

    /// Installs the closure that builds and publishes the session's current frame.
    pub fn set_frame_builder(&self, builder: Arc<dyn Fn() -> bool + Send + Sync>) {
        *self.frame_builder.lock() = Some(FrameBuilder(builder));
    }

    /// Builds the current frame when the ready one is stale. Called by a render that has begun,
    /// so output arriving after the build schedules a follow-up render instead of being lost.
    /// A render of an occluded surface builds too: it may be the frame that finds the surface
    /// visible again, and that frame must show the current grid.
    ///
    /// Never blocks: returns `false` when the session is busy, leaving the slot stale so the
    /// caller can render what is ready and schedule a follow-up.
    pub fn build_stale_frame(&self) -> bool {
        if !self.is_stale() {
            return true;
        }
        let builder = self
            .frame_builder
            .lock()
            .as_ref()
            .map(|builder| Arc::clone(&builder.0));
        builder.is_none_or(|builder| builder())
    }

    /// Whether the ready frame is older than the grid (see [`Self::mark_stale`]).
    pub fn is_stale(&self) -> bool {
        self.stale.load(Ordering::Acquire)
    }

    pub fn consume(&self) -> Option<Arc<PublishedFrame>> {
        if !self.is_attached() {
            return None;
        }
        let frame = self.ready.lock().clone()?;
        if frame.attachment_epoch == self.current_epoch() {
            Some(frame)
        } else {
            None
        }
    }

    /// Records a frame the GPU presented. Rejected (returning `false`) when the attachment the
    /// frame was rendered for is gone, so a detached or superseded completion cannot mark the
    /// current attachment painted.
    ///
    /// The validity check and the publish share [`Self::set_attached`]'s lock: without that, a
    /// detach landing between them would push a retired frame into the channel after the channel
    /// had already been cleared, and the next attachment's waiter would read it as its own.
    pub fn publish_presentation(
        &self,
        generation: u64,
        attachment_epoch: u64,
        attach_tuple: Option<&ferryx_terminal_types::protocol::PaneAttachTuple>,
        receipt: NativeTerminalSurfaceReceipt,
    ) -> bool {
        let ready = self.ready.lock();
        let Some(current_frame) = ready.as_ref() else {
            return false;
        };
        // A frame older than the grid is not what the pane shows; acknowledging it would tell a
        // waiter the current content is on screen when it is not.
        if !receipt.presented
            || receipt.render_deferred
            || receipt.render_suspended
            || self.stale.load(Ordering::Acquire)
            || !self.is_attached_with_epoch(attachment_epoch)
            || current_frame.generation != generation
            || current_frame.attachment_epoch != attachment_epoch
            || current_frame.attach_tuple.as_ref() != attach_tuple
        {
            return false;
        }
        self.presented.send_replace(Some(PresentedFrame {
            generation,
            attachment_epoch,
            receipt,
        }));
        true
    }

    pub fn subscribe_presentations(
        &self,
    ) -> tokio::sync::watch::Receiver<Option<PresentedFrame>> {
        self.presented.subscribe()
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Records whether the last completed frame was suspended because the surface is occluded.
    /// Becoming visible again wakes the pump so a paused animation resumes.
    pub fn set_render_suspended(&self, suspended: bool) {
        if self.render_suspended.swap(suspended, Ordering::AcqRel) && !suspended {
            self.receipt_wanted.store(true, Ordering::Release);
            self.animation_wake.notify_one();
        }
    }

    /// Asks for a presentation receipt from the next presented frame (see `receipt_wanted`).
    pub fn request_presentation_receipt(&self) {
        self.receipt_wanted.store(true, Ordering::Release);
    }

    /// Whether a presented frame must emit a presentation receipt; clears the request.
    pub fn take_presentation_receipt_request(&self) -> bool {
        self.receipt_wanted.swap(false, Ordering::AcqRel)
    }

    pub fn render_suspended(&self) -> bool {
        self.render_suspended.load(Ordering::Acquire)
    }

    /// Asks the pump to re-read the session's Kitty animation deadline.
    pub fn wake_animation(&self) {
        self.animation_wake.notify_one();
    }

    pub fn animation_woken(&self) -> tokio::sync::futures::Notified<'_> {
        self.animation_wake.notified()
    }

    /// Records that a request read the session's scrollback; the pump treats it as activity.
    pub fn mark_history_read(&self) {
        self.history_read.notify_one();
    }

    pub fn history_read(&self) -> tokio::sync::futures::Notified<'_> {
        self.history_read.notified()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::composition::PhysicalBounds;

    fn no_binding() -> Option<ferryx_terminal_types::protocol::PaneAttachTuple> {
        None
    }

    fn mock_input() -> SessionRenderInput {
        use crate::cursor::{CursorSnapshot, CursorVisualStyle};
        use crate::snapshot::RenderSnapshot;
        SessionRenderInput {
            snapshot: Arc::new(RenderSnapshot {
                cols: 80,
                rows: 24,
                cursor: CursorSnapshot {
                    x: 0,
                    y: 0,
                    visible: false,
                    blinking: false,
                    wide_tail: false,
                    visual_style: CursorVisualStyle::Block,
                },
                grid: Vec::new(),
                images: Vec::new(),
            }),
            selection: None,
            scrollbar_overlay: None,
            attention_frame: false,
            synchronized_output: false,
        }
    }

    #[test]
    fn cloning_session_render_input_shares_snapshot_arc() {
        let input = mock_input();
        let cloned = input.clone();
        assert!(Arc::ptr_eq(&input.snapshot, &cloned.snapshot));
    }

    #[test]
    fn pane_liveness_native_binding_frame_submission_is_not_presentation() {
        let slot = SnapshotSlot::new();
        let mut presentations = slot.subscribe_presentations();
        slot.set_attached(true);
        presentations.borrow_and_update();
        let layout = SurfaceCompositionLayout {
            cols: 80,
            rows: 24,
            physical_bounds: PhysicalBounds {
                x: 0,
                y: 0,
                width: 800,
                height: 480,
            },
        };
        let bounds = LogicalBounds {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 480.0,
            scale_factor: 1.0,
        };
        let generation = slot.publish(layout, bounds, mock_input(), None, None);
        slot.consume().expect("submitted frame");
        assert!(presentations.borrow().is_none());
        let mut receipt = NativeTerminalSurfaceReceipt {
            presented: false,
            render_deferred: true,
            render_suspended: false,
            renderer_released: false,
            cols: 80,
            rows: 24,
            rebuilt_rows: 0,
            reused_rows: 0,
            cursor_col: 0,
            cursor_row: 0,
            cell_width_px: 10,
            cell_height_px: 20,
            effective_scale_factor: Some(1.0),
        };
        assert!(!slot.publish_presentation(generation, slot.current_epoch(), None, receipt));
        assert!(!presentations.has_changed().expect("live channel"));
        receipt.presented = true;
        receipt.render_deferred = false;
        assert!(slot.publish_presentation(generation, slot.current_epoch(), None, receipt));
        assert!(presentations
            .has_changed()
            .expect("actual completion notification"));
        assert!(
            presentations
                .borrow_and_update()
                .as_ref()
                .expect("completion")
                .receipt
                .presented
        );
    }

    #[test]
    fn publish_and_consume_updates_generation_and_leaves_frame() {
        let slot = SnapshotSlot::new();
        slot.set_attached(true);
        let layout = SurfaceCompositionLayout {
            cols: 80,
            rows: 24,
            physical_bounds: PhysicalBounds {
                x: 0,
                y: 0,
                width: 800,
                height: 480,
            },
        };
        let bounds = LogicalBounds {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 480.0,
            scale_factor: 1.0,
        };

        assert_eq!(slot.generation(), 0);
        assert!(slot.consume().is_none());

        let gen = slot.publish(layout, bounds, mock_input(), no_binding(), None);
        assert_eq!(gen, 1);
        assert_eq!(slot.generation(), 1);

        let consumed = slot.consume().expect("frame available");
        assert_eq!(consumed.generation, 1);
        assert_eq!(consumed.attachment_epoch, slot.current_epoch());

        // Triple-buffered: consequent consume still returns the published frame
        let consumed2 = slot.consume().expect("frame still available");
        assert_eq!(consumed2.generation, 1);

        // Detaching clears the frame and invalidates consume
        slot.set_attached(false);
        assert!(slot.consume().is_none());
        assert!(!slot.is_attached_with_epoch(consumed.attachment_epoch));
    }

    #[test]
    fn pane_liveness_native_binding_each_identity_mismatch_rejects_readiness() {
        let slot = SnapshotSlot::new();
        slot.set_attached(true);
        let mut presentations = slot.subscribe_presentations();
        let active = ferryx_terminal_types::protocol::PaneAttachTuple {
            backend_session_id: "backend".into(),
            incarnation: Some("incarnation".into()),
            daemon_epoch: "7".into(),
            frontend_session_id: "frontend".into(),
            pane_identity: "pane".into(),
            binding_key: "binding".into(),
            attempt_generation: 3,
        };
        let layout = SurfaceCompositionLayout {
            cols: 80,
            rows: 24,
            physical_bounds: PhysicalBounds {
                x: 0,
                y: 0,
                width: 800,
                height: 480,
            },
        };
        let bounds = LogicalBounds {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 480.0,
            scale_factor: 1.0,
        };
        let generation = slot.publish(layout, bounds, mock_input(), Some(active.clone()), None);
        let receipt = NativeTerminalSurfaceReceipt {
            presented: true,
            render_deferred: false,
            render_suspended: false,
            renderer_released: false,
            cols: 80,
            rows: 24,
            rebuilt_rows: 0,
            reused_rows: 0,
            cursor_col: 0,
            cursor_row: 0,
            cell_width_px: 10,
            cell_height_px: 20,
            effective_scale_factor: Some(1.0),
        };
        for field in 0..7 {
            let mut stale = active.clone();
            match field {
                0 => stale.backend_session_id = "other".into(),
                1 => stale.incarnation = Some("other".into()),
                2 => stale.daemon_epoch = "8".into(),
                3 => stale.frontend_session_id = "other".into(),
                4 => stale.pane_identity = "other".into(),
                5 => stale.binding_key = "other".into(),
                6 => stale.attempt_generation = 4,
                _ => unreachable!(),
            }
            assert!(!slot.publish_presentation(
                generation,
                slot.current_epoch(),
                Some(&stale),
                receipt
            ));
            assert!(presentations.borrow().is_none());
        }
        assert!(slot.publish_presentation(
            generation,
            slot.current_epoch(),
            Some(&active),
            receipt
        ));
        presentations.borrow_and_update();
        let mut stale = active.clone();
        stale.attempt_generation -= 1;
        assert!(!slot.publish_presentation(
            generation,
            slot.current_epoch(),
            Some(&stale),
            receipt
        ));
        assert!(!presentations.has_changed().unwrap());
        assert!(presentations.borrow().as_ref().unwrap().receipt.presented);
    }

    #[test]
    fn epoch_change_invalidates_stale_frame() {
        let slot = SnapshotSlot::new();
        slot.set_attached(true);
        let epoch1 = slot.current_epoch();

        let layout = SurfaceCompositionLayout {
            cols: 80,
            rows: 24,
            physical_bounds: PhysicalBounds {
                x: 0,
                y: 0,
                width: 800,
                height: 480,
            },
        };
        let bounds = LogicalBounds {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 480.0,
            scale_factor: 1.0,
        };
        slot.publish(layout, bounds, mock_input(), no_binding(), None);

        assert!(slot.is_attached_with_epoch(epoch1));
        assert!(slot.consume().is_some());

        // Reattach creates a new epoch
        let epoch2 = slot.set_attached(true);
        assert_ne!(epoch1, epoch2);

        // Prior frame had epoch1, so consume rejects it as stale until next publish
        assert!(slot.consume().is_none());

        slot.publish(layout, bounds, mock_input(), no_binding(), None);
        let frame2 = slot.consume().expect("frame available for epoch 2");
        assert_eq!(frame2.attachment_epoch, epoch2);
    }
}
