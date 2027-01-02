//! `ferryx rd-probe`: a windowless session over the viewer's paired-host transport that
//! decodes every frame and prints latency statistics, so the relay path can be measured.
//! With `--mic` it is also a viewer that plays the host's audio and talks: the same playback,
//! echo cancellation and microphone uplink as the desktop pane, on the default devices.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ferryx_rd_app::{ClientSession, PairingStore, SessionConfig, SessionEvent};
use ferryx_rd_decode::{detect_codec, CodecKind, HevcDecoder};
use ferryx_rd_proto::{ControlMessage, StreamCodecPreference, StreamOptionsRequest};
use serde_json::json;

use crate::media::RdAudioPlayer;
use crate::mic::{CpalMicSource, MicTransport, MicUnavailable, RdMicUplink};
use crate::transport;
use ferryx_paired_host_runtime::client::MachineClient;
use ferryx_paired_host_runtime::inventory::{AuthStatus, GrantScope};
use ferryx_paired_host_runtime::service::PairedHostService;

#[derive(Clone)]
pub struct ProbeOptions {
    pub host_id: String,
    pub seconds: u64,
    pub fps: u16,
    pub bitrate_mbps: u32,
    /// Turn the microphone on once the host grants it.
    pub mic: bool,
    /// End the run when stdin closes, so a driver stops it without guessing a duration.
    pub stop_on_eof: bool,
}

impl ProbeOptions {
    pub fn parse(args: &[String]) -> Result<Self, String> {
        let mut host_id = None;
        let mut seconds = 30;
        let mut fps = 60;
        let mut bitrate_mbps = 50;
        let mut mic = false;
        let mut stop_on_eof = false;
        let mut index = 0;
        while index < args.len() {
            let value = |at: usize| {
                args.get(at + 1)
                    .ok_or_else(|| format!("missing value for {}", args[at]))
            };
            match args[index].as_str() {
                "--seconds" => {
                    seconds = value(index)?.parse().map_err(|_| "invalid --seconds")?;
                    index += 1;
                }
                "--fps" => {
                    fps = value(index)?.parse().map_err(|_| "invalid --fps")?;
                    index += 1;
                }
                "--bitrate-mbps" => {
                    bitrate_mbps = value(index)?
                        .parse()
                        .map_err(|_| "invalid --bitrate-mbps")?;
                    index += 1;
                }
                "--mic" => mic = true,
                "--stop-on-eof" => stop_on_eof = true,
                other if host_id.is_none() && !other.starts_with("--") => {
                    host_id = Some(other.to_owned());
                }
                other => return Err(format!("unexpected argument {other}")),
            }
            index += 1;
        }
        Ok(Self {
            host_id: host_id.ok_or(
                "usage: ferryx rd-probe <host-id> [--seconds N] [--fps N] [--bitrate-mbps N] \
                 [--mic] [--stop-on-eof]",
            )?,
            seconds: seconds.max(1),
            fps: fps.clamp(1, 240),
            bitrate_mbps,
            mic,
            stop_on_eof,
        })
    }
}

