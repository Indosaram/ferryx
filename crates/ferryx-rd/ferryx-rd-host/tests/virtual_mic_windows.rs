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
use std::time::{Duration, Instant};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    eCapture, IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_SHAREMODE_SHARED, DEVICE_STATE_ACTIVE, WAVEFORMATEX,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Variant::VT_LPWSTR;

const ENDPOINT_NAME: &str = "Ferryx Microphone";
const TONE_HZ: f32 = 1000.0;

/// Polls `check` until it yields a value or `limit` passes; device arrival
/// has no event this test can subscribe to without a window.
fn wait_for<T>(what: &str, limit: Duration, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "timed out after {limit:?} waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn probe_agrees_with_interface_presence() {
    let opened = FerryxMicDevice::open()
        .expect("SetupAPI enumeration")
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
            .Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 1_000_000, 0, format_ptr, None)
            .expect("IAudioClient::Initialize");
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
                    std::thread::sleep(Duration::from_millis(5));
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

    // Repeated installs: the second one updates the same devnode.
    let first = install_mic_driver(inf.as_ref()).expect("first install");
    println!("install #1: {first:?}");
    let second = install_mic_driver(inf.as_ref()).expect("second install");
    println!("install #2: {second:?}");
    assert!(
        !second.created_devnode,
        "a second install must not add a devnode"
    );

    let device = wait_for(
        "the FerryxMic control interface",
        Duration::from_secs(30),
        || FerryxMicDevice::open().expect("SetupAPI enumeration"),
    );
    assert_eq!(device.version().expect("version"), contract::DRIVER_VERSION);
    assert_eq!(
        probe(),
        MicDriverProbe::Installed {
            version: contract::DRIVER_VERSION
        }
    );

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
    let endpoint = wait_for(
        "the Ferryx Microphone endpoint",
        Duration::from_secs(30),
        find_endpoint,
    );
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
    drop(device);

    // Repeated uninstalls: the second finds nothing.
    let removed = uninstall_mic_driver().expect("first uninstall");
    println!("uninstall #1: {removed:?}");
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
