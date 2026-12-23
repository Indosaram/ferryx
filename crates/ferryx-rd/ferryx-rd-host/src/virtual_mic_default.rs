//! Keeps the owner's default input across a virtual microphone driver install. macOS makes the
//! newest input the default when the owner never chose one, so "Ferryx Microphone" would replace
//! the real microphone in every app. The GUI (the owner's session, where the default lives)
//! remembers the default before the privileged step and puts it back once the restarted audio
//! service has published its devices. An owner who had chosen "Ferryx Microphone" keeps it.

use std::path::Path;
use std::time::{Duration, Instant};

use tracing::warn;

/// The visible virtual microphone (`FerryxMicConfig.hpp` `MicUID`).
pub const MIC_UID: &str = "dev.ferryx.mic";
/// Once the microphone is back, this long without a notification means macOS has chosen.
const SETTLED: Duration = Duration::from_secs(3);
/// The most the audio service gets to restart and publish its devices.
const RESTART_LIMIT: Duration = Duration::from_secs(30);

/// One notification from the audio service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioChange {
    /// The service came back; anything read before this describes the old one.
    ServiceRestarted,
    /// The device list or the default input changed.
    Devices,
}

/// The audio service's inputs, and its notifications since this was created.
pub trait AudioInputs {
    fn default_input(&self) -> Option<String>;
    fn has_device(&self, uid: &str) -> bool;
    fn set_default_input(&self, uid: &str) -> bool;
    /// The next notification, or `None` once `quiet` passed without one.
    fn next_change(&self, quiet: Duration) -> Option<AudioChange>;
}

/// Runs the driver `step` (`install` or uninstall) without letting an install take over the
/// default input. `marker` is the file that remembers, across an uninstall, that the owner had
/// chosen the virtual microphone; macOS gives that choice back on the next install by itself.
pub fn keep_default_input<E>(
    audio: &impl AudioInputs,
    install: bool,
    marker: Option<&Path>,
    step: impl FnOnce() -> Result<(), E>,
) -> Result<(), E> {
    let previous = audio.default_input();
    let ours = previous.as_deref() == Some(MIC_UID);
    let loaded = audio.has_device(MIC_UID);
    // While the microphone is loaded the current default is the truth; the marker only speaks
    // for one that was removed.
    let chosen = ours || (!loaded && marker.is_some_and(Path::is_file));
    step()?;
    if !install {
        if let (true, Some(marker)) = (loaded, marker) {
            remember(marker, ours);
        }
    } else if let (false, Some(previous)) = (chosen, previous) {
        restore(audio, &previous);
    }
    Ok(())
}

fn remember(marker: &Path, chosen: bool) {
    let written = if chosen {
        marker
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(marker, b""))
    } else {
        match std::fs::remove_file(marker) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            removed => removed,
        }
    };
    if let Err(error) = written {
        warn!(%error, "remembering the default microphone choice failed");
    }
}

