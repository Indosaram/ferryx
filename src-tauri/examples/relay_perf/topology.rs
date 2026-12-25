//! The `topology` mode: what a data node costs next to one relay, and how much one node carries.
//!
//! `scripts/relay-perf/topology.sh` starts every process on one Linux host and pins them to CPUs:
//! a relay in its default role, a control relay with one data node, and a harness daemon behind
//! each of the two. The topologies are measured in turn, so that a pair shares the host's state:
//! - `single`: client, the default-role relay, daemon;
//! - `direct-node`: client, the data node, daemon;
//! - `forwarded`: a client that knows only the canonical origin, control, the data node, daemon.
//!
//! The client opens a terminal inside an end-to-end session, as paired clients do. After every
//! open, the log of the relay that must have served it has to name one more session: one that two
//! sockets joined there, or, for `forwarded`, one that control passed on to the node. A machine
//! that fell back to control therefore fails the run instead of being measured as something else.

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use futures_util::TryStreamExt;
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::*;

/// The machine behind the default-role relay, and the one whose home is the data node.
const SINGLE_MACHINE: &str = "relay-perf-single";
const NODE_MACHINE: &str = "relay-perf-node";
/// `handle_half_socket` in `relay_server.rs` logs this at debug level for a session of its relay.
const SESSION_PAIRED: &[&str] = &["relay session paired"];
/// `accept_forwarded_peer` in `relay_forward.rs` logs this on the node for a client's tunnel. The
/// allocation before it is forwarded too, under another route.
const TUNNEL_FORWARDED: &[&str] = &[
    "serving a request that control forwarded",
    "/tunnel/opaque/",
];

/// Fewer pairs than this prove nothing about a 5% difference.
const MIN_PAIRS: usize = 20;
const TOLERANCE: f64 = 0.05;
/// A relay is full at this share of what it was measured to carry safely.
const FULL_SHARE: f64 = 0.6;
/// Terminal echoes slower than this mean that the relay has more sessions than it can serve.
const SAFE_RTT_P95_MS: f64 = 50.0;

/// A relay admits 120 session requests a minute from one address, so a ramp sends this many from
/// each of its loopback addresses.
const SESSIONS_PER_SOURCE: usize = 100;

const WAIT: Duration = Duration::from_secs(30);
const ROUTE_WAIT: Duration = Duration::from_secs(60);
/// Exit status for a complete measurement in which the node is too slow.
const EXIT_OUTSIDE_TOLERANCE: i32 = 5;

/// A busy terminal, for RTT and CPU.
const PACED: StreamSpec = StreamSpec {
    bytes_per_sec: 2 * 1024 * 1024,
    msg_bytes: 1024,
    secs: 10,
    unpaced_bytes: None,
};
const PACED_PROBE_EVERY: Duration = Duration::from_millis(20);
/// As much as the path carries, for throughput.
const BULK: StreamSpec = StreamSpec {
    bytes_per_sec: 1,
    msg_bytes: 32 * 1024,
    secs: 0,
    unpaced_bytes: Some(256 * 1024 * 1024),
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Topology {
    Single,
    DirectNode,
    Forwarded,
}

impl Topology {
    const ALL: [Self; 3] = [Self::Single, Self::DirectNode, Self::Forwarded];

    fn name(self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::DirectNode => "direct-node",
            Self::Forwarded => "forwarded",
        }
    }

    /// One topology by name, or `all` of them.
    fn selected(name: &str) -> Result<Vec<Self>, String> {
        let selected: Vec<_> = Self::ALL
            .into_iter()
            .filter(|topology| name == "all" || name == topology.name())
            .collect();
        if selected.is_empty() {
            return Err(format!(
                "--topology must be single, direct-node, forwarded or all, not {name:?}"
            ));
        }
        Ok(selected)
    }
}

/// What a relay process has used so far and holds now.
#[derive(Debug, PartialEq)]
struct Usage {
    /// utime+stime.
    ticks: u64,
    rss_mib: f64,
    sockets: u64,
}

