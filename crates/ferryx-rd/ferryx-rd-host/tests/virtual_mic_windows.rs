//! FerryxMic driver tests on Windows.
//!
//! `driver_lifecycle_on_a_test_signed_vm` installs the driver, feeds a 1 kHz
//! tone through `IOCTL_FERRYXMIC_WRITE` and records it back from the
//! "Ferryx Microphone" endpoint with WASAPI. It changes the machine's driver
//! store, needs administrator rights and a driver the machine will load
//! (test-signing on a disposable VM, or an attestation-signed build), so it
//! only runs on request:
//!
//! ```text
//! set FERRYXMIC_INF=C:\path\to\out\x64\FerryxMic.inf
//! cargo test -p ferryx-rd-host --test virtual_mic_windows -- --ignored --nocapture
//! ```
#![cfg(target_os = "windows")]

use ferryx_rd_host::virtual_mic_windows::{
    contract, install_mic_driver, is_installed, probe, uninstall_mic_driver, FerryxMicDevice,
    MicDriverProbe,
};
use std::f32::consts::TAU;
use std::ffi::c_void;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Register_Notification, CM_Unregister_Notification, CM_NOTIFY_ACTION,
    CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL, CM_NOTIFY_EVENT_DATA, CM_NOTIFY_FILTER,
    CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE, CR_SUCCESS, HCMNOTIFICATION,
};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{
    CloseHandle, LocalFree, GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL, WAIT_OBJECT_0,
};
use windows::Win32::Media::Audio::{
    eCapture, IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_SHAREMODE_SHARED, DEVICE_STATE_ACTIVE, WAVEFORMATEX,
};
use windows::Win32::Media::Audio::{AUDCLNT_STREAMFLAGS_EVENTCALLBACK, DEVINTERFACE_AUDIO_CAPTURE};
use windows::Win32::Security::Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT};
use windows::Win32::Security::{DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FlushFileBuffers, ReadFile, WriteFile, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::Variant::VT_LPWSTR;

const ENDPOINT_NAME: &str = "Ferryx Microphone";
const TONE_HZ: f32 = 1000.0;

/// Endpoint arrival notifications: every arrival of a
/// `DEVINTERFACE_AUDIO_CAPTURE` interface (an audio capture endpoint) sends
/// one message. Register before the action that adds the device.
struct CaptureArrivals {
    notify: HCMNOTIFICATION,
    rx: Receiver<()>,
    _tx: Box<Sender<()>>,
}

unsafe extern "system" fn on_capture_arrival(
    _notify: HCMNOTIFICATION,
    context: *const c_void,
    action: CM_NOTIFY_ACTION,
    _data: *const CM_NOTIFY_EVENT_DATA,
    _size: u32,
) -> u32 {
    if action == CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL {
        // SAFETY: `context` is the boxed Sender owned by CaptureArrivals,
        // which unregisters before dropping it.
        let _ = unsafe { &*context.cast::<Sender<()>>() }.send(());
    }
    0
}

impl CaptureArrivals {
    fn register() -> Self {
        let (tx, rx) = channel();
        let tx = Box::new(tx);
        let mut filter = CM_NOTIFY_FILTER {
            cbSize: std::mem::size_of::<CM_NOTIFY_FILTER>() as u32,
            FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE,
            ..Default::default()
        };
        // SAFETY: the union's DeviceInterface arm starts with its ClassGuid.
        unsafe {
            std::ptr::addr_of_mut!(filter.u)
                .cast::<windows::core::GUID>()
                .write(DEVINTERFACE_AUDIO_CAPTURE)
        };
        let mut notify = HCMNOTIFICATION::default();
        // SAFETY: filter and context outlive the registration (see Drop).
        let result = unsafe {
            CM_Register_Notification(
                &filter,
                Some(std::ptr::from_ref::<Sender<()>>(&tx).cast()),
                Some(on_capture_arrival),
                &mut notify,
            )
        };
        assert_eq!(result, CR_SUCCESS, "CM_Register_Notification");
        Self {
            notify,
            rx,
            _tx: tx,
        }
    }

    /// Returns `check()` once it yields a value, re-checking after every
    /// endpoint arrival; panics when nothing arrives within `limit`.
    fn wait_for<T>(&self, what: &str, limit: Duration, mut check: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(value) = check() {
                return value;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            self.rx
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("timed out after {limit:?} waiting for {what}"));
        }
    }
}

impl Drop for CaptureArrivals {
    fn drop(&mut self) {
        // SAFETY: registered in `register`; returns after in-flight callbacks.
        unsafe { CM_Unregister_Notification(self.notify) };
    }
}