/// The pane's message for a refused request plus the code behind it, which several codes share.
fn refused(error: &ferryx_paired_host_runtime::client::ClientError) -> String {
    format!(
        "{} ({})",
        transport::map_client_error(error).message,
        error.code
    )
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// The error of a `--mic` run against a host that has not granted the microphone.
const NOT_GRANTED: &str = "not_granted";
/// How long a `--mic` run waits for the host's first `MicStatus`.
const MIC_STATUS_TIMEOUT: Duration = Duration::from_secs(20);

/// The viewer side of a `--mic` run.
struct ProbeMic {
    audio: RdAudioPlayer,
    uplink: RdMicUplink,
    started: Instant,
    status_seen: bool,
    live: bool,
    last_poll: Instant,
    session: Arc<ClientSession>,
    /// Every `MicStats` with a latency: (Unix ms, capture-to-host-playout us, buffered ms).
    latency: Vec<(u64, u64, u16)>,
    stats: Option<ferryx_rd_proto::MicStats>,
    /// The downlink at the same moments: (Unix ms, host audio capture to speaker us), as the
    /// receive latency of the last few seconds plus what still waits to be played.
    downlink: Vec<(u64, u64)>,
}

impl ProbeMic {
    fn new(session: &Arc<ClientSession>, started: Instant) -> Result<Self, String> {
        let audio = RdAudioPlayer::default();
        let uplink = RdMicUplink::new(
            Arc::clone(session) as Arc<dyn MicTransport>,
            Arc::new(CpalMicSource),
            audio.playback_queue(),
            session.supports_mic_uplink(),
        )
        .map_err(|error| format!("microphone encoder: {error}"))?;
        Ok(Self {
            audio,
            uplink,
            started,
            status_seen: false,
            live: false,
            last_poll: started,
            session: Arc::clone(session),
            latency: Vec::new(),
            stats: None,
            downlink: Vec::new(),
        })
    }

    fn event(&mut self, event: SessionEvent) -> Result<(), String> {
        match event {
            SessionEvent::Audio(pcm) => self.audio.push_pcm(&pcm),
            SessionEvent::MicStatus(status) => {
                self.uplink.on_status(status);
                self.status_seen = true;
                if !status.granted {
                    return Err(NOT_GRANTED.into());
                }
                if !self.uplink.enabled() {
                    self.uplink.set_enabled(true);
                    if !self.uplink.enabled() {
                        return Err(self.unavailable());
                    }
                }
            }
            SessionEvent::MicStats { stats, latency_us } => {
                self.uplink.on_stats(&stats, latency_us);
                self.stats = Some(stats);
                if let Some(us) = latency_us {
                    self.latency.push((now_unix_ms(), us, stats.buffered_ms));
                }
                let received = self
                    .session
                    .receiver_snapshot()
                    .map_err(|error| error.to_string())?
                    .audio_capture_to_receive_us;
                if let Some((received, waiting)) = received.zip(self.audio.buffered_latency()) {
                    self.downlink
                        .push((now_unix_ms(), received.p50_us + waiting.as_micros() as u64));
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn unavailable(&self) -> String {
        self.uplink
            .state()
            .reason
            .and_then(|reason| serde_json::to_value(reason).ok())
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_else(|| "microphone unavailable".into())
    }

    fn poll(&mut self, now: Instant) -> Result<(), String> {
        if !self.status_seen && now.duration_since(self.started) > MIC_STATUS_TIMEOUT {
            return Err("the host sent no MicStatus".into());
        }
        if now.duration_since(self.last_poll) < Duration::from_millis(50) {
            return Ok(());
        }
        self.last_poll = now;
        self.audio.poll(now);
        self.uplink.poll(now);
        let state = self.uplink.state();
        if matches!(
            state.reason,
            Some(MicUnavailable::DeviceError | MicUnavailable::PermissionDenied)
        ) {
            return Err(self.unavailable());
        }
        // A level reading means captured frames are flowing.
        if !self.live && state.level_db.is_some() {
            self.live = true;
            eprintln!("RD_PROBE_MIC_LIVE");
        }
        Ok(())
    }

    fn report(&self) -> serde_json::Value {
        json!({
            "latency": self.latency,
            "downlink": self.downlink,
            "lossPermille": self.stats.map(|s| s.loss_permille),
            "fecFrames": self.stats.map(|s| s.fec_frames),
            "plcFrames": self.stats.map(|s| s.plc_frames),
            "bufferedMs": self.stats.map(|s| s.buffered_ms),
            "captureLatencyUs": self.uplink.capture_latency().as_micros() as u64,
        })
    }
}

/// Entry point of the desktop binary's rd-probe subcommand: one JSON report, then exit code.
/// Diagnostics (bridge exits, reconnect causes) go to stderr so stdout stays one JSON report.
pub fn run_cli(args: &[String]) -> i32 {
    // FERRYX_RD_PROBE_LOG takes tracing targets (`info,tungstenite=trace`) to widen the trace.
    use tracing_subscriber::{filter::Targets, prelude::*};
    let filter = std::env::var("FERRYX_RD_PROBE_LOG")
        .ok()
        .and_then(|targets| targets.parse::<Targets>().ok())
        .unwrap_or_else(|| Targets::new().with_default(tracing::Level::INFO));
    let _ = tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
        .with(filter)
        .try_init();
    let report = ProbeOptions::parse(args).and_then(|options| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?
            .block_on(run(options))
    });
    match report {
        Ok(report) => {
            println!("{report}");
            0
        }
        Err(message) => {
            println!("{}", json!({ "error": message }));
            // A refused microphone is the host owner's decision, not a broken probe.
            if message == NOT_GRANTED {
                2
            } else {
                1
            }
        }
    }
}

pub async fn run(options: ProbeOptions) -> Result<serde_json::Value, String> {
    let dir = ferryx_remote_core::auth::canonical_identity_dir()?;
    let service = PairedHostService::open(dir.clone());
    let host = service
        .list()
        .await
        .map_err(|error| error.message)?
        .into_iter()
        .find(|host| host.host_id == options.host_id)
        .ok_or_else(|| format!("no paired host {}", options.host_id))?;
    if host.grant_scope != GrantScope::Machine || host.auth_status != AuthStatus::Paired {
        return Err("remote desktop needs a current Machine pairing".into());
    }
    let client = Arc::new(MachineClient::new());
    let body = client
        .remote_desktop_pair(&service, host.host_id.clone(), host.generation, None)
        .await
        .map_err(|error| refused(&error))?;
    let pairing = transport::pairing_record(&body, now_unix_ms()).map_err(|error| error.message)?;
    let first = client
        .remote_desktop_stream_with_transport(&service, host.host_id.clone(), host.generation, None)
        .await
        .map_err(|error| refused(&error))?;
    let route = first.transport.route().as_str();

    let store_dir = tempfile::tempdir().map_err(|error| error.to_string())?;
    let store_path = store_dir.path().join("pairings.json");
    PairingStore::new(store_path.clone())
        .save(pairing.clone())
        .map_err(|error| error.to_string())?;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|error| error.to_string())?;
    let udp = tokio::net::UdpSocket::bind(("127.0.0.1", 0))
        .await
        .map_err(|error| error.to_string())?;
    let _ = ferryx_rd_net::configure_udp_buffers(&udp, ferryx_rd_net::LOOPBACK_UDP_BUFFER_BYTES);
    let loopback_tcp = listener.local_addr().map_err(|e| e.to_string())?.port();
    let loopback_udp = udp.local_addr().map_err(|e| e.to_string())?.port();
    let mut config = SessionConfig::direct("127.0.0.1", "ferryx-rd-probe");
    config.tcp_port = loopback_tcp;
    config.udp_port = loopback_udp;
    config.pairing_store_path = Some(store_path);
    let session = Arc::new(ClientSession::new(config).map_err(|error| error.to_string())?);
    let _ = session.set_abr_profile(crate::viewer::abr_profile_for_route(route));

    let (bridge_stop, bridge_stopped) = tokio::sync::watch::channel(false);
    let transport_mode = Arc::new(parking_lot::Mutex::new(String::from(route)));
    let mode_sink = Arc::clone(&transport_mode);
    let route_session = Arc::clone(&session);
    ferryx_foundation::task::spawn(transport::start_bridge(
        listener,
        udp,
        first,
        transport::StreamSource {
            client,
            service,
            host_id: host.host_id.clone(),
            generation: host.generation,
            share: None,
            on_route: Some(Arc::new(move |route| {
                let _ = route_session
                    .set_abr_profile(crate::viewer::abr_profile_for_route(route.as_str()));
                *mode_sink.lock() = route.as_str().to_owned();
            })),
        },
        bridge_stopped,
        None,
    ));

    let probe_session = Arc::clone(&session);
    let stop = Arc::new(AtomicBool::new(false));
    if options.stop_on_eof {
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            // Whatever ends the read, the driver is done with this run.
            let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
            stop.store(true, Ordering::SeqCst);
        });
    }
    let probe_options = options.clone();
    let report = ferryx_foundation::task::spawn_blocking(move || {
        decode_for(
            &probe_session,
            pairing,
            loopback_tcp,
            loopback_udp,
            &probe_options,
            &stop,
        )
    })
    .await
    .map_err(|error| error.to_string())?;
    let _ = bridge_stop.send(true);
    let _ = session.disconnect();
    let mut report = report?;
    report["route"] = json!(route);
    report["transportFinal"] = json!(transport_mode.lock().clone());
    report["host"] = json!(host.display_label);
    Ok(report)
}

fn decode_for(
    session: &Arc<ClientSession>,
    pairing: ferryx_rd_app::PairingRecord,
    loopback_tcp: u16,
    loopback_udp: u16,
    options: &ProbeOptions,
    stop: &AtomicBool,
) -> Result<serde_json::Value, String> {
    let deadline = Duration::from_secs(options.seconds);
    let fps = options.fps;
    let bitrate = options.bitrate_mbps.saturating_mul(1_000_000);
    session
        .connect_with_pairing_via(pairing, "127.0.0.1", loopback_tcp, loopback_udp)
        .map_err(|error| format!("connect failed: {error}"))?;
    let mut tcp_runtime = session
        .spawn_tcp_runtime()
        .map_err(|error| format!("control channel failed: {error}"))?;
    session
        .set_udp_read_timeout(Some(Duration::from_millis(20)))
        .map_err(|error| error.to_string())?;
    let (abr_min, abr_max) = crate::viewer::abr_bounds_for(bitrate);
    let _ = session.configure_abr(abr_min, abr_max);
    session
        .request_stream_options(StreamOptionsRequest {
            request_id: 1,
            scale_permille: 1000,
            fps,
            codec: StreamCodecPreference::Auto,
            display_index: 0,
            bitrate,
        })
        .map_err(|error| error.to_string())?;
    let _ = session.send_control(ControlMessage::RequestKeyFrame);

    let mut decoder: Option<(CodecKind, HevcDecoder)> = None;
    let mut decoded_frames = 0_u64;
    let mut decode_us: Vec<u64> = Vec::new();
    let mut first_decode: Option<Instant> = None;
    let mut last_decode: Option<Instant> = None;
    let mut size = (0_u32, 0_u32);
    let mut backend = String::from("none");
    let started = Instant::now();
    let mut mic = if options.mic {
        Some(ProbeMic::new(session, started)?)
    } else {
        None
    };
    let mut direct_path = false;
    while started.elapsed() < deadline && !stop.load(Ordering::SeqCst) {
        direct_path |= session.direct_path_active();
        if let Some(mic) = mic.as_mut() {
            while let Ok(event) = tcp_runtime.events().try_recv() {
                mic.event(event.map_err(|error| format!("control channel: {error}"))?)?;
            }
            mic.poll(Instant::now())?;
        }
        let event = match session.receive_udp_event() {
            Ok(event) => event,
            Err(ferryx_rd_app::SessionError::Io(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                continue
            }
            Err(error) if ferryx_rd_app::is_rejected_datagram(&error) => continue,
            Err(error) => return Err(format!("media failed: {error}")),
        };
        let frame = match event {
            SessionEvent::Frame(frame) => frame,
            other => {
                if let Some(mic) = mic.as_mut() {
                    mic.event(other)?;
                }
                continue;
            }
        };
        let changed = frame.header.is_key_frame
            && decoder.as_ref().is_some_and(|(kind, _)| {
                detect_codec(&frame.data).is_ok_and(|detected| detected != *kind)
            });
        if decoder.is_none() || changed {
            match HevcDecoder::from_keyframe_auto(&frame.data) {
                Ok(built) => decoder = Some(built),
                Err(_) => {
                    let _ = session.send_control(ControlMessage::RequestKeyFrame);
                    continue;
                }
            }
        }
        let Some((_, dec)) = decoder.as_mut() else {
            continue;
        };
        let begun = Instant::now();
        match dec.decode(&frame.data, i64::from(frame.timestamp_ms)) {
            Ok(pictures) if !pictures.is_empty() => {
                let now = Instant::now();
                decode_us.push(now.duration_since(begun).as_micros() as u64);
                decoded_frames += pictures.len() as u64;
                first_decode.get_or_insert(now);
                last_decode = Some(now);
                let last = pictures.last().expect("non-empty");
                size = (last.width, last.height);
                backend = format!("{:?}", dec.acceleration());
                let _ = session.frame_presented(frame.header.frame_id);
            }
            Ok(_) => {}
            Err(_) => {
                decoder = None;
                let _ = session.send_control(ControlMessage::RequestKeyFrame);
            }
        }
    }
    let _ = tcp_runtime.stop();
    let receiver = session
        .receiver_snapshot()
        .map_err(|error| error.to_string())?;
    let fps_measured = match (first_decode, last_decode) {
        (Some(first), Some(last)) if decoded_frames > 1 => {
            (decoded_frames - 1) as f64 / last.duration_since(first).as_secs_f64().max(1e-6)
        }
        _ => 0.0,
    };
    decode_us.sort_unstable();
    let pct = |p: f64| {
        decode_us
            .get(((decode_us.len() as f64 - 1.0) * p).round().max(0.0) as usize)
            .copied()
            .unwrap_or(0)
    };
    Ok(json!({
        "decodedFrames": decoded_frames,
        "fps": (fps_measured * 10.0).round() / 10.0,
        "width": size.0,
        "height": size.1,
        "decoder": backend,
        "decodeUs": { "p50": pct(0.5), "p95": pct(0.95), "p99": pct(0.99) },
        "receiver": receiver,
        "directPath": direct_path,
        "mic": mic.as_ref().map(ProbeMic::report),
    }))
}