/// Reads `/proc/<pid>/stat` and `/proc/<pid>/status`. A process that ended has no `VmRSS`.
fn parse_usage(stat: &str, status: &str, sockets: u64) -> Option<Usage> {
    // The name may hold spaces and parentheses. After it come state (field 3), ..., utime (14)
    // and stime (15).
    let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    let ticks = |index: usize| fields.get(index)?.parse::<u64>().ok();
    let rss_kib: f64 = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    Some(Usage {
        ticks: ticks(11)? + ticks(12)?,
        rss_mib: rss_kib / 1024.0,
        sockets,
    })
}

/// One relay process.
struct Relay {
    name: &'static str,
    origin: String,
    pid: u32,
    log: PathBuf,
}

impl Relay {
    /// Takes `--<name>`, `--<name>-pid` and `--<name>-log`.
    fn from_args(args: &Args, name: &'static str) -> Result<Self, String> {
        let pid = args.text(&format!("{name}-pid"))?;
        Ok(Self {
            name,
            origin: args.text(name)?.to_owned(),
            pid: pid
                .parse()
                .map_err(|_| format!("invalid --{name}-pid {pid:?}"))?,
            log: args.text(&format!("{name}-log"))?.into(),
        })
    }

    fn usage(&self) -> Result<Usage, String> {
        let proc = PathBuf::from(format!("/proc/{}", self.pid));
        let gone = |err: std::io::Error| format!("the {} relay is gone: {err}", self.name);
        let stat = std::fs::read_to_string(proc.join("stat")).map_err(gone)?;
        let status = std::fs::read_to_string(proc.join("status")).map_err(gone)?;
        let sockets = std::fs::read_dir(proc.join("fd"))
            .map_err(gone)?
            .filter_map(|fd| std::fs::read_link(fd.ok()?.path()).ok())
            .filter(|target| target.to_string_lossy().starts_with("socket:"))
            .count();
        parse_usage(&stat, &status, sockets as u64)
            .ok_or_else(|| format!("the {} relay has ended", self.name))
    }

    /// The client sessions this relay has logged with a line like `mark`.
    fn sessions(&self, mark: &[&str]) -> Result<usize, String> {
        let log = std::fs::read(&self.log)
            .map_err(|err| format!("cannot read {}: {err}", self.log.display()))?;
        Ok(count_lines(&String::from_utf8_lossy(&log), mark))
    }
}

/// The lines of `log` that have every part of `mark`.
fn count_lines(log: &str, mark: &[&str]) -> usize {
    log.lines()
        .filter(|line| mark.iter().all(|part| line.contains(part)))
        .count()
}

/// What one relay on the path spent on a sample.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RelayUse {
    relay: &'static str,
    sockets: u64,
    rss_mib: f64,
    paced_cpu_s: f64,
    bulk_cpu_s: f64,
}

/// One topology of one pair.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Sample {
    /// From the session request to the first echo.
    attach_ms: f64,
    rtt_p50_ms: f64,
    rtt_p95_ms: f64,
    throughput_mib_s: f64,
    /// `single` has one relay; the others have control and the node.
    relays: Vec<RelayUse>,
}

impl Sample {
    fn sum(&self, of: fn(&RelayUse) -> f64) -> f64 {
        self.relays.iter().map(of).sum()
    }

    fn bulk_cpu_s(&self) -> f64 {
        self.sum(|relay| relay.bulk_cpu_s)
    }
}

fn collect(samples: &[Sample], of: fn(&Sample) -> f64) -> Vec<f64> {
    samples.iter().map(of).collect()
}

fn summary(samples: &[Sample]) -> Value {
    let of = |value: fn(&Sample) -> f64| stats(&collect(samples, value));
    json!({
        "attachMs": of(|sample| sample.attach_ms),
        "rttP50Ms": of(|sample| sample.rtt_p50_ms),
        "rttP95Ms": of(|sample| sample.rtt_p95_ms),
        "throughputMibS": of(|sample| sample.throughput_mib_s),
        "pacedCpuS": of(|sample| sample.sum(|relay| relay.paced_cpu_s)),
        "bulkCpuS": of(|sample| sample.bulk_cpu_s()),
        "rssMib": of(|sample| sample.sum(|relay| relay.rss_mib)),
        "sockets": of(|sample| sample.sum(|relay| relay.sockets as f64)),
    })
}

