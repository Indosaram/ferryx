//! Keeps the owner's default input across a virtual microphone driver install. macOS makes the
//! newest input the default when the owner never chose one, so "Ferryx Microphone" would replace
//! the real microphone in every app. The GUI (the owner's session, where the default lives)
//! remembers the default before the privileged step and puts it back once the restarted audio
//! service has published its devices. An owner who had chosen "Ferryx Microphone" keeps it.

use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use tracing::warn;

/// The visible virtual microphone (`FerryxMicConfig.hpp` `MicUID`).
pub const MIC_UID: &str = "dev.ferryx.mic";
/// Once the microphone is back, this long without a notification means macOS has chosen.
const SETTLED: Duration = Duration::from_secs(3);
/// The most the audio service gets to restart and publish its devices.
const RESTART_LIMIT: Duration = Duration::from_secs(30);
/// The most it gets to answer before the driver step, which must not wait for a hung service:
/// the step's administrator script is what restarts it.
#[cfg(target_os = "macos")]
const SETUP_LIMIT: Duration = Duration::from_secs(3);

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

/// What the audio service said before the driver step.
struct Before<A> {
    audio: A,
    previous: Option<String>,
    loaded: bool,
}

/// Opens and reads the audio service on a thread of its own, for at most `limit`. A later answer
/// is refused and dropped on that thread, so nothing is ever restored from it.
fn read_before<A: AudioInputs + Send + 'static>(
    open: impl FnOnce() -> Option<A> + Send + 'static,
    limit: Duration,
) -> Option<Before<A>> {
    let (sender, receiver) = mpsc::sync_channel(0);
    std::thread::spawn(move || {
        if let Some(audio) = open() {
            let previous = audio.default_input();
            let loaded = audio.has_device(MIC_UID);
            let _ = sender.send(Before {
                audio,
                previous,
                loaded,
            });
        }
    });
    receiver
        .recv_timeout(limit)
        .inspect_err(|error| warn!(%error, "the default microphone is not kept this time"))
        .ok()
}

