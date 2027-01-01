//! Input fencing (todo 12): one device types into a session at a time.
//!
//! Two devices viewing the same session used to interleave input bytes on the
//! PTY. This registry is the single ownership check every input path consults
//! before a byte reaches the pane's writer. It lives in the gateway crate so
//! the phone sockets (terminal/grid), the paired-host machine transport and
//! the daemon's local dispatch all share one process-wide fence
//! ([`input_fence`]):
//!
//! - local desktop (`write_session_input`) and desktop-into-SSH (`RemoteWrite`)
//!   name their daemon client's PID ([`InputDevice::LocalClient`]);
//! - paired `Write`/`PasteWrite` from the phone sockets name the paired device
//!   id ([`InputDevice::PairedDevice`]);
//! - the paired host (`write_machine_input` / `interrupt_machine_input`) names
//!   a synthetic paired-host device ([`InputDevice::PairedHost`]);
//! - agent writes ([`InputDevice::Agent`]) go through the same check and are
//!   refused while a device holds, never acquiring ownership.
//!
//! Rules: the first device to type while no one holds acquires; the holder
//! keeps the right while it types (each write extends the idle deadline) and
//! loses it after [`INPUT_OWNERSHIP_IDLE_TIMEOUT_SECS`] without input, on
//! disconnect ([`InputFence::release`]), on revoke
//! ([`InputFence::release_device`]), or on an explicit takeover
//! ([`InputFence::takeover`]). A non-holder's bytes are never written or
//! queued: the check runs before the `inputAckV1` sequence admission
//! ([`crate::remote::input_ack`]), so a refused numbered frame does not
//! consume its sequence number.
//!
//! Automatic terminal query replies (cursor position, device attributes,
//! mode/colour reports, and the kitty keyboard reply `CSI ? <digits> u`,
//! matched by [`classify_input`]) are exempt: the reply owner writes them
//! without acquiring or extending the right, so a held phone still answers the
//! program's queries while the holder types.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::machine_backend::is_terminal_report;

/// How long a holder keeps the input right without typing before another
/// device's write is admitted again.
pub const INPUT_OWNERSHIP_IDLE_TIMEOUT_SECS: u64 = 30;

/// Stable `Error.code` of a refused write. Clients show the "another device is
/// viewing" indicator with a takeover action for exactly this code; the bytes
/// of a refused frame are never written or queued.
pub const INPUT_HELD_CODE: &str = "INPUT_HELD";

/// The wire code of the `inputHeld` / `inputOwnership` socket frames.
pub const INPUT_HELD_MESSAGE: &str = "inputHeld";

/// Advertised in `GetCapabilities` by a daemon that enforces input fencing.
pub const INPUT_FENCING_CAPABILITY: &str = "inputFencingV1";

/// Which client is asking for the right to type. Two transports with the same
/// identity share one right (one device's two sockets into the same session do
/// not fence each other out).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum InputDevice {
    /// A local daemon client (desktop, CLI). The PID separates the desktop
    /// from a co-hosted agent process.
    LocalClient(u32),
    /// A paired device (phone, tablet) behind the remote gateway, by device id.
    PairedDevice(String),
    /// The paired-host machine transport writing into a pane it owns.
    PairedHost(String),
    /// An agent (supervisor/hub) write. It never acquires: admitted only while
    /// no device holds, refused with `Held` otherwise.
    Agent(String),
}

impl InputDevice {
    /// The label the indicator shows for this holder.
    pub fn label(&self) -> String {
        match self {
            Self::LocalClient(pid) => format!("desktop ({pid})"),
            Self::PairedDevice(id) => format!("device {id}"),
            Self::PairedHost(id) => format!("paired host {id}"),
            Self::Agent(id) => format!("agent {id}"),
        }
    }

    /// The machine-readable holder kind on the wire.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::LocalClient(_) => "desktop",
            Self::PairedDevice(_) => "device",
            Self::PairedHost(_) => "pairedHost",
            Self::Agent(_) => "agent",
        }
    }
}