/// The median over the pairs of `other / single`, so that a change of the host's speed during
/// the run cancels out.
fn paired_ratio(single: &[f64], other: &[f64]) -> f64 {
    let mut ratios: Vec<f64> = single.iter().zip(other).map(|(a, b)| b / a).collect();
    ratios.sort_by(f64::total_cmp);
    let middle = ratios.len() / 2;
    if ratios.len() % 2 == 1 {
        ratios[middle]
    } else {
        (ratios[middle - 1] + ratios[middle]) / 2.0
    }
}

/// Paired ratios to `single`; 1.0 is the same.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Overhead {
    attach: f64,
    rtt_p50: f64,
    rtt_p95: f64,
    throughput: f64,
    bulk_cpu: f64,
}

impl Overhead {
    fn of(single: &[Sample], other: &[Sample]) -> Self {
        let ratio = |value: fn(&Sample) -> f64| {
            paired_ratio(&collect(single, value), &collect(other, value))
        };
        Self {
            attach: ratio(|sample| sample.attach_ms),
            rtt_p50: ratio(|sample| sample.rtt_p50_ms),
            rtt_p95: ratio(|sample| sample.rtt_p95_ms),
            throughput: ratio(|sample| sample.throughput_mib_s),
            bulk_cpu: ratio(Sample::bulk_cpu_s),
        }
    }

    /// RTT p95 and throughput are at most 5% worse. Better is never a failure.
    fn within_tolerance(&self) -> bool {
        self.rtt_p95 <= 1.0 + TOLERANCE && self.throughput >= 1.0 - TOLERANCE
    }
}

/// How much of each resource a relay uses. Bandwidth is terminal payload; the relay receives it
/// and sends it on, so its network interface carries that much in each direction.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Load {
    cpu_cores: f64,
    rss_mib: f64,
    sockets: f64,
    bandwidth_mib_s: f64,
}

impl Load {
    fn zip(self, other: Self, with: impl Fn(f64, f64) -> f64) -> Self {
        Self {
            cpu_cores: with(self.cpu_cores, other.cpu_cores),
            rss_mib: with(self.rss_mib, other.rss_mib),
            sockets: with(self.sockets, other.sockets),
            bandwidth_mib_s: with(self.bandwidth_mib_s, other.bandwidth_mib_s),
        }
    }

    /// Another node is needed once a relay reaches any one of these, given what it carries safely.
    fn full(safe: Self) -> Self {
        safe.zip(safe, |safe, _| safe * FULL_SHARE)
    }

    /// The most `node-0` may use so that it can still take over the largest other node.
    fn node_0_limit(safe: Self, largest_other: Self) -> Self {
        Self::full(safe).zip(
            safe.zip(largest_other, |safe, other| (safe - other).max(0.0)),
            f64::min,
        )
    }
}

/// Equal sessions, added until the node cannot serve them.
struct Ramp {
    name: &'static str,
    first: usize,
    last: usize,
    spec: StreamSpec,
}

/// Busy terminals use up CPU and bandwidth; many quiet ones use up memory and sockets.
const BUSY: Ramp = Ramp {
    name: "busy",
    first: 8,
    last: 1024,
    spec: PACED,
};
const MANY: Ramp = Ramp {
    name: "many",
    first: 100,
    last: 2000,
    spec: StreamSpec {
        bytes_per_sec: 4096,
        msg_bytes: 1024,
        secs: 10,
        unpaced_bytes: None,
    },
};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Step {
    sessions: usize,
    elapsed_s: f64,
    rtt_p95_ms: f64,
    load: Load,
}

impl Step {
    /// Why the node cannot serve this many sessions, if so.
    fn overload(&self, spec: &StreamSpec) -> Option<String> {
        let (rtt, elapsed) = (self.rtt_p95_ms, self.elapsed_s);
        if rtt > SAFE_RTT_P95_MS {
            Some(format!("RTT p95 {rtt:.1} ms"))
        } else if elapsed > spec.secs as f64 * 1.1 {
            Some(format!("{} s of output took {elapsed:.1} s", spec.secs))
        } else {
            None
        }
    }
}

struct World {
    single: Relay,
    control: Relay,
    node: Relay,
    token: String,
    clk_tck: f64,
    client: reqwest::Client,
    /// The loopback addresses that ramps have used.
    sources: AtomicU32,
}