/// Runs the driver `step` (`install` or uninstall) without letting an install take over the
/// default input. `marker` is the file that remembers, across an uninstall, that the owner had
/// chosen the virtual microphone; macOS gives that choice back on the next install by itself.
/// Without an answer from `open` within `limit`, only `step` runs.
pub fn keep_default_input<A: AudioInputs + Send + 'static, E>(
    open: impl FnOnce() -> Option<A> + Send + 'static,
    limit: Duration,
    install: bool,
    marker: Option<&Path>,
    step: impl FnOnce() -> Result<(), E>,
) -> Result<(), E> {
    let Some(Before {
        audio,
        previous,
        loaded,
    }) = read_before(open, limit)
    else {
        return step();
    };
    let ours = previous.as_deref() == Some(MIC_UID);
    // While the microphone is loaded the current default is the truth; the marker only speaks
    // for one that was removed.
    let chosen = ours || (!loaded && marker.is_some_and(Path::is_file));
    step()?;
    if !install {
        if let (true, Some(marker)) = (loaded, marker) {
            remember(marker, ours);
        }
    } else if let (false, Some(previous)) = (chosen, previous) {
        restore(&audio, &previous);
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
    {
        let open = || {
            crate::virtual_mic_macos::HalInputs::subscribe()
                .inspect_err(|status| warn!(status, "watching the default microphone failed"))
                .ok()
        };
        keep_default_input(open, SETUP_LIMIT, install, marker, step)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (install, marker);
        step()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    const BUILT_IN: &str = "builtin";
    /// A bound that only a broken test reaches.
    const BOUND: Duration = Duration::from_secs(10);

    /// The service after one notification: what changed, the inputs listed, the default.
    type Step = (AudioChange, &'static [&'static str], &'static str);

    struct Service {
        devices: RefCell<Vec<&'static str>>,
        default: RefCell<Option<String>>,
        steps: RefCell<VecDeque<Step>>,
        set: Arc<Mutex<Vec<String>>>,
        /// How long the service says nothing while it restarts.
        restart_silence: Duration,
        /// Disconnects its receiver when the service is dropped.
        _alive: Option<mpsc::Sender<()>>,
    }

    impl Service {
        fn new(devices: &[&'static str], default: Option<&str>, steps: &[Step]) -> Self {
            Self {
                devices: RefCell::new(devices.to_vec()),
                default: RefCell::new(default.map(str::to_owned)),
                steps: RefCell::new(steps.iter().copied().collect()),
                set: Arc::default(),
                restart_silence: Duration::ZERO,
                _alive: None,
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
            self.set.lock().expect("writes").push(uid.to_owned());
            *self.default.borrow_mut() = Some(uid.to_owned());
            true
        }

        fn next_change(&self, quiet: Duration) -> Option<AudioChange> {
            let (change, devices, default) = self.steps.borrow_mut().pop_front()?;
            if change == AudioChange::ServiceRestarted && quiet < self.restart_silence {
                return None;
            }
            *self.devices.borrow_mut() = devices.to_vec();
            *self.default.borrow_mut() = Some(default.to_owned());
            Some(change)
        }
    }

    const BOTH: &[&str] = &[BUILT_IN, MIC_UID];
    const RESTART_TAKES_OVER: &[Step] = &[(AudioChange::ServiceRestarted, BOTH, MIC_UID)];

    /// Runs one driver change and returns the default inputs it wrote.
    fn run(service: Service, install: bool, marker: &Path) -> Vec<String> {
        let set = service.set.clone();
        let open = move || Some(service);
        keep_default_input(open, BOUND, install, Some(marker), || Ok::<_, ()>(()))
            .expect("driver step");
        let written = set.lock().expect("writes").clone();
        written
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
        assert_eq!(run(service, true, &marker), [BUILT_IN]);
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
        assert_eq!(run(late_device, true, &marker), [BUILT_IN]);
        // The default moves only after every device is back.
        let late_move = Service::new(
            &[BUILT_IN],
            Some(BUILT_IN),
            &[
                (AudioChange::ServiceRestarted, BOTH, BUILT_IN),
                (AudioChange::Devices, BOTH, MIC_UID),
            ],
        );
        assert_eq!(run(late_move, true, &marker), [BUILT_IN]);
    }

    #[test]
    fn rd_mic_default_input_is_left_alone_when_the_install_did_not_move_it() {
        let (_dir, marker) = marker();
        let service = Service::new(
            &[BUILT_IN],
            Some(BUILT_IN),
            &[(AudioChange::ServiceRestarted, BOTH, BUILT_IN)],
        );
        assert!(run(service, true, &marker).is_empty());
    }

    #[test]
    fn rd_mic_default_input_stays_on_the_microphone_the_owner_chose() {
        let (_dir, marker) = marker();
        // Update while it is the default.
        let update = Service::new(BOTH, Some(MIC_UID), RESTART_TAKES_OVER);
        assert!(run(update, true, &marker).is_empty());
        // Uninstalled while it was the default, then installed again.
        run(Service::new(BOTH, Some(MIC_UID), &[]), false, &marker);
        let reinstall = Service::new(&[BUILT_IN], Some(BUILT_IN), RESTART_TAKES_OVER);
        assert!(run(reinstall, true, &marker).is_empty());
        // A later uninstall with another default forgets the choice.
        run(Service::new(BOTH, Some(BUILT_IN), &[]), false, &marker);
        let fresh = Service::new(&[BUILT_IN], Some(BUILT_IN), RESTART_TAKES_OVER);
        assert_eq!(run(fresh, true, &marker), [BUILT_IN]);
    }

    #[test]
    fn rd_mic_default_input_is_not_guessed_when_the_previous_device_is_gone() {
        let (_dir, marker) = marker();
        let service = Service::new(
            &[BUILT_IN],
            Some(BUILT_IN),
            &[(AudioChange::ServiceRestarted, &[MIC_UID], MIC_UID)],
        );
        assert!(run(service, true, &marker).is_empty());
    }

    #[test]
    fn rd_mic_default_input_is_watched_through_a_slow_restart_during_an_update() {
        let (_dir, marker) = marker();
        // The loaded microphone is listed before the restart too.
        let mut update = Service::new(BOTH, Some(BUILT_IN), RESTART_TAKES_OVER);
        update.restart_silence = SETTLED * 3;
        assert_eq!(run(update, true, &marker), [BUILT_IN]);
    }

    #[test]
    fn rd_mic_default_input_ignores_an_old_marker_while_the_microphone_is_loaded() {
        let (_dir, marker) = marker();
        std::fs::write(&marker, b"").expect("marker");
        // The driver came back without the app and the owner uses another input again.
        let update = Service::new(BOTH, Some(BUILT_IN), RESTART_TAKES_OVER);
        assert_eq!(run(update, true, &marker), [BUILT_IN]);
    }

    #[test]
    fn rd_mic_default_input_gives_up_on_a_hung_audio_service_and_drops_its_late_answer() {
        let mut service = Service::new(&[BUILT_IN], Some(BUILT_IN), RESTART_TAKES_OVER);
        let (alive, dropped) = mpsc::channel();
        service._alive = Some(alive);
        let set = service.set.clone();
        let (answer, hung) = mpsc::channel::<()>();
        let (stepped, step_ran) = mpsc::channel();
        let caller = std::thread::spawn(move || {
            let open = move || {
                let _ = hung.recv();
                Some(service)
            };
            keep_default_input(open, Duration::ZERO, true, None, || stepped.send(()))
        });
        step_ran
            .recv_timeout(BOUND)
            .expect("the driver step runs although the service never answered");
        assert_eq!(caller.join().expect("caller"), Ok(()));
        answer.send(()).expect("the reader still waits");
        assert_eq!(
            dropped.recv_timeout(BOUND),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        assert!(set.lock().expect("writes").is_empty());
    }

    #[test]
    fn rd_mic_default_input_is_untouched_when_the_driver_step_fails() {
        let service = Service::new(&[BUILT_IN], Some(BUILT_IN), RESTART_TAKES_OVER);
        let set = service.set.clone();
        let open = move || Some(service);
        let result = keep_default_input(open, BOUND, true, None, || Err("cancelled"));
        assert_eq!(result, Err("cancelled"));
        assert!(set.lock().expect("writes").is_empty());
    }
}