/// What a holder looks like to the refused device and the indicator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputHolder {
    pub device: String,
    pub kind: String,
    /// Seconds left before the right lapses without input.
    pub idle_remaining_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HeldRight {
    owner: InputDevice,
    last_input: Instant,
}

/// The outcome of the ownership check for one write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputFenceVerdict {
    /// The write goes through. With `acquired` the device just took the right;
    /// the holder's writes keep it (and extend the idle deadline).
    Admitted { acquired: bool },
    /// Another device holds the right; the bytes are not written or queued.
    Held { holder: InputHolder },
}

/// Whether the bytes are a human's typing or the terminal's own answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputKind {
    /// Human (or agent) typing: goes through the ownership check.
    Typing,
    /// An automatic terminal query reply: always admitted, never acquires or
    /// extends the right, and never changes the holder.
    TerminalReport,
}

/// Classifies one write. The kitty keyboard reply `CSI ? <digits> u` is a
/// terminal report like DSR/CPR/DA: [`is_terminal_report`] already covers the
/// other reply shapes, and the kitty reply's `u` terminator with a `?`-flag
/// body follows the same rule.
pub fn classify_input(data: &[u8]) -> InputKind {
    if is_terminal_report(data) || is_kitty_keyboard_reply(data) {
        InputKind::TerminalReport
    } else {
        InputKind::Typing
    }
}

/// The kitty keyboard protocol's reply: `CSI ? <flags> u` (optionally with
/// `;`-separated event fields). Always written by the reply owner.
fn is_kitty_keyboard_reply(data: &[u8]) -> bool {
    match data {
        [0x1b, b'[', b'?', body @ .., b'u'] => {
            !body.is_empty()
                && body
                    .iter()
                    .all(|b| b.is_ascii_digit() || *b == b';' || *b == b':')
        }
        _ => false,
    }
}

/// The daemon-side registry of who types into which session. One per daemon
/// process; the idle timeout is a wall-clock deadline against `last_input`.
#[derive(Debug, Default)]
pub struct InputFence {
    rights: HashMap<String, HeldRight>,
}

impl InputFence {
    /// The ownership check every input path runs before writing. Terminal
    /// reports are answered `Admitted { acquired: false }` without touching
    /// the right.
    pub fn admit(
        &self,
        session_id: &str,
        device: &InputDevice,
        kind: InputKind,
    ) -> InputFenceVerdict {
        self.admit_at(session_id, device, kind, Instant::now())
    }

    fn admit_at(
        &self,
        session_id: &str,
        device: &InputDevice,
        kind: InputKind,
        now: Instant,
    ) -> InputFenceVerdict {
        if kind == InputKind::TerminalReport {
            return InputFenceVerdict::Admitted { acquired: false };
        }
        match self.rights.get(session_id) {
            None => InputFenceVerdict::Admitted { acquired: true },
            Some(held) if held.owner == *device => InputFenceVerdict::Admitted { acquired: false },
            Some(held) if now.duration_since(held.last_input) >= idle_timeout() => {
                InputFenceVerdict::Admitted { acquired: true }
            }
            Some(held) => InputFenceVerdict::Held {
                holder: holder_of(held, now),
            },
        }
    }

    /// Records an admitted write: acquires when the right is free or lapsed,
    /// extends the holder's idle deadline. An agent never acquires.
    pub fn note_admitted(&mut self, session_id: &str, device: &InputDevice, kind: InputKind) {
        self.note_admitted_at(session_id, device, kind, Instant::now());
    }

    fn note_admitted_at(
        &mut self,
        session_id: &str,
        device: &InputDevice,
        kind: InputKind,
        now: Instant,
    ) {
        if kind == InputKind::TerminalReport || matches!(device, InputDevice::Agent(_)) {
            return;
        }
        let acquire = match self.rights.get(session_id) {
            None => true,
            Some(held) if held.owner == *device => false,
            Some(held) => now.duration_since(held.last_input) >= idle_timeout(),
        };
        if acquire || matches!(self.rights.get(session_id), Some(held) if held.owner == *device) {
            self.rights.insert(
                session_id.to_string(),
                HeldRight {
                    owner: device.clone(),
                    last_input: now,
                },
            );
        }
    }