impl World {
    /// A client on a loopback address that no earlier request came from.
    fn client_on_new_source(&self) -> Result<reqwest::Client, String> {
        let used = self.sources.fetch_add(1, Ordering::Relaxed);
        // 127.0.0.1 is the address of every other client.
        http_client_on(Some(Ipv4Addr::from_bits(0x7f00_0002 + used).into()))
    }

    fn relays(&self, topology: Topology) -> Vec<&Relay> {
        match topology {
            Topology::Single => vec![&self.single],
            Topology::DirectNode | Topology::Forwarded => vec![&self.control, &self.node],
        }
    }

    /// Opens a terminal and waits for its first echo. Fails when another relay than the
    /// topology's served it.
    async fn attach(&self, topology: Topology) -> Result<(TerminalSocket, Duration), String> {
        let (machine, dialed, serving, mark) = match topology {
            Topology::Single => (SINGLE_MACHINE, &self.single, &self.single, SESSION_PAIRED),
            Topology::DirectNode => (NODE_MACHINE, &self.node, &self.node, SESSION_PAIRED),
            Topology::Forwarded => (NODE_MACHINE, &self.control, &self.node, TUNNEL_FORWARDED),
        };
        let served = serving.sessions(mark)?;
        let started = Instant::now();
        let mut socket = open_terminal(&self.client, &dialed.origin, machine, &self.token).await?;
        timeout(WAIT, first_echo(&mut socket))
            .await
            .map_err(|_| "the terminal did not echo in time".to_owned())??;
        let elapsed = started.elapsed();
        if serving.sessions(mark)? != served + 1 {
            return Err(format!(
                "the {} relay did not serve the terminal opened at the {} relay",
                serving.name, dialed.name
            ));
        }
        Ok((socket, elapsed))
    }

    /// Waits until the topology carries terminals: a new assignment reaches the daemon first and
    /// clients later.
    async fn wait_routed(&self, topology: Topology) -> Result<(), String> {
        let deadline = Instant::now() + ROUTE_WAIT;
        // An unpaired session counts against the machine for 30 s, so this must not poll fast.
        let mut poll = tokio::time::interval(Duration::from_secs(2));
        loop {
            poll.tick().await;
            match self.attach(topology).await {
                Ok(_) => return Ok(()),
                Err(error) if Instant::now() >= deadline => {
                    return Err(format!("{} is not ready: {error}", topology.name()));
                }
                Err(_) => {}
            }
        }
    }

    async fn sample(&self, topology: Topology) -> Result<Sample, String> {
        // Not measured: it makes the relay's cached token check equally fresh in every sample.
        self.attach(topology).await?;
        let (socket, attach) = self.attach(topology).await?;
        let relays = self.relays(topology);
        let usage =
            || -> Result<Vec<Usage>, String> { relays.iter().map(|relay| relay.usage()).collect() };
        let limit = |spec: &StreamSpec| Duration::from_secs(spec.secs) + WAIT;

        let open = usage()?;
        let paced = stream_terminal(socket, PACED, PACED_PROBE_EVERY, limit(&PACED)).await?;
        let paced_end = usage()?;
        let (socket, _) = self.attach(topology).await?;
        let bulk_start = usage()?;
        let bulk = stream_terminal(socket, BULK, Duration::from_secs(1), limit(&BULK)).await?;
        let bulk_end = usage()?;

        let cpu_s = |from: &Usage, to: &Usage| (to.ticks - from.ticks) as f64 / self.clk_tck;
        let relays = relays
            .iter()
            .enumerate()
            .map(|(i, relay)| RelayUse {
                relay: relay.name,
                sockets: open[i].sockets,
                rss_mib: paced_end[i].rss_mib,
                paced_cpu_s: cpu_s(&open[i], &paced_end[i]),
                bulk_cpu_s: cpu_s(&bulk_start[i], &bulk_end[i]),
            })
            .collect();
        let rtt = |quantile| percentile(&paced.rtts, quantile).ok_or("no probe was echoed");
        Ok(Sample {
            attach_ms: millis(attach),
            rtt_p50_ms: rtt(0.5)?,
            rtt_p95_ms: rtt(0.95)?,
            throughput_mib_s: bulk.bytes as f64 / MIB / bulk.elapsed.as_secs_f64(),
            relays,
        })
    }

