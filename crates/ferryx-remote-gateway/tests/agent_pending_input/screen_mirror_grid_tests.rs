//! The daemon's screen mirror as the remote grid subscriber consumes it.

use super::screen_mirror::ScreenMirror;

#[test]
fn grid_export_invalidates_baselines_after_seed_and_replay() {
    let mut mirror = ScreenMirror::new(80, 24).unwrap();
    mirror.feed(b"seed contents");
    let before = mirror.grid_frame(0).unwrap();
    let mut subscriber = crate::remote::mirror::GridSubscriber::new(80, 24);
    subscriber.frame(before.clone());
    let seed = mirror.seed().unwrap();
    let mut restored = ScreenMirror::from_seed(&seed).unwrap();
    let after = restored.grid_frame(0).unwrap();
    assert_ne!(before.epoch, after.epoch);
    assert!(matches!(
        subscriber.frame(after),
        crate::remote::protocol::RemoteGridFrame::Grid { .. }
    ));
    mirror.feed_replay(b"\r\nreplay");
    assert_ne!(before.epoch, mirror.grid_frame(0).unwrap().epoch);
}
