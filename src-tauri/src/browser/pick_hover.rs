//! Hover for the element picker on a Chromium tab whose page receives no mouse moves.
//!
//! On macOS the engine's window belongs to another app. Chromium drops mouse-moved events for a
//! window that is neither key nor main, and the engine cannot make itself active while Ferryx is
//! the active app (macOS cooperative activation ignores its activate request), so an armed picker
//! never saw a `mouseover` and drew no outline (F3 final run, todo 56). While a pick is armed the
//! host reads the pointer itself and moves the page's mouse there through DevTools
//! (`Input.dispatchMouseEvent`), which Blink delivers as trusted input.
//!
//! Only macOS needs it: on Windows and Linux X11 the engine window is a child of Ferryx's window
//! and gets its own mouse moves, and an off-screen tab gets the moves Ferryx forwards. The driver
//! is built and tested on every OS; only the macOS app starts it (`ipc::browser`).
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::future::Future;
use std::time::Duration;

use futures_util::{Stream, StreamExt};

/// How often the pointer is read while a pick is armed.
pub const HOVER_INTERVAL: Duration = Duration::from_millis(33);

/// A rectangle on screen, in points (top-left origin).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScreenRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Where the page of an engine tab is on screen: its pane, less the engine's own bars above the
/// page (Chrome's toolbar, an infobar), at the tab's zoom.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PageViewport {
    pane: ScreenRect,
    bars: f64,
    zoom: f64,
}

impl PageViewport {
    /// The viewport of a pane whose page is `inner_height` CSS pixels tall at `zoom`: the page
    /// fills the bottom of the pane and the bars the rest.
    pub fn new(pane: ScreenRect, inner_height: f64, zoom: f64) -> Self {
        let zoom = if zoom > 0.0 { zoom } else { 1.0 };
        let bars = (pane.height - inner_height * zoom).clamp(0.0, pane.height);
        Self { pane, bars, zoom }
    }

    /// The same page in the pane at its new place (a moved window keeps its bars).
    fn moved_to(self, pane: ScreenRect) -> Self {
        Self { pane, ..self }
    }

    /// The page point (CSS pixels in its viewport) under `cursor` (screen points), if the
    /// pointer is over the page.
    pub fn page_point(&self, cursor: (f64, f64)) -> Option<(f64, f64)> {
        let dx = cursor.0 - self.pane.x;
        let dy = cursor.1 - self.pane.y - self.bars;
        let inside =
            dx >= 0.0 && dy >= 0.0 && dx < self.pane.width && dy < self.pane.height - self.bars;
        inside.then(|| (dx / self.zoom, dy / self.zoom))
    }
}

/// What the driver reads and drives; the app wires it to the window, the pointer and the engine.
pub trait HoverHost {
    /// Whether the pick this driver serves is still armed.
    fn armed(&self) -> bool;
    /// The tab's pane and the pointer, both in screen points; `None` once the tab is gone.
    fn sample(&self) -> Option<(ScreenRect, (f64, f64))>;
    /// The tab's zoom factor.
    fn zoom(&self) -> f64;
    /// The page viewport's height in CSS pixels (`innerHeight`), if the page answers.
    fn inner_height(&self) -> impl Future<Output = Option<f64>> + Send;
    /// Moves the page's mouse to the viewport point.
    fn move_to(&self, x: f64, y: f64) -> impl Future<Output = ()> + Send;
}

/// Moves the page's mouse with the pointer on every tick until the pick ends or the tab goes
/// away. A move is sent only when the pointer is over the page and has moved a whole CSS pixel.
pub async fn drive<H: HoverHost>(host: &H, mut ticks: impl Stream<Item = ()> + Unpin) {
    let mut viewport: Option<PageViewport> = None;
    let mut last: Option<(i64, i64)> = None;
    while ticks.next().await.is_some() {
        if !host.armed() {
            return;
        }
        let Some((pane, cursor)) = host.sample() else {
            return;
        };
        // The bars are measured again only when the pane's height changes.
        let current = match viewport {
            Some(known) if known.pane.height == pane.height => known.moved_to(pane),
            _ => {
                let Some(inner_height) = host.inner_height().await else {
                    continue;
                };
                PageViewport::new(pane, inner_height, host.zoom())
            }
        };
        viewport = Some(current);
        let Some((x, y)) = current.page_point(cursor) else {
            last = None;
            continue;
        };
        let at = (x.floor() as i64, y.floor() as i64);
        if last == Some(at) {
            continue;
        }
        last = Some(at);
        host.move_to(x, y).await;
    }
}