    /// Runs `sessions` streams at once through the node.
    async fn step(&self, spec: &StreamSpec, sessions: usize) -> Result<Step, String> {
        let clients = (0..sessions.div_ceil(SESSIONS_PER_SOURCE))
            .map(|_| self.client_on_new_source())
            .collect::<Result<Vec<_>, _>>()?;
        // The relay bounds the sockets that wait for one machine, so they open a few at a time.
        let sockets: Vec<TerminalSocket> = futures_util::stream::iter(0..sessions)
            .map(|session| {
                let client = &clients[session / SESSIONS_PER_SOURCE];
                let open = open_terminal(client, &self.node.origin, NODE_MACHINE, &self.token);
                async move {
                    timeout(WAIT, open)
                        .await
                        .unwrap_or_else(|_| Err("a terminal did not open in time".into()))
                }
            })
            .buffer_unordered(8)
            .try_collect()
            .await?;
        let before = self.node.usage()?;
        let started = Instant::now();
        let limit = Duration::from_secs(spec.secs) + WAIT;
        let mut streams = JoinSet::new();
        for socket in sockets {
            let probe_every = Duration::from_millis(500);
            streams.spawn(stream_terminal(socket, spec.clone(), probe_every, limit));
        }
        let (mut bytes, mut rtts) = (0, Vec::new());
        while let Some(ended) = streams.join_next().await {
            let stream = ended.map_err(|err| format!("stream task: {err}"))??;
            bytes += stream.bytes;
            rtts.extend(stream.rtts);
        }
        let elapsed_s = started.elapsed().as_secs_f64();
        let after = self.node.usage()?;
        Ok(Step {
            sessions,
            elapsed_s,
            rtt_p95_ms: percentile(&rtts, 0.95).ok_or("no probe was echoed")?,
            load: Load {
                cpu_cores: (after.ticks - before.ticks) as f64 / self.clk_tck / elapsed_s,
                rss_mib: before.rss_mib.max(after.rss_mib),
                sockets: before.sockets as f64,
                bandwidth_mib_s: bytes as f64 / MIB / elapsed_s,
            },
        })
    }

    /// The last step before the node was overloaded, and what overloaded it. `None` means that
    /// the ramp ended first, so the node carries at least this much.
    async fn climb(
        &self,
        ramp: &Ramp,
        rows: &mut JsonLines,
    ) -> Result<(Step, Option<String>), String> {
        let mut sessions = ramp.first;
        let mut safe = None;
        let limited_by = loop {
            let step = self.step(&ramp.spec, sessions).await;
            let overload = match &step {
                Ok(step) => step.overload(&ramp.spec),
                Err(error) => Some(error.clone()),
            };
            rows.write(&json!({
                "metric": "ramp",
                "ramp": ramp.name,
                "sessions": sessions,
                "overload": overload,
                "step": step.as_ref().ok(),
            }))?;
            match step {
                Ok(step) if overload.is_none() => safe = Some(step),
                _ => break overload,
            }
            if sessions == ramp.last {
                break None;
            }
            sessions = (sessions * 3 / 2).min(ramp.last);
        };
        // An overloaded node recovers. One that died has no safe load.
        self.node.usage()?;
        self.wait_routed(Topology::DirectNode).await?;
        let safe = safe.ok_or_else(|| {
            format!(
                "the node cannot serve {} {} sessions: {}",
                ramp.first,
                ramp.name,
                limited_by.as_deref().unwrap_or_default()
            )
        })?;
        Ok((safe, limited_by))
    }

    async fn capacity(&self, rows: &mut JsonLines) -> Result<Value, String> {
        let (busy, busy_limit) = self.climb(&BUSY, rows).await?;
        let (many, many_limit) = self.climb(&MANY, rows).await?;
        let safe = Load {
            cpu_cores: busy.load.cpu_cores,
            bandwidth_mib_s: busy.load.bandwidth_mib_s,
            rss_mib: many.load.rss_mib,
            sockets: many.load.sockets,
        };
        let full = Load::full(safe);
        Ok(json!({
            "safeRttP95Ms": SAFE_RTT_P95_MS,
            "busy": { "safe": busy, "limitedBy": busy_limit },
            "many": { "safe": many, "limitedBy": many_limit },
            "safe": safe,
            "addNodeAt": full,
            "node0LimitBesideFullNode": Load::node_0_limit(safe, full),
        }))
    }
}

