//! Shared CPU-frame producer: portal only when screencopy is unavailable at connect.
use super::*;
use crate::capture_linux::CaptureError;

#[derive(Debug)]
enum WlrError {
    Connect(CaptureError),
    Stream(CaptureError),
}

pub(super) fn run(
    handoff: &native_pipeline::Handoff<LinuxRawFrame>,
    sender: &SyncSender<MediaEvent>,
    output_name: Option<String>,
    fps: u32,
    scale_permille: u16,
    metadata_cursor: bool,
) -> Result<(), String> {
    fallback(
        || {
            run_wlr(
                handoff,
                sender,
                output_name,
                fps,
                scale_permille,
                metadata_cursor,
            )
        },
        || handoff.is_stopped(),
        |error| {
            warn!(%error, "screencopy unavailable; requesting portal capture");
            let mut cursor = CursorEmitter::default();
            let mut publisher = Publisher::new(scale_permille);
            crate::capture_linux_portal::PortalCapture::run(
                fps,
                metadata_cursor,
                handoff.cancellation(),
                |frame| match frame {
                    Some(frame) => publisher.captured(handoff, frame, Instant::now()),
                    None => publisher.still(handoff, Instant::now()),
                },
                |position, shape| cursor.emit(sender, handoff, position, shape),
            )
            .map_err(|error| format!("portal capture: {error:#}"))
        },
        |error| {
            warn!(%error, "Wayland capture unavailable; trying X11 / headless Xvfb capture");
            crate::capture_linux_x11::run_x11(handoff, fps, scale_permille)
        },
    )
}

#[derive(Default)]
struct CursorEmitter {
    cache: crate::cursor::ShapeCache,
    shape_id: Option<u32>,
    pending: Option<CursorShape>,
}
impl CursorEmitter {
    fn emit(
        &mut self,
        sender: &SyncSender<MediaEvent>,
        handoff: &native_pipeline::Handoff<LinuxRawFrame>,
        position: CursorUpdate,
        shape: Option<CursorShape>,
    ) {
        if let Some(shape) = shape {
            let (id, changed) = self.cache.update(shape);
            self.shape_id = Some(id);
            if changed.is_some() {
                self.pending = changed;
            }
        }
        match sender.try_send(MediaEvent::Cursor(
            position,
            self.shape_id,
            self.pending.take(),
        )) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(MediaEvent::Cursor(_, _, shape))) => self.pending = shape,
            Err(mpsc::TrySendError::Disconnected(_)) => handoff.stop(),
            Err(mpsc::TrySendError::Full(_)) => unreachable!("cursor event"),
        }
    }
}

fn fallback(
    wlr: impl FnOnce() -> Result<(), WlrError>,
    stopped: impl Fn() -> bool,
    portal: impl FnOnce(CaptureError) -> Result<(), String>,
    x11: impl FnOnce(CaptureError) -> Result<(), String>,
) -> Result<(), String> {
    match wlr() {
        Err(WlrError::Connect(error @ CaptureError::PortalRequired(_))) if !stopped() => {
            portal(error)
        }
        Err(WlrError::Connect(error)) if !stopped() => x11(error),
        Err(WlrError::Connect(error) | WlrError::Stream(error)) => Err(error.to_string()),
        Ok(()) => Ok(()),
    }
}

fn run_wlr(
    handoff: &native_pipeline::Handoff<LinuxRawFrame>,
    sender: &SyncSender<MediaEvent>,
    output_name: Option<String>,
    fps: u32,
    scale_permille: u16,
    metadata_cursor: bool,
) -> Result<(), WlrError> {
    let mut capture = LinuxCapture::connect_cancellable(
        LinuxCaptureConfig {
            output_name,
            ..Default::default()
        },
        handoff.cancellation(),
        Instant::now() + Duration::from_secs(5),
    )
    .map_err(WlrError::Connect)?;
    capture.enable_cursor_metadata(metadata_cursor);
    capture.set_use_damage(true);
    let mut cursor = CursorEmitter::default();
    let interval = Duration::from_micros(1_000_000 / u64::from(fps));
    let mut publisher = Publisher::new(scale_permille);
    // Without damage for this long, look at the screen anyway: a compositor that lost a
    // damage event must not freeze the viewer. An unchanged picture still sends nothing.
    const DAMAGE_RECHECK_INTERVAL: Duration = Duration::from_millis(500);
    let mut last_capture = Instant::now();
    while !handoff.is_stopped() {
        let started = Instant::now();
        if let Some(frame) = capture
            .capture_frame_cancellable(handoff.cancellation(), Duration::from_millis(50))
            .map_err(WlrError::Stream)?
        {
            last_capture = Instant::now();
            publisher.captured(handoff, frame, last_capture);
            handoff.pace_until(started + interval);
        } else {
            publisher.still(handoff, Instant::now());
            if last_capture.elapsed() >= DAMAGE_RECHECK_INTERVAL {
                capture.request_immediate_frame();
                last_capture = Instant::now();
            }
        }
        if let Some((position, shape)) = capture.take_cursor() {
            cursor.emit(sender, handoff, position, shape);
        }
    }
    Ok(())
}