/// Opens the control device directly so the test can send it IRPs the
/// client API never sends.
fn raw_control_handle() -> HANDLE {
    let path: Vec<u16> = contract::CONTROL_PATH.encode_utf16().chain([0]).collect();
    // SAFETY: valid NUL-terminated path; closed by the caller.
    unsafe {
        CreateFileW(
            PCWSTR(path.as_ptr()),
            (GENERIC_READ | GENERIC_WRITE).0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }
    .expect("open the control device")
}

#[test]
fn probe_agrees_with_control_device_presence() {
    let opened = FerryxMicDevice::open()
        .expect("open the control device")
        .is_some();
    match probe() {
        MicDriverProbe::NotInstalled => assert!(!opened),
        MicDriverProbe::Installed { version } => {
            assert!(opened);
            assert_eq!(version, contract::DRIVER_VERSION);
        }
        MicDriverProbe::Failed(reason) => panic!("probe failed: {reason}"),
    }
}

#[test]
fn uninstall_without_driver_is_a_noop_twice() {
    assert!(
        !is_installed().expect("scan"),
        "FerryxMic is installed on this machine; this test only covers the absent case"
    );
    for _ in 0..2 {
        let outcome = uninstall_mic_driver().expect("uninstall with nothing installed");
        assert!(!outcome.removed_anything(), "{outcome:?}");
    }
    assert_eq!(probe(), MicDriverProbe::NotInstalled);
}

fn tone_frame(phase: &mut f32) -> [f32; contract::FRAME_SAMPLES] {
    let step = TAU * TONE_HZ / contract::SAMPLE_RATE as f32;
    let mut frame = [0.0f32; contract::FRAME_SAMPLES];
    for sample in &mut frame {
        *sample = 0.5 * phase.sin();
        *phase = (*phase + step) % TAU;
    }
    frame
}

fn find_endpoint() -> Option<IMMDevice> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let devices = enumerator
            .EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)
            .ok()?;
        for index in 0..devices.GetCount().ok()? {
            let device = devices.Item(index).ok()?;
            let store = device.OpenPropertyStore(STGM_READ).ok()?;
            let mut value = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
            let name = if value.Anonymous.Anonymous.vt == VT_LPWSTR {
                value
                    .Anonymous
                    .Anonymous
                    .Anonymous
                    .pwszVal
                    .to_string()
                    .unwrap_or_default()
            } else {
                String::new()
            };
            let _ = PropVariantClear(&mut value);
            println!("capture endpoint: {name}");
            if name.contains(ENDPOINT_NAME) {
                return Some(device);
            }
        }
        None
    }
}

/// Records `duration` of channel 0 from `device` in shared mode while
/// `feed` runs on another thread. Returns (samples, sample rate).
fn record_while(
    device: &IMMDevice,
    duration: Duration,
    feed: impl FnOnce() + Send,
) -> (Vec<f32>, u32) {
    unsafe {
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None).expect("IAudioClient");
        let format_ptr: *mut WAVEFORMATEX = client.GetMixFormat().expect("GetMixFormat");
        let format = *format_ptr;
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                1_000_000,
                0,
                format_ptr,
                None,
            )
            .expect("IAudioClient::Initialize");
        let ready = CreateEventW(None, false, false, None).expect("CreateEventW");
        client.SetEventHandle(ready).expect("SetEventHandle");
        CoTaskMemFree(Some(format_ptr.cast()));
        let capture: IAudioCaptureClient = client.GetService().expect("IAudioCaptureClient");
        let channels = format.nChannels as usize;
        let bits = format.wBitsPerSample;
        let rate = format.nSamplesPerSec;
        println!("mix format: {rate} Hz, {channels} ch, {bits} bit");

        client.Start().expect("Start");
        let mut samples = Vec::new();
        std::thread::scope(|scope| {
            scope.spawn(feed);
            let end = Instant::now() + duration;
            while Instant::now() < end {
                let mut packet = capture.GetNextPacketSize().expect("GetNextPacketSize");
                if packet == 0 {
                    // The engine signals `ready` once per period; 200 ms
                    // bounds a stalled stream so the deadline still applies.
                    let signalled = WaitForSingleObject(ready, 200);
                    assert!(
                        signalled == WAIT_OBJECT_0 || Instant::now() >= end,
                        "capture stream stalled"
                    );
                    continue;
                }
                while packet > 0 {
                    let mut data = std::ptr::null_mut();
                    let mut frames = 0u32;
                    let mut flags = 0u32;
                    capture
                        .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
                        .expect("GetBuffer");
                    for frame in 0..frames as usize {
                        let offset = frame * channels;
                        let value = match bits {
                            32 => *data.cast::<f32>().add(offset),
                            16 => *data.cast::<i16>().add(offset) as f32 / 32768.0,
                            other => panic!("unexpected mix format: {other} bits"),
                        };
                        samples.push(value);
                    }
                    capture.ReleaseBuffer(frames).expect("ReleaseBuffer");
                    packet = capture.GetNextPacketSize().expect("GetNextPacketSize");
                }
            }
        });
        client.Stop().expect("Stop");
        CloseHandle(ready).expect("CloseHandle(ready)");
        (samples, rate)
    }
}