async fn first_echo(socket: &mut TerminalSocket) -> Result<(), String> {
    let probe = ClientMessage::Text("p 0".into());
    socket.send(probe).await.map_err(|err| err.to_string())?;
    while let Some(message) = socket.next().await {
        match message {
            Ok(ClientMessage::Text(text)) if text.as_str() == "p 0" => return Ok(()),
            Ok(_) => {}
            Err(err) => return Err(err.to_string()),
        }
    }
    Err("the terminal closed before its first echo".into())
}

pub async fn run(args: &Args) -> Outcome {
    let usage = |message| Failure { code: 2, message };
    let selected = args
        .text("topology")
        .and_then(Topology::selected)
        .map_err(usage)?;
    let pairs: usize = args.number("pairs", MIN_PAIRS).map_err(usage)?;
    if pairs < MIN_PAIRS {
        return Err(usage(format!("--pairs must be at least {MIN_PAIRS}")));
    }
    let out = args.text("out")?;
    let meta = read_meta(args)?;
    let mut rows = JsonLines::open(args.text("samples")?)?;
    let world = World {
        single: Relay::from_args(args, "single")?,
        control: Relay::from_args(args, "control")?,
        node: Relay::from_args(args, "node")?,
        token: args.token()?,
        clk_tck: args.number("clk-tck", 100.0)?,
        client: http_client()?,
        sources: AtomicU32::new(0),
    };
    for relay in [&world.single, &world.control, &world.node] {
        wait_reachable(&world.client, &relay.origin, 15).await?;
    }
    for topology in &selected {
        world.wait_routed(*topology).await?;
    }

    let mut measured: [Vec<Sample>; 3] = Default::default();
    for pair in 0..pairs {
        for position in 0..selected.len() {
            // Every topology comes first, second and third equally often.
            let topology = selected[(pair + position) % selected.len()];
            let sample = world
                .sample(topology)
                .await
                .map_err(|err| format!("pair {pair}, {}: {err}", topology.name()))?;
            rows.write(&json!({
                "metric": "sample",
                "pair": pair,
                "position": position,
                "topology": topology.name(),
                "sample": sample,
            }))?;
            measured[topology as usize].push(sample);
        }
    }

    let topologies: serde_json::Map<String, Value> = selected
        .iter()
        .map(|topology| {
            let samples = &measured[*topology as usize];
            (topology.name().to_owned(), summary(samples))
        })
        .collect();
    let mut document = json!({
        "generatedAtMs": now_ms(),
        "meta": meta,
        "pairs": pairs,
        "topologies": topologies,
    });
    // One topology alone is a measurement without a verdict.
    let mut pass = true;
    if selected.len() == Topology::ALL.len() {
        let [single, direct, forwarded] = &measured;
        let direct = Overhead::of(single, direct);
        pass = direct.within_tolerance();
        document["comparison"] = json!({
            "tolerance": TOLERANCE,
            "directNode": direct,
            "forwarded": Overhead::of(single, forwarded),
        });
        document["capacity"] = world.capacity(&mut rows).await?;
        document["pass"] = json!(pass);
    }
    write_document(out, &document)?;
    println!("{out}");
    if !pass {
        return Err(Failure {
            code: EXIT_OUTSIDE_TOLERANCE,
            message: format!("direct-node is more than 5% worse than single; see {out}"),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(rtt_p95_ms: f64, throughput_mib_s: f64) -> Sample {
        Sample {
            attach_ms: 1.0,
            rtt_p50_ms: 1.0,
            rtt_p95_ms,
            throughput_mib_s,
            relays: vec![RelayUse {
                relay: "node",
                sockets: 3,
                rss_mib: 1.0,
                paced_cpu_s: 1.0,
                bulk_cpu_s: 1.0,
            }],
        }
    }

    fn even(value: f64) -> Load {
        Load {
            cpu_cores: value,
            rss_mib: value,
            sockets: value,
            bandwidth_mib_s: value,
        }
    }

    fn assert_close(load: Load, expected: f64) {
        let error = load.zip(even(expected), |actual, expected| (actual - expected).abs());
        let resources = [
            error.cpu_cores,
            error.rss_mib,
            error.sockets,
            error.bandwidth_mib_s,
        ];
        assert!(resources.iter().all(|error| *error < 1e-9), "{load:?}");
    }

    #[test]
    fn a_host_that_slows_down_during_the_run_does_not_change_the_comparison() {
        let slower = |factor: f64| -> Vec<Sample> {
            (1..=20)
                .map(|pair| sample(factor * f64::from(pair), 100.0 / f64::from(pair)))
                .collect()
        };
        let overhead = Overhead::of(&slower(1.0), &slower(1.04));
        assert!((overhead.rtt_p95 - 1.04).abs() < 1e-9);
        assert!((overhead.throughput - 1.0).abs() < 1e-9);
    }

    #[test]
    fn a_ratio_is_the_median_of_the_pairs() {
        assert_eq!(paired_ratio(&[1.0, 1.0, 1.0], &[1.0, 9.0, 2.0]), 2.0);
        assert_eq!(
            paired_ratio(&[1.0, 2.0, 1.0, 1.0], &[1.0, 4.0, 3.0, 9.0]),
            2.5
        );
    }

    #[test]
    fn only_a_node_more_than_five_percent_worse_fails() {
        let within = |rtt_p95, throughput| {
            let overhead = Overhead::of(&[sample(100.0, 100.0)], &[sample(rtt_p95, throughput)]);
            overhead.within_tolerance()
        };
        assert!(within(104.9, 95.1));
        assert!(within(50.0, 200.0));
        assert!(!within(105.1, 100.0));
        assert!(!within(100.0, 94.9));
    }

    #[test]
    fn node_0_keeps_room_for_the_largest_other_node() {
        let safe = even(100.0);
        assert_close(Load::full(safe), 60.0);
        assert_close(Load::node_0_limit(safe, even(0.0)), 60.0);
        assert_close(Load::node_0_limit(safe, Load::full(safe)), 40.0);
        assert_close(Load::node_0_limit(safe, even(120.0)), 0.0);
    }

    #[test]
    fn slow_echoes_and_late_output_are_overload() {
        let step = |rtt_p95_ms, elapsed_s| Step {
            sessions: 1,
            elapsed_s,
            rtt_p95_ms,
            load: even(1.0),
        };
        assert_eq!(step(50.0, 10.9).overload(&PACED), None);
        assert!(step(50.1, 10.0).overload(&PACED).is_some());
        assert!(step(1.0, 11.1).overload(&PACED).is_some());
    }

    #[test]
    fn usage_is_read_from_proc_and_an_ended_process_has_none() {
        let stat = "7 (a) relay (x)) S 1 7 7 0 -1 4194304 1 0 0 0 250 50 0 0 20 0 9 0 1 2 3";
        let status = "Name:\trelay\nVmHWM:\t    4096 kB\nVmRSS:\t    2048 kB\n";
        let usage = Usage {
            ticks: 300,
            rss_mib: 2.0,
            sockets: 5,
        };
        assert_eq!(parse_usage(stat, status, 5), Some(usage));
        let ended = "Name:\trelay\nState:\tZ (zombie)\n";
        assert_eq!(parse_usage(stat, ended, 0), None);
    }

    #[test]
    fn a_session_that_control_served_itself_is_no_forwarded_one() {
        let paired = "DEBUG ferryx_lib::remote::relay_server: relay session paired\n";
        let forwarded = |route: &str| {
            format!(
                "INFO ferryx_lib::remote::relay_server::relay_forward: serving a request that \
                 control forwarded peer=127.0.0.1 route={route:?}\n"
            )
        };
        let allocation = forwarded("/api/v1/attach/session");
        let session = format!("{allocation}{}{paired}", forwarded("/tunnel/opaque/"));
        assert_eq!(count_lines(&session, TUNNEL_FORWARDED), 1);
        assert_eq!(count_lines(&session, SESSION_PAIRED), 1);
        // The node refused the allocation, or a client dialed the node.
        assert_eq!(
            count_lines(&format!("{allocation}{paired}"), TUNNEL_FORWARDED),
            0
        );
    }

    #[test]
    fn a_topology_is_selected_by_name() {
        assert_eq!(Topology::selected("all").unwrap(), Topology::ALL);
        assert_eq!(
            Topology::selected("forwarded").unwrap(),
            [Topology::Forwarded]
        );
        assert!(Topology::selected("two-nodes").is_err());
    }
}
