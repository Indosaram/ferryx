//! `ferryx-cli rd-probe`: a windowless session over the viewer's paired-host transport that
//! decodes every frame and prints latency statistics, so the relay path can be measured.

use std::sync::Arc;
use std::time::{Duration, Instant};

use ferryx_rd_app::{ClientSession, PairingStore, SessionConfig, SessionEvent};
use ferryx_rd_decode::{detect_codec, CodecKind, HevcDecoder};
use ferryx_rd_proto::{ControlMessage, StreamCodecPreference, StreamOptionsRequest};
use serde_json::json;

use super::transport;
use crate::paired_host::client::MachineClient;
use crate::paired_host::inventory::{AuthStatus, GrantScope};
use crate::paired_host::service::PairedHostService;

pub struct ProbeOptions {
    pub host_id: String,
    pub seconds: u64,
    pub fps: u16,
    pub bitrate_mbps: u32,
}

impl ProbeOptions {
    pub fn parse(args: &[String]) -> Result<Self, String> {
        let mut host_id = None;
        let mut seconds = 30;
        let mut fps = 60;
        let mut bitrate_mbps = 50;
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
                other if host_id.is_none() && !other.starts_with("--") => {
                    host_id = Some(other.to_owned());
                }
                other => return Err(format!("unexpected argument {other}")),
            }
            index += 1;
        }
        Ok(Self {
            host_id: host_id.ok_or(
                "usage: ferryx-cli rd-probe <host-id> [--seconds N] [--fps N] [--bitrate-mbps N]",
            )?,
            seconds: seconds.max(1),
            fps: fps.clamp(1, 240),
            bitrate_mbps,
        })
    }
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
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
            1
        }
    }
}

pub async fn run(options: ProbeOptions) -> Result<serde_json::Value, String> {
    let dir = crate::remote::auth::canonical_identity_dir()?;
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
        .remote_desktop_pair(&service, host.host_id.clone(), host.generation)
        .await
        .map_err(|error| transport::map_client_error(&error).message)?;
    let pairing = transport::pairing_record(&body, now_unix_ms()).map_err(|error| error.message)?;
    let first = client
        .remote_desktop_stream_with_transport(&service, host.host_id.clone(), host.generation)
        .await
        .map_err(|error| transport::map_client_error(&error).message)?;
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
    let loopback_tcp = listener.local_addr().map_err(|e| e.to_string())?.port();
    let loopback_udp = udp.local_addr().map_err(|e| e.to_string())?.port();
    let mut config = SessionConfig::direct("127.0.0.1", "ferryx-rd-probe");
    config.tcp_port = loopback_tcp;
    config.udp_port = loopback_udp;
    config.pairing_store_path = Some(store_path);
    let session = Arc::new(ClientSession::new(config).map_err(|error| error.to_string())?);
    let _ = session.set_abr_profile(super::viewer::abr_profile_for_route(route));

    let (bridge_stop, bridge_stopped) = tokio::sync::watch::channel(false);
    let transport_mode = Arc::new(parking_lot::Mutex::new(String::from(route)));
    let mode_sink = Arc::clone(&transport_mode);
    let route_session = Arc::clone(&session);
    tokio::spawn(transport::start_bridge(
        listener,
        udp,
        first,
        transport::StreamSource {
            client,
            service,
            host_id: host.host_id.clone(),
            generation: host.generation,
            on_route: Some(Arc::new(move |route| {
                let _ = route_session
                    .set_abr_profile(super::viewer::abr_profile_for_route(route.as_str()));
                *mode_sink.lock() = route.as_str().to_owned();
            })),
        },
        bridge_stopped,
        None,
    ));

    let deadline = Duration::from_secs(options.seconds);
    let fps = options.fps;
    let bitrate = options.bitrate_mbps.saturating_mul(1_000_000);
    let probe_session = Arc::clone(&session);
    let report = tokio::task::spawn_blocking(move || {
        decode_for(
            &probe_session,
            pairing,
            loopback_tcp,
            loopback_udp,
            deadline,
            fps,
            bitrate,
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
    deadline: Duration,
    fps: u16,
    bitrate: u32,
) -> Result<serde_json::Value, String> {
    session
        .connect_with_pairing_via(pairing, "127.0.0.1", loopback_tcp, loopback_udp)
        .map_err(|error| format!("connect failed: {error}"))?;
    let mut tcp_runtime = session
        .spawn_tcp_runtime()
        .map_err(|error| format!("control channel failed: {error}"))?;
    session
        .set_udp_read_timeout(Some(Duration::from_millis(20)))
        .map_err(|error| error.to_string())?;
    let (abr_min, abr_max) = super::viewer::abr_bounds_for(bitrate);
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
    while started.elapsed() < deadline {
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
        let SessionEvent::Frame(frame) = event else {
            continue;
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
    }))
}