    /// Atomically checks and records one write. The non-atomic `admit` +
    /// `note_admitted` pair is for callers that must check first and write
    /// later (sequenced input); this is the ordinary path.
    pub fn admit_and_note(
        &mut self,
        session_id: &str,
        device: &InputDevice,
        kind: InputKind,
    ) -> InputFenceVerdict {
        self.admit_and_note_at(session_id, device, kind, Instant::now())
    }

    fn admit_and_note_at(
        &mut self,
        session_id: &str,
        device: &InputDevice,
        kind: InputKind,
        now: Instant,
    ) -> InputFenceVerdict {
        let verdict = self.admit_at(session_id, device, kind, now);
        if matches!(verdict, InputFenceVerdict::Admitted { .. }) {
            self.note_admitted_at(session_id, device, kind, now);
        }
        verdict
    }

    /// Explicit takeover: `device` becomes the holder regardless of the idle
    /// deadline. Returns the previous holder when the right moved.
    pub fn takeover(&mut self, session_id: &str, device: &InputDevice) -> Option<InputHolder> {
        let previous = self
            .rights
            .get(session_id)
            .map(|held| holder_of(held, Instant::now()));
        if matches!(&previous, Some(prev) if prev.device == device.label()) {
            return None;
        }
        self.rights.insert(
            session_id.to_string(),
            HeldRight {
                owner: device.clone(),
                last_input: Instant::now(),
            },
        );
        previous
    }

    /// Releases the right when the holder's socket closes or its device is
    /// revoked. A release by a non-holder is a no-op.
    pub fn release(&mut self, session_id: &str, device: &InputDevice) {
        if matches!(self.rights.get(session_id), Some(held) if held.owner == *device) {
            self.rights.remove(session_id);
        }
    }

    /// Every right this device holds (one device can hold several sessions).
    pub fn release_device(&mut self, device: &InputDevice) {
        self.rights.retain(|_, held| held.owner != *device);
    }

    /// Who holds the right now, for the indicator and `inputOwnership` frames.
    pub fn holder(&self, session_id: &str) -> Option<InputHolder> {
        self.rights
            .get(session_id)
            .map(|held| holder_of(held, Instant::now()))
    }
}

fn idle_timeout() -> Duration {
    Duration::from_secs(INPUT_OWNERSHIP_IDLE_TIMEOUT_SECS)
}

/// The process's single input fence, shared by the daemon's local dispatch,
/// the phone gateway sockets and the paired-host machine transport, which is
/// what makes a phone's hold fence the desktop's RemoteWrite on the same
/// session. The `inputAckV1` authority follows the same process-wide pattern.
pub fn input_fence() -> &'static parking_lot::Mutex<InputFence> {
    static FENCE: std::sync::LazyLock<parking_lot::Mutex<InputFence>> =
        std::sync::LazyLock::new(Default::default);
    &FENCE
}

fn holder_of(held: &HeldRight, now: Instant) -> InputHolder {
    let elapsed = now.duration_since(held.last_input);
    let idle_remaining_secs = idle_timeout().saturating_sub(elapsed).as_secs();
    InputHolder {
        device: held.owner.label(),
        kind: held.owner.kind().to_string(),
        idle_remaining_secs,
    }
}

/// One open connection of a device. When the device's last one drops, its rights are released:
/// a local client that quit or restarted must not keep others (or itself, under a new process id)
/// waiting out the idle timeout.
#[must_use = "the rights are released when the last connection drops"]
pub struct InputConnection(InputDevice);

fn connections() -> &'static parking_lot::Mutex<HashMap<InputDevice, usize>> {
    static OPEN: std::sync::LazyLock<parking_lot::Mutex<HashMap<InputDevice, usize>>> =
        std::sync::LazyLock::new(Default::default);
    &OPEN
}

pub fn hold_while_connected(device: InputDevice) -> InputConnection {
    *connections().lock().entry(device.clone()).or_default() += 1;
    InputConnection(device)
}