/// Puts the CPU backends' captures through the idle gate.
///
/// Only wlr screencopy reports damage, and only for frames it waited for. Immediate wlr
/// copies, the portal and X11 always report an empty list, which there means "unknown" and
/// not "nothing changed". An empty list is therefore confirmed by comparing pixels; the
/// comparison stops at the first differing byte.
pub(crate) struct Publisher {
    pump: idle_gate::FramePump<LinuxRawFrame>,
    scale_permille: u16,
}

impl Publisher {
    pub(crate) fn new(scale_permille: u16) -> Self {
        Self {
            pump: idle_gate::FramePump::new(None),
            scale_permille,
        }
    }

    pub(crate) fn captured(
        &mut self,
        handoff: &native_pipeline::Handoff<LinuxRawFrame>,
        frame: crate::capture_linux::CapturedFrame,
        now: Instant,
    ) {
        let damaged = !frame.damage.is_empty();
        let frame = raw_frame(frame, self.scale_permille, now);
        if damaged
            || !self
                .pump
                .last()
                .is_some_and(|last| last.same_picture(&frame))
        {
            self.pump.changed(handoff, frame, now);
        } else {
            self.still(handoff, now);
        }
    }

    /// No new picture: the screen still shows the last one.
    pub(crate) fn still(
        &mut self,
        handoff: &native_pipeline::Handoff<LinuxRawFrame>,
        now: Instant,
    ) {
        self.pump.unchanged(handoff, now, |last| LinuxRawFrame {
            captured_at: now,
            ..last.clone()
        });
    }
}