/// The ticks the app drives hover with.
pub fn interval_ticks() -> impl Stream<Item = ()> + Unpin + Send {
    let mut interval = tokio::time::interval(HOVER_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    Box::pin(futures_util::stream::unfold(
        interval,
        |mut interval| async move {
            interval.tick().await;
            Some(((), interval))
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;
    use std::collections::VecDeque;

    const PANE: ScreenRect = ScreenRect {
        x: 700.0,
        y: 150.0,
        width: 900.0,
        height: 800.0,
    };

    /// A host whose pointer follows a script, one position per tick.
    struct Scripted {
        pointer: Mutex<VecDeque<Option<(f64, f64)>>>,
        armed_ticks: Mutex<usize>,
        moves: Mutex<Vec<(f64, f64)>>,
        measured: Mutex<usize>,
        inner_height: f64,
        zoom: f64,
    }

    impl Scripted {
        fn new(pointer: Vec<Option<(f64, f64)>>, armed_ticks: usize) -> Self {
            Self {
                pointer: Mutex::new(pointer.into()),
                armed_ticks: Mutex::new(armed_ticks),
                moves: Mutex::new(Vec::new()),
                measured: Mutex::new(0),
                // Chrome's 56-point toolbar above the page.
                inner_height: 744.0,
                zoom: 1.0,
            }
        }
    }

    impl HoverHost for Scripted {
        fn armed(&self) -> bool {
            let mut left = self.armed_ticks.lock();
            let armed = *left > 0;
            *left = left.saturating_sub(1);
            armed
        }
        fn sample(&self) -> Option<(ScreenRect, (f64, f64))> {
            // `None` in the script is the pointer off the pane; an empty script, a closed tab.
            let next = self.pointer.lock().pop_front()?;
            Some((PANE, next.unwrap_or((0.0, 0.0))))
        }
        fn zoom(&self) -> f64 {
            self.zoom
        }
        fn inner_height(&self) -> impl Future<Output = Option<f64>> + Send {
            *self.measured.lock() += 1;
            std::future::ready(Some(self.inner_height))
        }
        fn move_to(&self, x: f64, y: f64) -> impl Future<Output = ()> + Send {
            self.moves.lock().push((x, y));
            std::future::ready(())
        }
    }

    fn ticks(count: usize) -> impl Stream<Item = ()> + Unpin {
        futures_util::stream::iter(std::iter::repeat_n((), count))
    }

    #[test]
    fn the_page_point_is_the_pointer_below_the_engine_bars() {
        let viewport = PageViewport::new(PANE, 744.0, 1.0);
        assert_eq!(viewport.page_point((710.0, 216.0)), Some((10.0, 10.0)));
        // On Chrome's toolbar, left of the pane, past its bottom: not over the page.
        assert_eq!(viewport.page_point((710.0, 190.0)), None);
        assert_eq!(viewport.page_point((699.0, 400.0)), None);
        assert_eq!(viewport.page_point((710.0, 950.0)), None);
        // At 200% a screen point covers half a CSS pixel.
        let zoomed = PageViewport::new(PANE, 372.0, 2.0);
        assert_eq!(zoomed.page_point((720.0, 226.0)), Some((10.0, 10.0)));
        // A page taller than the pane (no bars) starts at the pane's top.
        assert_eq!(
            PageViewport::new(PANE, 900.0, 1.0).page_point((700.0, 150.0)),
            Some((0.0, 0.0))
        );
    }

    /// Todo 56: an armed pick on a tab that gets no mouse moves of its own follows the pointer.
    #[test]
    fn an_armed_pick_moves_the_page_mouse_with_the_pointer() {
        let host = Scripted::new(
            vec![
                Some((710.0, 216.0)),
                // Less than a CSS pixel away: nothing new to hover.
                Some((710.4, 216.4)),
                Some((800.0, 300.0)),
                // Off the page and back to the same point: hovered again.
                None,
                Some((800.0, 300.0)),
            ],
            usize::MAX,
        );
        futures_util::FutureExt::now_or_never(drive(&host, ticks(5))).expect("ready");
        assert_eq!(
            *host.moves.lock(),
            vec![(10.0, 10.0), (100.0, 94.0), (100.0, 94.0)]
        );
        // The bars are measured once while the pane keeps its height.
        assert_eq!(*host.measured.lock(), 1);
    }

    #[test]
    fn hover_stops_when_the_pick_ends_or_the_tab_goes() {
        let disarmed = Scripted::new(vec![Some((710.0, 216.0)); 4], 1);
        futures_util::FutureExt::now_or_never(drive(&disarmed, ticks(4))).expect("ready");
        assert_eq!(*disarmed.moves.lock(), vec![(10.0, 10.0)]);
        // The driver returned at the first disarmed tick: the rest of the script is unread.
        assert_eq!(disarmed.pointer.lock().len(), 3);

        let closed = Scripted::new(vec![Some((710.0, 216.0))], usize::MAX);
        futures_util::FutureExt::now_or_never(drive(&closed, ticks(10))).expect("ready");
        assert_eq!(*closed.moves.lock(), vec![(10.0, 10.0)]);
    }
}