impl Drop for InputConnection {
    fn drop(&mut self) {
        // The count stays locked over the release, so a reconnect cannot slip between them.
        let mut open = connections().lock();
        let Some(count) = open.get_mut(&self.0) else {
            return;
        };
        *count -= 1;
        if *count == 0 {
            open.remove(&self.0);
            input_fence().lock().release_device(&self.0);
        }
    }
}

/// Builds the refusal the wire carries: the stable code, the holder's label
/// for the indicator, and the takeover action the client offers.
pub fn input_held_details(holder: &InputHolder) -> serde_json::Value {
    serde_json::json!({
        "code": INPUT_HELD_CODE,
        "holder": holder.device,
        "holderKind": holder.kind,
        "idleRemainingSecs": holder.idle_remaining_secs,
        "action": "takeover",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_keeps_its_right_until_its_last_connection_drops() {
        let device = InputDevice::LocalClient(u32::MAX - 7);
        let first = hold_while_connected(device.clone());
        let second = hold_while_connected(device.clone());
        input_fence()
            .lock()
            .admit_and_note("lease-session", &device, InputKind::Typing);
        drop(first);
        assert!(input_fence().lock().holder("lease-session").is_some());
        drop(second);
        assert!(input_fence().lock().holder("lease-session").is_none());
    }

    fn desktop() -> InputDevice {
        InputDevice::LocalClient(4242)
    }

    fn phone() -> InputDevice {
        InputDevice::PairedDevice("phone-1".into())
    }

    fn agent() -> InputDevice {
        InputDevice::Agent("hub-supervisor".into())
    }

    #[test]
    fn first_come_acquires_and_other_device_is_held() {
        let mut fence = InputFence::default();
        let verdict = fence.admit_and_note("s-1", &phone(), InputKind::Typing);
        assert_eq!(verdict, InputFenceVerdict::Admitted { acquired: true });
        // The holder's own writes keep going through without re-acquiring.
        let verdict = fence.admit_and_note("s-1", &phone(), InputKind::Typing);
        assert_eq!(verdict, InputFenceVerdict::Admitted { acquired: false });
        // A second device is refused and the refusal names the holder.
        let verdict = fence.admit_and_note("s-1", &desktop(), InputKind::Typing);
        match verdict {
            InputFenceVerdict::Held { holder } => {
                assert_eq!(holder.device, "device phone-1");
                assert_eq!(holder.kind, "device");
            }
            other => panic!("expected held, got {other:?}"),
        }
    }

    #[test]
    fn held_bytes_are_never_admitted_and_holder_stays() {
        let mut fence = InputFence::default();
        assert!(matches!(
            fence.admit_and_note("s-1", &desktop(), InputKind::Typing),
            InputFenceVerdict::Admitted { .. }
        ));
        // A refused write does not change the holder or extend anything.
        assert!(matches!(
            fence.admit_and_note("s-1", &phone(), InputKind::Typing),
            InputFenceVerdict::Held { .. }
        ));
        let holder = fence.holder("s-1").expect("holder");
        assert_eq!(holder.device, "desktop (4242)");
    }

    #[test]
    fn idle_timeout_releases_the_right() {
        let mut fence = InputFence::default();
        let start = Instant::now();
        assert!(matches!(
            fence.admit_and_note_at("s-1", &desktop(), InputKind::Typing, start),
            InputFenceVerdict::Admitted { acquired: true }
        ));
        // Inside the idle window another device is still refused.
        let inside = start + Duration::from_secs(INPUT_OWNERSHIP_IDLE_TIMEOUT_SECS - 1);
        assert!(matches!(
            fence.admit_and_note_at("s-1", &phone(), InputKind::Typing, inside),
            InputFenceVerdict::Held { .. }
        ));
        // Past the window the next device acquires.
        let past = start + Duration::from_secs(INPUT_OWNERSHIP_IDLE_TIMEOUT_SECS);
        assert!(matches!(
            fence.admit_and_note_at("s-1", &phone(), InputKind::Typing, past),
            InputFenceVerdict::Admitted { acquired: true }
        ));
        assert_eq!(
            fence.holder("s-1").expect("holder").device,
            "device phone-1"
        );
    }

    #[test]
    fn release_and_takeover_move_the_right() {
        let mut fence = InputFence::default();
        fence.admit_and_note("s-1", &phone(), InputKind::Typing);
        // A non-holder's release is a no-op.
        fence.release("s-1", &desktop());
        assert!(fence.holder("s-1").is_some());
        // The holder's own release frees the right.
        fence.release("s-1", &phone());
        assert!(fence.holder("s-1").is_none());
        // Takeover moves the right immediately and reports the previous holder.
        fence.admit_and_note("s-1", &desktop(), InputKind::Typing);
        let previous = fence.takeover("s-1", &phone());
        assert_eq!(previous.expect("previous").device, "desktop (4242)");
        assert_eq!(
            fence.holder("s-1").expect("holder").device,
            "device phone-1"
        );
    }

    #[test]
    fn terminal_reports_are_exempt_and_never_hold() {
        let mut fence = InputFence::default();
        fence.admit_and_note("s-1", &desktop(), InputKind::Typing);
        // DSR/CPR/DA from the held-out phone is still answered (always
        // admitted), and it neither acquires nor extends a right.
        for reply in [&b"\x1b[6n"[..], b"\x1b[24;80R", b"\x1b[?1;2c"] {
            let kind = classify_input(reply);
            assert_eq!(kind, InputKind::TerminalReport);
            assert_eq!(
                fence.admit_and_note("s-1", &phone(), kind),
                InputFenceVerdict::Admitted { acquired: false }
            );
        }
        // The kitty keyboard reply `CSI ? <digits> u` is exempt too.
        let kitty = b"\x1b[?1u";
        assert_eq!(classify_input(kitty), InputKind::TerminalReport);
        assert_eq!(
            fence.admit_and_note("s-1", &phone(), classify_input(kitty)),
            InputFenceVerdict::Admitted { acquired: false }
        );
        // The holder never changed.
        assert_eq!(
            fence.holder("s-1").expect("holder").device,
            "desktop (4242)"
        );
    }

    #[test]
    fn agent_writes_never_acquire_and_are_refused_while_held() {
        let mut fence = InputFence::default();
        // With no holder an agent write is admitted but takes no right.
        assert!(matches!(
            fence.admit_and_note("s-1", &agent(), InputKind::Typing),
            InputFenceVerdict::Admitted { .. }
        ));
        assert!(fence.holder("s-1").is_none());
        // Once a device holds, the agent is refused like any non-holder.
        fence.admit_and_note("s-1", &phone(), InputKind::Typing);
        assert!(matches!(
            fence.admit_and_note("s-1", &agent(), InputKind::Typing),
            InputFenceVerdict::Held { .. }
        ));
    }

    #[test]
    fn interrupt_from_non_holder_is_held() {
        // An interrupt is typing: it goes through the same check, so the
        // non-holder's Ctrl-C is refused and never reaches the program.
        let mut fence = InputFence::default();
        fence.admit_and_note("s-1", &phone(), InputKind::Typing);
        let verdict = fence.admit_and_note("s-1", &desktop(), InputKind::Typing);
        assert!(matches!(verdict, InputFenceVerdict::Held { .. }));
    }

    #[test]
    fn phone_holding_an_ssh_session_blocks_desktop_remote_write() {
        // The same registry fences every transport: the phone's hold on the
        // SSH session refuses the desktop's RemoteWrite with the holder named.
        let mut fence = InputFence::default();
        fence.admit_and_note("ssh-session", &phone(), InputKind::Typing);
        let verdict = fence.admit_and_note("ssh-session", &desktop(), InputKind::Typing);
        match verdict {
            InputFenceVerdict::Held { holder } => assert_eq!(holder.kind, "device"),
            other => panic!("expected held, got {other:?}"),
        }
    }

    #[test]
    fn input_held_details_carry_the_takeover_action() {
        let holder = InputHolder {
            device: "device phone-1".into(),
            kind: "device".into(),
            idle_remaining_secs: 12,
        };
        let details = input_held_details(&holder);
        assert_eq!(details["code"], INPUT_HELD_CODE);
        assert_eq!(details["holder"], "device phone-1");
        assert_eq!(details["action"], "takeover");
    }
}