fn raw_frame(
    mut frame: crate::capture_linux::CapturedFrame,
    scale_permille: u16,
    captured_at: Instant,
) -> LinuxRawFrame {
    let (bgra, stride, width, height) = if scale_permille < 1000 {
        let width =
            (((u64::from(frame.width) * u64::from(scale_permille)) / 1000) & !1).max(2) as u32;
        let height =
            (((u64::from(frame.height) * u64::from(scale_permille)) / 1000) & !1).max(2) as u32;
        let bgra = downscale_bgra_nearest(
            &frame.bgra,
            frame.stride as usize,
            frame.width,
            frame.height,
            width,
            height,
        );
        (bgra, width as usize * 4, width, height)
    } else {
        (
            std::mem::take(&mut frame.bgra),
            frame.stride as usize,
            frame.width,
            frame.height,
        )
    };
    LinuxRawFrame {
        bgra: Arc::new(PooledBgra(bgra)),
        stride,
        width,
        height,
        captured_at,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn cursor_emitter_retains_shape_under_backpressure_and_deduplicates() {
        let handoff = native_pipeline::Handoff::new();
        let (sender, receiver) = mpsc::sync_channel(1);
        let position = CursorUpdate {
            x: 0.5,
            y: 0.5,
            cursor_type: 1,
        };
        let shape = CursorShape {
            shape_id: 0,
            width: 1,
            height: 1,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba: vec![1, 2, 3, 255],
        };
        sender
            .try_send(MediaEvent::Cursor(position, None, None))
            .unwrap();
        let mut emitter = CursorEmitter::default();
        emitter.emit(&sender, &handoff, position, Some(shape.clone()));
        assert!(emitter.pending.is_some());
        receiver.recv().unwrap();
        emitter.emit(&sender, &handoff, position, None);
        let MediaEvent::Cursor(_, id, changed) = receiver.recv().unwrap() else {
            panic!("cursor event");
        };
        assert_eq!(changed.unwrap().shape_id, id.unwrap());
        emitter.emit(&sender, &handoff, position, Some(shape));
        let MediaEvent::Cursor(_, next_id, changed) = receiver.recv().unwrap() else {
            panic!("cursor event");
        };
        assert_eq!(id, next_id);
        assert!(changed.is_none());
        emitter.emit(&sender, &handoff, position, None);
        let MediaEvent::Cursor(_, next_id, changed) = receiver.recv().unwrap() else {
            panic!("cursor event");
        };
        assert_eq!(id, next_id);
        assert!(changed.is_none());
    }

    fn screen(
        pixel: u8,
        damage: Vec<crate::capture_linux::DamageRect>,
    ) -> crate::capture_linux::CapturedFrame {
        crate::capture_linux::CapturedFrame {
            bgra: vec![pixel; 4 * 4 * 2],
            width: 4,
            height: 2,
            stride: 16,
            damage,
            presentation_time_ns: 0,
        }
    }

    #[test]
    fn captures_without_damage_are_skipped_only_when_the_pixels_are_equal() {
        let handoff = native_pipeline::Handoff::new();
        let mut publisher = Publisher::new(1000);
        let start = Instant::now();
        let mut published = 0;
        let mut capture = |tick: u32, frame| {
            publisher.captured(&handoff, frame, start + tick * Duration::from_millis(16));
            if let Some(work) = handoff.try_next() {
                published += u32::from(work.frame.is_some());
                handoff.mark_keyframe_emitted();
            }
            published
        };
        // X11 and the portal: 60 captures of a still screen encode one picture.
        for tick in 0..60 {
            capture(tick, screen(1, Vec::new()));
        }
        assert_eq!(capture(60, screen(1, Vec::new())), 1);
        // Changed pixels are sent although the backend reports no damage.
        assert_eq!(capture(61, screen(2, Vec::new())), 2);
        // Reported damage is trusted without comparing.
        let damage = crate::capture_linux::DamageRect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        assert_eq!(capture(62, screen(2, vec![damage])), 3);
    }

    #[test]
    fn screencopy_success_never_opens_portal() {
        fallback(
            || Ok(()),
            || false,
            |_| panic!("portal must not open"),
            |_| panic!("x11 must not open"),
        )
        .unwrap();
    }

    #[test]
    fn screencopy_failure_precedes_portal() {
        let order = RefCell::new(Vec::new());
        fallback(
            || {
                order.borrow_mut().push("wlr");
                Err(WlrError::Connect(CaptureError::PortalRequired(
                    "screencopy",
                )))
            },
            || false,
            |error| {
                assert!(matches!(error, CaptureError::PortalRequired("screencopy")));
                order.borrow_mut().push("portal");
                Ok(())
            },
            |_| panic!("x11 must not open when the portal is available"),
        )
        .unwrap();
        assert_eq!(*order.borrow(), ["wlr", "portal"]);
    }

    #[test]
    fn cancelled_screencopy_does_not_open_picker() {
        assert!(fallback(
            || Err(WlrError::Connect(CaptureError::PortalRequired(
                "screencopy"
            ))),
            || true,
            |_| panic!("portal must not open"),
            |_| panic!("x11 must not open")
        )
        .is_err());
    }

    #[test]
    fn mid_stream_screencopy_error_does_not_open_portal() {
        for error in [
            CaptureError::CaptureFailed,
            CaptureError::PortalRequired("output removed"),
        ] {
            assert!(fallback(
                || Err(WlrError::Stream(error)),
                || false,
                |_| panic!("connected screencopy must not open portal"),
                |_| panic!("connected screencopy must not open x11"),
            )
            .is_err());
        }
    }

    #[test]
    fn non_portal_connect_error_falls_back_to_x11() {
        let order = RefCell::new(Vec::new());
        fallback(
            || {
                Err(WlrError::Connect(CaptureError::OutputNotFound(Some(
                    "HDMI-A-2".into(),
                ))))
            },
            || false,
            |_| panic!("a non-protocol connect error must not open the portal"),
            |error| {
                assert!(matches!(error, CaptureError::OutputNotFound(_)));
                order.borrow_mut().push("x11");
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(*order.borrow(), ["x11"]);
    }

    #[test]
    fn portal_error_is_not_hidden() {
        assert_eq!(
            fallback(
                || Err(WlrError::Connect(CaptureError::PortalRequired(
                    "screencopy"
                ))),
                || false,
                |_| Err("denied".into()),
                |_| panic!("x11 must not open when the portal is available"),
            ),
            Err("denied".into())
        );
    }
}