/// Puts `previous` back if the restarted service made the virtual microphone the default. A
/// previous device that does not come back leaves the default as macOS chose it.
fn restore(audio: &impl AudioInputs, previous: &str) {
    let deadline = Instant::now() + RESTART_LIMIT;
    let mut restarted = false;
    loop {
        let back = restarted && audio.has_device(MIC_UID);
        if back
            && audio.default_input().as_deref() == Some(MIC_UID)
            && audio.has_device(previous)
            && !audio.set_default_input(previous)
        {
            warn!("putting the previous default microphone back failed");
            return;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        // Silence before the microphone is back means the restart is still going on.
        let quiet = if back { SETTLED.min(left) } else { left };
        match audio.next_change(quiet) {
            Some(AudioChange::ServiceRestarted) => restarted = true,
            Some(AudioChange::Devices) if !left.is_zero() => {}
            _ => return,
        }
    }
}

/// [`keep_default_input`] against this Mac's audio service; elsewhere there is no default to
/// protect and only `step` runs.
pub fn keeping_default_input<E>(
    install: bool,
    marker: Option<&Path>,
    step: impl FnOnce() -> Result<(), E>,
) -> Result<(), E> {
    #[cfg(target_os = "macos")]
    match crate::virtual_mic_macos::HalInputs::subscribe() {
        Ok(audio) => return keep_default_input(&audio, install, marker, step),
        Err(status) => warn!(status, "watching the default microphone failed"),
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (install, marker);
    step()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    const BUILT_IN: &str = "builtin";

    /// The service after one notification: what changed, the inputs listed, the default.
    type Step = (AudioChange, &'static [&'static str], &'static str);

    struct Service {
        devices: RefCell<Vec<&'static str>>,
        default: RefCell<Option<String>>,
        steps: RefCell<VecDeque<Step>>,
        set: RefCell<Vec<String>>,
    }

    impl Service {
        fn new(devices: &[&'static str], default: Option<&str>, steps: &[Step]) -> Self {
            Self {
                devices: RefCell::new(devices.to_vec()),
                default: RefCell::new(default.map(str::to_owned)),
                steps: RefCell::new(steps.iter().copied().collect()),
                set: RefCell::default(),
            }
        }
    }

    impl AudioInputs for Service {
        fn default_input(&self) -> Option<String> {
            self.default.borrow().clone()
        }

        fn has_device(&self, uid: &str) -> bool {
            self.devices.borrow().contains(&uid)
        }

        fn set_default_input(&self, uid: &str) -> bool {
            self.set.borrow_mut().push(uid.to_owned());
            *self.default.borrow_mut() = Some(uid.to_owned());
            true
        }

        fn next_change(&self, _quiet: Duration) -> Option<AudioChange> {
            let (change, devices, default) = self.steps.borrow_mut().pop_front()?;
            *self.devices.borrow_mut() = devices.to_vec();
            *self.default.borrow_mut() = Some(default.to_owned());
            Some(change)
        }
    }

    const BOTH: &[&str] = &[BUILT_IN, MIC_UID];
    const RESTART_TAKES_OVER: &[Step] = &[(AudioChange::ServiceRestarted, BOTH, MIC_UID)];

    fn run(service: &Service, install: bool, marker: &Path) {
        keep_default_input(service, install, Some(marker), || Ok::<_, ()>(()))
            .expect("driver step");
    }

    fn marker() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("chosen");
        (dir, marker)
    }

    #[test]
    fn rd_mic_default_input_is_put_back_when_the_install_takes_it() {
        let (_dir, marker) = marker();
        let service = Service::new(&[BUILT_IN], Some(BUILT_IN), RESTART_TAKES_OVER);
        run(&service, true, &marker);
        assert_eq!(*service.set.borrow(), [BUILT_IN]);
    }

    #[test]
    fn rd_mic_default_input_waits_for_the_previous_device_and_a_late_move() {
        let (_dir, marker) = marker();
        // The plug-in is published first, the previous device later.
        let late_device = Service::new(
            &[BUILT_IN],
            Some(BUILT_IN),
            &[
                (AudioChange::ServiceRestarted, &[MIC_UID], MIC_UID),
                (AudioChange::Devices, BOTH, MIC_UID),
            ],
        );
        run(&late_device, true, &marker);
        assert_eq!(*late_device.set.borrow(), [BUILT_IN]);
        // The default moves only after every device is back.
        let late_move = Service::new(
            &[BUILT_IN],
            Some(BUILT_IN),
            &[
                (AudioChange::ServiceRestarted, BOTH, BUILT_IN),
                (AudioChange::Devices, BOTH, MIC_UID),
            ],
        );
        run(&late_move, true, &marker);
        assert_eq!(*late_move.set.borrow(), [BUILT_IN]);
    }

    #[test]
    fn rd_mic_default_input_is_left_alone_when_the_install_did_not_move_it() {
        let (_dir, marker) = marker();
        let service = Service::new(
            &[BUILT_IN],
            Some(BUILT_IN),
            &[(AudioChange::ServiceRestarted, BOTH, BUILT_IN)],
        );
        run(&service, true, &marker);
        assert!(service.set.borrow().is_empty());
    }

    #[test]
    fn rd_mic_default_input_stays_on_the_microphone_the_owner_chose() {
        let (_dir, marker) = marker();
        // Update while it is the default.
        let update = Service::new(BOTH, Some(MIC_UID), RESTART_TAKES_OVER);
        run(&update, true, &marker);
        assert!(update.set.borrow().is_empty());
        // Uninstalled while it was the default, then installed again.
        run(&Service::new(BOTH, Some(MIC_UID), &[]), false, &marker);
        let reinstall = Service::new(&[BUILT_IN], Some(BUILT_IN), RESTART_TAKES_OVER);
        run(&reinstall, true, &marker);
        assert!(reinstall.set.borrow().is_empty());
        // A later uninstall with another default forgets the choice.
        run(&Service::new(BOTH, Some(BUILT_IN), &[]), false, &marker);
        let fresh = Service::new(&[BUILT_IN], Some(BUILT_IN), RESTART_TAKES_OVER);
        run(&fresh, true, &marker);
        assert_eq!(*fresh.set.borrow(), [BUILT_IN]);
    }

    #[test]
    fn rd_mic_default_input_is_not_guessed_when_the_previous_device_is_gone() {
        let (_dir, marker) = marker();
        let service = Service::new(
            &[BUILT_IN],
            Some(BUILT_IN),
            &[(AudioChange::ServiceRestarted, &[MIC_UID], MIC_UID)],
        );
        run(&service, true, &marker);
        assert!(service.set.borrow().is_empty());
    }

    #[test]
    fn rd_mic_default_input_is_untouched_when_the_driver_step_fails() {
        let service = Service::new(&[BUILT_IN], Some(BUILT_IN), RESTART_TAKES_OVER);
        let result = keep_default_input(&service, true, None, || Err("cancelled"));
        assert_eq!(result, Err("cancelled"));
        assert!(service.set.borrow().is_empty());
    }
}