/// Fraction of the signal's power at `hz` (Goertzel) and its RMS.
fn tone_share(samples: &[f32], rate: u32, hz: f32) -> (f32, f32) {
    let n = samples.len() as f32;
    let k = (n * hz / rate as f32).round();
    let coefficient = 2.0 * (TAU * k / n).cos();
    let (mut s1, mut s2) = (0.0f32, 0.0f32);
    for &sample in samples {
        let s0 = sample + coefficient * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    let tone_power = (s1 * s1 + s2 * s2 - coefficient * s1 * s2) * 2.0 / (n * n);
    let total_power = samples.iter().map(|s| s * s).sum::<f32>() / n;
    let rms = total_power.sqrt();
    (tone_power / total_power.max(f32::MIN_POSITIVE), rms)
}

#[test]
#[ignore = "installs a kernel driver; run on a disposable test-signed Windows VM"]
fn driver_lifecycle_on_a_test_signed_vm() {
    let inf =
        std::env::var_os("FERRYXMIC_INF").expect("set FERRYXMIC_INF to the built FerryxMic.inf");
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let silence = [0.0f32; contract::FRAME_SAMPLES];

    // The endpoint appears after the adapter's StartDevice, which creates
    // the control device, has returned.
    let arrivals = CaptureArrivals::register();
    let first = install_mic_driver(inf.as_ref()).expect("first install");
    println!("install #1: {first:?}");
    arrivals.wait_for(
        "the Ferryx Microphone endpoint",
        Duration::from_secs(30),
        find_endpoint,
    );

    // Repeated installs: the second one updates and restarts the same
    // devnode while a control handle from the first stays open. That handle's
    // device is gone, so its IOCTLs must fail (STATUS_DEVICE_REMOVED) rather
    // than reach PortCls/KS, and closing it must not crash.
    let stale = FerryxMicDevice::open()
        .expect("open the control device")
        .expect("control device present once the endpoint exists");
    stale.write_frame(&silence).expect("write before reinstall");
    let second = install_mic_driver(inf.as_ref()).expect("second install");
    println!("install #2: {second:?}");
    assert!(
        !second.created_devnode,
        "a second install must not add a devnode"
    );
    let after_reinstall = stale.write_frame(&silence);
    println!("IOCTL on a handle opened before reinstall: {after_reinstall:?}");
    if second.reboot_required {
        // PnP could not restart the devnode (audiodg held the endpoint), so the
        // old handle still reaches the running driver until Windows restarts.
        println!("install #2 needs a restart; stale-handle check skipped");
    } else {
        // The host's sink reopens on exactly this error.
        assert_eq!(
            after_reinstall.map_err(|error| error.raw_os_error()),
            Err(Some(contract::ERROR_DEVICE_REMOVED)),
            "an IOCTL on a pre-reinstall handle must fail with ERROR_DEVICE_REMOVED"
        );
    }
    drop(stale);

    let endpoint = arrivals.wait_for(
        "the Ferryx Microphone endpoint after reinstall",
        Duration::from_secs(30),
        find_endpoint,
    );
    let device = arrivals.wait_for(
        "the control device after reinstall",
        Duration::from_secs(30),
        || FerryxMicDevice::open().expect("open the control device"),
    );
    assert_eq!(device.version().expect("version"), contract::DRIVER_VERSION);
    assert_eq!(
        probe(),
        MicDriverProbe::Installed {
            version: contract::DRIVER_VERSION
        }
    );

    // IRPs the control device does not serve fail instead of reaching
    // PortCls/KS (a KS handler would treat FsContext as a KS object header).
    unsafe {
        let raw = raw_control_handle();
        let mut buf = [0u8; 16];
        let mut moved = 0u32;
        assert!(
            ReadFile(raw, Some(&mut buf), Some(&mut moved), None).is_err(),
            "ReadFile"
        );
        assert!(
            WriteFile(raw, Some(&buf), Some(&mut moved), None).is_err(),
            "WriteFile"
        );
        assert!(FlushFileBuffers(raw).is_err(), "FlushFileBuffers");
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // The I/O manager may answer this for the device object itself; the
        // point is that it returns rather than reaching KS.
        let security = GetSecurityInfo(
            raw,
            SE_KERNEL_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            None,
            None,
            Some(&mut descriptor),
        );
        println!("GetSecurityInfo on the control handle: {security:?}");
        if !descriptor.0.is_null() {
            let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        }
        CloseHandle(raw).expect("CloseHandle");
    }

    // Malformed input is refused with STATUS_INVALID_BUFFER_SIZE / BUFFER_TOO_SMALL.
    for len in [
        0usize,
        4,
        contract::FRAME_BYTES - 4,
        contract::FRAME_BYTES + 4,
    ] {
        let error = device
            .ioctl(contract::IOCTL_WRITE, &vec![0u8; len], &mut [])
            .expect_err("wrong-size write must fail");
        assert_eq!(
            error.raw_os_error(),
            Some(contract::ERROR_WRONG_FRAME_SIZE),
            "len {len}: {error}"
        );
    }
    let error = device
        .ioctl(contract::IOCTL_VERSION, &[], &mut [0u8; 2])
        .expect_err("short version buffer must fail");
    assert_eq!(
        error.raw_os_error(),
        Some(contract::ERROR_OUTPUT_TOO_SMALL),
        "{error}"
    );
    let mut hostile = [f32::NAN; contract::FRAME_SAMPLES];
    hostile[1] = f32::INFINITY;
    hostile[2] = -7.5;
    device
        .write_frame(&hostile)
        .expect("non-finite samples are sanitized, not refused");

    // 100 Hz IOCTL loop: p99 call time under 1 ms.
    let mut phase = 0.0f32;
    let mut calls = Vec::with_capacity(500);
    let start = Instant::now();
    for tick in 0..500u32 {
        let frame = tone_frame(&mut phase);
        let before = Instant::now();
        device.write_frame(&frame).expect("write");
        calls.push(before.elapsed());
        let next = start + Duration::from_millis(10) * (tick + 1);
        if let Some(wait) = next.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
    }
    calls.sort();
    let p99 = calls[calls.len() * 99 / 100];
    println!(
        "IOCTL write p50 {:?} p99 {:?} max {:?}",
        calls[calls.len() / 2],
        p99,
        calls[calls.len() - 1]
    );
    assert!(p99 < Duration::from_millis(1), "p99 IOCTL time {p99:?}");

    // Tone in, tone out.
    let (samples, rate) = record_while(&endpoint, Duration::from_secs(3), || {
        let mut phase = 0.0f32;
        let start = Instant::now();
        for tick in 0..300u32 {
            device
                .write_frame(&tone_frame(&mut phase))
                .expect("tone write");
            let next = start + Duration::from_millis(10) * (tick + 1);
            if let Some(wait) = next.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
        }
    });
    let settled = &samples[(rate as usize / 2).min(samples.len())..];
    assert!(
        settled.len() > rate as usize,
        "recorded only {} samples",
        samples.len()
    );
    let (share, rms) = tone_share(settled, rate, TONE_HZ);
    println!(
        "recorded {} samples, 1 kHz share {share:.3}, rms {rms:.3}",
        samples.len()
    );
    assert!(rms > 0.05, "recorded level too low: rms {rms}");
    assert!(
        share > 0.8,
        "1 kHz is only {share:.3} of the recorded power"
    );
    drop(endpoint);

    // Repeated uninstalls with a control handle still open: the second finds
    // nothing, and the held handle's IOCTLs fail without a crash.
    let removed = uninstall_mic_driver().expect("first uninstall");
    println!("uninstall #1: {removed:?}");
    let after_uninstall = device.write_frame(&silence);
    println!("IOCTL on a handle held across uninstall: {after_uninstall:?}");
    assert!(
        after_uninstall.is_err(),
        "an IOCTL after uninstall must fail"
    );
    drop(device);
    assert!(
        removed.removed_devnodes >= 1 && !removed.removed_packages.is_empty(),
        "{removed:?}"
    );
    let again = uninstall_mic_driver().expect("second uninstall");
    println!("uninstall #2: {again:?}");
    assert!(!again.removed_anything(), "{again:?}");
    assert!(!is_installed().expect("scan"));
    assert_eq!(probe(), MicDriverProbe::NotInstalled);
}
