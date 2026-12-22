//! AirPlay member orchestration, live loopback and finite quiet qualification.
use crate::{
    auth,
    clock::{Clock, PtpMaster},
    crypto::derive,
    preemption,
    rtp::{self, FRAMES, PCM_BYTES, Packetizer},
    rtsp::{Cancellation, Connection, WORKER_JOIN_BUDGET, join_bounded},
    telemetry::TimelineResetReason,
    transport::{
        EventWorker, Fault, FeedbackTiming, FeedbackWorker, Health, MediaSchedule, MediaTransport,
    },
};
use anyhow::{Context, Result, ensure};
use plist::{Dictionary, Value};
use serde::Deserialize;
use serde_json::{Value as Json, json};
use std::{
    net::{IpAddr, SocketAddr, UdpSocket},
    path::PathBuf,
    sync::atomic::Ordering,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use uuid::Uuid;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Peer {
    #[serde(default)]
    pub receiver_id: String,
    #[serde(default)]
    pub group_id: Option<String>,
    pub host: IpAddr,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub codecs: Vec<u8>,
    #[serde(default)]
    pub profile: crate::profile::Profile,
    /// Last audible volume supplied by the desktop for this session. Written
    /// before the streaming event and the first audio packet; omitted when the
    /// receiver has no remembered volume.
    #[serde(default)]
    pub volume: Option<u8>,
}
fn default_port() -> u16 {
    7000
}
fn default_sample_rate() -> u32 {
    44100
}
/// Bit-exact passthrough is the default: a 1:1 capture must not be filtered.
fn default_bit_exact() -> bool {
    true
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeOptions {
    #[serde(skip)]
    pub sound_glow: crate::sound_glow::Control,
    pub peers: Vec<Peer>,
    #[serde(default)]
    pub intent: StartIntent,
    #[serde(default)]
    pub wav_path: PathBuf,
    #[serde(default = "default_source")]
    pub source: String,
    #[serde(default)]
    pub capture_endpoint: Option<String>,
    #[serde(default)]
    pub capture_application_path: Option<String>,
    #[serde(default)]
    pub capture_process_id: Option<u32>,
    #[serde(default)]
    pub capture_process_started_at: Option<u64>,
    #[serde(default)]
    pub standby: crate::standby::Settings,
    pub duration_ms: u32,
    pub latency_ms: u32,
    #[serde(default)]
    pub force_latency: bool,
    #[serde(default)]
    pub adaptive_latency: bool,
    #[serde(default)]
    pub adaptive_initial_latency_ms: Option<u32>,
    pub gain: f32,
    #[serde(default)]
    pub equalizer: crate::equalizer::Settings,
    /// Copy the capture through untouched when its rate already matches the
    /// stream rate. Defaults to on: there is no reason to filter a 1:1 stream.
    #[serde(default = "default_bit_exact")]
    pub bit_exact: bool,
    #[serde(default = "default_sample_rate")]
    pub sample_rate: u32,
    #[serde(default = "default_timing")]
    pub timing: String,
    #[serde(default)]
    pub group_id: Option<String>,
    #[serde(default)]
    pub group_mode: String,
    #[serde(default)]
    pub handshake_only: bool,
    #[serde(default)]
    pub record_mic_path: Option<PathBuf>,
    /// Correlation id supplied by the IPC host (the request's `session_id`).
    /// `serde(skip)` keeps the wire parameters unchanged: the engine front end
    /// fills this in after deserializing, and standalone callers leave it empty.
    #[serde(skip)]
    pub report_session_id: String,
}
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StartIntent {
    #[default]
    Manual,
    Automatic,
}
fn default_source() -> String {
    "wav".into()
}
fn default_timing() -> String {
    "ptp".into()
}
impl ProbeOptions {
    fn validate_forced_latency(&self) -> Result<()> {
        ensure!(
            self.adaptive_initial_latency_ms.is_none_or(|ms| ms <= 2000),
            "adaptive initial latency must be 0..2000 ms"
        );
        ensure!(
            !self.adaptive_latency || !self.force_latency,
            "adaptive and forced latency are mutually exclusive"
        );
        if self.force_latency {
            let mut targets = self
                .peers
                .iter()
                .map(|p| p.profile.latency_ms.unwrap_or(self.latency_ms));
            if let Some(first) = targets.next() {
                ensure!(
                    targets.all(|value| value == first),
                    "forced latency requires the same target on every group member"
                );
            }
        }
        Ok(())
    }
    pub fn validate_start(&self) -> Result<()> {
        self.validate_forced_latency()?;
        ensure!(
            matches!(self.source.as_str(), "loopback" | "application") && self.duration_ms == 0,
            "start requires unbounded live source"
        );
        ensure!(
            self.gain.is_finite() && (0.0..=1.0).contains(&self.gain),
            "gain must be 0..1"
        );
        self.standby.validate()?;
        if self.source == "application" {
            ensure!(
                self.capture_application_path
                    .as_ref()
                    .is_some_and(|p| !p.trim().is_empty()),
                "select an application"
            );
            ensure!(
                self.capture_endpoint.is_none(),
                "application capture cannot select an endpoint"
            );
            ensure!(
                self.capture_process_id != Some(0),
                "invalid application process ID"
            );
            ensure!(
                self.capture_process_id.is_some() == self.capture_process_started_at.is_some(),
                "application process ID and creation time must be supplied together"
            );
        }
        let mut bounded = self.clone();
        bounded.source = "loopback".into();
        bounded.capture_application_path = None;
        bounded.capture_process_id = None;
        bounded.capture_process_started_at = None;
        bounded.standby = crate::standby::Settings::default();
        bounded.duration_ms = 5000;
        bounded.gain = 0.1;
        self.equalizer.validate()?;
        bounded.equalizer = crate::equalizer::Settings::default();
        bounded.validate()
    }
    pub fn validate(&self) -> Result<()> {
        self.validate_forced_latency()?;
        self.equalizer.validate()?;
        ensure!(
            !self.standby.enabled
                && self.capture_application_path.is_none()
                && self.capture_process_id.is_none()
                && self.capture_process_started_at.is_none(),
            "finite probes do not accept application capture or standby"
        );
        ensure!(
            !self.equalizer.enabled,
            "finite probes require the equalizer to be disabled"
        );
        ensure!(
            self.source == "wav" || self.source == "loopback",
            "unknown audio source"
        );
        ensure!(
            !self.peers.is_empty() && (self.peers.len() <= 2 || self.group_mode == "multi_room"),
            "probe supports one device, one stereo pair, or a multi-room group"
        );
        ensure!(
            self.peers.iter().all(|p| p.host.is_ipv4() && p.port > 0),
            "IPv4 endpoint required"
        );
        let mut seen_peers = std::collections::HashSet::new();
        for peer in &self.peers {
            ensure!(seen_peers.insert(peer.host), "duplicate peer");
        }
        ensure!(
            [
                "",
                "single",
                "native_stereo",
                "software_stereo",
                "multi_room"
            ]
            .contains(&self.group_mode.as_str()),
            "invalid group mode"
        );
        for peer in &self.peers {
            ensure!(
                (-500..=500).contains(&peer.profile.sync_offset_ms),
                "sync offset must be -500..500 ms"
            );
            ensure!(
                peer.profile.latency_ms.is_none_or(|v| v <= 2000),
                "latency must be 0..2000 ms"
            );
            ensure!(
                peer.volume.is_none_or(|volume| volume <= 100),
                "volume must be 0..100"
            );
        }
        if self.group_mode == "software_stereo" {
            ensure!(
                self.peers.len() == 2
                    && self
                        .peers
                        .iter()
                        .any(|p| p.profile.channel == crate::profile::Channel::Left)
                    && self
                        .peers
                        .iter()
                        .any(|p| p.profile.channel == crate::profile::Channel::Right),
                "software stereo requires one left and one right member"
            );
        } else if self.group_mode == "multi_room" {
            ensure!(
                self.peers.len() >= 2,
                "multi-room requires at least two members"
            );
            ensure!(
                self.peers
                    .iter()
                    .all(|p| p.profile.channel == crate::profile::Channel::Stereo),
                "multi-room members must use stereo channel routing"
            );
        } else {
            ensure!(
                self.peers
                    .iter()
                    .all(|p| p.profile.channel == crate::profile::Channel::Stereo),
                "channel routing requires a software stereo group"
            );
        }
        ensure!(
            (1..=5000).contains(&self.duration_ms),
            "probe duration must be 1..5000 ms"
        );
        ensure!(
            (0..=2000).contains(&self.latency_ms),
            "latency must be 0..2000 ms"
        );
        ensure!(
            self.gain.is_finite() && (0.0..=0.1).contains(&self.gain),
            "probe gain must be 0..0.1"
        );
        ensure!(
            self.timing == "ptp" || self.timing == "ntp",
            "timing must be ptp or ntp"
        );
        ensure!(
            crate::rtp::SUPPORTED_RATES.contains(&self.sample_rate),
            "sample rate must be 44100 or 48000"
        );
        Ok(())
    }
    /// WAC's topology plan takes one codec for the whole group. Software stereo
    /// may request different profiles per member, but the codec does not change
    /// the timing verdict, so the first member's request is the group's.
    fn profile_codec(&self) -> crate::profile::Codec {
        self.peers
            .first()
            .map_or(crate::profile::Codec::Auto, |peer| peer.profile.codec)
    }
}
fn clock_status(timer: &PtpMaster, hosts: &[IpAddr], phase: &str) -> Json {
    let members: Vec<_> = timer
        .snapshots()
        .into_iter()
        .filter(|peer| hosts.contains(&peer.host))
        .collect();
    json!({
        "event":"clock_status", "phase":phase, "members":members,
        "network":timer.network_snapshot(), "mmcss":*timer.mmcss.lock().unwrap(),
        "engine_path":std::env::current_exe().ok(),
        "event_port":319, "general_port":320,
    })
}
fn clock_warning(host: &str) -> Json {
    json!({
        "event":"warning", "channel":"clock", "code":"recovery_original_fault",
        "host":host, "fault_code":"clock_lost", "recovered":false,
        "message":"PTP exchanges stopped; verifying receiver ownership before recovery",
    })
}
/// PTP came back and the ownership probe already confirmed the session is ours.
/// This closes the warning emitted by [`clock_warning`] instead of leaving the
/// desktop with a latched "timing lost" state.
fn clock_recovered(host: &str) -> Json {
    json!({
        "event":"warning", "channel":"clock", "code":"recovery_original_fault",
        "host":host, "fault_code":"clock_lost", "recovered":true,
        "message":"PTP exchanges resumed; timing recovered",
    })
}
fn dictionary(items: Vec<(&str, Value)>) -> Value {
    Value::Dictionary(
        items
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect::<Dictionary>(),
    )
}
fn string(s: impl Into<String>) -> Value {
    Value::String(s.into())
}
fn number(n: u64) -> Value {
    Value::Integer(n.into())
}
fn get_port(value: &Value, key: &str) -> Result<u16> {
    let p = value
        .as_dictionary()
        .and_then(|d| d.get(key))
        .and_then(Value::as_unsigned_integer)
        .context(format!("missing {key}"))?;
    ensure!(p > 0 && p <= 65535, "invalid {key}");
    Ok(p as u16)
}

struct NtpServer {
    port: u16,
    cancel: Cancellation,
    worker: Option<JoinHandle<()>>,
}
impl NtpServer {
    fn start(peers: Vec<IpAddr>, clock: Clock) -> Result<Self> {
        let sock = UdpSocket::bind("0.0.0.0:0")?;
        let port = sock.local_addr()?.port();
        sock.set_read_timeout(Some(Duration::from_millis(100)))?;
        let cancel = Cancellation::default();
        let stop = cancel.clone();
        let worker = thread::spawn(move || {
            let mut buf = [0; 128];
            while !stop.is_cancelled() {
                if let Ok((n, addr)) = sock.recv_from(&mut buf) {
                    if n != 32 || !peers.contains(&addr.ip()) || buf[1] & 0x7f != 0x52 {
                        continue;
                    }
                    let received = clock.now_ns();
                    let mut out = vec![0x80, 0xd3, 0, 7, 0, 0, 0, 0];
                    out.extend_from_slice(&buf[24..32]);
                    out.extend(rtp::ntp(received));
                    out.extend(rtp::ntp(clock.now_ns()));
                    let _ = sock.send_to(&out, addr);
                }
            }
        });
        Ok(Self {
            port,
            cancel,
            worker: Some(worker),
        })
    }
}
impl Drop for NtpServer {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}
fn authenticate_with<C, T>(
    host: IpAddr,
    connection: &mut C,
    device_id: &str,
    load_saved: impl FnOnce(&str) -> Result<Option<auth::Credentials>>,
    load_password: impl FnOnce(&str) -> Result<Option<zeroize::Zeroizing<String>>>,
    verify: impl FnOnce(&mut C, &auth::Credentials) -> Result<T>,
    transient: impl FnOnce(&mut C, Option<&str>) -> Result<T>,
) -> Result<T> {
    // Without an accessory identity there is no storage key. Lookup errors
    // precede the exchange wrapper and retain their setup classification.
    (if device_id.is_empty() {
        transient(connection, None)
    } else if let Some(credentials) = load_saved(device_id)? {
        verify(connection, &credentials)
    } else {
        let password = load_password(device_id)?;
        transient(connection, password.as_ref().map(|value| value.as_str()))
    })
    .map_err(|error| {
        let mut fault = Fault::from_error(host, "authentication", &error);
        if fault.code == "protocol_error" {
            fault.code = "authentication_failed".into();
        }
        fault.into()
    })
}

#[derive(Clone, Copy, Debug)]
struct EventRebuildBudget {
    failures: u8,
    next_attempt: Instant,
    healthy_since: Option<Instant>,
}
impl EventRebuildBudget {
    fn new(now: Instant) -> Self {
        Self {
            failures: 0,
            next_attempt: now,
            healthy_since: None,
        }
    }
    fn observe(&mut self, now: Instant, degraded: bool) {
        if let Some(since) = self.healthy_since {
            if degraded {
                self.healthy_since = None;
            } else if now.saturating_duration_since(since) >= EVENT_REBUILD_STABLE {
                self.failures = 0;
                self.healthy_since = None;
            }
        }
    }
    fn due(&self, now: Instant, degraded: bool) -> bool {
        degraded && self.failures < MAX_EVENT_REBUILD_ATTEMPTS && now >= self.next_attempt
    }
    fn start_attempt(&mut self, now: Instant) {
        self.failures = self.failures.saturating_add(1);
        self.next_attempt = now + EVENT_REBUILD_INTERVAL;
        self.healthy_since = None;
    }
    fn rebuilt(&mut self, now: Instant, healthy: bool) {
        if healthy {
            self.healthy_since = Some(now);
        } else {
            self.healthy_since = None;
        }
    }
    fn failed(&mut self) {
        self.healthy_since = None;
    }
}
struct Member {
    compat: crate::profile::CompatProfile,
    peer: Peer,
    conn: std::sync::Arc<std::sync::Mutex<Connection>>,
    receiver_ended: std::sync::Arc<std::sync::atomic::AtomicBool>,
    events: Option<EventWorker>,
    feedback: Option<FeedbackWorker>,
    health: Health,
    media: MediaTransport,
    uri: String,
    remote_control: u16,
    rtsp_session: Option<String>,
    ready: bool,
    closed: bool,
    session_started: bool,
    /// True while the timeline is running on a frozen PTP offset.
    clock_frozen: bool,
    /// Where and with which key the event channel is opened, so it can be rebuilt
    /// without touching the media stream (the reference implementation keeps the
    /// shared RTP alive in multi-device sessions).
    event_addr: Option<SocketAddr>,
    event_key: Vec<u8>,
    event_rebuild: EventRebuildBudget,
    /// Control-plane evidence and probe scheduling (confirmation and liveness
    /// retries). The receiver's live `statusFlags` probe — not a signal and not
    /// a media symptom — decides.
    preemption: preemption::Tracker,
    /// The receiver took this session over. Never send a TEARDOWN back to it.
    preempted: bool,
    /// Loss of the established feedback/clock association is not proof of takeover.
    ownership_uncertain: bool,
    ownership_check_started: Option<Instant>,
    probe_task: Option<ProbeTask>,
    event_task: Option<EventTask>,
}
struct ProbeTask {
    stop: Cancellation,
    worker: Option<JoinHandle<PreemptionRound>>,
    /// Signals carried into an in-flight probe, retained for timeout evidence.
    signals: Vec<preemption::Signal>,
}
impl Drop for ProbeTask {
    fn drop(&mut self) {
        self.stop.cancel();
        if let Some(worker) = self.worker.take() {
            let _ = join_bounded(worker, WORKER_JOIN_BUDGET);
        }
    }
}
/// Bound on how long a complete probe wave may wait for its slowest member.
/// Covers the liveness probe, the `/info` connect, the `/info` read and a
/// small scheduling margin.
const GROUP_ROUND_WINDOW: Duration = preemption::LIVENESS_TIMEOUT
    .saturating_add(crate::rtsp::CONNECT_TIMEOUT)
    .saturating_add(preemption::PROBE_TIMEOUT)
    .saturating_add(Duration::from_secs(1));

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GatewayProbeRequest {
    Discover,
    Probe(IpAddr),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GatewayProbeOutcome {
    NoRoute,
    Gateway {
        gateway: IpAddr,
        reachability: preemption::GatewayReachability,
    },
    Failed,
}

struct GatewayProbeTask {
    stop: Cancellation,
    worker: Option<JoinHandle<GatewayProbeOutcome>>,
}
impl GatewayProbeTask {
    fn start(request: GatewayProbeRequest) -> Self {
        let stop = Cancellation::default();
        let done = stop.clone();
        let worker = thread::Builder::new()
            .name("airplay-gateway-probe".into())
            .spawn(move || {
                if done.is_cancelled() {
                    return GatewayProbeOutcome::Failed;
                }
                let gateway = match request {
                    GatewayProbeRequest::Discover => match preemption::default_gateway() {
                        Some(gateway) => gateway,
                        None if done.is_cancelled() => return GatewayProbeOutcome::Failed,
                        None => return GatewayProbeOutcome::NoRoute,
                    },
                    GatewayProbeRequest::Probe(gateway) => gateway,
                };
                match preemption::reference_reachability_cancellable(
                    gateway,
                    &preemption::GATEWAY_PROBE_PORTS,
                    preemption::GATEWAY_PROBE_TIMEOUT,
                    &done,
                ) {
                    Some(reachability) if !done.is_cancelled() => GatewayProbeOutcome::Gateway {
                        gateway,
                        reachability,
                    },
                    _ => GatewayProbeOutcome::Failed,
                }
            })
            .ok();
        Self { stop, worker }
    }

    fn is_finished(&self) -> bool {
        self.worker.as_ref().is_none_or(JoinHandle::is_finished)
    }

    fn join(mut self) -> GatewayProbeOutcome {
        match self.worker.take() {
            Some(worker) => worker.join().unwrap_or(GatewayProbeOutcome::Failed),
            None => GatewayProbeOutcome::Failed,
        }
    }
}
impl Drop for GatewayProbeTask {
    fn drop(&mut self) {
        self.stop.cancel();
        if let Some(worker) = self.worker.take() {
            let _ = join_bounded(worker, WORKER_JOIN_BUDGET);
        }
    }
}
struct EventTask {
    stop: Cancellation,
    worker: Option<JoinHandle<Result<EventWorker>>>,
}
impl Drop for EventTask {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            self.stop.cancel();
            let _ = join_bounded(worker, WORKER_JOIN_BUDGET);
        }
    }
}
/// Outcome of one preemption poll under `receiver_ownership_guard`. `Yield`
/// is the only terminal outcome: a member never reclaims its receiver
/// in-session (see the `preemption` module docs).
#[derive(Debug)]
enum PreemptionPoll {
    /// No evidence, or the next probe is not due yet.
    None,
    /// An ownership check is open and a probe (or its confirmation) is in
    /// flight or scheduled. The media loop keeps running meanwhile, and a dead
    /// control channel is expected rather than a fault.
    Waiting,
    /// End this attempt and stop the whole group: `preempted` (another
    /// controller took over), `ownership_unconfirmed` (ownership could not be
    /// proven; manual reconnect) or `peer_closed` (the receiver confirmed free;
    /// retryable, and an automatic restart re-runs the free-receiver preflight).
    Yield(Fault),
}

/// One member's preemption round for a loop tick. Every member's round is
/// prepared (finished probes collected, due probes started on a background
/// thread) before any member's verdict is applied. The group coordinator
/// buffers completed rounds into waves before applying Q46's rule.
struct PreemptionRound {
    media_healthy: bool,
    /// Signals the tracker collected since the previous probe started; they
    /// are logged on this probe's evidence line.
    signals: Vec<preemption::Signal>,
    /// The verdict half: present only on the tick a probe finished.
    probe: Option<RoundProbe>,
}

/// The status-probe half of a due round, already combined with the raw
/// liveness. It is re-derived from the same `statusFlags` when the escalation
/// or the group-wide rule settles on a different verdict.
struct RoundProbe {
    /// The raw control-port probe (the log keeps `refused` distinct from
    /// `dead`, Q42).
    liveness: preemption::ReceiverLiveness,
    result: Result<preemption::ProbeReport>,
    we_hold_session: bool,
}

/// Q46's all-failed episode: the gateway reference discovered for the current
/// run of all-failed full rounds, plus the suppression state.
///
/// Keeping the bookkeeping here (instead of four locals in the audio loop) lets
/// the rule be exercised with fake time, a fake gateway and no stream: what the
/// coordinator does is hand in each wave's probed liveness and emit the one
/// warning the episode returns. Discovery runs once per episode; the reference
/// is re-checked on every full all-failed round so a recovered gateway ends the
/// suppression. With no gateway, even an incomplete round must respect the
/// wall-clock fallback deadline.
struct AllFailedEpisode {
    /// Start of the current all-failed episode; `None` between episodes.
    since: Option<Instant>,
    /// The default gateway discovered for this episode. `None` **inside** a
    /// started episode means "no default route", which is what triggers
    /// [`preemption::GATEWAY_FALLBACK_WINDOW`].
    gateway: Option<IpAddr>,
    /// Whether `gateway` was discovered for this episode (it may legitimately be
    /// `None`).
    discovered: bool,
    /// Whether the previous full round was suppressed, so the warning is a state
    /// change and not a line per outage round.
    suppressing: bool,
}

impl AllFailedEpisode {
    fn new() -> Self {
        Self {
            since: None,
            gateway: None,
            discovered: false,
            suppressing: false,
        }
    }

    fn reset(&mut self) {
        *self = Self::new();
    }

    /// Feed one polling round. `discover` is called at most once per episode,
    /// `probe` once per full all-failed round. Returns whether the group-wide
    /// rule suppresses this round, and the one warning to log when the
    /// suppression state changed.
    fn observe(
        &mut self,
        probes: &[preemption::ReceiverLiveness],
        receivers: usize,
        now: Instant,
        discover: &dyn Fn() -> Option<IpAddr>,
        probe: &dyn Fn(IpAddr) -> preemption::GatewayReachability,
    ) -> (bool, Option<Json>) {
        // A round that did not probe every member proves nothing about the
        // group, and it must not reset the episode clock either.
        if probes.len() != receivers {
            return (false, None);
        }
        if !preemption::all_receivers_failed(probes, receivers) {
            self.reset();
            return (false, None);
        }
        let since = *self.since.get_or_insert(now);
        if !self.discovered {
            self.gateway = discover();
            self.discovered = true;
        }
        let reference = self.gateway.map(probe);
        let held = now.saturating_duration_since(since);
        let judgement = preemption::judge_all_failed(probes, receivers, reference, Some(held));
        let suppress = judgement.suppress();
        let warning = if suppress && !self.suppressing {
            Some(preemption_local_network(
                receivers, probes, judgement, reference, held,
            ))
        } else {
            None
        };
        // A round that stops suppressing (the fallback expired, or a receiver
        // answered again) leaves the episode armed: the loop reclaims right
        // away on the former, and the latter already reset `self` above.
        self.suppressing = suppress;
        (suppress, warning)
    }
}

enum GroupAction {
    Apply(PreemptionRound, bool),
    Hold,
    Empty { local_suspected: bool },
}

struct GroupDecision {
    actions: Vec<GroupAction>,
    suppression_ended: bool,
}

type GatewayLauncher = Box<dyn Fn(GatewayProbeRequest) -> GatewayProbeTask>;

/// Bounded asynchronous coordinator around the per-member probe rounds. It
/// never performs network I/O or sleeps on the audio thread; gateway work runs
/// on a named [`GatewayProbeTask`] that is cancelled and joined on drop.
struct GroupPreemption {
    receivers: usize,
    held: Vec<Option<PreemptionRound>>,
    held_since: Option<Instant>,
    gateway_task: Option<GatewayProbeTask>,
    episode: AllFailedEpisode,
    launcher: GatewayLauncher,
    actions: Vec<GroupAction>,
}

impl GroupPreemption {
    fn new(receivers: usize) -> Self {
        Self::build(receivers, Box::new(GatewayProbeTask::start))
    }

    #[cfg(test)]
    fn with_launcher(receivers: usize, launcher: GatewayLauncher) -> Self {
        Self::build(receivers, launcher)
    }

    fn build(receivers: usize, launcher: GatewayLauncher) -> Self {
        Self {
            receivers,
            held: (0..receivers).map(|_| None).collect(),
            held_since: None,
            gateway_task: None,
            episode: AllFailedEpisode::new(),
            launcher,
            actions: Vec::with_capacity(receivers),
        }
    }

    fn recycle_actions(&mut self, mut actions: Vec<GroupAction>) {
        actions.clear();
        self.actions = actions;
    }

    fn is_holding(&self, index: usize) -> bool {
        self.held[index].is_some()
    }

    fn hold_round(&mut self, index: usize, round: PreemptionRound, now: Instant) {
        debug_assert!(round.probe.is_some());
        self.held[index] = Some(round);
        self.held_since.get_or_insert(now);
    }

    fn stop(&mut self) {
        self.gateway_task = None;
        for slot in &mut self.held {
            slot.take();
        }
        self.held_since = None;
    }

    fn hold_actions(&mut self) -> Vec<GroupAction> {
        let mut actions = std::mem::take(&mut self.actions);
        actions.clear();
        actions.reserve(self.receivers);
        for index in 0..self.receivers {
            actions.push(if self.held[index].is_some() {
                GroupAction::Hold
            } else {
                GroupAction::Empty {
                    local_suspected: self.episode.suppressing,
                }
            });
        }
        actions
    }

    fn flush_held(&mut self, local_suspected: bool) -> Vec<GroupAction> {
        let no_round_suppressed = self.episode.suppressing;
        let held_suspected = local_suspected || no_round_suppressed;
        let mut actions = std::mem::take(&mut self.actions);
        actions.clear();
        actions.reserve(self.receivers);
        for slot in &mut self.held {
            actions.push(match slot.take() {
                Some(round) => GroupAction::Apply(round, held_suspected),
                None => GroupAction::Empty {
                    local_suspected: no_round_suppressed,
                },
            });
        }
        self.held_since = None;
        actions
    }

    fn wave_probes(&self) -> Option<Vec<preemption::ReceiverLiveness>> {
        self.held
            .iter()
            .map(|slot| {
                let round = slot.as_ref()?;
                Some(round.probe.as_ref()?.liveness)
            })
            .collect()
    }

    fn decide(
        &mut self,
        now: Instant,
        in_flight: &[bool],
        cancel: &Cancellation,
        emit: &impl Fn(Json),
    ) -> GroupDecision {
        if cancel.is_cancelled() {
            self.stop();
            return GroupDecision {
                actions: (0..self.receivers).map(|_| GroupAction::Hold).collect(),
                suppression_ended: false,
            };
        }
        // A complete wave starts the no-route fallback, but staggered retries
        // may never form another complete wave. Expire it on the sender tick
        // and keep the episode origin so the next wave cannot restart it.
        // A full wave still goes through observe() to check for recovery.
        if self.episode.suppressing
            && self.episode.gateway.is_none()
            && self.held.iter().any(Option::is_none)
            && self.episode.since.is_some_and(|since| {
                now.saturating_duration_since(since) >= preemption::GATEWAY_FALLBACK_WINDOW
            })
        {
            self.episode.suppressing = false;
            return GroupDecision {
                actions: self.flush_held(false),
                suppression_ended: true,
            };
        }
        if let Some(task) = self.gateway_task.take() {
            if !task.is_finished() {
                self.gateway_task = Some(task);
                return GroupDecision {
                    actions: self.hold_actions(),
                    suppression_ended: false,
                };
            }
            let outcome = task.join();
            return self.finish_gateway(outcome, now, emit);
        }
        if !self.held.iter().any(Option::is_some) {
            self.held_since = None;
            return GroupDecision {
                actions: self.hold_actions(),
                suppression_ended: false,
            };
        }
        let complete = (0..self.receivers).all(|index| {
            self.held[index].is_some() || in_flight.get(index).copied().unwrap_or(false)
        });
        if !complete {
            let actions = self.flush_held(false);
            return GroupDecision {
                actions,
                suppression_ended: false,
            };
        }
        if !(0..self.receivers).all(|index| self.held[index].is_some()) {
            let start = *self.held_since.get_or_insert(now);
            if now.saturating_duration_since(start) >= GROUP_ROUND_WINDOW {
                let actions = self.flush_held(false);
                return GroupDecision {
                    actions,
                    suppression_ended: false,
                };
            }
            return GroupDecision {
                actions: self.hold_actions(),
                suppression_ended: false,
            };
        }
        let Some(probes) = self.wave_probes() else {
            let actions = self.flush_held(false);
            return GroupDecision {
                actions,
                suppression_ended: false,
            };
        };
        if !preemption::all_receivers_failed(&probes, self.receivers) {
            let was_suppressing = self.episode.suppressing;
            let _ = self
                .episode
                .observe(&probes, self.receivers, now, &|| None, &|_| {
                    preemption::GatewayReachability::Silent
                });
            let actions = self.flush_held(false);
            return GroupDecision {
                actions,
                suppression_ended: was_suppressing,
            };
        }
        self.episode.since.get_or_insert(now);
        let request = if !self.episode.discovered {
            Some(GatewayProbeRequest::Discover)
        } else {
            self.episode.gateway.map(GatewayProbeRequest::Probe)
        };
        if let Some(request) = request {
            self.gateway_task = Some((self.launcher)(request));
            return GroupDecision {
                actions: self.hold_actions(),
                suppression_ended: false,
            };
        }
        let was_suppressing = self.episode.suppressing;
        let (suppress, warning) =
            self.episode
                .observe(&probes, self.receivers, now, &|| None, &|_| {
                    preemption::GatewayReachability::Silent
                });
        if let Some(warning) = warning {
            emit(warning);
        }
        let actions = self.flush_held(suppress);
        GroupDecision {
            actions,
            suppression_ended: was_suppressing && !suppress,
        }
    }

    fn finish_gateway(
        &mut self,
        outcome: GatewayProbeOutcome,
        now: Instant,
        emit: &impl Fn(Json),
    ) -> GroupDecision {
        let Some(probes) = self.wave_probes() else {
            let was_suppressing = self.episode.suppressing;
            self.episode.reset();
            let actions = self.flush_held(false);
            return GroupDecision {
                actions,
                suppression_ended: was_suppressing,
            };
        };
        let was_suppressing = self.episode.suppressing;
        let (discover, reachability) = match outcome {
            GatewayProbeOutcome::NoRoute => {
                self.episode.gateway = None;
                self.episode.discovered = true;
                (None, None)
            }
            GatewayProbeOutcome::Gateway {
                gateway,
                reachability,
            } => {
                self.episode.gateway = Some(gateway);
                self.episode.discovered = true;
                (Some(gateway), Some(reachability))
            }
            GatewayProbeOutcome::Failed => {
                if !self.episode.discovered {
                    self.episode.gateway = None;
                    self.episode.discovered = true;
                }
                (
                    self.episode.gateway,
                    self.episode
                        .gateway
                        .map(|_| preemption::GatewayReachability::Silent),
                )
            }
        };
        let (suppress, warning) =
            self.episode
                .observe(&probes, self.receivers, now, &|| discover, &|_| {
                    reachability.unwrap_or(preemption::GatewayReachability::Silent)
                });
        if let Some(warning) = warning {
            emit(warning);
        }
        let actions = self.flush_held(suppress);
        GroupDecision {
            actions,
            suppression_ended: was_suppressing && !suppress,
        }
    }
}

/// One receiver's `/info` evidence, fetched before the group timing decision.
///
/// The RTSP connection stays open between probing and SETUP; `fingerprint` is
/// what the group plan reads, so every member is characterized before any member
/// is configured.
struct MemberProbe {
    peer: Peer,
    conn: Connection,
    info: Value,
    fingerprint: crate::profile::CompatFingerprint,
}

impl MemberProbe {
    fn connect(peer: &Peer, cancel: Cancellation, emit: &dyn Fn(Json)) -> Result<Self> {
        let mut conn = Connection::connect(SocketAddr::new(peer.host, peer.port), cancel)?;
        emit(json!({"event":"phase","host":peer.host,"phase":"info"}));
        let info = conn.request("GET", "/info", &[], &[])?.plist()?;
        let fingerprint =
            crate::profile::CompatFingerprint::from_info(&info, &peer.profile, &peer.codecs);
        Ok(Self {
            peer: peer.clone(),
            conn,
            info,
            fingerprint,
        })
    }
}

fn peer_info_event(
    host: IpAddr,
    fingerprint: &crate::profile::CompatFingerprint,
    compat: &crate::profile::CompatProfile,
) -> Json {
    json!({
        "event": "peer_info",
        "host": host,
        "model": fingerprint.model(),
        "source_version": fingerprint.source_version(),
        "features": fingerprint.features(),
        "realtime_formats": fingerprint.realtime_formats(),
        "buffered_formats": fingerprint.buffered_formats(),
        "airplay2": fingerprint.airplay2(),
        "ptp_expected": fingerprint.ptp_expected(),
        "advertises_audio": fingerprint.advertises_audio(),
        "codec": compat.codec_name(),
        "transport": compat.transport(),
        "timing": compat.timing_name(),
        "clock_role": compat.clock_role(),
    })
}

impl Member {
    #[allow(clippy::too_many_arguments)]
    fn connect(
        probe: MemberProbe,
        plan: crate::profile::TimingPlan,
        options: &ProbeOptions,
        ptp: &mut Option<PtpMaster>,
        clock: &Clock,
        ntp_port: u16,
        initial_rtp: u32,
        cancel: &Cancellation,
        emit: &dyn Fn(Json),
    ) -> Result<Self> {
        let MemberProbe {
            peer,
            mut conn,
            info,
            fingerprint,
        } = probe;
        let local = conn.local_addr()?.ip();
        let ssrc = rand::random::<u32>();
        let uri = format!("rtsp://{local}/{ssrc}");
        let capabilities = info.as_dictionary().context("info is not a dictionary")?;
        let compat = fingerprint.negotiate_planned(
            plan,
            &peer.profile,
            options.sample_rate,
            peer.profile.inherits_ptp(&options.timing),
        )?;
        if compat.uses_ptp() && ptp.is_none() {
            let peers = options.peers.iter().map(|p| p.host).collect();
            let followers = options
                .peers
                .iter()
                .filter(|p| p.profile.follow_receiver_clock)
                .map(|p| p.host)
                .collect();
            let timer = PtpMaster::start_with_followers(peers, followers, clock.clone())?;
            // The clock role is the profile's (`follow_receiver_clock`); there is
            // no runtime BMCA negotiation (see the `clock` module docs). Timing
            // is activated after SETPEERS below.
            *ptp = Some(timer);
        }
        let clock_id = compat.uses_ptp().then(|| ptp.as_ref().unwrap().clock_id);
        emit(peer_info_event(peer.host, &fingerprint, &compat));
        emit(json!({"event":"phase","host":peer.host,"phase":"authenticate"}));
        let device_id = capabilities
            .get("deviceID")
            .and_then(Value::as_string)
            .unwrap_or("");
        let secret = authenticate_with(
            peer.host,
            &mut conn,
            device_id,
            |id| crate::credentials::load(&crate::credentials::directory(), id),
            |id| crate::credentials::load_password(&crate::credentials::directory(), id),
            auth::verify,
            |connection, password| match password {
                Some(password) => auth::transient_password(connection, password),
                None => auth::transient(connection),
            },
        )?;
        emit(json!({"event":"phase","host":peer.host,"phase":"authenticated"}));
        let control = UdpSocket::bind(SocketAddr::new(local, 0))?;
        control.set_nonblocking(true)?;
        let audio = UdpSocket::bind(SocketAddr::new(local, 0))?;
        let audio_key = derive(&secret, "Events-Salt", "Events-Write-Encryption-Key");
        let rate = options.sample_rate;
        let mut packetizer =
            Packetizer::with_rate(audio_key, rand::random(), initial_rtp, ssrc, rate);
        let use_alac = compat.prefers_alac();
        if use_alac {
            packetizer.enable_alac();
        }
        let mut member = Self {
            compat,
            peer: peer.clone(),
            receiver_ended: conn.receiver_ended(),
            conn: std::sync::Arc::new(std::sync::Mutex::new(conn)),
            events: None,
            feedback: None,
            health: Health::default(),
            media: MediaTransport::new(packetizer, audio, control, SocketAddr::new(peer.host, 0))?,
            uri,
            remote_control: 0,
            rtsp_session: None,
            ready: false,
            closed: false,
            session_started: false,
            clock_frozen: false,
            event_addr: None,
            event_key: secret.to_vec(),
            event_rebuild: EventRebuildBudget::new(Instant::now()),
            preemption: preemption::Tracker::default(),
            preempted: false,
            ownership_uncertain: false,
            ownership_check_started: None,
            probe_task: None,
            event_task: None,
        };
        // RAII owns the connection before SETUP so partial handshakes are torn down too.
        let sender_id = "02:57:32:41:50:01";
        let mut setup = vec![
            ("deviceID", string(sender_id)),
            ("macAddress", string(sender_id)),
            ("name", string("AirFlash")),
            ("sessionUUID", string(Uuid::new_v4().to_string())),
            ("timingProtocol", string(member.compat.timing_protocol())),
            ("isMultiSelectAirPlay", Value::Boolean(true)),
            ("groupContainsGroupLeader", Value::Boolean(false)),
            ("senderSupportsRelay", Value::Boolean(false)),
        ];
        if let Some(group) = peer.group_id.as_ref().or(options.group_id.as_ref()) {
            setup.push(("groupUUID", string(group)));
        }
        let timing_peer_id = Uuid::new_v4().to_string();
        if let Some(id) = clock_id {
            let peer_info = dictionary(vec![
                ("ID", string(timing_peer_id.clone())),
                ("DeviceType", number(0)),
                ("ClockID", number(id)),
                ("SupportsClockPortMatchingOverride", Value::Boolean(false)),
                ("Addresses", Value::Array(vec![string(local.to_string())])),
            ]);
            setup.push(("timingPeerInfo", peer_info.clone()));
            setup.push(("timingPeerList", Value::Array(vec![peer_info])));
        } else {
            setup.push(("timingPort", number(ntp_port as u64)));
        }
        emit(
            json!({"event":"phase","host":peer.host,"phase":"setup_session","timing":options.timing}),
        );
        let response =
            member
                .conn
                .lock()
                .unwrap()
                .plist_request("SETUP", &member.uri, &dictionary(setup))?;
        member.rtsp_session = response
            .headers
            .get("session")
            .map(|s| s.split(';').next().unwrap_or(s).trim().to_owned());
        let response = response.plist()?;
        member.session_started = true;
        let event_port = get_port(&response, "eventPort")?;
        member.event_addr = Some(SocketAddr::new(peer.host, event_port));
        member.events = Some(EventWorker::connect_with_stop(
            SocketAddr::new(peer.host, event_port),
            &secret,
            member.health.clone(),
            cancel.child(),
        )?);
        member.record()?;
        if let Some(id) = clock_id {
            // A HomePod mini 2 accepts a bare SETPEERS but never completes the PTP
            // exchange; it needs the SETPEERSX timing-peer form.
            let (method, peers) =
                if member.compat.ptp_expected() == Some(true) {
                    let timing_peer = |peer_id: String, clock: Option<u64>, address: String| {
                        let mut fields = vec![("ID", string(peer_id)), ("DeviceType", number(0))];
                        if let Some(clock) = clock {
                            fields.push(("ClockID", number(clock)));
                        }
                        fields.push(("SupportsClockPortMatchingOverride", Value::Boolean(false)));
                        fields.push(("Addresses", Value::Array(vec![string(address)])));
                        dictionary(fields)
                    };
                    let mut peers = vec![timing_peer(
                        timing_peer_id.clone(),
                        Some(id),
                        local.to_string(),
                    )];
                    peers.extend(options.peers.iter().map(|p| {
                        timing_peer(Uuid::new_v4().to_string(), None, p.host.to_string())
                    }));
                    ("SETPEERSX", peers)
                } else {
                    let mut peers: Vec<Value> = options
                        .peers
                        .iter()
                        .map(|p| string(p.host.to_string()))
                        .collect();
                    peers.push(string(local.to_string()));
                    ("SETPEERS", peers)
                };
            member
                .conn
                .lock()
                .unwrap()
                .plist_request(method, &member.uri, &Value::Array(peers))?;
            ptp.as_ref().unwrap().activate(peer.host, local);
        }
        let requested_latency = peer.profile.latency_ms.unwrap_or(options.latency_ms);
        let latency = (requested_latency as u64 * rate as u64) / 1000;
        let mut stream_fields = vec![
            (
                "audioFormat",
                number(crate::rtp::audio_format(use_alac, rate)),
            ),
            ("audioMode", string("default")),
            ("controlPort", number(member.media.control_port()? as u64)),
            ("ct", number(if use_alac { 2 } else { 1 })),
            ("isMedia", Value::Boolean(true)),
            ("shk", Value::Data(audio_key.to_vec())),
            ("spf", number(FRAMES as u64)),
            ("sr", number(rate as u64)),
            (
                "type",
                number(if member.compat.uses_buffered_stream() {
                    103
                } else {
                    96
                }),
            ),
            ("supportsDynamicStreamID", Value::Boolean(false)),
            ("streamConnectionID", number(ssrc as u64)),
        ];
        if !member.compat.uses_buffered_stream() {
            stream_fields.push(("latencyMin", number(latency)));
            stream_fields.push(("latencyMax", number(latency)));
        }
        let stream = dictionary(stream_fields);
        emit(
            json!({"event":"phase","host":peer.host,"phase":"setup_audio","requested_latency_ms":options.latency_ms}),
        );
        let response = member.conn.lock().unwrap().plist_request(
            "SETUP",
            &member.uri,
            &dictionary(vec![("streams", Value::Array(vec![stream]))]),
        )?;
        if let Some(session) = response.headers.get("session") {
            member.rtsp_session = Some(
                session
                    .split(';')
                    .next()
                    .unwrap_or(session)
                    .trim()
                    .to_owned(),
            );
        }
        let response = response.plist()?;
        let stream = response
            .as_dictionary()
            .and_then(|d| d.get("streams"))
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .context("missing stream response")?;
        member.remote_control = if member.compat.uses_buffered_stream() {
            0
        } else {
            get_port(stream, "controlPort")?
        };
        let data_port = get_port(stream, "dataPort")?;
        member.media.set_control_port(member.remote_control);
        if member.compat.uses_buffered_stream() {
            member
                .media
                .connect_buffered_with_cancel(SocketAddr::new(peer.host, data_port), cancel)?;
        } else {
            member
                .media
                .connect_audio(SocketAddr::new(peer.host, data_port))?;
        }
        let receiver_latency = stream
            .as_dictionary()
            .and_then(|d| d.get("latencyMin"))
            .and_then(Value::as_unsigned_integer);
        let receiver_min = receiver_latency
            .filter(|v| *v > 0 && *v <= rate as u64 * 10)
            .map(|samples| Duration::from_nanos(samples * 1_000_000_000 / rate as u64));
        let effective_latency =
            selected_latency(requested_latency, receiver_min, options.force_latency);
        // A recovery rebuild must actually retain its raised target even when
        // the receiver reports a lower minimum. Fixed modes keep negotiation.
        let effective_latency = if options.adaptive_latency {
            effective_latency.max(Duration::from_millis(u64::from(requested_latency)))
        } else {
            effective_latency
        };
        member.media.configure_latency(
            effective_latency,
            receiver_min.is_none() || options.force_latency,
        );
        emit(
            json!({"event":"negotiated","receiver_id":peer.receiver_id,"host":peer.host,"port":peer.port,"clock_role":member.compat.clock_role(),"data_port":data_port,"codec":member.compat.codec_name(),"transport":member.compat.transport(),"timing":member.compat.timing_name(),"channel":peer.profile.channel,"sync_offset_ms":peer.profile.sync_offset_ms,"qualification":"experimental","sample_rate":rate,"control_port":member.remote_control,"requested_latency_ms":requested_latency,"effective_latency_ms":effective_latency.as_secs_f64()*1000.0,"force_latency":options.force_latency,"receiver_latency_min_ms":receiver_min.map(|v|v.as_secs_f64()*1000.0),"receiver_latency_min_samples":receiver_latency,"measured_latency_ms":null}),
        );
        if options.force_latency && receiver_min.is_some_and(|min| effective_latency < min) {
            emit(
                json!({"event":"warning","channel":"latency","host":peer.host,
                "code":"forced_latency_below_minimum","recovered":false,
                "requested_latency_ms":requested_latency,"receiver_latency_min_ms":receiver_min.map(|v|v.as_secs_f64()*1000.0),
                "message":"Forced target is below the receiver's reported minimum; continuing with the requested value. Playback may be rejected or silent."}),
            );
        }
        // A receiver that already ended the session during setup is a plain setup
        // failure, never preemption: there is no media or PTP history to pair the
        // request with yet.
        ensure!(
            !member.conn.lock().unwrap().has_unsolicited(),
            "receiver ended the session during setup"
        );
        Ok(member)
    }
    fn record(&mut self) -> Result<()> {
        let headers = [
            ("Range", "npt=0-".into()),
            (
                "RTP-Info",
                format!(
                    "seq={};rtptime={}",
                    self.media.packetizer.seq, self.media.packetizer.timestamp
                ),
            ),
        ];
        self.conn
            .lock()
            .unwrap()
            .request("RECORD", &self.uri, &headers, &[])?;
        self.ready = true;
        Ok(())
    }
    fn start_feedback(&mut self, now: Instant) -> Result<()> {
        self.media.reset_watchdog(now);
        self.feedback = Some(FeedbackWorker::start(
            self.conn.clone(),
            self.peer.host.to_string(),
            self.health.clone(),
            FeedbackTiming::default(),
        )?);
        Ok(())
    }
    /// Synchronous fixture wrapper around the asynchronous production probe.
    /// Confirmed busy ownership yields; free or unreachable peers are ordinary
    /// retryable transport faults, and healthy media survives auxiliary failures.
    #[cfg(test)]
    fn poll_preemption(
        &mut self,
        cancel: &Cancellation,
        now: Instant,
        emit: &impl Fn(Json),
    ) -> (PreemptionPoll, bool) {
        let mut round = self.prepare_preemption(cancel, now);
        while round.probe.is_none() && self.probe_task.is_some() {
            thread::sleep(Duration::from_millis(1));
            round = self.prepare_preemption(cancel, now);
        }
        self.apply_preemption(round, now, emit, false)
    }

    /// Drain completed probe results or start one bounded background round.
    /// The sender never waits for a TCP connect or a receiver response here.
    fn prepare_preemption(&mut self, cancel: &Cancellation, now: Instant) -> PreemptionRound {
        let healthy = self.media.media_healthy(now, MEDIA_HEALTH_WINDOW);
        let empty = || PreemptionRound {
            media_healthy: healthy,
            signals: Vec::new(),
            probe: None,
        };
        if cancel.is_cancelled() {
            return empty();
        }
        if let Some(task) = &self.probe_task {
            if !task
                .worker
                .as_ref()
                .is_some_and(|worker| worker.is_finished())
            {
                return empty();
            }
            let mut task = self.probe_task.take().unwrap();
            let task_signals = task.signals.clone();
            let mut round =
                task.worker
                    .take()
                    .unwrap()
                    .join()
                    .unwrap_or_else(|_| PreemptionRound {
                        media_healthy: healthy,
                        signals: Vec::new(),
                        probe: None,
                    });
            if round.signals.is_empty() {
                round.signals = task_signals;
            }
            return self.refresh_probe_round(round, now);
        }
        for signal in &self.health.take_preemption_signals() {
            if signal.ends_session()
                || matches!(
                    signal,
                    preemption::Signal::FeedbackLost | preemption::Signal::ClockLost
                )
            {
                self.ownership_check_started.get_or_insert(now);
            }
            if matches!(
                signal,
                preemption::Signal::FeedbackLost | preemption::Signal::ClockLost
            ) {
                self.ownership_uncertain = true;
            }
            self.preemption.observe(*signal, now);
        }
        if !self.preemption.due(now) {
            return empty();
        }
        // Everything observed since the previous probe, including signals that
        // arrived while a confirmation or liveness retry was pending.
        let signals = self.preemption.take_signals();
        let task_signals = signals.clone();
        // A receiver-initiated TEARDOWN is the only control-plane event that can
        // outvote a healthy RTP path. A lost PTP exchange or feedback connection
        // is evidence about an auxiliary channel, not proof of who owns the
        // receiver; the tracker already derives that from media health and the
        // retained TEARDOWN instant (Q32). Folding `ownership_uncertain` into
        // these two inputs made `OursActive` unreachable and turned our own
        // session bit into `BusyElsewhere`, i.e. a manual reconnect.
        let rtp_healthy = self.media.media_healthy(now, MEDIA_HEALTH_WINDOW);
        let ended = self.preemption.session_ended();
        let media_healthy = rtp_healthy && !ended;
        let we_hold_session = !ended && self.preemption.we_hold_session(rtp_healthy, now);
        let host = self.peer.host;
        let port = self.peer.port;
        let stop = Cancellation::default();
        let done = stop.clone();
        let worker = thread::Builder::new()
            .name("airplay-status-probe".into())
            .spawn(move || {
                let Some(liveness) = preemption::receiver_liveness_cancellable(
                    host,
                    port,
                    preemption::LIVENESS_TIMEOUT,
                    &done,
                ) else {
                    return PreemptionRound {
                        media_healthy,
                        signals: Vec::new(),
                        probe: None,
                    };
                };
                let result = if done.is_cancelled() {
                    Err(crate::rtsp::WireError::Cancelled.into())
                } else if matches!(
                    liveness,
                    preemption::ReceiverLiveness::Dead | preemption::ReceiverLiveness::Refused
                ) {
                    Ok(preemption::ProbeReport {
                        outcome: preemption::ProbeOutcome::Gone,
                        status_flags: None,
                        status_flags_state: preemption::StatusFlagsState::NotRead,
                    })
                } else {
                    match preemption::probe_report(
                        SocketAddr::new(host, port),
                        &done,
                        preemption::PROBE_TIMEOUT,
                        we_hold_session,
                    ) {
                        Ok(report) => Ok(preemption::ProbeReport {
                            outcome: preemption::combine(
                                media_healthy,
                                liveness,
                                report.status_flags,
                                we_hold_session,
                            ),
                            status_flags: report.status_flags,
                            status_flags_state: report.status_flags_state,
                        }),
                        Err(_) if media_healthy => Ok(preemption::ProbeReport {
                            outcome: preemption::ProbeOutcome::OursActive,
                            status_flags: None,
                            status_flags_state: preemption::StatusFlagsState::NotRead,
                        }),
                        Err(error) => Err(error),
                    }
                };
                if done.is_cancelled() {
                    return PreemptionRound {
                        media_healthy,
                        signals: Vec::new(),
                        probe: None,
                    };
                }
                PreemptionRound {
                    media_healthy,
                    signals,
                    probe: Some(RoundProbe {
                        liveness,
                        result,
                        we_hold_session,
                    }),
                }
            });
        match worker {
            Ok(worker) => {
                self.probe_task = Some(ProbeTask {
                    stop,
                    worker: Some(worker),
                    signals: task_signals,
                })
            }
            Err(_) => self.preemption.await_liveness(now),
        }
        empty()
    }

    fn timeout_ownership_signals(&self, round: &PreemptionRound) -> Vec<preemption::Signal> {
        let mut signals = round.signals.clone();
        if let Some(task) = &self.probe_task {
            for signal in &task.signals {
                if !signals.contains(signal) {
                    signals.push(*signal);
                }
            }
        }
        for signal in self
            .preemption
            .pending_signals()
            .into_iter()
            .chain(self.health.preemption_signals())
        {
            if !signals.contains(&signal) {
                signals.push(signal);
            }
        }
        signals
    }

    fn refresh_probe_round(&self, mut round: PreemptionRound, now: Instant) -> PreemptionRound {
        let rtp_healthy = self.media.media_healthy(now, MEDIA_HEALTH_WINDOW);
        let ended = self.preemption.session_ended();
        let media_healthy = rtp_healthy && !ended;
        let we_hold_session = !ended && self.preemption.we_hold_session(rtp_healthy, now);
        round.media_healthy = media_healthy;
        if let Some(probe) = round.probe.take() {
            let RoundProbe {
                liveness, result, ..
            } = probe;
            let result = match result {
                Ok(report) => Ok(preemption::ProbeReport {
                    outcome: preemption::combine(
                        media_healthy,
                        liveness,
                        report.status_flags,
                        we_hold_session,
                    ),
                    status_flags: report.status_flags,
                    status_flags_state: report.status_flags_state,
                }),
                Err(_) if media_healthy => Ok(preemption::ProbeReport {
                    outcome: preemption::ProbeOutcome::OursActive,
                    status_flags: None,
                    status_flags_state: preemption::StatusFlagsState::NotRead,
                }),
                Err(error) => Err(error),
            };
            round.probe = Some(RoundProbe {
                liveness,
                result,
                we_hold_session,
            });
        }
        round
    }

    fn apply_held_preemption(
        &mut self,
        round: PreemptionRound,
        now: Instant,
        emit: &impl Fn(Json),
        local_suspected: bool,
    ) -> (PreemptionPoll, bool) {
        // The wait for peers and the gateway can outlast MEDIA_HEALTH_WINDOW.
        // Keep the original receiver evidence, but decide using current media.
        let round = self.refresh_probe_round(round, now);
        self.apply_preemption(round, now, emit, local_suspected)
    }

    /// Phase 2: feed the round through Q42's escalation rule and act on the
    /// verdict. `local_suspected` is Q46's group-wide result (every receiver
    /// failed at once and the gateway reference did not clear them).
    fn apply_preemption(
        &mut self,
        round: PreemptionRound,
        now: Instant,
        emit: &impl Fn(Json),
        local_suspected: bool,
    ) -> (PreemptionPoll, bool) {
        let media_healthy = round.media_healthy;
        if local_suspected {
            // A group-wide local-network episode is not a verdict about this
            // receiver. Keep the media loop alive even when media is unhealthy,
            // and skip the 15 s deadline until the episode ends.
            let (probed, result, we_hold_session) = match &round.probe {
                Some(probe) => {
                    let result = Ok(match &probe.result {
                        Ok(report) => preemption::ProbeReport {
                            outcome: preemption::ProbeOutcome::OursActive,
                            status_flags: report.status_flags,
                            status_flags_state: report.status_flags_state,
                        },
                        Err(_) => preemption::ProbeReport {
                            outcome: preemption::ProbeOutcome::OursActive,
                            status_flags: None,
                            status_flags_state: preemption::StatusFlagsState::NotRead,
                        },
                    });
                    (probe.liveness, result, probe.we_hold_session)
                }
                None => {
                    let rtp_healthy = self.media.media_healthy(now, MEDIA_HEALTH_WINDOW);
                    let ended = self.preemption.session_ended();
                    let we_hold_session =
                        !ended && self.preemption.we_hold_session(rtp_healthy, now);
                    (
                        preemption::ReceiverLiveness::Unknown,
                        Ok(preemption::ProbeReport {
                            outcome: preemption::ProbeOutcome::OursActive,
                            status_flags: None,
                            status_flags_state: preemption::StatusFlagsState::NotRead,
                        }),
                        we_hold_session,
                    )
                }
            };
            self.preemption.clear_pending_confirmation();
            let liveness = self
                .preemption
                .observe_liveness(preemption::LivenessSample::LocalSuspect, now);
            if !round.signals.is_empty() {
                emit(preemption_evidence(
                    self,
                    &round.signals,
                    media_healthy,
                    probed,
                    Some(liveness.verdict),
                    true,
                ));
            }
            if liveness.log_changed {
                emit(preemption_probe(
                    self,
                    &result,
                    we_hold_session,
                    media_healthy,
                    ProbeLiveness {
                        probed,
                        verdict: liveness.verdict,
                        failures: self.preemption.liveness_failures(),
                        local_suspected: true,
                    },
                ));
            }
            self.ownership_uncertain = true;
            self.preemption.await_liveness(now);
            return (PreemptionPoll::Waiting, media_healthy);
        }
        if let Some(at) = self.ownership_check_started {
            let elapsed = now.saturating_duration_since(at);
            if elapsed >= OWNERSHIP_CHECK_TIMEOUT {
                emit(ownership_timeout_warning(
                    self,
                    &round,
                    media_healthy,
                    elapsed,
                    now,
                ));
                self.preempted = true;
                self.preemption.suspend();
                return (
                    PreemptionPoll::Yield(preemption::ownership_unconfirmed_for(
                        self.peer.host,
                        "ownership_timeout",
                    )),
                    media_healthy,
                );
            }
        }
        let Some(probe) = round.probe else {
            // No probe finished this tick. Signals stay with the tracker and
            // are logged with the next probe's evidence line.
            let investigating = (self.ownership_uncertain || self.preemption.session_ended())
                && (self.probe_task.is_some() || self.preemption.scheduled().is_some());
            return (
                if investigating {
                    PreemptionPoll::Waiting
                } else {
                    PreemptionPoll::None
                },
                media_healthy,
            );
        };
        let sample = preemption::LivenessSample::Probe(probe.liveness);
        let liveness = self.preemption.observe_liveness(sample, now);
        let result = settle_liveness(
            media_healthy,
            probe.liveness,
            liveness.verdict,
            probe.result,
            probe.we_hold_session,
        );
        if !round.signals.is_empty() {
            emit(preemption_evidence(
                self,
                &round.signals,
                media_healthy,
                probe.liveness,
                Some(liveness.verdict),
                local_suspected,
            ));
        }
        let note = self.preemption.note_result(&result, now);
        if note.log_changed || liveness.log_changed {
            emit(preemption_probe(
                self,
                &result,
                probe.we_hold_session,
                media_healthy,
                ProbeLiveness {
                    probed: probe.liveness,
                    verdict: liveness.verdict,
                    failures: self.preemption.liveness_failures(),
                    local_suspected,
                },
            ));
        }
        if let Some((first, second)) = note.disagreement {
            emit(preemption_probe_disagreement(self, first, second));
            self.preempted = true;
            self.preemption.suspend();
            return (
                PreemptionPoll::Yield(ownership_unconfirmed(self.peer.host)),
                media_healthy,
            );
        }
        match note.action {
            preemption::ProbeAction::Confirm => (PreemptionPoll::Waiting, media_healthy),
            preemption::ProbeAction::Requeue => {
                self.preempted = true;
                if let Ok(mut connection) = self.conn.try_lock() {
                    connection.poison();
                }
                self.preemption.suspend();
                (
                    PreemptionPoll::Yield(
                        if self.preemption.session_ended()
                            && result
                                .as_ref()
                                .is_ok_and(|r| r.outcome == preemption::ProbeOutcome::BusyElsewhere)
                        {
                            preemption_fault(self)
                        } else {
                            ownership_unconfirmed(self.peer.host)
                        },
                    ),
                    media_healthy,
                )
            }
            preemption::ProbeAction::FallThrough => {
                // Only the sender drains signals, and never while a probe is in flight.
                // A new loss belongs to the next round. Preserve the original deadline.
                if !self.health.try_clear_ownership_uncertain() {
                    self.ownership_uncertain = true;
                    return (PreemptionPoll::Waiting, media_healthy);
                }
                if liveness.verdict == preemption::Verdict::Unknown {
                    self.preemption.await_liveness(now);
                }
                // `OursActive`: the receiver is still serving this session, so
                // the clock/feedback symptom was not a takeover. Clear the
                // cleanup guard (an ordinary stop may send TEARDOWN again) and
                // the 15 s deadline so the clock-fault path can recover.
                self.ownership_uncertain = false;
                self.ownership_check_started = None;
                (PreemptionPoll::None, media_healthy)
            }
            preemption::ProbeAction::Reclaim => {
                self.preempted = true;
                if let Ok(mut connection) = self.conn.try_lock() {
                    connection.poison();
                }
                self.preemption.suspend();
                // Only confirmed Free permits a new association. A timeout, an
                // unreachable peer or missing flags cannot authorize a takeover.
                (
                    PreemptionPoll::Yield(
                        if result
                            .as_ref()
                            .is_ok_and(|r| r.outcome == preemption::ProbeOutcome::Free)
                        {
                            Fault::new(
                                self.peer.host,
                                "feedback",
                                "peer_closed",
                                true,
                                "Receiver ended the current session; reconnect explicitly or use the configured transport retry",
                            )
                        } else {
                            ownership_unconfirmed(self.peer.host)
                        },
                    ),
                    media_healthy,
                )
            }
        }
    }
    fn poll_event_rebuild(&mut self, now: Instant, emit: &impl Fn(Json)) {
        let mut degraded = self.health.degraded_channel("events").is_some();
        self.event_rebuild.observe(now, degraded);
        if let Some(task) = &self.event_task {
            if !task
                .worker
                .as_ref()
                .is_some_and(|worker| worker.is_finished())
            {
                return;
            }
            let mut task = self.event_task.take().unwrap();
            match task.worker.take().unwrap().join() {
                Ok(Ok(worker)) if self.health.degraded_channel("events").is_none() => {
                    self.events = Some(worker);
                    self.event_rebuild.rebuilt(now, true);
                    emit(
                        json!({"event":"warning","host":self.peer.host,"channel":"events","code":"event_channel_rebuilt","recovered":true,"message":"Event channel reopened"}),
                    );
                }
                Ok(Ok(worker)) => {
                    drop(worker);
                    self.event_rebuild.failed();
                    emit(
                        json!({"event":"warning","host":self.peer.host,"channel":"events","code":"event_channel_rebuild_failed","recovered":false,"message":"Event channel could not be reopened"}),
                    );
                }
                _ => {
                    self.event_rebuild.failed();
                    emit(
                        json!({"event":"warning","host":self.peer.host,"channel":"events","code":"event_channel_rebuild_failed","recovered":false,"message":"Event channel could not be reopened"}),
                    );
                }
            }
            degraded = self.health.degraded_channel("events").is_some();
        }
        if !self.event_rebuild.due(now, degraded) {
            return;
        }
        let Some(addr) = self.event_addr else {
            return;
        };
        self.event_rebuild.start_attempt(now);
        let key = zeroize::Zeroizing::new(self.event_key.clone());
        let health = self.health.clone();
        let old = self.events.take();
        let stop = Cancellation::default();
        let done = stop.clone();
        match thread::Builder::new()
            .name("airplay-event-rebuild".into())
            .spawn(move || {
                drop(old);
                done.check()?;
                EventWorker::connect_with_stop(addr, &key, health, done)
            }) {
            Ok(worker) => {
                self.event_task = Some(EventTask {
                    stop,
                    worker: Some(worker),
                });
            }
            Err(_) => {
                self.event_rebuild.failed();
                emit(
                    json!({"event":"warning","host":self.peer.host,"channel":"events","code":"event_channel_rebuild_failed","recovered":false,"message":"Event channel could not be reopened"}),
                );
            }
        }
    }

    fn metrics(&self, ptp: Option<&PtpMaster>) -> Json {
        let clock = ptp.and_then(|timer| {
            timer
                .snapshots()
                .into_iter()
                .find(|snapshot| snapshot.host == self.peer.host)
        });
        json!({"id":if self.peer.receiver_id.is_empty() {self.peer.host.to_string()} else {self.peer.receiver_id.clone()}, "host":self.peer.host, "ip":self.peer.host, "active":!self.closed, "codec":self.compat.codec_name(),"transport":self.compat.transport(),"timing":self.compat.timing_name(),"clock_role":self.compat.clock_role(),"channel":self.peer.profile.channel,"sync_offset_ms":self.peer.profile.sync_offset_ms,"qualification":"experimental","media":self.media.metrics(), "health":self.health.snapshot(), "ptp_offset_ns":clock.as_ref().and_then(|s| s.offset_ns), "ptp_offset_count":clock.as_ref().map(|s| s.exchanges), "ptp_required":self.compat.uses_ptp(), "ptp_ready":clock.as_ref().is_some_and(|s| s.ready), "ptp_phase":clock.as_ref().map(|s| s.phase), "ptp_offset_source":clock.as_ref().and_then(|s| s.offset_source), "ptp_round_trip_us":clock.as_ref().and_then(|s| s.round_trip_ns).map(|ns| ns / 1000.0), "ptp_jitter_us":clock.as_ref().and_then(|s| s.jitter_ns).map(|ns| ns / 1000.0), "ptp_last_exchange_age_ms":clock.as_ref().and_then(|s| s.last_exchange_age_ms).map(|age| age as u64), "ptp_exchange_timeout_ms":clock.as_ref().map(|s| s.exchange_timeout_ms as u64)})
    }
    fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.probe_task.take();
        self.event_task.take();
        self.feedback.take();
        self.events.take();
        // A receiver that took the session over must not receive a TEARDOWN from
        // the session it just displaced; the takeover already ended it.
        if self.session_started && !self.preempted && !self.ownership_loss_pending() {
            if let Some(mut connection) = lock_connection_bounded(&self.conn, WORKER_JOIN_BUDGET) {
                let _ = connection.finish_session(&self.uri);
            }
        }
        self.ready = false;
    }

    fn ownership_loss_pending(&self) -> bool {
        // Avoid the control lock while a worker is waiting for a response.
        self.ownership_uncertain
            || self.receiver_ended.load(Ordering::Acquire)
            || self.health.ownership_uncertain()
    }

    /// Give a recovered episode a fresh 15 s ownership deadline instead of
    /// immediately timing out against a timestamp from before the suppression.
    fn reset_ownership_check_deadline(&mut self, now: Instant) {
        if self.ownership_check_started.is_some() {
            self.ownership_check_started = Some(now);
        }
    }
}
impl Drop for Member {
    fn drop(&mut self) {
        self.close();
    }
}

fn lock_connection_bounded<'a>(
    connection: &'a std::sync::Mutex<Connection>,
    budget: Duration,
) -> Option<std::sync::MutexGuard<'a, Connection>> {
    let deadline = Instant::now() + budget;
    loop {
        match connection.try_lock() {
            Ok(guard) => return Some(guard),
            Err(std::sync::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return None;
                }
                thread::sleep(Duration::from_millis(2));
            }
            Err(std::sync::TryLockError::Poisoned(_)) => return None,
        }
    }
}
fn sleep_unless_cancelled(cancel: &Cancellation, wait: Duration) -> Result<()> {
    let deadline = Instant::now() + wait;
    loop {
        cancel.check()?;
        let now = Instant::now();
        if now >= deadline {
            return Ok(());
        }
        thread::sleep((deadline - now).min(Duration::from_millis(10)));
    }
}

/// Probe one member's `/info`, retrying a transient connection failure exactly
/// like the old single-phase connect did.
fn probe_member(peer: &Peer, cancel: &Cancellation, emit: &dyn Fn(Json)) -> Result<MemberProbe> {
    let mut attempt = 0;
    loop {
        match MemberProbe::connect(peer, cancel.clone(), emit) {
            Ok(probe) => return Ok(probe),
            Err(error) if attempt < MEMBER_SETUP_RETRIES && !cancel.is_cancelled() => {
                attempt += 1;
                emit(json!({
                    "event": "warning",
                    "host": peer.host.to_string(),
                    "channel": "setup",
                    "code": "member_setup_retry",
                    "recovered": false,
                    "message": error.to_string(),
                }));
                if let Err(stop) = sleep_unless_cancelled(cancel, MEMBER_SETUP_RETRY_DELAY) {
                    return Err(Fault::from_setup_error(peer.host, &stop).into());
                }
            }
            Err(error) => return Err(setup_failure(peer, cancel, &error).into()),
        }
    }
}
fn setup_failure(peer: &Peer, cancel: &Cancellation, error: &anyhow::Error) -> Fault {
    if !cancel.is_cancelled() {
        return Fault::from_setup_error(peer.host, error);
    }
    let cancelled: anyhow::Error = crate::rtsp::WireError::Cancelled.into();
    Fault::from_setup_error(peer.host, &cancelled)
}

/// The member a group-level fault should name.
///
/// A refused group has no single failing receiver. Pointing at the first member
/// whose AirPlay 2 evidence differs from the group's first member gives
/// diagnostics the concrete device that disagrees, deterministically.
fn mixed_group_host(peers: &[Peer], fingerprints: &[crate::profile::CompatFingerprint]) -> String {
    let Some(reference) = fingerprints
        .first()
        .map(crate::profile::CompatFingerprint::airplay2)
    else {
        return String::new();
    };
    let index = fingerprints
        .iter()
        .position(|fingerprint| fingerprint.airplay2() != reference)
        .unwrap_or(0);
    peers
        .get(index)
        .map(|peer| peer.host.to_string())
        .unwrap_or_default()
}

/// The internal diagnostic for one group setup, never a user-facing warning.
///
/// Q33: the reference implementation has one timing plan per group and asserts
/// `snapshot.Timing == plan.Timing` at runtime, so a group that runs two clock
/// domains is a planning bug, not a runtime risk the user can act on. The old
/// `group_timing_divergence` warning therefore becomes a stderr log line: the
/// desktop's `warning` channel never sees it, but the evidence summary (every
/// member, its AirPlay 2 evidence, its solo answer and its explicit request)
/// survives in the engine log and in diagnostic exports.
///
/// It reports when a member's solo answer differs from the group plan or when
/// an explicit per-member request is overridden. Both are expected inputs to
/// the one-plan design. AirPlay 2 evidence is homogeneous by construction --
/// `TimingPlan::select` refuses a mixed group before this point (Q39) -- so the
/// line never explains a whole-group downgrade.
fn group_timing_diagnostic(
    peers: &[Peer],
    fingerprints: &[crate::profile::CompatFingerprint],
    plan: crate::profile::TimingPlan,
) -> Option<String> {
    use crate::profile::Timing;
    if !plan.is_group() || peers.len() != fingerprints.len() {
        return None;
    }
    let evidence: Vec<_> = fingerprints
        .iter()
        .map(crate::profile::CompatFingerprint::timing_evidence)
        .collect();
    debug_assert!(
        evidence
            .windows(2)
            .all(|pair| pair[0].airplay2 == pair[1].airplay2),
        "mixed groups are refused before the plan exists"
    );
    let solos: Vec<_> = evidence
        .iter()
        .map(|evidence| evidence.solo_timing())
        .collect();
    let solo_answers_disagree = solos.windows(2).any(|pair| pair[0] != pair[1]);
    let settings_forced = peers.iter().any(|peer| match peer.profile.timing {
        Timing::Ntp => plan.timing() != Timing::Ntp,
        Timing::Ptp => plan.timing() != Timing::Ptp,
        _ => false,
    });
    if !solo_answers_disagree && !settings_forced {
        return None;
    }
    let label = |peer: &Peer| {
        if peer.receiver_id.is_empty() {
            peer.host.to_string()
        } else {
            peer.receiver_id.clone()
        }
    };
    let described: Vec<_> = peers
        .iter()
        .zip(&evidence)
        .zip(&solos)
        .map(|((peer, evidence), solo)| {
            let requested = match peer.profile.timing {
                Timing::Ntp => ", requested ntp",
                Timing::Ptp => ", requested ptp",
                _ => "",
            };
            format!(
                "{}{} ({}, {}{})",
                label(peer),
                if peer.profile.follow_receiver_clock {
                    " [follow]"
                } else {
                    ""
                },
                if evidence.airplay2 == Some(true) {
                    "airplay2"
                } else {
                    "no airplay2"
                },
                if *solo == Timing::Ptp { "ptp" } else { "ntp" },
                requested,
            )
        })
        .collect();
    Some(format!(
        "group_timing_plan: {}; one {} clock domain for the group",
        described.join(", "),
        if plan.timing() == Timing::Ptp {
            "PTP"
        } else {
            "NTP"
        },
    ))
}

fn load_quiet_wav(options: &ProbeOptions) -> Result<Vec<i16>> {
    let rate = options.sample_rate;
    let mut reader = hound::WavReader::open(&options.wav_path).context("open probe WAV")?;
    let spec = reader.spec();
    ensure!(
        spec.channels == 2
            && spec.sample_rate == rate
            && spec.bits_per_sample == 16
            && spec.sample_format == hound::SampleFormat::Int,
        "probe WAV must be S16 stereo {rate} Hz"
    );
    ensure!(
        u64::from(reader.len()) <= rate as u64 * 2 * 5,
        "probe WAV exceeds five seconds"
    );
    let samples = reader
        .samples::<i16>()
        .collect::<std::result::Result<Vec<_>, _>>()?;
    ensure!(
        !samples.is_empty() && samples.iter().all(|s| (*s as i32).abs() <= 1639),
        "probe WAV must have peak amplitude <= 0.05"
    );
    Ok(samples
        .into_iter()
        .map(|s| (s as f32 * options.gain).round() as i16)
        .collect())
}

pub fn probe(
    options: ProbeOptions,
    cancel: Cancellation,
    gain: std::sync::Arc<std::sync::atomic::AtomicU32>,
    emit: impl Fn(Json),
) -> Result<()> {
    probe_with_volume(
        options,
        cancel,
        gain,
        crate::volume::Control::default(),
        emit,
    )
}

pub fn probe_with_volume(
    options: ProbeOptions,
    cancel: Cancellation,
    gain: std::sync::Arc<std::sync::atomic::AtomicU32>,
    volume: crate::volume::Control,
    emit: impl Fn(Json),
) -> Result<()> {
    let equalizer = crate::equalizer::Control::new(options.equalizer, options.sample_rate)?;
    probe_with_controls(options, cancel, gain, volume, equalizer, emit)
}

pub fn probe_with_controls(
    options: ProbeOptions,
    cancel: Cancellation,
    gain: std::sync::Arc<std::sync::atomic::AtomicU32>,
    volume: crate::volume::Control,
    equalizer: crate::equalizer::Control,
    emit: impl Fn(Json),
) -> Result<()> {
    let standby = crate::standby::Control::new(options.standby);
    probe_with_all_controls(options, cancel, gain, volume, equalizer, standby, emit)
}

pub fn probe_with_all_controls(
    options: ProbeOptions,
    cancel: Cancellation,
    gain: std::sync::Arc<std::sync::atomic::AtomicU32>,
    volume: crate::volume::Control,
    equalizer: crate::equalizer::Control,
    standby: crate::standby::Control,
    emit: impl Fn(Json),
) -> Result<()> {
    if options.duration_ms == 0 {
        options.validate_start()?;
        run_live(options, cancel, gain, volume, equalizer, standby, emit)
    } else {
        run_session(
            options,
            cancel,
            gain,
            volume,
            equalizer,
            emit,
            (Clock::new(), None),
        )
    }
}

// Finite qualification can inject a local clock in the transport simulation.
#[allow(clippy::too_many_arguments)]
fn run_session(
    options: ProbeOptions,
    cancel: Cancellation,
    gain: std::sync::Arc<std::sync::atomic::AtomicU32>,
    volume: crate::volume::Control,
    equalizer: crate::equalizer::Control,
    emit: impl Fn(Json),
    clocks: (Clock, Option<PtpMaster>),
) -> Result<()> {
    options.validate()?;
    let standby = crate::standby::Control::new(options.standby);
    // A finite qualification is a single fresh timeline: the baseline of its
    // own row, not a reset (`reset_before` is `None`).
    run_stream(
        &options, &cancel, &gain, volume, equalizer, None, &standby, None, &emit, clocks,
    )?;
    emit(json!({"event":"stopped","cancelled":cancel.is_cancelled()}));
    Ok(())
}

#[derive(Debug)]
enum StreamEnd {
    Finished,
    Silence(u64),
    SourceEnded,
}

/// A capture source that ended is reopened with a brand-new timeline. This is
/// deliberately not `start`: the reference implementation's `start` means
/// "session start", which AirFlash never counts because the first timeline of a
/// row is its baseline (Q43 §四). `source_restart` keeps the two meanings apart.
fn source_restart_reason() -> TimelineResetReason {
    TimelineResetReason::SourceRestart
}

fn run_live(
    mut options: ProbeOptions,
    cancel: Cancellation,
    gain: std::sync::Arc<std::sync::atomic::AtomicU32>,
    volume: crate::volume::Control,
    equalizer: crate::equalizer::Control,
    standby: crate::standby::Control,
    emit: impl Fn(Json),
) -> Result<()> {
    if options.source == "application" {
        ensure!(
            crate::applications::supported(),
            "Application capture requires Windows build 20348 or later. Use a virtual audio endpoint on this Windows version."
        );
    }
    let mut source = if options.source == "loopback" {
        Some(crate::live::Loopback::start(
            options.capture_endpoint.clone(),
            options.sample_rate,
            equalizer.clone(),
            options.bit_exact,
        )?)
    } else {
        None
    };
    let mut paused = None;
    let mut reason = "";
    let mut hint = options
        .capture_process_id
        .zip(options.capture_process_started_at);
    let mut next_metrics = Instant::now();
    // Q40: why the *next* attempt builds a fresh timeline. `None` for the first
    // attempt — that schedule is the baseline of the row, so a normal stop stays
    // all-zero. Every resumed attempt must name its cause here.
    let mut reset_before: Option<TimelineResetReason> = None;
    while !cancel.is_cancelled() {
        if let Some(live) = &source {
            emit_capture_warnings(live, &emit);
        }
        if source.as_ref().is_some_and(crate::live::Loopback::ended) {
            source = None;
            paused = None;
            // The capture source ended outside a transport end; the next loop
            // reopens it and starts playback again. That is a source restart, not
            // a session start and not a reconnect after a fault (Q43 §四).
            reset_before = Some(source_restart_reason());
        }
        if source.is_none() && options.source == "loopback" {
            // The capture thread repairs an endpoint in place. Reaching this
            // branch means its rebind budget was exhausted, so reopen the
            // requested (or current default) endpoint and try again.
            source = Some(crate::live::Loopback::start(
                options.capture_endpoint.clone(),
                options.sample_rate,
                equalizer.clone(),
                options.bit_exact,
            )?);
            paused = None;
            reason = "";
        }
        if source.is_none() {
            let path = options
                .capture_application_path
                .as_deref()
                .unwrap_or_default();
            let candidates = crate::applications::matching(path)?;
            let plan = crate::applications::bind_plan(
                path,
                &candidates,
                hint,
                crate::applications::MAX_CAPTURE_INSTANCES,
            );
            if let Some(application) = plan.first().cloned() {
                let pinned = hint.is_some_and(|(pid, started_at)| {
                    application.process_id == pid && application.started_at == started_at
                });
                match crate::live::Loopback::start_application(
                    application.clone(),
                    pinned,
                    options.sample_rate,
                    equalizer.clone(),
                    options.bit_exact,
                ) {
                    Ok(capture) => source = Some(capture),
                    Err(_) if crate::applications::Process::verify(&application).is_err() => {
                        hint = None;
                        continue;
                    }
                    Err(error) => return Err(error),
                }
                hint = None;
                paused = None;
                reason = "";
            } else {
                let current = if candidates.is_empty() {
                    "application_unavailable"
                } else {
                    "application_ambiguous"
                };
                if current != reason {
                    emit(json!({"event":"standby","reason":current}));
                    options.intent = StartIntent::Automatic;
                    reason = current;
                }
                if Instant::now() >= next_metrics {
                    emit(
                        json!({"event":"capture_metrics","metrics":crate::live::Metrics::default()}),
                    );
                    next_metrics = Instant::now() + Duration::from_secs(1);
                }
                for _ in 0..20 {
                    if cancel.is_cancelled() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                continue;
            }
        }
        let live = source.as_ref().unwrap();
        live.ready()?; // Endpoint failures remain errors even while transport is released.
        if let Some(at) = paused {
            if !standby.should_resume(live.last_audio(), at) {
                live.discard_stale();
                if Instant::now() >= next_metrics {
                    emit(
                        json!({"event":"capture_metrics","metrics":live.capture_metrics_report()}),
                    );
                    next_metrics = Instant::now() + Duration::from_secs(1);
                }
                thread::sleep(Duration::from_millis(20));
                continue;
            }
        }
        // A resumed transport needs a fresh sample from the desktop media session.
        options.sound_glow.forget_player_artwork();
        emit(json!({"event":"resuming"}));
        live.discard_stale();
        // A preemption yield (`preempted`, `ownership_unconfirmed`,
        // `peer_closed`) ends the live run like any other fault: the engine
        // never reclaims a receiver in-session, the host decides whether to
        // start again (receiver_ownership_guard).
        let ended = run_stream(
            &options,
            &cancel,
            &gain,
            volume.clone(),
            equalizer.clone(),
            Some(live),
            &standby,
            reset_before,
            &emit,
            (Clock::new(), None),
        )?;
        // Every subsequent attempt is automatic, including a capture-source
        // restart and waking after we released the receiver for silence.
        options.intent = StartIntent::Automatic;
        match ended {
            StreamEnd::Finished => break,
            StreamEnd::SourceEnded => {
                reset_adaptive_target(&mut options);
                source = None;
                paused = None;
                // A new capture source starts a new playback timeline, but the
                // session itself did not start: its own bucket, never `start`.
                reset_before = Some(source_restart_reason());
            }
            StreamEnd::Silence(at) => {
                reset_adaptive_target(&mut options);
                paused = Some(at);
                emit(json!({"event":"standby","reason":"silence"}));
                // Standby released the receiver, so resuming rebuilds the whole
                // timeline: this is exactly the `silence_resume` bucket and must
                // stay distinguishable from a transport failure.
                reset_before = Some(TimelineResetReason::SilenceResume);
            }
        }
    }
    emit(json!({"event":"stopped","cancelled":cancel.is_cancelled()}));
    Ok(())
}

fn reset_adaptive_target(options: &mut ProbeOptions) {
    if options.adaptive_latency
        && let Some(initial) = options.adaptive_initial_latency_ms
    {
        options.latency_ms = initial;
        for peer in &mut options.peers {
            peer.profile.latency_ms = Some(initial);
        }
    }
}

fn begin_clock_ownership_check(
    timer: &PtpMaster,
    members: &[Member],
    host: IpAddr,
    now: Instant,
    emit: &impl Fn(Json),
) -> (String, Instant) {
    let hosts: Vec<_> = members
        .iter()
        .filter(|member| member.compat.uses_ptp())
        .map(|member| member.peer.host)
        .collect();
    emit(clock_status(timer, &hosts, "lost"));
    let host = host.to_string();
    emit(clock_warning(&host));
    for member in members {
        member
            .health
            .preemption_signal(preemption::Signal::ClockLost);
    }
    (host, now)
}

fn ownership_unconfirmed(host: impl ToString) -> Fault {
    Fault::new(
        host,
        "preemption",
        "ownership_unconfirmed",
        false,
        "Receiver session ownership could not be confirmed; automatic recovery paused until manual reconnect",
    )
}

fn probe_block_reason(report: &Result<preemption::ProbeReport>) -> &'static str {
    match report {
        Ok(report) => match report.outcome {
            preemption::ProbeOutcome::Free => "free",
            preemption::ProbeOutcome::BusyElsewhere => "busy_elsewhere",
            preemption::ProbeOutcome::OursActive => "ours_active",
            preemption::ProbeOutcome::Gone => "gone",
            preemption::ProbeOutcome::Unknown => match report.status_flags_state {
                preemption::StatusFlagsState::Missing => "status_flags_missing",
                preemption::StatusFlagsState::Invalid => "status_flags_invalid",
                preemption::StatusFlagsState::NotRead | preemption::StatusFlagsState::Present => {
                    "status_flags_unreadable"
                }
            },
        },
        Err(_) => "probe_failed",
    }
}
/// Read-only preflight shared by transport retries and native standby resumes.
/// No authentication, SETUP or RECORD may precede both complete free rounds.
fn require_free_receivers(
    peers: &[Peer],
    cancel: &Cancellation,
    emit: &impl Fn(Json),
) -> Result<()> {
    for round in 0..2 {
        cancel.check()?;
        let reports = thread::scope(|scope| {
            let jobs: Vec<_> = peers
                .iter()
                .map(|peer| {
                    scope.spawn(move || {
                        preemption::probe_report(
                            SocketAddr::new(peer.host, peer.port),
                            cancel,
                            preemption::PROBE_TIMEOUT,
                            false,
                        )
                    })
                })
                .collect();
            jobs.into_iter()
                .map(|job| {
                    job.join()
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("ownership probe panicked")))
                })
                .collect::<Vec<_>>()
        });
        cancel.check()?;
        // A free member cannot authorize a group start on its own. Keep its
        // evidence distinct from the decision across all members.
        let allowed = round == 1
            && reports.iter().all(|report| {
                report
                    .as_ref()
                    .is_ok_and(|r| r.outcome == preemption::ProbeOutcome::Free)
            });
        let mut blocked: Option<(IpAddr, &'static str)> = None;
        for (peer, report) in peers.iter().zip(reports) {
            let free = report
                .as_ref()
                .is_ok_and(|r| r.outcome == preemption::ProbeOutcome::Free);
            let reason = probe_block_reason(&report);
            let (outcome, status_flags, status_flags_state, status_flags_present, probe_error) =
                match &report {
                    Ok(report) => (
                        json!(report.outcome.name()),
                        json!(report.status_flags),
                        json!(report.status_flags_state.name()),
                        json!(report.status_flags.is_some()),
                        Json::Null,
                    ),
                    Err(error) => (
                        json!("error"),
                        Json::Null,
                        json!("not_read"),
                        json!(false),
                        json!(format!("{error:#}")),
                    ),
                };
            emit(json!({
                "event":"warning","channel":"preemption","code":"automatic_start_probe",
                "host":peer.host,"round":round + 1,
                "status_flags":status_flags,
                "status_flags_state":status_flags_state,
                "status_flags_present":status_flags_present,
                "outcome":outcome,
                "probe_error":probe_error,
                "reason":if free { Json::Null } else { json!(reason) },
                "automatic_recovery_allowed":allowed,"recovered":free,
                "message":match &report {
                    Ok(r) => format!("Automatic start ownership check: {} ({})", r.outcome.name(), r.status_flags_state.name()),
                    Err(e) => format!("Automatic start ownership check failed: {e:#}"),
                }
            }));
            if !free && blocked.is_none() {
                blocked = Some((peer.host, reason));
            }
        }
        if let Some((host, reason)) = blocked {
            return Err(preemption::ownership_unconfirmed_for(host, reason).into());
        }
        if round == 0 {
            let until = Instant::now() + preemption::CONFIRM_DELAY;
            while Instant::now() < until {
                cancel.check()?;
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_stream(
    options: &ProbeOptions,
    cancel: &Cancellation,
    gain: &std::sync::Arc<std::sync::atomic::AtomicU32>,
    volume: crate::volume::Control,
    equalizer: crate::equalizer::Control,
    provided: Option<&crate::live::Loopback>,
    standby: &crate::standby::Control,
    reset_before: Option<TimelineResetReason>,
    emit: &impl Fn(Json),
    clocks: (Clock, Option<PtpMaster>),
) -> Result<StreamEnd> {
    if options.duration_ms == 0 {
        options.validate_start()?;
    } else {
        options.validate()?;
    }
    let samples = if options.source == "wav" {
        load_quiet_wav(options)?
    } else {
        Vec::new()
    };
    #[cfg(windows)]
    let microphone = options
        .record_mic_path
        .clone()
        .map(crate::wasapi::Microphone::start)
        .transpose()?;
    #[cfg(windows)]
    let _priority = crate::wasapi::Mmcss::new();
    #[cfg(windows)]
    emit(
        json!({"event":"scheduler_status","registered":_priority.registered(),"priority_set":_priority.priority_set()}),
    );
    let (clock, mut ptp) = clocks;
    let peers: Vec<_> = options.peers.iter().map(|p| p.host).collect();
    let ntp = NtpServer::start(peers.clone(), clock.clone())?;
    let initial_rtp = rand::random::<u32>();
    let mut members = Vec::new();
    // Phase one: characterize every member before any SETUP. The group timing
    // decision needs every fingerprint, and no receiver may be configured before
    // that one decision exists.
    let mut probes = Vec::new();
    if options.intent == StartIntent::Automatic {
        require_free_receivers(&options.peers, cancel, emit)?;
    }
    for peer in &options.peers {
        cancel.check()?;
        probes.push(probe_member(peer, cancel, &emit)?);
    }
    let fingerprints: Vec<_> = probes
        .iter()
        .map(|probe| probe.fingerprint.clone())
        .collect();
    let codec = options.profile_codec();
    let evidence: Vec<_> = fingerprints
        .iter()
        .map(crate::profile::CompatFingerprint::timing_evidence)
        .collect();
    // One topology decision for the whole group. `select_timing` already
    // implements every branch of WAC's `CreateTopologyPlan`; per-member
    // settings are folded in by `negotiate_planned`, never by changing the
    // plan here.
    //
    // Q39: a group whose members disagree on AirPlay 2 evidence is refused
    // here, after the `/info` probes and before any SETUP. WAC never creates
    // such a group (UI selection, member table and backend each refuse it), so
    // silently downgrading the AirPlay 2 members to NTP would ship the exact
    // "half an AirPlay 2 session" failure it refuses to ship.
    let plan = match crate::profile::TimingPlan::select(&evidence, codec) {
        Ok(plan) => plan,
        Err(mixed) => {
            return Err(Fault::new(
                mixed_group_host(&options.peers, &fingerprints),
                "setup",
                crate::profile::MixedTimingGroup::CODE,
                false,
                mixed,
            )
            .into());
        }
    };
    // Q33: a group has exactly one plan, so differences between a member's solo
    // answer and the group plan are expected inputs, not a runtime risk. Keep
    // the evidence summary as an internal debug log; it must never reach the
    // desktop's user-facing `warning` channel.
    if let Some(diagnostic) = group_timing_diagnostic(&options.peers, &fingerprints, plan) {
        eprintln!("{diagnostic}");
    }
    // Phase two: every member negotiates under the same timing decision.
    for (index, probe) in probes.into_iter().enumerate() {
        let peer = &options.peers[index];
        // A group joins as one unit: if a member cannot be brought up after one
        // retry, the members already built are dropped (their Drop sends TEARDOWN),
        // so the receiver never sees a half-configured stereo pair.
        let mut probe = Some(probe);
        let mut attempt = 0;
        let member = loop {
            let current = match probe.take() {
                Some(current) => current,
                None => probe_member(peer, cancel, &emit)?,
            };
            match Member::connect(
                current,
                plan,
                options,
                &mut ptp,
                &clock,
                ntp.port,
                initial_rtp,
                cancel,
                &emit,
            ) {
                Ok(member) => break member,
                Err(error) if attempt < MEMBER_SETUP_RETRIES && !cancel.is_cancelled() => {
                    attempt += 1;
                    emit(json!({
                        "event": "warning",
                        "host": peer.host.to_string(),
                        "channel": "setup",
                        "code": "member_setup_retry",
                        "recovered": false,
                        "message": error.to_string(),
                    }));
                    if let Err(stop) = sleep_unless_cancelled(cancel, MEMBER_SETUP_RETRY_DELAY) {
                        return Err(Fault::from_setup_error(peer.host, &stop).into());
                    }
                }
                Err(error) => return Err(setup_failure(peer, cancel, &error).into()),
            }
        };
        members.push(member);
    }
    if options.handshake_only {
        emit(
            json!({"event":"handshake_complete","members":members.len(),"audio_sent":false,"qualified":false}),
        );
        return Ok(StreamEnd::Finished);
    }
    let timing_peers: Vec<_> = members
        .iter()
        .filter(|member| member.compat.uses_ptp())
        .map(|member| member.peer.host)
        .collect();
    if let Some(timer) = &ptp {
        let started = Instant::now();
        let mut next_status = started;
        while members
            .iter()
            .any(|m| m.compat.uses_ptp() && !timer.ready(m.peer.host))
        {
            cancel.check()?;
            let now = Instant::now();
            let timeout = timing_peers
                .iter()
                .map(|host| timer.startup_timeout(*host))
                .max()
                .unwrap_or(Duration::from_secs(8));
            if now >= next_status || now.duration_since(started) >= timeout {
                emit(clock_status(timer, &timing_peers, "starting"));
                next_status = now + Duration::from_millis(500);
            }
            if now.duration_since(started) >= timeout {
                let failed: Vec<_> = timer
                    .snapshots()
                    .into_iter()
                    .filter(|peer| timing_peers.contains(&peer.host) && !peer.ready)
                    .collect();
                if failed.is_empty() {
                    break; // The worker completed the exchange at the deadline.
                }
                let details = failed
                    .iter()
                    .map(|peer| format!("{} ({})", peer.host, peer.phase))
                    .collect::<Vec<_>>()
                    .join(", ");
                let hint = if failed.iter().any(|peer| peer.phase == "no_rx") {
                    " Check UDP 319/320 access for airflash-engine.exe on this network."
                } else {
                    ""
                };
                return Err(Fault::new(
                    failed
                        .first()
                        .map(|peer| peer.host.to_string())
                        .unwrap_or_default(),
                    "clock",
                    "clock_not_ready",
                    true,
                    format!("PTP exchange did not become ready: {details}.{hint}"),
                )
                .into());
            }
            thread::sleep(Duration::from_millis(10));
        }
        emit(clock_status(timer, &timing_peers, "ready"));
    }
    let clock_id = ptp.as_ref().map(|p| p.clock_id);
    let rate = options.sample_rate;
    let owned_live = if provided.is_none() && options.source == "loopback" {
        Some(crate::live::Loopback::start(
            options.capture_endpoint.clone(),
            rate,
            equalizer,
            options.bit_exact,
        )?)
    } else {
        None
    };
    let live = provided.or(owned_live.as_ref());
    if let Some(source) = live {
        let until = Instant::now() + Duration::from_millis(200);
        while !source.ready()? && Instant::now() < until {
            cancel.check()?;
            thread::sleep(Duration::from_millis(2));
        }
    }
    let outcome = send_packets(
        options,
        cancel,
        gain,
        volume,
        live,
        standby,
        &clock,
        clock_id,
        &mut members,
        ptp.as_ref(),
        &samples,
        reset_before,
        emit,
    );
    #[cfg(windows)]
    if let Some(microphone) = microphone {
        let recording = microphone.finish()?;
        emit(
            json!({"event":"microphone_recorded","path":recording.path,"sample_rate":recording.sample_rate,"frames":recording.frames}),
        );
    }
    outcome
}

/// Cumulative RTP totals across the group: retransmit requests and packets sent.
///
/// The retransmit fraction (Q47 §二) needs both sides of the ratio, and the group
/// is one logical stream, so the members are summed just like the IPC metrics
/// already do.
fn rtp_totals(members: &[Member]) -> (u64, u64) {
    members.iter().fold((0, 0), |(rtx, sent), member| {
        (
            rtx.saturating_add(member.media.metrics.retransmit_requested_packets),
            sent.saturating_add(member.media.metrics.packets_sent),
        )
    })
}

fn rtp_queue_state(members: &[Member]) -> (usize, u64) {
    members
        .iter()
        .fold((0usize, 0u64), |(pending, drops), member| {
            (
                pending.saturating_add(member.media.retransmit_pending()),
                drops.saturating_add(member.media.metrics.retransmit_queue_drops),
            )
        })
}

fn group_ownership_uncertain(members: &[Member]) -> bool {
    members.iter().any(|member| {
        member.preempted
            || member.ownership_uncertain
            || member.preemption.session_ended()
            || member.ownership_loss_pending()
    })
}

// A control worker can observe a TEARDOWN while another member drains.
// Recheck the whole group's ownership before servicing each member's buffer.
fn service_final_drain(
    members: &mut [Member],
    mut service: impl FnMut(&mut Member) -> bool,
) -> bool {
    for index in 0..members.len() {
        if group_ownership_uncertain(members) || !service(&mut members[index]) {
            return false;
        }
    }
    true
}

fn close_group(members: &mut [Member]) {
    // Feedback may exit before it processes ownership evidence already read
    // by another control worker. Join all feedback workers, then collect it.
    for member in members.iter_mut() {
        member.feedback.take();
    }
    for member in members.iter() {
        let _ = crate::transport::observe_queued_ownership_signals(
            &member.conn,
            &member.peer.host.to_string(),
            &member.health,
        );
    }
    let mut uncertain = group_ownership_uncertain(members);
    for member in members.iter_mut() {
        member.preempted |= uncertain;
        member.close();
        // Even the reply wait during close can parse a request ending the group.
        uncertain |= member.receiver_ended.load(Ordering::Acquire);
    }
}

// Install before the first fallible anchor or worker setup. Even an early
// return must check every member for a peer end before closing the first one.
struct GroupCleanup<'a>(&'a mut [Member]);

impl Drop for GroupCleanup<'_> {
    fn drop(&mut self) {
        close_group(self.0);
    }
}

fn plan_recovery(
    schedule: &mut MediaSchedule,
    recovery_left: &mut u64,
    now: Instant,
    earliest_render: Instant,
) -> crate::transport::LateAction {
    let action = schedule.late_action(now, earliest_render);
    if let crate::transport::LateAction::Silence(fill) = action {
        *recovery_left = fill;
        schedule.recoveries += 1;
    }
    action
}

fn relax_after_stall(
    schedule: &mut MediaSchedule,
    now: Instant,
    late: Duration,
    live: Option<&crate::live::Loopback>,
    recovery_left: u64,
) -> Option<Duration> {
    // Removing a packet of pacing delay also consumes a packet of capture.
    // A steady clock cannot replace that much audio every second. Leave the
    // mapping and cached deadlines alone until there is actual surplus.
    if schedule.shift.is_zero() || recovery_left != 0 {
        return None;
    }
    if live.is_some_and(|source| !source.has_catch_up_reserve()) {
        schedule.settle_live_shift(now, late);
        return None;
    }
    schedule.relax_step(now, late, Duration::ZERO)
}

fn complete_media_slot(
    schedule: &mut MediaSchedule,
    recovery_left: &mut u64,
    telemetry: &mut crate::telemetry::SessionTelemetry,
) {
    schedule.sent();
    // A fault or Stop can interrupt a planned fill. Count each completed
    // timeline slot once, after all members have processed the packet.
    if *recovery_left > 0 {
        *recovery_left -= 1;
        telemetry.gap_filled += 1;
    }
}

#[allow(clippy::too_many_arguments)]
fn send_packets(
    options: &ProbeOptions,
    cancel: &Cancellation,
    gain: &std::sync::Arc<std::sync::atomic::AtomicU32>,
    volume: crate::volume::Control,
    live: Option<&crate::live::Loopback>,
    standby: &crate::standby::Control,
    clock: &Clock,
    clock_id: Option<u64>,
    members: &mut [Member],
    ptp: Option<&PtpMaster>,
    samples: &[i16],
    reset_before: Option<TimelineResetReason>,
    emit: &impl Fn(Json),
) -> Result<StreamEnd> {
    let cleanup = GroupCleanup(members);
    let members = &mut *cleanup.0;
    let rate = options.sample_rate;
    let start = Instant::now();
    let base_ns = clock.now_ns();
    let negotiated_baseline = members.iter().map(|m| m.media.latency()).max().unwrap();
    let common_latency = negotiated_baseline
        + Duration::from_millis(
            members
                .iter()
                .map(|m| (-m.peer.profile.sync_offset_ms).max(0) as u64)
                .max()
                .unwrap_or(0),
        );
    for member in members.iter() {
        if member.compat.uses_buffered_stream() {
            let render = offset_time(
                base_ns,
                common_latency,
                Duration::ZERO,
                member.peer.profile.sync_offset_ms,
            )?;
            let (id, network) = ptp.as_ref().unwrap().timeline(member.peer.host, render)?;
            member.conn.lock().unwrap().plist_request(
                "SETRATEANCHORTIME",
                &member.uri,
                &dictionary(vec![
                    ("rate", number(1)),
                    ("rtpTime", number(member.media.packetizer.timestamp as u64)),
                    ("networkTimeSecs", number(network / 1_000_000_000)),
                    (
                        "networkTimeFrac",
                        number(
                            (((network % 1_000_000_000) as u128) << 64)
                                .checked_div(1_000_000_000)
                                .unwrap() as u64,
                        ),
                    ),
                    ("networkTimeTimelineID", number(id)),
                ]),
            )?;
        }
    }
    let duration = Duration::from_millis(options.duration_ms as u64);
    // Q40: creating the schedule is the row's baseline, not a reset, so a normal
    // stop stays all-zero. A resumed attempt is created *because* something reset
    // the previous timeline; the caller passes that cause explicitly.
    let mut schedule = MediaSchedule::new(start, rate);
    let mut packets = 0u64;
    let mut telemetry = crate::telemetry::SessionTelemetry::new();
    if let Some(reason) = reset_before {
        telemetry.record_timeline_reset(reason);
    }
    let mut capture_baseline = live.map(|source| source.capture_metrics_report().metrics);
    for member in members.iter_mut() {
        member.start_feedback(start)?;
    }
    let positions = members
        .iter()
        .map(|m| {
            std::sync::Arc::new(std::sync::atomic::AtomicU64::new(
                crate::sound_glow::position(m.media.packetizer.seq, m.media.packetizer.timestamp),
            ))
        })
        .collect::<Vec<_>>();
    let metadata_peers: Vec<_> = members
        .iter()
        .zip(&positions)
        .map(|(m, position)| crate::sound_glow::Peer {
            host: m.peer.host.to_string(),
            uri: m.uri.clone(),
            session: m.rtsp_session.clone(),
            connection: m.conn.clone(),
            position: position.clone(),
        })
        .collect();
    let glow_worker =
        crate::sound_glow::Worker::start(metadata_peers.clone(), options.sound_glow.clone());
    let glow_worker = match glow_worker {
        Ok(worker) => Some(worker),
        Err(error) => {
            options.sound_glow.disable(error.to_string());
            emit(json!({"event":"sound_glow_error","message":error.to_string()}));
            None
        }
    };
    let volume_peers = members
        .iter()
        .map(|m| (m.peer.host.to_string(), m.uri.clone(), m.conn.clone()))
        .collect::<Vec<_>>();
    let volume_workers =
        if options.group_mode == "software_stereo" || options.group_mode == "multi_room" {
            let mut rooms =
                std::collections::BTreeMap::<String, (Vec<crate::volume::Peer>, Option<u8>)>::new();
            for (member, peer) in members.iter().zip(volume_peers.iter().cloned()) {
                let scope = member
                    .peer
                    .group_id
                    .as_ref()
                    .filter(|_| options.group_mode == "multi_room")
                    .map_or_else(|| peer.0.clone(), |id| format!("stereo:{id}"));
                let (room_peers, initial) = rooms.entry(scope).or_default();
                room_peers.push(peer);
                *initial = initial.or(member.peer.volume);
            }
            rooms
                .into_iter()
                .map(|(scope, (peers, initial))| {
                    crate::volume::Worker::start_scoped_with_cancel(
                        peers,
                        volume.clone(),
                        scope,
                        initial,
                        Some(cancel.clone()),
                    )
                })
                .collect::<Result<Vec<_>>>()?
        } else {
            let initial = members.iter().find_map(|member| member.peer.volume);
            vec![crate::volume::Worker::start_with_cancel(
                volume_peers.clone(),
                volume,
                initial,
                Some(cancel.clone()),
            )?]
        };
    let metadata_timeline =
        crate::metadata::Timeline::new(members[0].media.packetizer.timestamp, rate);
    let metadata_worker = crate::metadata::Worker::start(
        metadata_peers,
        crate::metadata::global().clone(),
        metadata_timeline.clone(),
        options.sound_glow.clone(),
    )
    .ok();
    let mut next_metrics = start + Duration::from_secs(1);
    // Applied lead in microseconds: the IPC request is whole milliseconds today,
    // but keeping the accumulator exact means a future finer-grained request (and
    // the microsecond reset comparison below) does not lose a remainder. This is
    // an internal invariant, not a promise of sub-millisecond lead control
    // (Q44 §二).
    begin_lead(telemetry.session_epoch);
    let mutable_anchor =
        !options.force_latency && members.iter().all(|m| m.media.supports_timeline_shift());
    let mut lead = LiveLead {
        ceiling_ms: lead_ceiling(common_latency),
        supported: mutable_anchor,
        ..LiveLead::default()
    };
    let mut lead_revision = 0;
    // RTP-side evidence for distinguishing a transport failure from a local
    // sender stall when a successful re-anchor absorbs a missed deadline (Q43,
    // Q44). The pre-stall window is compared against the sender's own steady
    // state, so a link with constant background loss is not a fault.
    let mut rtp_evidence = crate::telemetry::RtpEvidence::default();
    // The busy time of the most recent stall: a fixed 250 ms window that
    // accumulates the retransmit requests the stall left queued (Q44 §一,
    // Q47 §三). A second re-anchor closes it early as capped instead of merging
    // two stalls into one number.
    let mut stall_drain: Option<crate::telemetry::StallDrainWindow> = None;
    let mut last_marker = 0u64;
    let mut next_sync = start;
    let mut recovery_left = 0u64;
    let mut first_live_pull = options.duration_ms == 0;
    emit(with_lead(
        json!({"event":"streaming","members":members.len(),"clock_id":clock_id,"first_send_unix_ns":clock.now_ns(),"first_send_qpc_ns":crate::wasapi::qpc_ns(),"requested_latency_ms":options.latency_ms,"sample_rate":rate,"measured_latency_ms":null,"qualified":false}),
        &lead,
        &schedule,
        negotiated_baseline,
        telemetry.session_epoch,
    ));
    let mut pcm = vec![0; PCM_BYTES];
    let started_ns = crate::wasapi::qpc_ns();
    let mut pending_clock_fault: Option<(String, Instant)> = None;
    let outcome = (|| -> Result<StreamEnd> {
        let _playback_interval = live.map(crate::live::Loopback::playback_interval);
        let mut preemption_group = GroupPreemption::new(members.len());
        let mut prepared_rounds: Vec<Option<PreemptionRound>> = Vec::with_capacity(members.len());
        let mut in_flight: Vec<bool> = Vec::with_capacity(members.len());
        while (options.duration_ms == 0 || start.elapsed() < duration) && !cancel.is_cancelled() {
            if let Some(source) = live {
                emit_capture_warnings(source, emit);
                if source.ended() {
                    return Ok(StreamEnd::SourceEnded);
                }
                source.ready()?;
                let now = crate::wasapi::qpc_ns();
                if standby.should_pause(now, source.last_audio(), started_ns) {
                    return Ok(StreamEnd::Silence(now));
                }
            }
            metadata_timeline.set(members[0].media.packetizer.timestamp);
            if let Some(worker) = &glow_worker {
                for event in worker.events.try_iter() {
                    emit(event);
                }
            }
            for (member, position) in members.iter().zip(&positions) {
                position.store(
                    crate::sound_glow::position(
                        member.media.packetizer.seq,
                        member.media.packetizer.timestamp,
                    ),
                    Ordering::Release,
                );
            }
            for worker in &volume_workers {
                for event in worker.events.try_iter() {
                    emit(event);
                }
            }
            if let Some(worker) = &metadata_worker {
                for event in worker.events.try_iter() {
                    emit(event);
                }
            }
            // Prepare every member's round (collect finished probes, start due
            // ones on background threads) before applying any verdict. Nothing
            // here waits for the network.
            let now = Instant::now();
            prepared_rounds.clear();
            in_flight.clear();
            for (index, member) in members.iter_mut().enumerate() {
                if preemption_group.is_holding(index) {
                    prepared_rounds.push(None);
                    in_flight.push(false);
                    continue;
                }
                let round = member.prepare_preemption(cancel, now);
                if round.probe.is_some() {
                    preemption_group.hold_round(index, round, now);
                    prepared_rounds.push(None);
                    in_flight.push(false);
                } else {
                    in_flight.push(member.probe_task.is_some());
                    prepared_rounds.push(Some(round));
                }
            }
            let mut decision = preemption_group.decide(now, &in_flight, cancel, emit);
            if decision.suppression_ended {
                for member in members.iter_mut() {
                    member.reset_ownership_check_deadline(now);
                }
            }
            for (index, (member, action)) in members
                .iter_mut()
                .zip(decision.actions.drain(..))
                .enumerate()
            {
                for notice in member.health.notices() {
                    emit(notice);
                }
                let (preemption, media_healthy) = match action {
                    GroupAction::Apply(round, local_suspected) => {
                        member.apply_held_preemption(round, now, emit, local_suspected)
                    }
                    GroupAction::Empty { local_suspected } => {
                        let round =
                            prepared_rounds[index]
                                .take()
                                .unwrap_or_else(|| PreemptionRound {
                                    media_healthy: member
                                        .media
                                        .media_healthy(now, MEDIA_HEALTH_WINDOW),
                                    signals: Vec::new(),
                                    probe: None,
                                });
                        member.apply_preemption(round, now, emit, local_suspected)
                    }
                    GroupAction::Hold => (
                        PreemptionPoll::Waiting,
                        member.media.media_healthy(now, MEDIA_HEALTH_WINDOW),
                    ),
                };
                let waiting = match preemption {
                    PreemptionPoll::None => false,
                    PreemptionPoll::Waiting => true,
                    PreemptionPoll::Yield(mut fault) => {
                        if fault.code == "peer_closed"
                            && let Some((host, _)) = &pending_clock_fault
                        {
                            fault = Fault::new(
                                host,
                                "clock",
                                "clock_lost",
                                true,
                                "PTP exchanges stopped; receiver confirmed free",
                            );
                        }
                        emit(
                            json!({"event":"warning","channel":"preemption","code":"recovery_decision","host":fault.host,"recovered":false,"fault_code":fault.code,"automatic_recovery_allowed":fault.retryable,"message":fault.message}),
                        );
                        return Err(fault.into());
                    }
                };
                member.health.check()?;
                // While an ownership check is open, a dead control channel is
                // expected; the status probe decides whether this member yields,
                // not the generic control check.
                if !waiting {
                    // Control-plane trouble only ends media that has already stopped
                    // arriving; a dead RTSP feedback loop on a healthy RTP stream keeps
                    // playing (and is reported as a warning instead).
                    member.health.check_control(media_healthy)?;
                }
                // The event channel can be reopened on the same key while audio keeps
                // flowing, so a dead event channel costs metadata and buttons only
                // until the next attempt. Bounded, because a receiver that refuses
                // the channel will refuse it forever.
                member.poll_event_rebuild(Instant::now(), emit);
            }
            preemption_group.recycle_actions(decision.actions);
            if let Some(timer) = ptp {
                let now = Instant::now();
                if clock_may_resume(timer, members, pending_clock_fault.is_some()) {
                    let hosts: Vec<_> = members
                        .iter()
                        .filter(|member| member.compat.uses_ptp())
                        .map(|member| member.peer.host)
                        .collect();
                    emit(clock_status(timer, &hosts, "ready"));
                    if let Some((faulted, _)) = pending_clock_fault.take() {
                        emit(clock_recovered(&faulted));
                    }
                }
                // Use the same mapping test as the sync path. A ready mapping
                // can fall back to the cached association only during grace.
                if pending_clock_fault.is_none()
                    && let Some(host) = members.iter().find_map(|member| {
                        (member.compat.uses_ptp()
                            && !timer.playback_timing_available(
                                member.peer.host,
                                now,
                                CLOCK_FREEZE_GRACE,
                            ))
                        .then_some(member.peer.host)
                    })
                {
                    pending_clock_fault =
                        Some(begin_clock_ownership_check(timer, members, host, now, emit));
                }
            }
            if let Some((host, since)) = &pending_clock_fault {
                if clock_fault_expired(*since, Instant::now()) {
                    return Err(Fault::new(
                        host.as_str(),
                        "clock",
                        "clock_lost",
                        true,
                        "PTP exchanges did not resume; reconnecting the receiver session",
                    )
                    .into());
                }
                // Fresh PTP alone cannot identify the session's owner. Keep
                // media paused until the bounded ownership probes settle; once
                // they confirm ours, the check above resumes as soon as PTP is
                // ready again. Cancellation remains responsive.
                thread::sleep(Duration::from_millis(2));
                continue;
            }
            for member in members.iter_mut() {
                member
                    .media
                    .service_buffered(Instant::now())
                    .map_err(|e| Fault::from_error(member.peer.host, "buffered", &e))?;
            }
            // Adaptive latency: the desktop asks for more or less media held at the
            // receiver. `base_ns` stays immutable — the published mapping is
            // `base_ns + anchor_shift + frames`, so a lead change moves the sync
            // anchor without rewriting the session's origin (a rewritten origin is
            // exactly what makes the receiver jump a segment).
            let requested = lead_request();
            if requested.revision != lead_revision
                && requested.session_epoch == telemetry.session_epoch
            {
                lead_revision = requested.revision;
                emit(lead.apply(
                    requested,
                    &mut schedule,
                    &mut telemetry,
                    negotiated_baseline,
                    members,
                ));
                next_sync = Instant::now();
            }
            let deadline = schedule.deadline();
            let now = Instant::now();
            // Sample the cumulative RTP counters for the re-anchor evidence
            // window. `sample` throttles itself; this runs once per packet at
            // most, and never during a stall (the loop is not running). Packets
            // sent is sampled with the counters because the discriminator is a
            // retransmit *fraction*, not a rate (Q47 §二).
            let (rtx_total, sent_total) = rtp_totals(members);
            rtp_evidence.sample(now, rtx_total, telemetry.underruns_active, sent_total);
            if now < deadline {
                thread::sleep((deadline - now).min(Duration::from_millis(2)));
                continue;
            }
            let late = now.saturating_duration_since(deadline);
            schedule.max_lateness_us = schedule.max_lateness_us.max(late.as_micros());
            telemetry.observe_lateness(late.as_secs_f64() * 1000.0);
            if let Some(source) = &live {
                if let Some(age) = source.queued_capture_age_ms() {
                    telemetry.capture_age.observe(age);
                }
                // Slow outer loop: sustained lateness trims the capture resampler.
                source.report_lateness(late.as_secs_f64() * 1000.0);
            }
            if options.duration_ms > 0 {
                // Finite qualification: `recover` only skips slots so seq/rtptime
                // stay linear. Skipped slots are not a reset (the timeline keeps
                // its origin), so nothing is recorded here.
                schedule.recover(now, false)?;
            } else if recovery_left == 0 {
                let earliest = members
                    .iter()
                    .map(|m| {
                        offset_deadline(
                            schedule.playout_deadline(),
                            common_latency,
                            m.peer.profile.sync_offset_ms,
                        )
                    })
                    .collect::<Result<Vec<_>>>()?
                    .into_iter()
                    .min()
                    .unwrap();
                match plan_recovery(&mut schedule, &mut recovery_left, now, earliest) {
                    crate::transport::LateAction::OnTime => {}
                    crate::transport::LateAction::Silence(fill) => {
                        // Filling the scheduled slots with silence keeps the
                        // timeline intact: seq and rtptime are still linear, so
                        // this is *not* a reset and must not be counted as
                        // `silence_resume` (that bucket is the standby pause →
                        // resume path, which builds a brand-new timeline).
                        if let Some(source) = &live {
                            source.discard_stale();
                        }
                        emit(
                            json!({"event":"warning","code":"sender_late_recovered","channel":"scheduler","host":null,"recovered":true,"silence_packets":fill,"message":"Sender scheduled encoded silence for valid timeline slots"}),
                        );
                    }
                    crate::transport::LateAction::Reanchor => {
                        if !mutable_anchor {
                            telemetry.expired += 1;
                            return Err(Fault::new("", "scheduler", "timeline_expired", true,
                                if options.force_latency { "Forced latency requires a fresh session after a sender stall" } else { "Buffered playback requires a fresh session anchor after a sender stall" }).into());
                        }
                        // Over budget: move the whole timeline forward instead of
                        // tearing the session down. Sequence numbers and RTP
                        // timestamps stay untouched; only the rtptime→networkTime
                        // anchor moves, one frame of phase margin ahead of now.
                        let Some(shift) = schedule.reanchor(now) else {
                            telemetry.expired += 1;
                            // Delivery was late beyond both the silence window and
                            // the re-anchor budget; a fresh session is the only
                            // answer, which is a confirmed transport failure rather
                            // than a local adjustment.
                            telemetry.record_timeline_reset(
                                TimelineResetReason::ConfirmedTransportFailure,
                            );
                            emit(
                                json!({"event":"warning","code":"timeline_reanchor_exhausted","channel":"scheduler","host":null,"recovered":false,"message":"Sender stalled past the re-anchor budget; a fresh group timeline is required"}),
                            );
                            return Err(Fault::new(
                                "",
                                "scheduler",
                                "timeline_expired",
                                true,
                                "expired audio requires a fresh group timeline",
                            )
                            .into());
                        };
                        telemetry.reanchored = schedule.reanchored;
                        telemetry.reanchor_shift_us = schedule.reanchor_shift_us;
                        if !shift.is_zero() {
                            let delta_ns = i64::try_from(shift.as_nanos()).unwrap_or(i64::MAX);
                            shift_cached_playout(
                                members,
                                delta_ns,
                                schedule.shift.saturating_add(schedule.playout_lead),
                            );
                            // Q43 §三, Q44 §一: a successful re-anchor is not
                            // automatically a transport failure. A missed deadline
                            // can be the local scheduler (GC, CPU contention,
                            // disk), which must not pollute the only drift signal.
                            // Only an RTP spike above this link's own steady rate
                            // in the window leading into the stall is transport
                            // evidence; clean or steady counters mean a sender
                            // stall. The heuristic is documented on `RtpEvidence`;
                            // the fallback is deliberately the conservative
                            // `sender_stall`.
                            let (rtp_req, packets_sent) = rtp_totals(members);
                            let reason = rtp_evidence.reset_reason(
                                now,
                                rtp_req,
                                telemetry.underruns_active,
                                packets_sent,
                            );
                            // Start a new pre-stall window: the RTCP requests that
                            // arrived during this stall are drained after it, and
                            // must not be counted against the next re-anchor. The
                            // long steady baseline is kept.
                            rtp_evidence.reset(now);
                            // A window still open here belongs to an *earlier*
                            // stall: close it capped (a lower bound) instead of
                            // letting this re-anchor merge two stalls (Q47 §三).
                            if let Some(window) = stall_drain.take() {
                                telemetry.record_stall_drain(window.close_early(rtp_req));
                            }
                            stall_drain = Some(crate::telemetry::StallDrainWindow::open(
                                now,
                                rtp_req,
                                rtp_queue_state(members).1,
                            ));
                            telemetry.record_timeline_reset(reason);
                            recovery_left = 0;
                            if let Some(source) = &live {
                                // Everything queued is older than the new deadline.
                                source.discard_stale();
                            }
                            emit(
                                json!({"event":"warning","code":"timeline_reanchored","channel":"scheduler","host":null,"recovered":true,"late_ms":round3(late.as_secs_f64() * 1000.0),"shift_ms":round3(shift.as_secs_f64() * 1000.0),"lead_ms":round3(schedule.shift.as_secs_f64() * 1000.0),"reanchored":schedule.reanchored,"reset_reason":reason.name(),"message":"Sender thread fell behind its catch-up budget; re-anchored the deadline one frame ahead"}),
                            );
                        }
                    }
                }
            }
            // A deliberate lead change (adaptive latency ladder) keeps its value;
            // only an automatic re-anchor surplus is slewed back. Relaxing is the
            // unwind of an already-counted re-anchor, not a new timeline reset:
            // counting it would turn one stall into a stream of `latency_change`
            // events that nobody caused.
            if let Some(removed) = relax_after_stall(&mut schedule, now, late, live, recovery_left)
            {
                let delta_ns = i64::try_from(removed.as_nanos()).unwrap_or(i64::MAX);
                shift_cached_playout(
                    members,
                    -delta_ns,
                    schedule.shift.saturating_add(schedule.playout_lead),
                );
            }
            if now >= next_sync {
                let mut failed_clock = None;
                for m in members.iter_mut() {
                    let local = offset_time(
                        base_ns + schedule.anchor_shift_ns() + schedule.timeline_ns(),
                        common_latency,
                        m.media.latency(),
                        m.peer.profile.sync_offset_ms,
                    )?;
                    let (id, network) = if m.compat.uses_ptp() {
                        let Some((id, t, frozen)) = ptp.as_ref().unwrap().try_timeline_frozen(
                            m.peer.host,
                            local,
                            CLOCK_FREEZE_GRACE,
                        )?
                        else {
                            // The mapping can expire or change association after
                            // the earlier availability check. Use the same guard.
                            failed_clock = Some(m.peer.host);
                            break;
                        };
                        if frozen != m.clock_frozen {
                            m.clock_frozen = frozen;
                            emit(json!({
                                "event": "warning",
                                "host": m.peer.host.to_string(),
                                "channel": "clock",
                                "code": "clock_frozen",
                                "recovered": !frozen,
                                "message": if frozen {
                                    "PTP timing is stale; holding the last offset"
                                } else {
                                    "PTP timing is fresh again"
                                },
                            }));
                        }
                        (Some(id), t)
                    } else {
                        (None, local)
                    };
                    let latency =
                        (m.media.latency().as_nanos() * u128::from(rate) / 1_000_000_000) as u32;
                    m.media.sync(network, id, latency, packets == 0);
                }
                if let Some(host) = failed_clock {
                    pending_clock_fault = Some(begin_clock_ownership_check(
                        ptp.unwrap(),
                        members,
                        host,
                        Instant::now(),
                        emit,
                    ));
                    continue;
                }
                next_sync = now + Duration::from_millis(100);
            }
            if let Some(source) = &live {
                let current_gain = f32::from_bits(gain.load(Ordering::Relaxed));
                let (packet, marker) = if recovery_left > 0 {
                    source.silence_packet(current_gain)?
                } else if std::mem::take(&mut first_live_pull) {
                    source.first_live_packet(current_gain, crate::wasapi::qpc_ns())?
                } else {
                    source.packet(current_gain)?
                };
                pcm = packet;
                if let Some(qpc) = marker {
                    if qpc.saturating_sub(last_marker) > 200_000_000 {
                        emit(
                            json!({"event":"audio_onset","capture_qpc_ns":qpc,"send_qpc_ns":crate::wasapi::qpc_ns()}),
                        );
                    }
                    last_marker = qpc;
                }
            } else {
                for (j, bytes) in pcm.chunks_exact_mut(2).enumerate() {
                    let index = schedule.frames as usize * 2 + j;
                    let sample = samples.get(index).copied().unwrap_or(0);
                    bytes.copy_from_slice(&sample.to_be_bytes());
                }
            }
            if now >= next_metrics {
                if let Some(timer) = &ptp {
                    let hosts: Vec<_> = members
                        .iter()
                        .filter(|m| m.compat.uses_ptp())
                        .map(|m| m.peer.host)
                        .collect();
                    emit(clock_status(timer, &hosts, "streaming"));
                }
                if let Some(source) = &live {
                    let metrics = sample_capture(source, &mut capture_baseline, &mut telemetry);
                    emit(json!({"event":"capture_metrics","metrics":metrics}));
                }
                record_member_counters(&mut telemetry, members);
                let snapshot = transport_metrics(
                    members,
                    &schedule,
                    &telemetry,
                    common_latency,
                    live.map(crate::live::Loopback::depth),
                    ptp,
                    &lead,
                );
                crate::telemetry::publish_diagnostics(snapshot.clone());
                telemetry.lateness_interval = crate::telemetry::Histogram::default();
                emit(snapshot);
                next_metrics = now + Duration::from_secs(1);
            }
            // Receiver-side buttons and sliders arrive on the event channel; relay
            // them so the desktop side can drive the system media session.
            for member in members.iter_mut() {
                for command in member.health.commands() {
                    emit(json!({
                        "event": "remote_command",
                        "host": member.peer.host,
                        "receiver_id": member.peer.receiver_id,
                        "commands": command.commands.iter().map(|c| c.name()).collect::<Vec<_>>(),
                        "source": command.source,
                        "volume": command.volume,
                    }));
                }
            }
            // Every member gets new media before any member services retransmissions.
            for member in members.iter_mut() {
                member.media.send(
                    &member.peer.profile.channel.map(&pcm),
                    packets == 0,
                    Instant::now(),
                    offset_deadline(
                        schedule.playout_deadline(),
                        common_latency - member.media.latency(),
                        member.peer.profile.sync_offset_ms,
                    )?,
                    &member.health,
                )?;
            }
            for member in members.iter_mut() {
                member.media.service_retransmits();
            }
            // Q44 §一, Q47 §三: accumulate the backlog a stall left queued over a
            // fixed 250 ms window. One `service_retransmits` call accepts at most
            // 16 requests, so measuring only the first drain after the re-anchor
            // saturates at 16 and stops saying anything about severity.
            if let Some(window) = stall_drain.as_mut() {
                let (pending, drops) = rtp_queue_state(members);
                let drained = window.observe(Instant::now(), rtp_totals(members).0, pending, drops);
                if let Some(drain) = drained {
                    telemetry.record_stall_drain(drain);
                    stall_drain = None;
                }
            }
            complete_media_slot(&mut schedule, &mut recovery_left, &mut telemetry);
            packets += 1;
        }
        Ok(StreamEnd::Finished)
    })();
    // A stall in the last 250 ms of the session never reaches its own deadline.
    // Report what the window saw rather than dropping the stall from the summary.
    if let Some(window) = stall_drain.take() {
        let (pending, drops) = rtp_queue_state(members);
        telemetry.record_stall_drain(window.close(rtp_totals(members).0, pending, drops));
    }
    // Stop/reconfiguration shares one faded final packet and drains its render
    // deadline on every member before tearing down the common session.
    //
    // The drain is fallible (the final packet still goes through the packetizer),
    // but its error must not skip the end-of-session record below. Keep it and
    // return it after the summary has been emitted.
    // Stop, source end or silence can win before a pending ownership signal is
    // polled. One uncertain member rules out a final write for the whole group.
    let drained = if outcome.is_ok()
        && pending_clock_fault.is_none()
        && !group_ownership_uncertain(members)
    {
        (|| -> Result<()> {
            if let Some(source) = &live {
                let cancel_at_entry = cancel.is_cancelled();
                let started = Instant::now();
                let render = offset_deadline(schedule.playout_deadline(), common_latency, 0)?;
                let (fade, _) = source.silence_packet(0.0)?;
                let mut sent = true;
                for index in 0..members.len() {
                    if group_ownership_uncertain(members) {
                        return Ok(());
                    }
                    let member = &mut members[index];
                    sent &= member
                        .media
                        .send(
                            &member.peer.profile.channel.map(&fade),
                            false,
                            Instant::now(),
                            offset_deadline(
                                schedule.playout_deadline(),
                                common_latency - member.media.latency(),
                                member.peer.profile.sync_offset_ms,
                            )?,
                            &Health::default(),
                        )
                        .is_ok();
                }
                let mut truncated = false;
                if sent {
                    let desired_until = render
                        + Duration::from_nanos(FRAMES as u64 * 1_000_000_000 / u64::from(rate))
                        + Duration::from_millis(
                            members
                                .iter()
                                .map(|m| m.peer.profile.sync_offset_ms.max(0) as u64)
                                .max()
                                .unwrap_or(0),
                        );
                    let deadline = final_drain_deadline(desired_until, started);
                    while Instant::now() < deadline {
                        if cancel.is_cancelled() && !cancel_at_entry {
                            break;
                        }
                        if !service_final_drain(members, |m| {
                            m.media.service_buffered(Instant::now()).is_ok()
                        }) {
                            break;
                        }
                        let now = Instant::now();
                        if now >= deadline {
                            break;
                        }
                        thread::sleep((deadline - now).min(DRAIN_POLL));
                    }
                    truncated =
                        !group_ownership_uncertain(members) && Instant::now() < desired_until;
                }
                // A normal stop sends one faded final packet and drains it. That
                // is a deliberate end of the timeline, not a `flush` reset: the
                // receiver is never asked to discard queued audio, so a normal
                // stop keeps every reset bucket at zero.
                if !group_ownership_uncertain(members) {
                    emit(json!({"event":"timeline_drained","faded":sent,"truncated":truncated}));
                }
            }
            Ok(())
        })()
    } else {
        Ok(())
    };
    if let Some(source) = &live {
        let metrics = sample_capture(source, &mut capture_baseline, &mut telemetry);
        emit(json!({"event":"capture_metrics","metrics":metrics}));
    }
    for member in members.iter() {
        for notice in member.health.notices() {
            emit(notice);
        }
    }
    record_member_counters(&mut telemetry, members);
    let snapshot = transport_metrics(
        members,
        &schedule,
        &telemetry,
        common_latency,
        live.map(crate::live::Loopback::depth),
        ptp,
        &lead,
    );
    crate::telemetry::publish_diagnostics(snapshot.clone());
    emit(snapshot);
    let mut summary = telemetry.snapshot();
    if let Json::Object(ref mut fields) = summary {
        fields.insert("event".into(), json!("metrics"));
        fields.insert("packets_per_member".into(), json!(packets));
        fields.insert("frames".into(), json!(schedule.frames));
        fields.insert("silence_packets".into(), json!(telemetry.gap_filled));
        fields.insert(
            "max_send_lateness_us".into(),
            json!(schedule.max_lateness_us),
        );
        fields.insert(
            "retransmits".into(),
            json!(
                members
                    .iter()
                    .map(|m| m.media.metrics.retransmits_sent)
                    .sum::<u64>()
            ),
        );
        fields.insert(
            "ptp_packets_received".into(),
            json!(ptp.as_ref().map(|p| p.received.load(Ordering::Relaxed))),
        );
        fields.insert("measured_latency_ms".into(), Json::Null);
        fields.insert("qualified".into(), json!(false));
    }
    emit(summary);
    // Roadmap §12.3: exactly one summary per stream attempt. A normal stop, an
    // in-loop fault and the teardown above all reach this single call site with
    // `outcome` already decided, so no path can emit a second record.
    let summary = session_summary(
        options,
        members,
        &telemetry,
        schedule.playout_lead.as_millis() as i64,
        start.elapsed(),
    );
    let path = (!options.report_session_id.is_empty()).then(crate::telemetry::summary_path);
    emit_session_summary(&summary, path.as_deref(), emit);
    // Join the workers that share the control connection before TEARDOWN.
    drop(metadata_worker);
    drop(glow_worker);
    drop(volume_workers);
    drop(cleanup);
    drained?;
    outcome
}

/// Build the §12.3 summary from counters that already exist. Nothing is sampled
/// here, so calling it after the audio loop cannot disturb the audio path.
fn session_summary(
    options: &ProbeOptions,
    members: &[Member],
    telemetry: &crate::telemetry::SessionTelemetry,
    applied_lead_ms: i64,
    duration: Duration,
) -> crate::telemetry::SessionSummary {
    let first = members.first();
    // The desktop regenerates its session id per reconnect; the epoch suffix
    // keeps resumed attempts inside one IPC `start` distinguishable as well.
    let session_id = if options.report_session_id.is_empty() {
        format!("local-{}", telemetry.session_epoch)
    } else {
        format!("{}-{}", options.report_session_id, telemetry.session_epoch)
    };
    // Existing negotiated topology labels. An unset group mode (a standalone
    // qualification call) falls back to the member count.
    let topology = match options.group_mode.as_str() {
        "software_stereo" => "software_stereo",
        "multi_room" => "multi_room",
        "native_stereo" => "native_stereo",
        "single" => "single",
        _ if members.len() > 1 => "group",
        _ => "single",
    };
    crate::telemetry::SessionSummary {
        session_id,
        topology,
        // The group plan negotiates one codec/timing for the whole session, so
        // the first member is representative.
        codec: first.map_or("pcm", |member| member.compat.codec_name()),
        timing: first.map_or("ntp", |member| member.compat.timing_name()),
        applied_lead_ms,
        // Q44 §二: the adaptive ladder's twitching lives here, not in the reset
        // buckets. Every applied shift counts; only shifts at least as long as
        // the splice ramp (5 ms) are resets.
        lead_shift_count: telemetry.lead_shift_count,
        lead_shift_total_us: telemetry.lead_shift_total_us,
        // One scheduler tick per media packet; `packets` is the existing
        // per-member counter that `transport_metrics` already publishes.
        packets: telemetry.packets,
        rtx_req: members
            .iter()
            .map(|member| member.media.metrics.retransmit_requests)
            .sum(),
        rtx_resent: members
            .iter()
            .map(|member| member.media.metrics.retransmits_sent)
            .sum(),
        // Only concealed underruns count: an idle keepalive gap is not a dropout.
        underruns: telemetry.underruns_active,
        gap_filled: telemetry.gap_filled,
        reanchored: telemetry.reanchored,
        // Q44 §一, Q47 §三: severity, not just count. `reanchored` says how often
        // the sender stalled; these say how loud the stalls were. A high stall
        // count with a near-zero drain is healthy (the buffer absorbed it).
        stall_rtx_drained: telemetry.stall_rtx_drained,
        stall_rtx_drained_max: telemetry.stall_rtx_drained_max,
        // Stalls whose 250 ms window closed capped: the drain is a lower bound,
        // so it stays out of `_max` and is counted here instead.
        stall_rtx_drained_capped: telemetry.stall_rtx_drained_capped,
        servo_engagements: telemetry.servo_engagements,
        // Servo "steps" is the existing full-loop reset after a discontinuity
        // (filter, correction and engagement cleared). It is the closest counter
        // to the roadmap's `baseline_resets`; there is no separate counter.
        baseline_resets: telemetry.servo_step_resets,
        mean_lateness_ms: round3(telemetry.lateness.mean_ms()),
        p99_lateness_ms: round3(telemetry.lateness.percentile_ms(0.99)),
        // `percentile_ms(1.0)` returns the true maximum, including out-of-range
        // samples, without exposing histogram internals.
        max_lateness_ms: round3(telemetry.lateness.percentile_ms(1.0)),
        duration_s: round3(duration.as_secs_f64()),
        // Q40: the record says *why* the timeline was reset, never how many times
        // in total. `confirmed_transport_failure` is the only drift signal.
        timeline_resets: telemetry.timeline_resets,
        last_timeline_reset_reason: telemetry
            .last_timeline_reset_reason
            .map_or(crate::telemetry::NO_TIMELINE_RESET, |reason| reason.name()),
    }
}

/// Best-effort end-of-session record. The IPC event is always emitted; the CSV
/// append is attempted only when `path` is given, and every I/O error is logged
/// to stderr (the desktop drains engine stderr into its log) and swallowed.
pub(crate) fn emit_session_summary(
    summary: &crate::telemetry::SessionSummary,
    path: Option<&std::path::Path>,
    emit: &impl Fn(Json),
) {
    emit(crate::telemetry::redact(&summary.event()));
    let Some(path) = path else {
        return;
    };
    if let Err(error) = crate::telemetry::append_summary_row(path, summary) {
        eprintln!(
            "session_summary: could not append {}: {error}",
            path.display()
        );
    }
}

fn ownership_timeout_warning(
    member: &Member,
    round: &PreemptionRound,
    media_healthy: bool,
    elapsed: Duration,
    now: Instant,
) -> Json {
    let timeout_signals = member.timeout_ownership_signals(round);
    let mut event = json!({
        "event": "warning",
        "host": member.peer.host.to_string(),
        "channel": "preemption",
        "code": "ownership_timeout",
        "recovered": false,
        "timeout_ms": OWNERSHIP_CHECK_TIMEOUT.as_millis() as u64,
        "elapsed_ms": elapsed.as_millis() as u64,
        "media_healthy": media_healthy,
        "signals": timeout_signals.iter().map(|signal| signal.name()).collect::<Vec<_>>(),
        "liveness_failures": member.preemption.liveness_failures(),
        "probe_in_flight": member.probe_task.is_some(),
        "ownership_uncertain": member.ownership_uncertain,
        "queueing": member.preemption.queueing(),
        "scheduled_ms": member.preemption.scheduled().map(|at| at.saturating_duration_since(now).as_millis() as u64),
        "message": format!("Ownership verification did not settle within {} s; yielding ownership_unconfirmed", OWNERSHIP_CHECK_TIMEOUT.as_secs()),
    });
    if let Some(probe) = &round.probe {
        event["tcp_liveness"] = json!(probe.liveness.name());
        event["we_hold_session"] = json!(probe.we_hold_session);
        match &probe.result {
            Ok(report) => {
                event["outcome"] = json!(report.outcome.name());
                event["status_flags"] = json!(report.status_flags);
                event["status_flags_state"] = json!(report.status_flags_state.name());
            }
            Err(error) => {
                event["outcome"] = json!("error");
                event["status_flags"] = Json::Null;
                event["status_flags_state"] = json!("not_read");
                event["probe_error"] = json!(format!("{error:#}"));
            }
        }
    }
    event
}
/// A confirmed takeover yields until the user explicitly starts playback again.
fn preemption_fault(member: &Member) -> Fault {
    Fault::new(
        member.peer.host,
        "control",
        "preempted",
        false,
        "Another controller took over this receiver; AirFlash stopped and will not reconnect automatically. Start playback again to claim it back.",
    )
    .with_reason(preemption::ReclaimReason::Takeover.name())
}
/// Re-derive Q34's combine table for the verdict Q42's escalation rule or the
/// group-wide cross-check settled on.
///
/// The raw `/info` half is reused — when the verdict differs from the raw probe
/// (an `Unknown` chain escalated to `Dead`, or an all-failed round downgraded to
/// `Unknown`) the already fetched `statusFlags` are combined again instead of
/// probing the receiver a second time. A failed `/info` probe stays a failure:
/// there is nothing better to combine, and the caller's fail-open path applies.
fn settle_liveness(
    media_healthy: bool,
    probed: preemption::ReceiverLiveness,
    verdict: preemption::Verdict,
    result: Result<preemption::ProbeReport>,
    we_hold_session: bool,
) -> Result<preemption::ProbeReport> {
    let effective = verdict.liveness();
    if effective == probed {
        return result;
    }
    match result {
        Ok(report) => Ok(preemption::ProbeReport {
            outcome: preemption::combine(
                media_healthy,
                effective,
                report.status_flags,
                we_hold_session,
            ),
            status_flags: report.status_flags,
            status_flags_state: report.status_flags_state,
        }),
        Err(error) => Err(error),
    }
}
/// Control-plane symptoms are logged as evidence, never as a verdict. The three
/// context fields are the ones Q30 recovers from the reference log; `policy` is
/// our proxy for WAC's session policy (timing/codec family). Q34 adds the
/// receiver-side liveness dimension as the first-class `tcp_reachable` field;
/// `tcp_liveness` keeps the four-state distinction a bool cannot (`alive` /
/// `refused` / `dead` / `unknown`, Q42) and `liveness_verdict` is what the
/// escalation rule made of it. `local_network_suspected` marks the rounds where
/// every receiver failed at once, i.e. the failure is ours, not the device's.
fn preemption_evidence(
    member: &Member,
    signals: &[preemption::Signal],
    rtp_healthy: bool,
    liveness: preemption::ReceiverLiveness,
    verdict: Option<preemption::Verdict>,
    local_suspected: bool,
) -> Json {
    json!({
        "event": "warning",
        "host": member.peer.host.to_string(),
        "channel": "preemption",
        "code": "preemption_evidence",
        "recovered": true,
        "signals": signals.iter().map(|signal| signal.name()).collect::<Vec<_>>(),
        "policy": format!("{}/{}", member.compat.timing_label(), member.compat.codec_name()),
        "rtp_healthy": rtp_healthy,
        "packets_prepared": member.media.metrics.packets_sent,
        "tcp_reachable": liveness.reachable(),
        "tcp_liveness": liveness.name(),
        "liveness_verdict": verdict.map(preemption::Verdict::name),
        "local_network_suspected": local_suspected,
        "message": "Control-plane takeover evidence; asking the receiver for its live statusFlags and TCP reachability",
    })
}
/// The liveness half of one diagnostic line (Q34/Q42): what the control-port
/// probe said, what the escalation rule made of it, how many consecutive
/// non-definitive samples there are, and whether the whole group failed at
/// once.
#[derive(Clone, Copy, Debug)]
struct ProbeLiveness {
    probed: preemption::ReceiverLiveness,
    verdict: preemption::Verdict,
    failures: u32,
    local_suspected: bool,
}
/// One diagnostic line per probe change. It carries the same context fields as
/// the evidence line (the reference implementation logs them next to the
/// symptom) plus `we_hold_session`, the locally derived dimension the verdict
/// uses, the raw 64-bit `statusFlags` value so the bits can be checked against a
/// real receiver, and Q34/Q42's liveness fields.
fn preemption_probe(
    member: &Member,
    result: &Result<preemption::ProbeReport>,
    we_hold_session: bool,
    rtp_healthy: bool,
    liveness: ProbeLiveness,
) -> Json {
    let ProbeLiveness {
        probed,
        verdict,
        failures,
        local_suspected,
    } = liveness;
    let mut event = json!({
        "event": "warning",
        "host": member.peer.host.to_string(),
        "channel": "preemption",
        "code": "preemption_probe",
        "recovered": true,
        "policy": format!("{}/{}", member.compat.timing_label(), member.compat.codec_name()),
        "rtp_healthy": rtp_healthy,
        "packets_prepared": member.media.metrics.packets_sent,
        "we_hold_session": we_hold_session,
        "tcp_reachable": probed.reachable(),
        "tcp_liveness": probed.name(),
        "liveness_verdict": verdict.name(),
        "liveness_failures": failures,
        "local_network_suspected": local_suspected,
    });
    match result {
        Ok(report) => {
            event["outcome"] = json!(report.outcome.name());
            event["status_flags"] = json!(report.status_flags);
            event["status_flags_state"] = json!(report.status_flags_state.name());
            // Telemetry only: bit 14 says the stereo partner is unreachable. It
            // has no session-ownership meaning and never changes the verdict.
            event["stereo_partner_unreachable"] = json!(
                report
                    .status_flags
                    .is_some_and(|flags| flags & preemption::STEREO_PARTNER_UNREACHABLE != 0)
            );
            event["message"] = json!(match (
                report.outcome,
                report.status_flags,
                report.status_flags_state
            ) {
                // A group-wide failure is never reported as a dead device: the
                // evidence belongs to our own side (Q42).
                _ if local_suspected => {
                    "Every receiver failed its liveness probe in the same round; treating it as a local network problem, not a dead device".to_string()
                }
                (preemption::ProbeOutcome::Gone, _, _)
                    if probed == preemption::ReceiverLiveness::Refused =>
                {
                    "Receiver refused the control connection (the host is alive, it is just not serving AirPlay); ownership is unconfirmed"
                        .to_string()
                }
                (preemption::ProbeOutcome::Gone, _, _) => {
                    "Receiver control port is not reachable; ownership is unconfirmed".to_string()
                }
                (_, Some(flags), _) => {
                    format!("Receiver /info statusFlags=0x{flags:016x} ({flags})")
                }
                (preemption::ProbeOutcome::OursActive, None, _) => {
                    "Receiver /info has no usable statusFlags; keeping our session (conservative)"
                        .to_string()
                }
                (_, None, preemption::StatusFlagsState::Missing) => {
                    "Receiver /info omitted statusFlags; ownership cannot be confirmed".to_string()
                }
                (_, None, preemption::StatusFlagsState::Invalid) => {
                    "Receiver /info statusFlags is not an unsigned integer; ownership cannot be confirmed"
                        .to_string()
                }
                (_, None, preemption::StatusFlagsState::NotRead) => {
                    "Receiver /info statusFlags was not read; ownership cannot be confirmed"
                        .to_string()
                }
                (_, None, preemption::StatusFlagsState::Present) => {
                    "Receiver /info has no usable statusFlags; ownership is unconfirmed".to_string()
                }
            });
        }
        Err(error) => {
            event["outcome"] = json!("error");
            event["status_flags_state"] = json!("not_read");
            event["message"] = json!(format!(
                "Receiver status probe failed ({error:#}); ownership is unconfirmed"
            ));
        }
    }
    event
}
/// Q46's all-failed rule fired: every receiver failed its liveness probe in the
/// same round and the gateway reference did not clear them. The common cause is
/// our own side (routing table, interface, Wi-Fi), not several devices dying at
/// once, so no device is marked dead and the media-health backstop keeps the
/// decision. The event is emitted once per episode — the state change — not on
/// every re-evaluation round; `verdict` separates "the gateway answered nothing"
/// (`local_network`) from "there was no default route to ask"
/// (`local_network_unproven`), and `all_failed_for_ms` is how long the episode
/// has run (it matters only for the time-boxed fallback).
fn preemption_local_network(
    receivers: usize,
    probes: &[preemption::ReceiverLiveness],
    judgement: preemption::AllFailed,
    gateway: Option<preemption::GatewayReachability>,
    held: Duration,
) -> Json {
    let message = match judgement {
        preemption::AllFailed::LocalNetwork => format!(
            "All {receivers} receiver liveness probes failed this round and the gateway did not answer; suspecting the local network, keeping the session"
        ),
        _ => format!(
            "All {receivers} receiver liveness probes failed this round and no default gateway could be probed; suppressing for at most {} s, then reclaiming",
            preemption::GATEWAY_FALLBACK_WINDOW.as_secs()
        ),
    };
    json!({
        "event": "warning",
        "host": null,
        "channel": "preemption",
        "code": "preemption_local_network",
        "recovered": false,
        "receivers": receivers,
        "probes": probes.iter().map(|probed| probed.name()).collect::<Vec<_>>(),
        "verdict": judgement.name(),
        "gateway": gateway.map(preemption::GatewayReachability::name),
        "gateway_probed": gateway.is_some(),
        "all_failed_for_ms": held.as_millis() as u64,
        "message": message,
    })
}
/// The confirmation probe disagreed with the first verdict. Both raw outcomes
/// are logged; the caller keeps the non-destructive verdict (never a reclaim),
/// so a receiver flapping between `Free` and `BusyElsewhere` cannot make us
/// fight for it.
fn preemption_probe_disagreement(
    member: &Member,
    first: preemption::ProbeOutcome,
    second: preemption::ProbeOutcome,
) -> Json {
    json!({
        "event": "warning",
        "host": member.peer.host.to_string(),
        "channel": "preemption",
        "code": "preemption_probe_disagreement",
        "recovered": true,
        "first": first.name(),
        "second": second.name(),
        "message": "The two statusFlags probes disagreed; keeping the non-destructive verdict",
    })
}
fn emit_capture_warnings(source: &crate::live::Loopback, emit: &impl Fn(Json)) {
    for warning in source.take_warnings() {
        emit(json!({
            "event": "warning",
            "code": warning.code,
            "channel": "capture",
            "host": null,
            "recovered": warning.recovered,
            "message": warning.message,
        }));
    }
}

fn sample_capture(
    source: &crate::live::Loopback,
    baseline: &mut Option<crate::live::Metrics>,
    telemetry: &mut crate::telemetry::SessionTelemetry,
) -> crate::live::CaptureMetricsReport {
    let report = source.capture_metrics_report();
    let metrics = &report.metrics;
    if let Some(previous) = baseline {
        let startup_trim = metrics
            .startup_trim_frames
            .saturating_sub(previous.startup_trim_frames);
        telemetry.input_drops += metrics
            .dropped_frames
            .saturating_sub(previous.dropped_frames)
            .saturating_sub(startup_trim);
        let glitches = metrics
            .discontinuities
            .saturating_add(metrics.overflow_events);
        let previous_glitches = previous
            .discontinuities
            .saturating_add(previous.overflow_events);
        telemetry.capture_glitches += glitches.saturating_sub(previous_glitches);
        let servo = source.servo_metrics();
        telemetry.servo_engagements = servo.engagements;
        telemetry.servo_releases = servo.releases;
        telemetry.servo_step_resets = servo.steps;
        telemetry.servo_correction_ms = servo.correction_ppm / 1000.0;
        telemetry.servo_filtered_ms = servo.filtered_ms;
        telemetry.servo_drift_ppb = source.drift_ppb();
        let underruns = metrics
            .underrun_packets
            .saturating_sub(previous.underrun_packets);
        if underruns > 0 {
            // An underrun while the source has been quiet for a second is a
            // keepalive gap, not a concealed music dropout.
            let idle = metrics.last_audio_qpc_ns == 0
                || crate::wasapi::qpc_ns().saturating_sub(metrics.last_audio_qpc_ns)
                    > 1_000_000_000;
            for _ in 0..underruns {
                telemetry.underflow(if idle {
                    crate::telemetry::UnderflowCause::IdleKeepalive
                } else {
                    crate::telemetry::UnderflowCause::ActiveMedia
                });
            }
        }
    }
    *baseline = Some(metrics.clone());
    report
}

/// Copy per-member counters into the session block before a snapshot. The
/// member values are cumulative, so they are assigned rather than added.
fn record_member_counters(telemetry: &mut crate::telemetry::SessionTelemetry, members: &[Member]) {
    telemetry.events_dropped = members.iter().map(|m| m.health.commands_dropped()).sum();
    let mut rtx_gap = crate::telemetry::Histogram::default();
    for member in members {
        rtx_gap.merge(&member.media.rtx_gap);
    }
    telemetry.rtx_gap = rtx_gap;
}

fn transport_metrics(
    members: &[Member],
    schedule: &MediaSchedule,
    telemetry: &crate::telemetry::SessionTelemetry,
    playout: Duration,
    queue: Option<(usize, usize)>,
    ptp: Option<&PtpMaster>,
    lead: &LiveLead,
) -> Json {
    let mut snapshot = telemetry.snapshot();
    if let Json::Object(ref mut fields) = snapshot {
        fields.insert("event".into(), json!("transport_metrics"));
        fields.insert(
            "session_uptime_ms".into(),
            json!(schedule.start.elapsed().as_millis()),
        );
        fields.insert("sender_late_recoveries".into(), json!(schedule.recoveries));
        fields.insert("skipped_packets".into(), json!(schedule.skipped_packets));
        fields.insert(
            "max_send_lateness_us".into(),
            json!(schedule.max_lateness_us),
        );
        fields.insert(
            "playout_ms".into(),
            json!(round3(
                (playout + schedule.playout_lead).as_secs_f64() * 1000.0
            )),
        );
        fields.insert("queue_depth".into(), json!(queue.map(|q| q.0)));
        fields.insert("queue_capacity".into(), json!(queue.map(|q| q.1)));
        fields.insert(
            "members".into(),
            json!(members.iter().map(|m| m.metrics(ptp)).collect::<Vec<_>>()),
        );
    }
    let baseline = members
        .iter()
        .map(|m| m.media.latency())
        .max()
        .unwrap_or(playout);
    with_lead(snapshot, lead, schedule, baseline, telemetry.session_epoch)
}
fn shift_cached_playout(members: &mut [Member], delta_ns: i64, extra: Duration) {
    for member in members {
        if member.media.supports_timeline_shift() {
            member.media.packetizer.shift_playout_ns(delta_ns, extra);
        }
    }
}
#[derive(Default)]
struct LiveLead {
    sequence: u64,
    requested_ms: i64,
    ceiling_ms: i64,
    supported: bool,
}
impl LiveLead {
    fn apply(
        &mut self,
        request: LeadRequest,
        schedule: &mut MediaSchedule,
        telemetry: &mut crate::telemetry::SessionTelemetry,
        baseline: Duration,
        members: &mut [Member],
    ) -> Json {
        if !self.supported {
            return json!({"event":"lead_error","sequence":request.sequence,"session_epoch":telemetry.session_epoch,"message":"Runtime lead changes require unforced realtime UDP on every member"});
        }
        let wanted_us = request.ms.min(self.ceiling_ms) * 1_000;
        let applied_us =
            schedule.add_shift_us(wanted_us - schedule.playout_lead.as_micros() as i64);
        self.sequence = request.sequence;
        self.requested_ms = request.ms;
        telemetry.lead_extra_ms = schedule.playout_lead.as_secs_f64() * 1000.0;
        if applied_us != 0 {
            telemetry.record_lead_shift(applied_us);
            shift_cached_playout(
                members,
                applied_us.saturating_mul(1_000),
                schedule.shift.saturating_add(schedule.playout_lead),
            );
        }
        // No-ops and clamps must acknowledge the real result, too.
        with_lead(
            json!({"event":"lead_changed","channel":"scheduler","host":null,"sequence":request.sequence,"requested_ms":request.ms,"applied_ms":schedule.playout_lead.as_millis(),"shift_us":applied_us,"ceiling_ms":self.ceiling_ms,"shift_ms":round3(schedule.shift.as_secs_f64() * 1000.0)}),
            self,
            schedule,
            baseline,
            telemetry.session_epoch,
        )
    }
}
fn with_lead(
    mut event: Json,
    lead: &LiveLead,
    schedule: &MediaSchedule,
    baseline: Duration,
    epoch: u64,
) -> Json {
    event["session_epoch"] = json!(epoch);
    event["lead_sequence"] = json!(lead.sequence);
    event["lead_requested_ms"] = json!(lead.requested_ms);
    event["baseline_ms"] = json!(round3(baseline.as_secs_f64() * 1000.0));
    event["lead_extra_ms"] = json!(round3(schedule.playout_lead.as_secs_f64() * 1000.0));
    event["effective_latency_ms"] = json!(round3(
        (baseline + schedule.playout_lead).as_secs_f64() * 1000.0
    ));
    event["lead_ceiling_ms"] = json!(lead.ceiling_ms);
    event["live_lead_supported"] = json!(lead.supported);
    event
}
fn round3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}
/// Extra media lead requested by the adaptive latency ladder, in milliseconds.
///
/// The engine runs one session at a time (the IPC front end serialises `start`),
/// so a process-wide cell keeps `set_lead` from having to thread another parameter
/// through six call sites. Zero means "whatever the timeline needs".
#[derive(Clone, Copy, Default)]
struct LeadRequest {
    ms: i64,
    sequence: u64,
    session_epoch: u64,
    revision: u64,
}
static LEAD_REQUEST: std::sync::Mutex<LeadRequest> = std::sync::Mutex::new(LeadRequest {
    ms: 0,
    sequence: 0,
    session_epoch: 0,
    revision: 0,
});
/// Absolute ceiling for an operator-requested extra lead. The lower session cap
/// is a local policy derived from requested latency, not a measured device buffer.
pub const MAX_LEAD_MS: i64 = 2000;
/// Local headroom above requested latency; receiver capacity is not measured here.
pub const LEAD_HEADROOM_MS: i64 = 100;
fn selected_latency(requested_ms: u32, receiver_min: Option<Duration>, forced: bool) -> Duration {
    let requested = Duration::from_millis(u64::from(requested_ms));
    if forced {
        requested
    } else {
        receiver_min.unwrap_or(requested)
    }
}
/// Bound requested extra lead conservatively using the session's latency settings.
fn lead_ceiling(baseline: Duration) -> i64 {
    (MAX_LEAD_MS - baseline.as_millis().min(i64::MAX as u128) as i64).clamp(0, LEAD_HEADROOM_MS)
}
pub fn request_lead(ms: i64) {
    let mut request = LEAD_REQUEST.lock().unwrap();
    request.ms = ms.clamp(0, MAX_LEAD_MS);
    request.sequence += 1;
    request.revision += 1;
}
pub fn request_lead_for(ms: i64, sequence: u64, epoch: u64) -> Result<()> {
    let mut request = LEAD_REQUEST.lock().unwrap();
    ensure!(
        epoch > 0 && request.session_epoch == epoch,
        "lead stream epoch is no longer active"
    );
    ensure!(
        sequence > 0 && sequence >= request.sequence,
        "stale lead sequence"
    );
    ensure!(
        sequence != request.sequence || ms == request.ms,
        "lead sequence already used"
    );
    request.ms = ms.clamp(0, MAX_LEAD_MS);
    request.sequence = sequence;
    request.revision += 1;
    Ok(())
}
fn lead_request() -> LeadRequest {
    *LEAD_REQUEST.lock().unwrap()
}
pub fn requested_lead() -> i64 {
    lead_request().ms
}
pub fn reset_lead() {
    *LEAD_REQUEST.lock().unwrap() = LeadRequest::default();
}
fn begin_lead(epoch: u64) {
    *LEAD_REQUEST.lock().unwrap() = LeadRequest {
        session_epoch: epoch,
        ..LeadRequest::default()
    };
}
/// Recent socket-write health. This does not prove receiver ownership and cannot
/// override an explicit receiver-initiated TEARDOWN.
const MEDIA_HEALTH_WINDOW: Duration = Duration::from_secs(2);
/// How long a stale PTP offset keeps driving the timeline. The reference
/// implementation freezes drift correction on PTP silence instead of ending the
/// session; ten seconds is our own patience limit before we do end it.
const CLOCK_FREEZE_GRACE: Duration = Duration::from_secs(10);
/// How long a confirmed-ours session may stay paused waiting for PTP to resume.
/// Without a bound a permanently silent PTP path (after we removed the ownership
/// latch) would leave media paused forever; past this point the retryable
/// `clock_lost` fault hands the decision back to the desktop.
const CLOCK_FAULT_LIMIT: Duration = Duration::from_secs(30);
fn clock_fault_expired(since: Instant, now: Instant) -> bool {
    now.saturating_duration_since(since) >= CLOCK_FAULT_LIMIT
}
/// Fresh PTP is necessary but not sufficient to resume media: the ownership
/// probe must also have settled on ours. Keeping this explicit preserves
/// 71da825's invariant, so timing recovery can never outrun a pending takeover
/// adjudication.
fn clock_may_resume(timer: &PtpMaster, members: &[Member], pending: bool) -> bool {
    pending
        && members
            .iter()
            .filter(|m| m.compat.uses_ptp())
            .all(|m| timer.ready(m.peer.host))
        && !group_ownership_uncertain(members)
}
/// Event-channel rebuild budget. Each attempt is a fresh TCP connection with the
/// same key; audio is never touched.
const MAX_EVENT_REBUILD_ATTEMPTS: u8 = 3;
const EVENT_REBUILD_INTERVAL: Duration = Duration::from_secs(2);
const EVENT_REBUILD_STABLE: Duration = Duration::from_secs(5);
const MAX_FINAL_DRAIN: Duration = Duration::from_secs(1);
const DRAIN_POLL: Duration = Duration::from_millis(2);
const OWNERSHIP_CHECK_TIMEOUT: Duration = Duration::from_secs(15);
/// One retry per member: enough to ride out a transient refusal, short enough that
/// a stereo pair does not wait seconds before giving up.
const MEMBER_SETUP_RETRIES: u8 = 1;
const MEMBER_SETUP_RETRY_DELAY: Duration = Duration::from_millis(400);
fn offset_time(base: u64, common: Duration, own: Duration, offset_ms: i32) -> Result<u64> {
    Ok(u64::try_from(
        base as i128 + common.as_nanos() as i128 - own.as_nanos() as i128
            + i128::from(offset_ms) * 1_000_000,
    )?)
}
fn final_drain_deadline(desired_until: Instant, started: Instant) -> Instant {
    desired_until.min(started + MAX_FINAL_DRAIN)
}
fn offset_deadline(base: Instant, lead: Duration, offset_ms: i32) -> Result<Instant> {
    let ns = lead.as_nanos() as i128 + i128::from(offset_ms) * 1_000_000;
    if ns >= 0 {
        base.checked_add(Duration::from_nanos(u64::try_from(ns)?))
    } else {
        base.checked_sub(Duration::from_nanos(u64::try_from(-ns)?))
    }
    .context("invalid media deadline")
}

#[cfg(test)]
#[path = "session_simulation.rs"]
mod simulation;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn forced_latency_keeps_the_requested_value_and_legacy_keeps_negotiation() {
        for requested in [0, 120, 200, 500, 2000] {
            for minimum in [
                None,
                Some(Duration::from_millis(50)),
                Some(Duration::from_millis(200)),
                Some(Duration::from_millis(500)),
            ] {
                assert_eq!(
                    selected_latency(requested, minimum, true),
                    Duration::from_millis(u64::from(requested))
                );
                assert_eq!(
                    selected_latency(requested, minimum, false),
                    minimum.unwrap_or(Duration::from_millis(u64::from(requested)))
                );
            }
        }
    }
    #[test]
    fn forced_group_targets_must_match_but_legacy_values_remain_valid() {
        let mut options: ProbeOptions = serde_json::from_value(json!({
            "peers":[{"host":"127.0.0.1","profile":{"latency_ms":120}},{"host":"127.0.0.2","profile":{"latency_ms":200}}],
            "source":"loopback","duration_ms":0,"latency_ms":120,"gain":0.1
        })).unwrap();
        assert!(!options.force_latency);
        assert!(options.validate_start().is_ok());
        options.force_latency = true;
        assert!(options.validate_start().is_err());
        options.peers[1].profile.latency_ms = Some(120);
        assert!(options.validate_start().is_ok());
    }
    use crate::profile::{
        AIRPLAY2_BIT, Codec, CompatFingerprint, Formats, Profile, Timing, TimingPlan, Transport,
    };
    #[test]
    fn lead_ceiling_bounds_extra_and_total_latency_separately() {
        for baseline in [0, 50, 120, 250, 300] {
            assert_eq!(lead_ceiling(Duration::from_millis(baseline)), 100);
        }
        assert_eq!(lead_ceiling(Duration::from_millis(1950)), 50);
        assert_eq!(lead_ceiling(Duration::from_millis(2000)), 0);
        assert_eq!(lead_ceiling(Duration::from_millis(5000)), 0);
    }
    #[test]
    fn lead_acknowledges_no_ops_clamps_and_rejections_with_actual_runtime() {
        let mut schedule = MediaSchedule::new(Instant::now(), 44_100);
        let mut telemetry = crate::telemetry::SessionTelemetry::new();
        let mut lead = LiveLead {
            supported: true,
            ceiling_ms: 100,
            ..LiveLead::default()
        };
        let baseline = Duration::from_millis(120);
        for (sequence, requested, applied) in [(1, 0, 0), (2, 20, 20), (3, 20, 20), (4, 500, 100)] {
            let reply = lead.apply(
                LeadRequest {
                    ms: requested,
                    sequence,
                    ..LeadRequest::default()
                },
                &mut schedule,
                &mut telemetry,
                baseline,
                &mut [],
            );
            assert_eq!(reply["event"], "lead_changed");
            assert_eq!(reply["sequence"], sequence);
            assert_eq!(reply["session_epoch"], telemetry.session_epoch);
            assert_eq!(reply["requested_ms"], requested);
            assert_eq!(reply["applied_ms"], applied);
            assert_eq!(reply["effective_latency_ms"], 120.0 + applied as f64);
            let periodic = with_lead(
                json!({}),
                &lead,
                &schedule,
                baseline,
                telemetry.session_epoch,
            );
            assert_eq!(periodic["lead_sequence"], reply["sequence"]);
            assert_eq!(
                periodic["effective_latency_ms"],
                reply["effective_latency_ms"]
            );
        }
        assert_eq!(
            telemetry.lead_shift_count, 2,
            "no-op acknowledgements are not timeline changes"
        );
        lead.supported = false;
        let rejected = lead.apply(
            LeadRequest {
                sequence: 5,
                ..LeadRequest::default()
            },
            &mut schedule,
            &mut telemetry,
            baseline,
            &mut [],
        );
        assert_eq!(rejected["event"], "lead_error");
        assert_eq!(rejected["sequence"], 5);
        assert_eq!(lead.sequence, 4);
        assert_eq!(schedule.playout_lead, Duration::from_millis(100));
    }
    #[test]
    fn adaptive_udp_packets_and_sync_keep_sample_identity_and_gain_real_headroom() {
        for rate in [44_100, 48_000] {
            for ptp in [false, true] {
                for offset in [0, -80, 25] {
                    let audio_rx = UdpSocket::bind("127.0.0.1:0").unwrap();
                    let control_rx = UdpSocket::bind("127.0.0.1:0").unwrap();
                    for socket in [&audio_rx, &control_rx] {
                        socket
                            .set_read_timeout(Some(Duration::from_secs(1)))
                            .unwrap();
                    }
                    let mut media = MediaTransport::new(
                        Packetizer::with_rate([7; 32], 100, 0, 1, rate),
                        UdpSocket::bind("127.0.0.1:0").unwrap(),
                        UdpSocket::bind("127.0.0.1:0").unwrap(),
                        control_rx.local_addr().unwrap(),
                    )
                    .unwrap();
                    media.connect_audio(audio_rx.local_addr().unwrap()).unwrap();
                    media.configure_latency(Duration::from_millis(120), true);
                    let start = Instant::now();
                    let base_ns = 1_000_000_000u64;
                    let mut schedule = MediaSchedule::new(start, rate);
                    let common = Duration::from_millis(120 + (-offset).max(0) as u64);
                    let mut buf = [0; 4096];
                    for (index, target) in [120, 140, 160, 200].into_iter().enumerate() {
                        schedule.add_shift_us(
                            (target - 120) * 1_000 - schedule.playout_lead.as_micros() as i64,
                        );
                        let expected_send = start
                            + Duration::from_nanos(
                                index as u64 * FRAMES as u64 * 1_000_000_000 / rate as u64,
                            );
                        assert_eq!(schedule.deadline(), expected_send);
                        let media_time = offset_deadline(
                            schedule.playout_deadline(),
                            common - media.latency(),
                            offset,
                        )
                        .unwrap();
                        let margin = media_time + media.latency() - schedule.deadline();
                        assert_eq!(
                            margin,
                            common
                                + schedule.playout_lead
                                + Duration::from_millis(offset.max(0) as u64)
                                - Duration::from_millis((-offset).max(0) as u64)
                        );
                        let network = offset_time(
                            base_ns
                                + schedule.anchor_shift_ns()
                                + schedule.frames * 1_000_000_000 / rate as u64,
                            common,
                            media.latency(),
                            offset,
                        )
                        .unwrap();
                        media.sync(network, ptp.then_some(7), rate * 120 / 1000, index == 0);
                        let length = control_rx.recv(&mut buf).unwrap();
                        assert_eq!(
                            u32::from_be_bytes(buf[4..8].try_into().unwrap()),
                            index as u32 * FRAMES as u32
                        );
                        if ptp {
                            assert_eq!(length, 28);
                            assert_eq!(
                                u64::from_be_bytes(buf[8..16].try_into().unwrap())
                                    - base_ns
                                    - schedule.frames * 1_000_000_000 / rate as u64,
                                (margin - media.latency()).as_nanos() as u64
                            );
                        } else {
                            assert_eq!(length, 20);
                            assert_eq!(&buf[8..16], &rtp::ntp(network));
                        }
                        media
                            .send(
                                &vec![0; PCM_BYTES],
                                index == 0,
                                expected_send,
                                media_time,
                                &Health::default(),
                            )
                            .unwrap();
                        audio_rx.recv(&mut buf).unwrap();
                        assert_eq!(
                            u16::from_be_bytes(buf[2..4].try_into().unwrap()),
                            100 + index as u16
                        );
                        assert_eq!(
                            u32::from_be_bytes(buf[4..8].try_into().unwrap()),
                            index as u32 * FRAMES as u32
                        );
                        schedule.sent();
                    }
                }
            }
        }
    }
    #[test]
    fn adaptive_standby_restores_initial_target_without_changing_fixed_modes() {
        let mut options = summary_options("", "native_stereo", 0);
        options.latency_ms = 200;
        options.peers[0].profile.latency_ms = Some(200);
        options.adaptive_initial_latency_ms = Some(120);
        reset_adaptive_target(&mut options);
        assert_eq!(options.latency_ms, 200);
        options.adaptive_latency = true;
        reset_adaptive_target(&mut options);
        assert_eq!(options.latency_ms, 120);
        assert_eq!(options.peers[0].profile.latency_ms, Some(120));
    }
    #[test]
    fn member_counters_reach_transport_metrics() {
        let (mut left, _left_receiver, left_server) = local_member();
        let (mut right, _right_receiver, right_server) = local_member();
        left.media.rtx_gap.observe(8.0);
        right.media.rtx_gap.observe(24.0);
        let command = || crate::events::ParsedEvent {
            commands: vec![crate::events::RemoteCommand::Pause],
            volume: None,
            source: None,
        };
        // The inbox keeps the newest 32 commands; the rest are evicted.
        for _ in 0..35 {
            left.health.push_command_for_test(command());
        }
        for _ in 0..33 {
            right.health.push_command_for_test(command());
        }
        let members = vec![left, right];
        let mut telemetry = crate::telemetry::SessionTelemetry::new();
        assert_eq!(telemetry.snapshot()["events_dropped"], 0);
        record_member_counters(&mut telemetry, &members);
        let snapshot = transport_metrics(
            &members,
            &MediaSchedule::new(Instant::now(), 44_100),
            &telemetry,
            Duration::from_millis(200),
            None,
            None,
            &LiveLead::default(),
        );
        assert_eq!(snapshot["event"], "transport_metrics");
        assert_eq!(snapshot["events_dropped"], 4);
        assert_eq!(snapshot["retransmit_gap"]["count"], 2);
        assert_eq!(snapshot["retransmit_gap"]["max_ms"], 24.0);
        // Draining the inbox does not undo the count, and re-recording does
        // not double either counter.
        let _ = members[0].health.commands();
        record_member_counters(&mut telemetry, &members);
        assert_eq!(telemetry.snapshot()["events_dropped"], 4);
        assert_eq!(telemetry.snapshot()["retransmit_gap"]["count"], 2);
        drop(members);
        left_server.join().unwrap();
        right_server.join().unwrap();
    }
    #[test]
    fn alignment_guard_is_not_mistaken_for_an_adaptive_ladder_step() {
        let (mut member, _receiver, server) = local_member();
        member
            .media
            .configure_latency(Duration::from_millis(120), true);
        member.peer.profile.sync_offset_ms = -80;
        let mut schedule = MediaSchedule::new(Instant::now(), 44_100);
        schedule.add_shift(20);
        let telemetry = crate::telemetry::SessionTelemetry::new();
        let lead = LiveLead {
            sequence: 1,
            requested_ms: 20,
            ceiling_ms: 100,
            supported: true,
        };
        let members = vec![member];
        let snapshot = transport_metrics(
            &members,
            &schedule,
            &telemetry,
            Duration::from_millis(200),
            None,
            None,
            &lead,
        );
        assert_eq!(snapshot["baseline_ms"], 120.0);
        assert_eq!(snapshot["effective_latency_ms"], 140.0);
        assert_eq!(snapshot["playout_ms"], 220.0);
        drop(members);
        server.join().unwrap();
    }
    #[test]
    fn group_timing_diagnostic_is_log_only_and_names_every_member() {
        let formats = Formats {
            realtime: Some(1 << 18),
            features: Some(AIRPLAY2_BIT),
            ..Default::default()
        };
        let advertised = Profile::default();
        let homepod = CompatFingerprint::from_evidence(
            formats,
            &advertised,
            &[],
            Some("AudioAccessory5,1"),
            None,
            Some("366.0"),
        );
        // Both members are AirPlay 2 (a legal group); only their solo answers
        // differ, which the group plan resolves to PTP.
        let appletv = CompatFingerprint::from_evidence(
            formats,
            &advertised,
            &[],
            Some("AppleTV6,2"),
            None,
            Some("366.0"),
        );
        let peers: Vec<Peer> = serde_json::from_value(json!([
            {"receiver_id": "left", "host": "127.0.0.2", "profile": {"timing": "auto"}},
            {"receiver_id": "right", "host": "127.0.0.3", "profile": {"timing": "auto"}},
        ]))
        .unwrap();
        let plan = TimingPlan::select(
            &[homepod.timing_evidence(), appletv.timing_evidence()],
            Codec::Auto,
        )
        .unwrap();
        let line = group_timing_diagnostic(&peers, &[homepod.clone(), appletv], plan).unwrap();
        // The content that used to ride on the warning is still available, but
        // as a plain string written to the engine log. It explains the group
        // plan, never a downgrade.
        assert!(line.starts_with("group_timing_plan:"));
        assert!(line.contains("left") && line.contains("right"), "{line}");
        assert!(
            line.contains("one PTP clock domain for the group"),
            "{line}"
        );
        assert!(!line.contains("forced"), "{line}");
        // A group whose members agree on everything has no diagnostic at all.
        let homepod_plan = TimingPlan::select(
            &[homepod.timing_evidence(), homepod.timing_evidence()],
            Codec::Auto,
        )
        .unwrap();
        assert_eq!(
            group_timing_diagnostic(&peers, &[homepod.clone(), homepod], homepod_plan),
            None
        );
    }
    #[test]
    fn a_group_plan_governs_explicit_member_timing() {
        let formats = Formats {
            realtime: Some(1 << 18),
            features: Some(crate::profile::AIRPLAY2_BIT),
            ..Default::default()
        };
        let advertised = Profile::default();
        let appletv = CompatFingerprint::from_evidence(
            formats,
            &advertised,
            &[],
            Some("AppleTV6,2"),
            None,
            Some("366.0"),
        );
        let plan = TimingPlan::new(Timing::Ptp, 2);
        let profile = Profile {
            codec: Codec::Auto,
            transport: Transport::Realtime,
            timing: Timing::Ntp,
            ..Default::default()
        };
        // The group plan wins over the member's explicit request: no second
        // clock domain, and the Apple TV is a PTP participant.
        let compat = appletv
            .negotiate_planned(plan, &profile, 44100, false)
            .unwrap();
        assert!(compat.uses_ptp());
        assert_eq!(compat.timing_protocol(), "PTP");
    }
    // A minimal live-status probe target: one fresh TCP connection, one
    // `GET /info`, one binary plist. `status_flags = None` omits the field.
    fn status_probe_server(status_flags: Option<u64>) -> (SocketAddr, JoinHandle<()>) {
        status_probe_server_seq(vec![status_flags])
    }
    /// Same, but answers one `/info` per entry, each on a fresh connection. A
    /// state-changing verdict (Free / BusyElsewhere) is always confirmed by a
    /// second probe, so tests expecting a verdict need two (or more) entries.
    ///
    /// Q34's TCP liveness probe also connects to this port before each `/info`
    /// probe and closes immediately without a request. Such connections are
    /// skipped: they are not `/info` probes and must not consume a response.
    fn status_probe_server_seq(responses: Vec<Option<u64>>) -> (SocketAddr, JoinHandle<()>) {
        status_probe_server_fields(
            responses
                .into_iter()
                .map(|flags| flags.map(|flags| Value::Integer(flags.into())))
                .collect(),
        )
    }
    fn status_probe_server_fields(responses: Vec<Option<Value>>) -> (SocketAddr, JoinHandle<()>) {
        let (address, worker, _) = counted_status_probe_server(responses);
        (address, worker)
    }
    fn counted_status_probe_server(
        responses: Vec<Option<Value>>,
    ) -> (
        SocketAddr,
        JoinHandle<()>,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = requests.clone();
        let worker = thread::spawn(move || {
            for status_flags in responses {
                loop {
                    let (socket, _) = listener.accept().unwrap();
                    let mut connection =
                        Connection::from_stream(socket, Cancellation::default()).unwrap();
                    let Ok(request) = connection.read() else {
                        // The liveness probe (or any client that hung up): not
                        // an `/info` request.
                        continue;
                    };
                    assert!(request.first.starts_with("GET /info"));
                    count.fetch_add(1, Ordering::Relaxed);
                    let mut body = Dictionary::new();
                    if let Some(flags) = status_flags.clone() {
                        body.insert("statusFlags".into(), flags);
                    }
                    let mut bytes = Vec::new();
                    Value::Dictionary(body)
                        .to_writer_binary(&mut bytes)
                        .unwrap();
                    let response = format!(
                        "RTSP/1.0 200 OK\r\nCSeq: {}\r\nContent-Length: {}\r\n\r\n",
                        request.headers["cseq"],
                        bytes.len()
                    )
                    .into_bytes();
                    let mut response = response;
                    response.extend(bytes);
                    connection.write(&response).unwrap();
                    break;
                }
            }
        });
        (address, worker, requests)
    }
    // Exercises the production media loop and TEARDOWN against two localhost
    // RTSP/UDP peers, with a synthetic capture queue and no HAP/audio devices.
    fn local_member() -> (Member, UdpSocket, JoinHandle<()>) {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_millis(30)))
            .unwrap();
        let (member, worker, _) = local_member_with(receiver.local_addr().unwrap(), None);
        (member, receiver, worker)
    }
    /// The fake receiver answers every request. With `teardown` it also sends an
    /// unsolicited TEARDOWN after the first volume probe and drops the media
    /// socket, which is the offline shape of "another controller took over".
    fn local_member_with(
        receiver_addr: SocketAddr,
        teardown: Option<std::sync::Arc<std::sync::Mutex<Option<UdpSocket>>>>,
    ) -> (
        Member,
        JoinHandle<()>,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        local_member_with_health(receiver_addr, teardown, Health::default())
    }
    fn local_member_with_health(
        receiver_addr: SocketAddr,
        teardown: Option<std::sync::Arc<std::sync::Mutex<Option<UdpSocket>>>>,
        health: Health,
    ) -> (
        Member,
        JoinHandle<()>,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        local_member_with_feedback_drop(receiver_addr, teardown, health, false, None)
    }
    fn local_member_with_feedback_drop(
        receiver_addr: SocketAddr,
        teardown: Option<std::sync::Arc<std::sync::Mutex<Option<UdpSocket>>>>,
        health: Health,
        drop_feedback: bool,
        queued_signal: Option<preemption::Signal>,
    ) -> (
        Member,
        JoinHandle<()>,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let conn =
            Connection::connect(listener.local_addr().unwrap(), Cancellation::default()).unwrap();
        let (socket, _) = listener.accept().unwrap();
        let methods = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = methods.clone();
        let worker = thread::spawn(move || {
            let mut connection = Connection::from_stream(socket, Cancellation::default()).unwrap();
            loop {
                let Ok(request) = connection.read() else {
                    break;
                };
                recorded.lock().unwrap().push(
                    request
                        .first
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .to_owned(),
                );
                if drop_feedback && request.first.starts_with("POST /feedback") {
                    break;
                }
                let body = if request.first.starts_with("GET /info") {
                    let value = dictionary(vec![("initialVolume", Value::Real(-15.0))]);
                    let mut bytes = Vec::new();
                    value.to_writer_binary(&mut bytes).unwrap();
                    bytes
                } else {
                    Vec::new()
                };
                let mut close_header = "";
                if request.first.starts_with("GET /test-peer-end ") {
                    connection
                        .write(b"TEARDOWN rtsp://127.0.0.1/test RTSP/1.0\r\nCSeq: 4242\r\n\r\n")
                        .unwrap();
                } else if request.first.starts_with("GET /test-advisory-close ") {
                    close_header = "Connection: close\r\n";
                } else if request.method() == Some("SET_PARAMETER") {
                    match queued_signal {
                        Some(preemption::Signal::UnexpectedTeardown) => {
                            connection
                                .write(b"TEARDOWN rtsp://127.0.0.1/test RTSP/1.0\r\nCSeq: 4242\r\nContent-Length: 0\r\n\r\n")
                                .unwrap();
                        }
                        Some(preemption::Signal::ConnectionClose) => {
                            close_header = "Connection: close\r\n";
                        }
                        _ => {}
                    }
                }
                let response = format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {}\r\n{close_header}Content-Length: {}\r\n\r\n",
                    request.headers["cseq"],
                    body.len()
                );
                let mut bytes = response.into_bytes();
                bytes.extend(body);
                if connection.write(&bytes).is_err() {
                    break;
                }
                if request.first.starts_with("TEARDOWN ") {
                    break;
                }
                if let Some(slot) = &teardown
                    && request.first.starts_with("POST /feedback")
                {
                    if connection
                        .write(b"TEARDOWN rtsp://127.0.0.1/test RTSP/1.0\r\nCSeq: 4242\r\n\r\n")
                        .is_err()
                    {
                        break;
                    }
                    drop(slot.lock().unwrap().take());
                    // The status probe, not a media-stopped symptom, is the
                    // verdict path exercised by the sender test.
                    break;
                }
            }
        });
        let audio = UdpSocket::bind("127.0.0.1:0").unwrap();
        let control = UdpSocket::bind("127.0.0.1:0").unwrap();
        let media = MediaTransport::new(
            Packetizer::new([7; 32], 1, 0, 1),
            audio,
            control,
            receiver_addr,
        )
        .unwrap();
        let member = Member {
            compat: crate::profile::CompatProfile::unnegotiated(),
            peer: Peer {
                receiver_id: String::new(),
                group_id: None,
                host: "127.0.0.1".parse().unwrap(),
                port,
                codecs: vec![],
                profile: crate::profile::Profile::default(),
                volume: None,
            },
            receiver_ended: conn.receiver_ended(),
            conn: std::sync::Arc::new(std::sync::Mutex::new(conn)),
            events: None,
            feedback: None,
            health,
            media,
            uri: "rtsp://127.0.0.1/test".into(),
            remote_control: 0,
            rtsp_session: None,
            ready: true,
            closed: false,
            session_started: true,
            clock_frozen: false,
            event_addr: None,
            event_key: Vec::new(),
            event_rebuild: EventRebuildBudget::new(Instant::now()),
            preemption: preemption::Tracker::default(),
            preempted: false,
            ownership_uncertain: false,
            ownership_check_started: None,
            probe_task: None,
            event_task: None,
        };
        (member, worker, methods)
    }
    fn finished_probe_task(round: PreemptionRound) -> ProbeTask {
        let worker = thread::spawn(move || round);
        let deadline = Instant::now() + Duration::from_secs(1);
        while !worker.is_finished() {
            assert!(Instant::now() < deadline, "probe task did not finish");
            thread::yield_now();
        }
        ProbeTask {
            stop: Cancellation::default(),
            worker: Some(worker),
            signals: Vec::new(),
        }
    }
    fn wait_for_event_task(member: &Member) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while member.event_task.as_ref().is_some_and(|task| {
            !task
                .worker
                .as_ref()
                .is_some_and(|worker| worker.is_finished())
        }) {
            assert!(Instant::now() < deadline, "event task did not finish");
            thread::sleep(Duration::from_millis(1));
        }
    }
    fn degraded_events_health() -> Health {
        let health = Health::default();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            drop(socket);
        });
        let worker = EventWorker::connect(address, &[9; 32], health.clone()).unwrap();
        server.join().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while health.degraded_channel("events").is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert!(health.degraded_channel("events").is_some());
        drop(worker);
        health
    }
    #[test]
    fn group_stop_preserves_normal_fade_and_teardown() {
        verify_group_shutdown("/test-ordinary", "streaming", true, true);
    }

    #[test]
    fn group_stop_preserves_fade_after_advisory_close() {
        verify_group_shutdown("/test-advisory-close", "streaming", true, true);
    }

    #[test]
    fn group_stop_skips_final_media_and_teardown_after_parsed_peer_end() {
        verify_group_shutdown("/test-peer-end", "streaming", false, false);
    }

    #[test]
    fn group_stop_rechecks_peer_end_after_final_media() {
        verify_group_shutdown("/test-peer-end", "transport_metrics", true, false);
    }

    #[test]
    fn failed_buffered_setup_honors_a_peer_end_across_the_group() {
        use crate::profile::{
            AIRPLAY2_BIT, Codec, CompatFingerprint, Formats, Profile, Timing, Transport,
        };

        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = receiver.local_addr().unwrap();
        let (left, left_server, left_methods) = local_member_with(addr, None);
        let (right, right_server, right_methods) = local_member_with(addr, None);
        let mut members = [left, right];
        let profile = Profile {
            codec: Codec::Auto,
            transport: Transport::Buffered,
            timing: Timing::Auto,
            ..Default::default()
        };
        let formats = Formats {
            realtime: Some(0),
            buffered: Some(crate::rtp::audio_format(true, 44100)),
            features: Some(AIRPLAY2_BIT),
        };
        for member in &mut members {
            member.compat =
                CompatFingerprint::from_evidence(formats, &profile, &[], None, None, Some("366.0"))
                    .negotiate(&profile, 44100, false)
                    .unwrap();
        }
        {
            let mut control = members[1].conn.lock().unwrap();
            control.request("GET", "/test-peer-end", &[], &[]).unwrap();
            assert_eq!(control.take_unsolicited().len(), 1);
        }
        // The first anchor fails before any feedback or volume worker starts.
        let timer = followed_test_clock(&[]);
        let error = send_packets(
            &summary_options("", "native_stereo", 0),
            &Cancellation::default(),
            &std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0)),
            crate::volume::Control::default(),
            None,
            &crate::standby::Control::default(),
            &Clock::new(),
            None,
            &mut members,
            Some(&timer),
            &[],
            None,
            &|_| {},
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "unknown timing peer");
        drop(members);
        for (server, methods) in [(left_server, left_methods), (right_server, right_methods)] {
            server.join().unwrap();
            assert!(!methods.lock().unwrap().iter().any(|m| m == "TEARDOWN"));
        }
    }

    fn verify_group_shutdown(
        path: &str,
        inject_at: &str,
        expect_fade: bool,
        expect_teardown: bool,
    ) {
        let (mut members, receivers): (Vec<_>, Vec<_>) = (0..2)
            .map(|_| {
                let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
                receiver.set_nonblocking(true).unwrap();
                let address = receiver.local_addr().unwrap();
                let (mut member, worker, requests) = local_member_with(address, None);
                member.media.connect_audio(address).unwrap();
                (member, (receiver, worker, requests))
            })
            .unzip();
        // Use the second association. A per-connection shutdown guard alone
        // would still send the first member a stale TEARDOWN.
        let control = members[1].conn.clone();
        let cancel = Cancellation::default();
        let source = crate::live::tests::source();
        let events = std::sync::Mutex::new(Vec::new());
        let result = send_packets(
            &summary_options("", "native_stereo", 0),
            &cancel,
            &std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0)),
            crate::volume::Control::default(),
            Some(&source),
            &crate::standby::Control::default(),
            &Clock::new(),
            None,
            &mut members,
            None,
            &[],
            None,
            &|event| {
                if event["event"] == inject_at {
                    let mut connection = control.lock().unwrap();
                    connection.request("GET", path, &[], &[]).unwrap();
                    if path == "/test-peer-end" {
                        // Draining a request must not reset the final-write guard.
                        let messages = connection.take_unsolicited();
                        assert_eq!(messages.len(), 1);
                        assert_eq!(messages[0].method(), Some("TEARDOWN"));
                    } else if path == "/test-advisory-close" {
                        // Isolate the advisory header from a separately failed
                        // feedback worker, which has its own ownership policy.
                        assert!(connection.take_close_requested());
                    }
                }
                if event["event"] == "streaming" {
                    cancel.cancel();
                }
                events.lock().unwrap().push(event);
            },
        );
        assert!(matches!(result, Ok(StreamEnd::Finished)), "{result:?}");
        let events = events.into_inner().unwrap();
        assert_eq!(
            events
                .iter()
                .any(|e| e["event"] == "timeline_drained" && e["faded"] == true),
            expect_fade
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| e["event"] == "session_summary")
                .count(),
            1
        );
        drop(control);
        drop(members);
        for (receiver, worker, requests) in receivers {
            worker.join().unwrap();
            assert_eq!(receiver.recv(&mut [0; 2048]).is_ok(), expect_fade);
            assert_eq!(
                requests
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|method| *method == "TEARDOWN")
                    .count(),
                expect_teardown as usize
            );
        }
    }

    #[test]
    fn feedback_eof_without_teardown_keeps_the_group_playing() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut left, left_worker, left_methods) = local_member_with_feedback_drop(
            receiver.local_addr().unwrap(),
            None,
            Health::default(),
            true,
            None,
        );
        let (mut right, right_worker, right_methods) =
            local_member_with(receiver.local_addr().unwrap(), None);
        // The left member still holds the session, so one active-session reply
        // is already `OursActive`; no confirmation round is due.
        let (probe_addr, probe_worker) =
            status_probe_server_seq(vec![Some(preemption::RECEIVER_SESSION_ACTIVE)]);
        left.peer.port = probe_addr.port();
        left.media
            .connect_audio(receiver.local_addr().unwrap())
            .unwrap();
        right
            .media
            .connect_audio(receiver.local_addr().unwrap())
            .unwrap();
        left.start_feedback(Instant::now()).unwrap();
        let mut members = vec![left, right];
        let events = std::sync::Mutex::new(Vec::new());
        let result = send_packets(
            &summary_options("", "native_stereo", 4500),
            &Cancellation::default(),
            &std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0.0f32.to_bits())),
            crate::volume::Control::default(),
            None,
            &crate::standby::Control::default(),
            &Clock::new(),
            None,
            &mut members,
            None,
            &vec![0; FRAMES * 2],
            None,
            &|event| events.lock().unwrap().push(event),
        );
        assert!(matches!(&result, Ok(StreamEnd::Finished)), "{result:?}");
        assert!(members.iter().all(|m| m.media.metrics.packets_sent > 0));
        assert!(members.iter().all(|m| !m.preempted));
        assert!(members.iter().all(|m| !m.health.ownership_uncertain()));
        assert!(
            events
                .lock()
                .unwrap()
                .iter()
                .any(|e| e["code"] == "feedback_lost")
        );
        drop(members);
        left_worker.join().unwrap();
        right_worker.join().unwrap();
        probe_worker.join().unwrap();
        // The left control connection died with its feedback probe, so no
        // TEARDOWN can reach it; the right member proves the session is still
        // torn down instead of being leaked.
        assert!(!left_methods.lock().unwrap().iter().any(|m| m == "TEARDOWN"));
        assert_eq!(
            right_methods
                .lock()
                .unwrap()
                .iter()
                .filter(|m| *m == "TEARDOWN")
                .count(),
            1,
            "a degraded feedback channel must not leak the session"
        );
    }
    #[test]
    fn clock_loss_with_a_locally_held_session_stays_ours() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut member, worker, methods) = local_member_with(receiver.local_addr().unwrap(), None);
        // Local RTP is healthy, so the first `OursActive` reply is a verdict;
        // `BusyElsewhere` is not even considered.
        let (addr, probe_worker) =
            status_probe_server_seq(vec![Some(preemption::RECEIVER_SESSION_ACTIVE)]);
        member.peer.port = addr.port();
        member
            .health
            .preemption_signal(preemption::Signal::ClockLost);
        let now = Instant::now();
        let (poll, _) = member.poll_preemption(&Cancellation::default(), now, &|_| {});
        assert!(matches!(poll, PreemptionPoll::None));
        assert!(!member.ownership_uncertain);
        assert!(!member.health.ownership_uncertain());
        // Confirmed ours: an ordinary close must tear the session down again
        // instead of leaking it on the receiver.
        member.close();
        drop(member);
        worker.join().unwrap();
        probe_worker.join().unwrap();
        assert_eq!(
            methods
                .lock()
                .unwrap()
                .iter()
                .filter(|m| *m == "TEARDOWN")
                .count(),
            1
        );
    }
    #[test]
    fn clock_warning_retains_the_original_fault_and_host() {
        let fault = clock_warning("192.0.2.1");
        assert_eq!(fault["host"], "192.0.2.1");
        assert_eq!(fault["fault_code"], "clock_lost");
        assert_eq!(fault["recovered"], false);
    }
    #[test]
    fn a_confirmed_clock_fault_expires_at_the_retry_boundary() {
        let since = Instant::now();
        assert!(!clock_fault_expired(
            since,
            since + CLOCK_FAULT_LIMIT - Duration::from_millis(1)
        ));
        assert!(clock_fault_expired(since, since + CLOCK_FAULT_LIMIT));
    }
    fn followed_test_clock(hosts: &[IpAddr]) -> PtpMaster {
        PtpMaster::from_sockets(
            hosts.to_vec(),
            hosts.to_vec(),
            Clock::new(),
            UdpSocket::bind("127.0.0.1:0").unwrap(),
            UdpSocket::bind("127.0.0.1:0").unwrap(),
        )
        .unwrap()
    }
    fn replay_ready_clock(timer: &PtpMaster, hosts: &[IpAddr], first_seq: u16, offset: u64) {
        let now = Instant::now();
        for index in 0..3u16 {
            let at = now - Duration::from_millis(u64::from(2 - index) * 150);
            for host in hosts {
                timer.replay_exchange(*host, first_seq + index, offset, at);
            }
        }
        assert!(hosts.iter().all(|host| timer.ready(*host)));
    }
    #[test]
    fn a_recent_exchange_without_a_mapping_pauses_the_group_before_sync() {
        verify_missing_receiver_mapping(false);
    }

    #[test]
    fn losing_a_mapping_during_group_sync_starts_the_same_ownership_check() {
        verify_missing_receiver_mapping(true);
    }

    fn verify_missing_receiver_mapping(during_sync: bool) {
        let hosts = ["127.0.0.1".parse().unwrap(), "127.0.0.2".parse().unwrap()];
        let timer = followed_test_clock(&hosts);
        let (mut members, peers): (Vec<_>, Vec<_>) = hosts
            .iter()
            .map(|&host| {
                let (mut member, receiver, server) = local_member();
                member.peer.host = host;
                member.compat = crate::profile::CompatProfile::derive(
                    &dictionary(vec![]),
                    &Profile {
                        timing: Timing::Ptp,
                        ..Default::default()
                    },
                    &[],
                    44100,
                    true,
                )
                .unwrap();
                member
                    .media
                    .connect_audio(receiver.local_addr().unwrap())
                    .unwrap();
                (member, (receiver, server))
            })
            .unzip();
        let cancel = Cancellation::default();
        let events = std::sync::Mutex::new(Vec::new());
        let jump = |host| {
            timer.replay_exchange(host, 3, 11_000_000, Instant::now());
            assert!(!timer.ready(host));
        };
        let result = send_packets(
            &summary_options("", "native_stereo", 2000),
            &cancel,
            &std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0)),
            crate::volume::Control::default(),
            None,
            &crate::standby::Control::default(),
            &Clock::new(),
            None,
            &mut members,
            Some(&timer),
            &[],
            None,
            &|event| {
                if event["event"] == "streaming" {
                    replay_ready_clock(&timer, &hosts, 0, 1_000_000);
                    // Only the first member has published a mapping it can freeze.
                    timer.timeline(hosts[0], 1_000_000_000).unwrap();
                    jump(hosts[0]);
                    if !during_sync {
                        jump(hosts[1]);
                    }
                } else if during_sync && event["code"] == "clock_frozen" {
                    // The first sync has passed the group availability check.
                    jump(hosts[1]);
                } else if event["code"] == "recovery_original_fault" {
                    cancel.cancel();
                }
                events.lock().unwrap().push(event);
            },
        );
        assert!(matches!(result, Ok(StreamEnd::Finished)), "{result:?}");
        assert!(cancel.is_cancelled());
        let events = events.into_inner().unwrap();
        assert_eq!(
            events.iter().any(|e| e["code"] == "clock_frozen"),
            during_sync
        );
        let loss = events
            .iter()
            .find(|e| e["code"] == "recovery_original_fault")
            .unwrap();
        assert_eq!(loss["fault_code"], "clock_lost");
        assert_eq!(loss["host"], hosts[1].to_string());
        for member in &members {
            assert_eq!(member.media.metrics.packets_sent, 0);
            assert_eq!(
                member.health.take_preemption_signals(),
                vec![preemption::Signal::ClockLost]
            );
        }
        drop(members);
        for (_receiver, server) in peers {
            server.join().unwrap();
        }
    }

    #[test]
    fn offset_jump_within_grace_keeps_media_and_does_not_probe_ownership() {
        let (mut member, receiver, server) = local_member();
        member.compat = crate::profile::CompatProfile::derive(
            &dictionary(vec![]),
            &Profile {
                timing: Timing::Ptp,
                ..Default::default()
            },
            &[],
            44100,
            true,
        )
        .unwrap();
        let host = member.peer.host;
        member
            .media
            .connect_audio(receiver.local_addr().unwrap())
            .unwrap();
        let timer = std::sync::Arc::new(followed_test_clock(&[host]));
        replay_ready_clock(&timer, &[host], 0, 1_000_000);
        timer.timeline(host, 1_000_000_000).unwrap();
        let (frozen, resume) = std::sync::mpsc::channel();
        let recovery_timer = timer.clone();
        let recovery = thread::spawn(move || {
            resume.recv_timeout(Duration::from_secs(2)).unwrap();
            thread::sleep(Duration::from_millis(310));
            replay_ready_clock(&recovery_timer, &[host], 4, 11_000_000);
        });
        let mut members = vec![member];
        let events = std::sync::Mutex::new(Vec::new());
        let result = send_packets(
            &summary_options("", "single", 1200),
            &Cancellation::default(),
            &std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0.0f32.to_bits())),
            crate::volume::Control::default(),
            None,
            &crate::standby::Control::default(),
            &Clock::new(),
            None,
            &mut members,
            Some(&timer),
            &vec![0; FRAMES * 2],
            None,
            &|event| {
                if event["event"] == "streaming" {
                    timer.replay_exchange(host, 3, 11_000_000, Instant::now());
                    assert!(!timer.ready(host));
                } else if event["code"] == "clock_frozen" && event["recovered"] == false {
                    // Re-converge in the background while media keeps using
                    // its frozen mapping, without stalling the sender itself.
                    frozen.send(()).unwrap();
                }
                events.lock().unwrap().push(event);
            },
        );
        recovery.join().unwrap();
        assert!(result.is_ok(), "{result:?}");
        assert!(members[0].media.metrics.packets_sent > 0);
        assert!(!members[0].ownership_uncertain);
        assert!(!members[0].health.ownership_uncertain());
        assert!(members[0].probe_task.is_none());
        let events = events.lock().unwrap();
        for recovered in [false, true] {
            assert!(
                events
                    .iter()
                    .any(|e| e["code"] == "clock_frozen" && e["recovered"] == recovered)
            );
        }
        assert!(
            !events
                .iter()
                .any(|e| e["code"] == "recovery_original_fault")
        );
        drop(events);
        drop(members);
        drop(receiver);
        server.join().unwrap();
    }

    fn observe_group_audio(
        receivers: &[UdpSocket],
        cancel: &Cancellation,
    ) -> std::io::Result<usize> {
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut heard = 0;
        let mut packet = [0; 4096];
        for receiver in receivers {
            loop {
                if cancel.is_cancelled() || Instant::now() >= deadline {
                    return Ok(heard);
                }
                match receiver.recv(&mut packet) {
                    // The fixture sends sync and audio to the same socket.
                    Ok(n) if n >= 12 && packet[0] >> 6 == 2 && packet[1] & 0x7f == 96 => {
                        heard += 1;
                        break;
                    }
                    Ok(_) => {}
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(heard)
    }

    #[test]
    fn confirmed_ours_resumes_after_clock_recovery_but_a_teardown_still_yields() {
        for signal in [
            None,
            Some(preemption::Signal::FeedbackLost),
            Some(preemption::Signal::UnexpectedTeardown),
        ] {
            // Both members probe the same port on different loopback
            // addresses, so the fake status server must listen on the
            // wildcard, not only on 127.0.0.1.
            let listener = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let probe_port = listener.local_addr().unwrap().port();
            let probe_stop = Cancellation::default();
            let stop = probe_stop.clone();
            let probe_server = thread::spawn(move || {
                while !stop.is_cancelled() {
                    let socket = match listener.accept() {
                        Ok((socket, _)) => socket,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(1));
                            continue;
                        }
                        Err(error) => panic!("status probe accept failed: {error}"),
                    };
                    let mut conn = Connection::from_stream(socket, stop.clone()).unwrap();
                    let Ok(request) = conn.read() else { continue };
                    assert!(request.first.starts_with("GET /info"));
                    let mut body = Vec::new();
                    dictionary(vec![(
                        "statusFlags",
                        Value::Integer(preemption::RECEIVER_SESSION_ACTIVE.into()),
                    )])
                    .to_writer_binary(&mut body)
                    .unwrap();
                    let mut response = format!(
                        "RTSP/1.0 200 OK\r\nCSeq: {}\r\nContent-Length: {}\r\n\r\n",
                        request.headers["cseq"],
                        body.len()
                    )
                    .into_bytes();
                    response.extend(body);
                    let _ = conn.write(&response);
                }
            });
            let mut members = Vec::new();
            let mut servers = Vec::new();
            let mut health = Vec::new();
            for host in ["127.0.0.1", "127.0.0.2"] {
                let (mut member, receiver, server) = local_member();
                member.peer.host = host.parse().unwrap();
                member.peer.port = probe_port;
                member
                    .media
                    .connect_audio(receiver.local_addr().unwrap())
                    .unwrap();
                member.compat = crate::profile::CompatProfile::derive(
                    &dictionary(vec![]),
                    &Profile {
                        timing: Timing::Ptp,
                        ..Default::default()
                    },
                    &[],
                    44100,
                    true,
                )
                .unwrap();
                // Keep the receiver and RTSP worker alive until media stops.
                servers.push((receiver, server));
                health.push(member.health.clone());
                members.push(member);
            }
            let hosts: Vec<_> = members.iter().map(|m| m.peer.host).collect();
            let timer = followed_test_clock(&hosts);
            let events = std::sync::Mutex::new(Vec::new());
            let receivers: Vec<_> = servers
                .iter()
                .map(|(rx, _)| rx.try_clone().unwrap())
                .collect();
            let cancel = Cancellation::default();
            let observer = thread::spawn({
                let cancel = cancel.clone();
                move || {
                    let received = observe_group_audio(&receivers, &cancel);
                    cancel.cancel();
                    received
                }
            });
            // Ownership recovery uses the streaming scheduler. End the successful
            // case once both peers have received audio after the ownership check.
            let result = send_packets(
                &summary_options("", "native_stereo", 0),
                &cancel,
                &std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0.0f32.to_bits())),
                crate::volume::Control::default(),
                None,
                &crate::standby::Control::default(),
                &Clock::new(),
                None,
                &mut members,
                Some(&timer),
                &vec![0; FRAMES * 2],
                None,
                &|event| {
                    if event["code"] == "recovery_original_fault" && event["recovered"] == false {
                        // Make every required clock ready before the next
                        // media-loop iteration consumes the ClockLost signal.
                        replay_ready_clock(&timer, &hosts, 0, 1_000_000);
                        if let Some(signal) = signal {
                            health[0].preemption_signal(signal);
                        }
                    }
                    events.lock().unwrap().push(event);
                },
            );
            cancel.cancel();
            let received = observer.join().unwrap();
            let media: Vec<_> = members
                .iter()
                .map(|m| m.media.metrics.packets_sent)
                .collect();
            let uncertain: Vec<_> = members
                .iter()
                .map(|m| m.health.ownership_uncertain())
                .collect();
            drop(members);
            probe_stop.cancel();
            probe_server.join().unwrap();
            for (receiver, server) in servers {
                drop(receiver);
                server.join().unwrap();
            }
            let received = received.unwrap();
            let teardown = matches!(signal, Some(preemption::Signal::UnexpectedTeardown));
            if teardown {
                let fault = result.unwrap_err().downcast::<Fault>().unwrap();
                assert_eq!(fault.code, "preempted");
                assert!(!fault.retryable);
                assert_eq!(received, 0);
                assert!(media.iter().all(|&sent| sent == 0));
                assert!(uncertain[0]);
            } else {
                assert!(matches!(&result, Ok(StreamEnd::Finished)), "{result:?}");
                assert_eq!(
                    received,
                    hosts.len(),
                    "both receivers must receive RTP audio"
                );
                assert!(media.iter().all(|&sent| sent > 0));
                assert!(uncertain.iter().all(|&flag| !flag));
            }
            let events = events.into_inner().unwrap();
            let loss = events
                .iter()
                .position(|e| e["code"] == "recovery_original_fault" && e["recovered"] == false)
                .expect("clock loss must enter ownership recovery");
            let ready = events
                .iter()
                .position(|e| e["event"] == "clock_status" && e["phase"] == "ready");
            let recovered = events
                .iter()
                .position(|e| e["code"] == "recovery_original_fault" && e["recovered"] == true);
            let decision = events
                .iter()
                .any(|e| e["event"] == "warning" && e["code"] == "recovery_decision");
            if teardown {
                assert!(ready.is_none() && recovered.is_none());
                assert!(decision);
            } else {
                let ready = ready.expect("ownership confirmed and clock ready");
                let recovered = recovered.expect("clock recovery reported");
                assert!(loss < ready && ready < recovered);
                assert!(!decision);
            }
        }
    }

    #[test]
    fn finished_ownership_probe_preserves_newer_loss_until_the_next_poll() {
        use preemption::Signal;
        for (signal, pending) in [
            (Signal::ConnectionClose, false),
            (Signal::FeedbackLost, true),
            (Signal::ClockLost, true),
            (Signal::UnexpectedTeardown, true),
        ] {
            let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
            let (mut member, worker, methods) =
                local_member_with(receiver.local_addr().unwrap(), None);
            let now = Instant::now();
            member.health.preemption_signal(Signal::ClockLost);
            member.ownership_uncertain = true;
            member.ownership_check_started = Some(now);
            let round = PreemptionRound {
                media_healthy: true,
                signals: member.health.take_preemption_signals(),
                probe: Some(RoundProbe {
                    liveness: preemption::ReceiverLiveness::Alive,
                    result: Ok(preemption::ProbeReport {
                        outcome: preemption::ProbeOutcome::OursActive,
                        status_flags: Some(preemption::RECEIVER_SESSION_ACTIVE),
                        status_flags_state: preemption::StatusFlagsState::Present,
                    }),
                    we_hold_session: true,
                }),
            };
            // A worker reports a new symptom after the probe took its inputs.
            member.health.preemption_signal(signal);
            let (poll, _) = member.apply_preemption(round, now, &|_| {}, false);
            // Stop before the sender has another chance to drain the signal.
            member.close();
            let health = member.health.clone();
            let started = member.ownership_check_started;
            drop(member);
            worker.join().unwrap();
            assert_eq!(
                methods.lock().unwrap().iter().any(|m| m == "TEARDOWN"),
                !pending,
                "{signal:?}"
            );
            assert_eq!(matches!(poll, PreemptionPoll::Waiting), pending);
            assert_eq!(started, pending.then_some(now));
            assert_eq!(health.ownership_uncertain(), pending);
            assert_eq!(health.take_preemption_signals(), vec![signal]);
        }
    }
    #[test]
    fn fresh_ptp_resumes_only_after_the_ownership_latch_is_cleared() {
        let (mut member, receiver, server) = local_member();
        member.compat = crate::profile::CompatProfile::derive(
            &dictionary(vec![]),
            &Profile {
                timing: Timing::Ptp,
                ..Default::default()
            },
            &[],
            44100,
            true,
        )
        .unwrap();
        let host = member.peer.host;
        let timer = followed_test_clock(&[host]);
        replay_ready_clock(&timer, &[host], 0, 1_000_000);
        let mut members = vec![member];
        // No fault, no resume.
        assert!(!clock_may_resume(&timer, &members, false));
        // Fresh PTP while the ownership probe is still unresolved must not
        // resume media: this preserves 71da825's "timing is not ownership".
        members[0].ownership_uncertain = true;
        members[0]
            .health
            .preemption_signal(preemption::Signal::ClockLost);
        assert!(!clock_may_resume(&timer, &members, true));
        members[0].ownership_uncertain = false;
        members[0].health.clear_ownership_uncertain();
        assert!(!clock_may_resume(&timer, &members, true));
        assert_eq!(
            members[0].health.take_preemption_signals(),
            vec![preemption::Signal::ClockLost]
        );
        assert!(members[0].health.try_clear_ownership_uncertain());
        assert!(clock_may_resume(&timer, &members, true));
        // RTSP has parsed the receiver's TEARDOWN but the feedback worker
        // has not yet published the signal to Health.
        members[0].receiver_ended.store(true, Ordering::Release);
        assert!(!clock_may_resume(&timer, &members, true));
        drop(members);
        drop(receiver);
        server.join().unwrap();
    }
    #[test]
    fn public_ownership_clear_preserves_queued_loss() {
        let health = Health::default();
        health.preemption_signal(preemption::Signal::UnexpectedTeardown);
        health.clear_ownership_uncertain();
        assert!(health.ownership_uncertain());
        assert_eq!(
            health.take_preemption_signals(),
            vec![preemption::Signal::UnexpectedTeardown]
        );
        health.clear_ownership_uncertain();
        assert!(!health.ownership_uncertain());
    }

    #[test]
    fn a_finished_ownership_probe_does_not_clear_a_newer_teardown() {
        let (mut member, _, worker) = local_member();
        let now = Instant::now();
        member.ownership_uncertain = true;
        member.ownership_check_started = Some(now);
        let round = PreemptionRound {
            media_healthy: true,
            signals: vec![preemption::Signal::ClockLost],
            probe: Some(RoundProbe {
                liveness: preemption::ReceiverLiveness::Alive,
                result: Ok(preemption::ProbeReport {
                    outcome: preemption::ProbeOutcome::OursActive,
                    status_flags: Some(preemption::RECEIVER_SESSION_ACTIVE),
                    status_flags_state: preemption::StatusFlagsState::Present,
                }),
                we_hold_session: true,
            }),
        };
        member
            .health
            .preemption_signal(preemption::Signal::UnexpectedTeardown);

        let (poll, _) = member.apply_preemption(round, now, &|_| {}, false);

        assert!(matches!(poll, PreemptionPoll::Waiting));
        assert!(member.ownership_uncertain);
        assert!(member.health.ownership_uncertain());
        assert_eq!(member.ownership_check_started, Some(now));
        assert_eq!(
            member.health.take_preemption_signals(),
            vec![preemption::Signal::UnexpectedTeardown]
        );
        drop(member);
        worker.join().unwrap();
    }

    #[test]
    fn final_drain_stops_between_members_when_a_receiver_ends_the_session() {
        let (first, _left, left_server) = local_member();
        let (second, _right, right_server) = local_member();
        let mut members = [first, second];
        let mut serviced = 0;
        assert!(service_final_drain(&mut members, |_| {
            serviced += 1;
            true
        }));
        assert_eq!(serviced, 2);
        serviced = 0;
        assert!(!service_final_drain(&mut members, |member| {
            serviced += 1;
            member.receiver_ended.store(true, Ordering::Release);
            true
        }));
        assert_eq!(serviced, 1);
        drop(members);
        left_server.join().unwrap();
        right_server.join().unwrap();
    }

    #[test]
    fn clock_failure_with_a_held_session_waits_for_timing_instead_of_yielding_ownership() {
        let (mut member, receiver, server) = local_member();
        member.compat = crate::profile::CompatProfile::derive(
            &dictionary(vec![]),
            &crate::profile::Profile {
                timing: crate::profile::Timing::Ptp,
                ..Default::default()
            },
            &[],
            44100,
            true,
        )
        .unwrap();
        member
            .media
            .connect_audio(receiver.local_addr().unwrap())
            .unwrap();
        // Locally held: one active-session reply is a verdict, not a busy
        // confirmation.
        let (addr, probe_server) =
            status_probe_server_seq(vec![Some(preemption::RECEIVER_SESSION_ACTIVE)]);
        member.peer.port = addr.port();
        let clock = Clock::new();
        let timer = PtpMaster::from_sockets(
            vec![],
            vec![],
            clock.clone(),
            UdpSocket::bind("127.0.0.1:0").unwrap(),
            UdpSocket::bind("127.0.0.1:0").unwrap(),
        )
        .unwrap();
        let mut members = vec![member];
        let events = std::sync::Mutex::new(Vec::new());
        let result = send_packets(
            &summary_options("", "single", 4000),
            &Cancellation::default(),
            &std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0.0f32.to_bits())),
            crate::volume::Control::default(),
            Some(&crate::live::tests::source()),
            &crate::standby::Control::default(),
            &clock,
            None,
            &mut members,
            Some(&timer),
            &vec![0; FRAMES * 2],
            None,
            &|e| events.lock().unwrap().push(e),
        );
        assert!(matches!(&result, Ok(StreamEnd::Finished)), "{result:?}");
        assert_eq!(members[0].media.metrics.packets_sent, 0);
        assert!(!members[0].ownership_uncertain);
        assert!(!members[0].health.ownership_uncertain());
        let events = events.lock().unwrap();
        assert!(!events.iter().any(|e| e["event"] == "timeline_drained"));
        assert!(
            events
                .iter()
                .any(|e| e["code"] == "recovery_original_fault" && e["fault_code"] == "clock_lost")
        );
        assert!(
            !events
                .iter()
                .any(|e| e["event"] == "warning" && e["code"] == "recovery_decision"),
            "a locally held session has no ownership verdict to yield on"
        );
        assert!(
            !events
                .iter()
                .any(|e| e["event"] == "clock_status" && e["phase"] == "ready")
        );
        drop(events);
        drop(members);
        server.join().unwrap();
        probe_server.join().unwrap();
    }
    #[test]
    fn cancelling_during_clock_ownership_check_does_not_send_a_final_packet() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_millis(30)))
            .unwrap();
        let (mut member, server, methods) = local_member_with(receiver.local_addr().unwrap(), None);
        member.compat = crate::profile::CompatProfile::derive(
            &dictionary(vec![]),
            &crate::profile::Profile {
                timing: crate::profile::Timing::Ptp,
                ..Default::default()
            },
            &[],
            44100,
            true,
        )
        .unwrap();
        member
            .media
            .connect_audio(receiver.local_addr().unwrap())
            .unwrap();
        let clock = Clock::new();
        let timer = PtpMaster::from_sockets(
            vec![],
            vec![],
            clock.clone(),
            UdpSocket::bind("127.0.0.1:0").unwrap(),
            UdpSocket::bind("127.0.0.1:0").unwrap(),
        )
        .unwrap();
        let source = crate::live::tests::source();
        let cancel = Cancellation::default();
        let mut members = vec![member];
        let events = std::sync::Mutex::new(Vec::new());
        let ended = send_packets(
            &summary_options("", "single", 0),
            &cancel,
            &std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0.0f32.to_bits())),
            crate::volume::Control::default(),
            Some(&source),
            &crate::standby::Control::default(),
            &clock,
            None,
            &mut members,
            Some(&timer),
            &[],
            None,
            &|event| {
                if event["code"] == "recovery_original_fault" && event["fault_code"] == "clock_lost"
                {
                    cancel.cancel();
                }
                events.lock().unwrap().push(event);
            },
        )
        .unwrap();
        assert!(matches!(ended, StreamEnd::Finished));
        assert!(cancel.is_cancelled());
        assert!(members[0].closed);
        assert!(members[0].health.ownership_uncertain());
        let events = events.into_inner().unwrap();
        assert!(
            !events
                .iter()
                .any(|event| event["event"] == "timeline_drained")
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event["event"] == "session_summary")
                .count(),
            1
        );
        assert!(receiver.recv(&mut [0; 2048]).is_err());
        drop(members);
        server.join().unwrap();
        assert!(
            !methods
                .lock()
                .unwrap()
                .iter()
                .any(|method| method == "TEARDOWN")
        );
    }

    #[test]
    fn ownership_probe_timeout_and_deadline_never_authorize_recovery() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut member, server, _) = local_member_with(receiver.local_addr().unwrap(), None);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        member.peer.port = listener.local_addr().unwrap().port();
        let probe_server = thread::spawn(move || {
            let (liveness, _) = listener.accept().unwrap();
            drop(liveness);
            let (socket, _) = listener.accept().unwrap();
            let mut conn = Connection::from_stream(socket, Cancellation::default()).unwrap();
            assert!(conn.read().unwrap().first.starts_with("GET /info"));
            assert!(conn.read().is_err()); // requester closes after its bounded timeout
        });
        member
            .health
            .preemption_signal(preemption::Signal::FeedbackLost);
        // Let the media-health window expire so the timed-out probe follows the
        // fail-closed path instead of the "healthy RTP, keep ours" shortcut.
        let now = Instant::now() + MEDIA_HEALTH_WINDOW;
        assert!(
            matches!(member.poll_preemption(&Cancellation::default(), now, &|_| {}).0,
            PreemptionPoll::Yield(ref f) if f.code == "ownership_unconfirmed" && !f.retryable)
        );
        drop(member);
        server.join().unwrap();
        probe_server.join().unwrap();

        let (mut member, _, server) = local_member();
        member.ownership_check_started = Some(now);
        let round = PreemptionRound {
            media_healthy: true,
            signals: vec![],
            probe: None,
        };
        assert!(
            matches!(member.apply_preemption(round, now + Duration::from_secs(15), &|_| {}, false).0,
            PreemptionPoll::Yield(ref f) if f.code == "ownership_unconfirmed" && !f.retryable)
        );
        drop(member);
        server.join().unwrap();
    }
    #[test]
    fn automatic_session_stops_after_busy_or_cancelled_first_round() {
        let busy = preemption::RECEIVER_SESSION_ACTIVE;
        for (first, next) in [(busy, 0), (busy, busy), (0, 0)] {
            let (addr, server) = status_probe_server_seq(vec![Some(first), Some(next)]);
            let mut options = summary_options("guard", "single", 100);
            options.intent = StartIntent::Automatic;
            options.peers[0].port = addr.port();
            let stop = Cancellation::default();
            let equalizer =
                crate::equalizer::Control::new(options.equalizer, options.sample_rate).unwrap();
            let events = std::sync::Mutex::new(Vec::new());
            let result = run_session(
                options,
                stop.clone(),
                Default::default(),
                crate::volume::Control::default(),
                equalizer,
                |event| {
                    if event["code"] == "automatic_start_probe" {
                        events.lock().unwrap().push(event);
                        if first == 0 {
                            stop.cancel();
                        }
                    }
                },
                (Clock::new(), None),
            );
            let error = result.unwrap_err();
            if first == 0 {
                assert!(matches!(
                    error.downcast_ref::<crate::rtsp::WireError>(),
                    Some(crate::rtsp::WireError::Cancelled)
                ));
            } else {
                let fault = error.downcast::<Fault>().unwrap();
                assert_eq!(fault.reason.as_deref(), Some("busy_elsewhere"));
                assert!(!fault.retryable);
            }
            let events = events.into_inner().unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0]["round"], 1);
            assert_eq!(events[0]["automatic_recovery_allowed"], false);

            // The scripted server accepts only GET /info. Its second response
            // must still be available to this independent observer.
            let report = preemption::probe_report(
                addr,
                &Cancellation::default(),
                preemption::PROBE_TIMEOUT,
                false,
            )
            .unwrap();
            assert_eq!(report.status_flags, Some(next));
            server.join().unwrap();
        }
    }
    #[test]
    fn automatic_start_requires_two_free_rounds_for_every_receiver() {
        for blocked in [None, Some(0), Some(preemption::RECEIVER_SESSION_ACTIVE)] {
            let (left_addr, left_server) = status_probe_server_seq(vec![Some(0), Some(0)]);
            let right_responses = if blocked == Some(0) {
                vec![Some(0), Some(0)]
            } else {
                vec![Some(0), blocked]
            };
            let (right_addr, right_server) = status_probe_server_seq(right_responses);
            let peers: Vec<Peer> = [left_addr, right_addr]
                .into_iter()
                .map(|addr| Peer {
                    receiver_id: String::new(),
                    group_id: None,
                    host: addr.ip(),
                    port: addr.port(),
                    codecs: vec![],
                    profile: Default::default(),
                    volume: None,
                })
                .collect();
            let result = require_free_receivers(&peers, &Cancellation::default(), &|_| {});
            if blocked == Some(0) {
                assert!(result.is_ok());
            } else {
                assert_eq!(
                    result.unwrap_err().downcast::<Fault>().unwrap().code,
                    "ownership_unconfirmed"
                );
            }
            left_server.join().unwrap();
            right_server.join().unwrap();
        }
    }
    #[test]
    fn a_preempted_member_closes_without_sending_a_teardown() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut member, worker, methods) = local_member_with(receiver.local_addr().unwrap(), None);
        member.preempted = true;
        member.close();
        drop(member);
        worker.join().unwrap();
        assert!(
            !methods.lock().unwrap().iter().any(|m| m == "TEARDOWN"),
            "the receiver that took the session over must not get a TEARDOWN back"
        );
    }
    #[test]
    fn stopping_before_ownership_signals_are_polled_skips_stale_teardown() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut member, worker, methods) = local_member_with(receiver.local_addr().unwrap(), None);
        member
            .health
            .preemption_signal(preemption::Signal::FeedbackLost);
        member.health.take_preemption_signals();
        assert!(member.health.ownership_uncertain());
        member.close();
        drop(member);
        worker.join().unwrap();
        assert!(!methods.lock().unwrap().iter().any(|m| m == "TEARDOWN"));
    }

    #[test]
    fn stop_checks_group_ownership_before_the_fade_and_again_before_teardown() {
        for (signal_at, expect_fade) in [("streaming", false), ("transport_metrics", true)] {
            let (mut members, receivers): (Vec<_>, Vec<_>) = (0..2)
                .map(|_| {
                    let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
                    receiver
                        .set_read_timeout(Some(Duration::from_millis(30)))
                        .unwrap();
                    let address = receiver.local_addr().unwrap();
                    let (mut member, server, methods) = local_member_with(address, None);
                    member.media.connect_audio(address).unwrap();
                    (member, (receiver, server, methods))
                })
                .unzip();
            let health = members[0].health.clone();
            let cancel = Cancellation::default();
            let source = crate::live::tests::source();
            let saw_drain = std::sync::atomic::AtomicBool::new(false);
            let ended = send_packets(
                &summary_options("", "native_stereo", 0),
                &cancel,
                &std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0.0f32.to_bits())),
                crate::volume::Control::default(),
                Some(&source),
                &crate::standby::Control::default(),
                &Clock::new(),
                None,
                &mut members,
                None,
                &[],
                None,
                &|event| {
                    if event["event"] == signal_at {
                        health.preemption_signal(preemption::Signal::FeedbackLost);
                    }
                    if event["event"] == "streaming" {
                        cancel.cancel();
                    }
                    if event["event"] == "timeline_drained" {
                        saw_drain.store(true, Ordering::Relaxed);
                    }
                },
            )
            .unwrap();
            assert!(matches!(ended, StreamEnd::Finished));
            assert!(health.ownership_uncertain());
            drop(members);
            for (receiver, server, methods) in receivers {
                server.join().unwrap();
                assert_eq!(
                    receiver.recv(&mut [0; 2048]).is_ok(),
                    expect_fade,
                    "signal during {signal_at}"
                );
                assert!(
                    !methods
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|method| method == "TEARDOWN"),
                    "signal during {signal_at} must suppress TEARDOWN for both members"
                );
            }
            assert_eq!(saw_drain.load(Ordering::Relaxed), expect_fade);
        }
    }

    #[test]
    fn a_normal_member_close_still_sends_teardown() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut member, worker, methods) = local_member_with(receiver.local_addr().unwrap(), None);
        member.close();
        drop(member);
        worker.join().unwrap();
        assert_eq!(
            methods
                .lock()
                .unwrap()
                .iter()
                .filter(|m| *m == "TEARDOWN")
                .count(),
            1
        );
    }

    #[test]
    fn group_close_sends_teardown_after_an_advisory_close_header() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = receiver.local_addr().unwrap();
        let (left, left_server, left_methods) = local_member_with(addr, None);
        let (right, right_server, right_methods) = local_member_with_feedback_drop(
            addr,
            None,
            Health::default(),
            false,
            Some(preemption::Signal::ConnectionClose),
        );
        let mut members = [left, right];
        // No feedback worker is active. The close header is the sole evidence.
        members[1]
            .conn
            .lock()
            .unwrap()
            .request("SET_PARAMETER", &members[1].uri, &[], b"volume: -15\r\n")
            .unwrap();

        close_group(&mut members);

        assert!(members.iter().all(|member| member.closed));
        assert_eq!(
            members[1].health.take_preemption_signals(),
            vec![preemption::Signal::ConnectionClose]
        );
        assert!(!members[1].health.ownership_uncertain());
        drop(members);
        for (server, methods) in [(left_server, left_methods), (right_server, right_methods)] {
            server.join().unwrap();
            assert_eq!(
                methods
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|method| *method == "TEARDOWN")
                    .count(),
                1
            );
        }
    }

    #[test]
    fn group_stop_checks_ownership_signals_already_read_by_other_control_workers() {
        let timeout = Duration::from_secs(5);
        for (signal, resolved) in [
            (None, false),
            (Some(preemption::Signal::UnexpectedTeardown), false),
            (Some(preemption::Signal::ConnectionClose), false),
            (Some(preemption::Signal::UnexpectedTeardown), true),
        ] {
            let setup = |signal| {
                let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
                receiver
                    .set_read_timeout(Some(Duration::from_millis(30)))
                    .unwrap();
                let address = receiver.local_addr().unwrap();
                let (mut member, server, methods) = local_member_with_feedback_drop(
                    address,
                    None,
                    Health::default(),
                    false,
                    signal,
                );
                member.media.connect_audio(address).unwrap();
                // Allow runner scheduling headroom for the real final send.
                member
                    .media
                    .configure_latency(Duration::from_millis(500), true);
                (member, (receiver, server, methods))
            };
            let (left, left_receiver) = setup(None);
            let (right, right_receiver) = setup(signal);
            let mut members = [left, right];
            let connection = members[1].conn.clone();
            let uri = members[1].uri.clone();
            let health = members[1].health.clone();
            let (parsed, wait_parsed) = std::sync::mpsc::channel();
            let (capture_sampled, release_control) = std::sync::mpsc::channel();
            let control = thread::spawn(move || {
                let mut connection = connection.lock().unwrap();
                connection
                    .request("SET_PARAMETER", &uri, &[], b"volume: -15\r\n")
                    .unwrap();
                assert!(!health.ownership_uncertain());
                if resolved {
                    // Exercise the handoff and release of the queue marker before
                    // a simulated successful ownership check clears Health.
                    assert!(connection.drain_unsolicited(|| {
                        health.preemption_signal(preemption::Signal::UnexpectedTeardown);
                    }));
                    assert!(health.ownership_uncertain());
                    assert_eq!(
                        health.take_preemption_signals(),
                        signal.into_iter().collect::<Vec<_>>()
                    );
                    assert!(health.try_clear_ownership_uncertain());
                }
                parsed.send(()).unwrap();
                // Hold the control lock through the final media checks. A media
                // path waiting on this lock cannot reach its capture snapshot.
                release_control.recv_timeout(timeout).unwrap();
            });
            // Complete the control request before the production media
            // schedule starts. The worker keeps its lock until final sampling.
            wait_parsed.recv_timeout(timeout).unwrap();
            let cancel = Cancellation::default();
            let source = crate::live::tests::source();
            let drained = std::sync::Mutex::new(None);

            let ended = send_packets(
                &summary_options("", "native_stereo", 0),
                &cancel,
                &std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0.0f32.to_bits())),
                crate::volume::Control::default(),
                Some(&source),
                &crate::standby::Control::default(),
                &Clock::new(),
                None,
                &mut members,
                None,
                &[],
                None,
                &|event| match event["event"].as_str() {
                    Some("streaming") => cancel.cancel(),
                    Some("timeline_drained") => {
                        let faded = event["faded"].as_bool().unwrap();
                        assert!(drained.lock().unwrap().replace(faded).is_none());
                    }
                    Some("capture_metrics") => capture_sampled.send(()).unwrap(),
                    _ => {}
                },
            )
            .unwrap();

            control.join().unwrap();
            assert!(matches!(ended, StreamEnd::Finished));
            assert!(members.iter().all(|member| member.closed));
            let expected_signal = signal.filter(|_| !resolved);
            let observed = members[1].health.take_preemption_signals();
            // Once the control lock is released, feedback can observe the
            // queued signal and exit before the shutdown joins it. Such an
            // exit also records FeedbackLost unless shutdown canceled it first.
            let feedback_lost = match (expected_signal, observed.as_slice()) {
                (None, []) => false,
                (Some(expected), [actual]) if expected == *actual => false,
                (Some(expected), [actual, preemption::Signal::FeedbackLost])
                    if expected == *actual =>
                {
                    true
                }
                _ => panic!("unexpected signals {observed:?} for {signal:?}, resolved {resolved}"),
            };
            // Clearing the current health signal cannot undo a parsed end
            // of this association, even after a successful ownership probe.
            let explicit_loss = signal == Some(preemption::Signal::UnexpectedTeardown);
            let uncertain = (explicit_loss && !resolved) || feedback_lost;
            assert_eq!(members[1].health.ownership_uncertain(), uncertain);
            assert_eq!(
                drained.into_inner().unwrap(),
                (!explicit_loss).then_some(true)
            );
            drop(members);
            for (receiver, server, methods) in [left_receiver, right_receiver] {
                server.join().unwrap();
                assert_eq!(
                    receiver.recv(&mut [0; 2048]).is_ok(),
                    !explicit_loss,
                    "final RTP for queued signal {signal:?}, resolved {resolved}"
                );
                if !explicit_loss {
                    receiver.set_nonblocking(true).unwrap();
                    assert_eq!(
                        receiver.recv(&mut [0; 2048]).unwrap_err().kind(),
                        std::io::ErrorKind::WouldBlock,
                        "only one faded packet per member"
                    );
                }
                assert_eq!(
                    methods
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|m| *m == "TEARDOWN")
                        .count(),
                    (!explicit_loss && !uncertain) as usize,
                    "TEARDOWN for queued signal {signal:?}, resolved {resolved}"
                );
            }
        }
    }
    #[test]
    fn a_stalled_status_probe_keeps_sending_audio_and_is_cancelled_on_close() {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let probe_port = listener.local_addr().unwrap().port();
        let (ready, waiting) = std::sync::mpsc::channel();
        let probe_server = thread::spawn(move || {
            let (mut liveness, _) = listener.accept().unwrap();
            liveness
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut bytes = [0; 1024];
            assert_eq!(liveness.read(&mut bytes).unwrap(), 0);
            let (mut status, _) = listener.accept().unwrap();
            status
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            assert!(status.read(&mut bytes).unwrap() > 0);
            ready.send(()).unwrap();
            // Keep /info unanswered until Member::close cancels the probe.
            assert_eq!(status.read(&mut bytes).unwrap(), 0);
        });
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let (mut member, worker, _) =
            local_member_with_health(receiver.local_addr().unwrap(), None, Health::default());
        member
            .media
            .connect_audio(receiver.local_addr().unwrap())
            .unwrap();
        member.peer.port = probe_port;
        member
            .health
            .preemption_signal(preemption::Signal::ConnectionClose);
        let cancel = Cancellation::default();
        let started = Instant::now();
        member.prepare_preemption(&cancel, started);
        assert!(started.elapsed() < Duration::from_millis(250));
        waiting.recv_timeout(Duration::from_secs(3)).unwrap();
        for index in 0..20 {
            member.prepare_preemption(&cancel, Instant::now());
            let now = Instant::now();
            member
                .media
                .send(
                    &[0; PCM_BYTES],
                    index == 0,
                    now,
                    now + Duration::from_millis(200),
                    &member.health,
                )
                .unwrap();
        }
        let mut packet = [0; 4096];
        for _ in 0..20 {
            assert!(receiver.recv(&mut packet).unwrap() > 0);
        }
        let stopped = Instant::now();
        member.close();
        assert!(stopped.elapsed() < Duration::from_secs(2));
        drop(member);
        worker.join().unwrap();
        probe_server.join().unwrap();
    }
    #[test]
    fn an_unexpected_teardown_with_a_free_receiver_is_a_transport_fault() {
        // The control symptom only triggers a probe. The fake receiver's fresh
        // `/info` connections say statusFlags=0. The old connection is closed
        // and a new attempt would need its own admission. Q34 only
        // consults statusFlags while the RTP side is unhealthy, so the poll
        // happens after the media-health window has expired.
        let (probe_addr, probe_server, requests) =
            counted_status_probe_server(vec![Some(Value::Integer(0u64.into())); 2]);
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut member, worker, methods) =
            local_member_with_health(receiver.local_addr().unwrap(), None, Health::default());
        member.peer.port = probe_addr.port();
        member
            .health
            .preemption_signal(preemption::Signal::UnexpectedTeardown);
        let emitted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = emitted.clone();
        let now = Instant::now() + Duration::from_secs(3);
        let (poll, healthy) = member.poll_preemption(&Cancellation::default(), now, &|json| {
            seen.lock().unwrap().push(json)
        });
        assert!(!healthy, "the media health window has expired");
        assert!(
            matches!(poll, PreemptionPoll::Waiting),
            "the first Free verdict must be confirmed before it is acted on"
        );
        assert!(!member.preempted);
        assert_eq!(
            member.preemption.scheduled(),
            Some(now + preemption::CONFIRM_DELAY)
        );
        {
            let events = emitted.lock().unwrap();
            assert!(
                !events.iter().any(|event| event["code"] == "preempted"),
                "one probe is not enough to confirm a free receiver"
            );
        }
        // An intervening symptom belongs in the confirmation evidence without
        // advancing the deadline or sending an extra request.
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        let before = emitted.lock().unwrap().len();
        member
            .health
            .preemption_signal(preemption::Signal::ClockLost);
        let (pending, _) = member.poll_preemption(
            &Cancellation::default(),
            now + Duration::from_millis(1),
            &|json| seen.lock().unwrap().push(json),
        );
        assert!(matches!(pending, PreemptionPoll::Waiting));
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        assert_eq!(emitted.lock().unwrap().len(), before);
        assert_eq!(
            member.preemption.scheduled(),
            Some(now + preemption::CONFIRM_DELAY)
        );
        let (poll, _) = member.poll_preemption(
            &Cancellation::default(),
            now + preemption::CONFIRM_DELAY,
            &|json| seen.lock().unwrap().push(json),
        );
        assert!(matches!(
            poll,
            PreemptionPoll::Yield(ref fault) if fault.code == "peer_closed"
        ));
        assert!(member.preempted);
        assert!(member.conn.lock().unwrap().is_poisoned());
        assert!(
            member
                .conn
                .lock()
                .unwrap()
                .finish_session("rtsp://127.0.0.1/test")
                .is_err(),
            "a poisoned connection must never carry another TEARDOWN"
        );
        assert_eq!(requests.load(Ordering::Relaxed), 2);
        {
            let events = emitted.lock().unwrap();
            let mut reports = events
                .iter()
                .filter(|event| event["code"] == "preemption_evidence");
            let evidence = reports.next().expect("the original control symptom");
            assert_eq!(evidence["signals"], json!(["unexpected_teardown"]));
            let confirmation = reports.next().expect("the intervening clock loss");
            assert_eq!(confirmation["signals"], json!(["clock_lost"]));
            assert!(reports.next().is_none());
            assert!(evidence["policy"].is_string());
            assert!(evidence["rtp_healthy"].is_boolean());
            assert!(evidence["packets_prepared"].is_number());
            assert_eq!(
                evidence["tcp_reachable"], true,
                "Q34's liveness field rides on the evidence line"
            );
            assert_eq!(evidence["tcp_liveness"], "alive");
            let probe = events
                .iter()
                .find(|event| event["code"] == "preemption_probe")
                .expect("the raw statusFlags must be logged");
            assert_eq!(probe["outcome"], "free");
            assert_eq!(probe["status_flags"], 0);
            assert_eq!(probe["tcp_reachable"], true);
            assert_eq!(probe["tcp_liveness"], "alive");
            // Q34 only consults statusFlags while RTP is unhealthy. The
            // TEARDOWN is fresh but the media has stopped, so the session is
            // not ours: this is the displacement path.
            assert_eq!(probe["we_hold_session"], false);
            assert!(probe["rtp_healthy"].is_boolean());
            assert!(probe["policy"].is_string());
            assert!(probe["packets_prepared"].is_number());
            assert_eq!(probe["stereo_partner_unreachable"], false);
            assert!(
                events.iter().all(|event| event["code"] != "preempted"),
                "an idle receiver does not prove another controller took over"
            );
        }
        drop(member);
        worker.join().unwrap();
        assert!(
            !methods.lock().unwrap().iter().any(|m| m == "TEARDOWN"),
            "the displaced session must not send TEARDOWN down the old connection"
        );
        probe_server.join().unwrap();
    }
    #[test]
    fn our_own_active_session_is_never_classified_as_a_takeover() {
        // Q31's hazard, end to end: the receiver reports an active session and
        // that session is ours (healthy media, no TEARDOWN/403). A spurious
        // `Connection: close` on the control channel must not reclaim it.
        let (probe_addr, probe_server) =
            status_probe_server(Some(preemption::RECEIVER_SESSION_ACTIVE));
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut member, worker, methods) =
            local_member_with_health(receiver.local_addr().unwrap(), None, Health::default());
        member.peer.port = probe_addr.port();
        member
            .health
            .preemption_signal(preemption::Signal::ConnectionClose);
        let emitted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = emitted.clone();
        let (poll, healthy) =
            member.poll_preemption(&Cancellation::default(), Instant::now(), &|json| {
                seen.lock().unwrap().push(json)
            });
        assert!(healthy, "our own media is still flowing");
        assert!(
            matches!(poll, PreemptionPoll::None),
            "our own session must fall through to the non-preemption path, not reclaim"
        );
        assert!(!member.preempted, "no takeover was detected");
        assert!(
            !member.conn.lock().unwrap().is_poisoned(),
            "a healthy session's control connection must stay usable"
        );
        {
            let events = emitted.lock().unwrap();
            assert!(
                !events.iter().any(|event| event["code"] == "preempted"),
                "no preemption warning may be reported for our own session"
            );
            let probe = events
                .iter()
                .find(|event| event["code"] == "preemption_probe")
                .expect("the probe must still be logged");
            assert_eq!(probe["outcome"], "ours_active");
            assert_eq!(probe["we_hold_session"], true);
            assert_eq!(probe["status_flags"], preemption::RECEIVER_SESSION_ACTIVE);
            assert_eq!(probe["rtp_healthy"], true);
            assert_eq!(probe["stereo_partner_unreachable"], false);
        }
        drop(member);
        worker.join().unwrap();
        // The session was never displaced, so it still ends with a normal
        // TEARDOWN instead of being abandoned.
        assert_eq!(
            methods
                .lock()
                .unwrap()
                .iter()
                .filter(|m| *m == "TEARDOWN")
                .count(),
            1
        );
        probe_server.join().unwrap();
    }
    #[test]
    fn udp_writes_do_not_override_a_confirmed_receiver_takeover() {
        let active = preemption::RECEIVER_SESSION_ACTIVE;
        let (probe_addr, probe_server) = status_probe_server_seq(vec![Some(active), Some(active)]);
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut member, worker, methods) =
            local_member_with_health(receiver.local_addr().unwrap(), None, Health::default());
        member.peer.port = probe_addr.port();
        member
            .health
            .preemption_signal(preemption::Signal::UnexpectedTeardown);
        let now = Instant::now();
        let (first, healthy) = member.poll_preemption(&Cancellation::default(), now, &|_| {});
        assert!(
            !healthy,
            "UDP acceptance cannot contradict the explicit TEARDOWN"
        );
        assert!(matches!(first, PreemptionPoll::Waiting));
        let (second, _) = member.poll_preemption(
            &Cancellation::default(),
            now + preemption::CONFIRM_DELAY,
            &|_| {},
        );
        assert!(
            matches!(second, PreemptionPoll::Yield(ref fault) if fault.code == "preempted" && !fault.retryable)
        );
        assert!(member.preemption.suspended());
        assert!(member.preempted);
        drop(member);
        worker.join().unwrap();
        assert_eq!(
            methods
                .lock()
                .unwrap()
                .iter()
                .filter(|m| *m == "TEARDOWN")
                .count(),
            0
        );
        probe_server.join().unwrap();
    }
    #[test]
    fn ended_session_with_unhealthy_rtp_is_busy_elsewhere() {
        // Only when the RTP side is unhealthy too does the receiver's TEARDOWN
        // turn a session-active probe into BusyElsewhere. The verdict is
        // confirmed once before it is queued.
        let active = preemption::RECEIVER_SESSION_ACTIVE | preemption::STEREO_PARTNER_UNREACHABLE;
        let (probe_addr, probe_server) = status_probe_server_seq(vec![Some(active), Some(active)]);
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut member, worker, _methods) =
            local_member_with_health(receiver.local_addr().unwrap(), None, Health::default());
        member.peer.port = probe_addr.port();
        // Push the health window past the last successful send so RTP is
        // unhealthy, then let the receiver end the session right now.
        let now = Instant::now() + Duration::from_secs(3);
        member
            .health
            .preemption_signal(preemption::Signal::UnexpectedTeardown);
        let emitted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = emitted.clone();
        let (first, healthy) = member.poll_preemption(&Cancellation::default(), now, &|json| {
            seen.lock().unwrap().push(json)
        });
        assert!(!healthy, "the media health window has expired");
        assert!(
            matches!(first, PreemptionPoll::Waiting),
            "the first busy verdict is confirmed before queueing"
        );
        assert!(!member.preempted);
        assert!(!member.conn.lock().unwrap().is_poisoned());
        let (poll, _) = member.poll_preemption(
            &Cancellation::default(),
            now + preemption::CONFIRM_DELAY,
            &|json| seen.lock().unwrap().push(json),
        );
        assert!(
            matches!(poll, PreemptionPoll::Yield(ref fault) if fault.code == "preempted" && !fault.retryable)
        );
        assert_eq!(member.preemption.scheduled(), None);
        {
            let events = emitted.lock().unwrap();
            let probe = events
                .iter()
                .find(|event| event["code"] == "preemption_probe")
                .expect("the probe must be logged");
            assert_eq!(probe["outcome"], "busy_elsewhere");
            assert_eq!(probe["we_hold_session"], false);
            assert_eq!(probe["tcp_reachable"], true);
            // Bit 14 is telemetry only and must not change the verdict.
            assert_eq!(probe["stereo_partner_unreachable"], true);
            assert!(events.iter().all(|event| event["code"] != "preempted"));
            assert!(
                events.iter().all(|event| event["code"] != "busy_exhausted"),
                "queueing is unbounded: there is no forced-reclaim escape any more"
            );
        }
        drop(member);
        worker.join().unwrap();
        probe_server.join().unwrap();
    }
    #[test]
    fn missing_status_flags_require_manual_reconnect() {
        let (probe_addr, probe_server) = status_probe_server(None);
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut member, worker, _methods) =
            local_member_with_health(receiver.local_addr().unwrap(), None, Health::default());
        member.peer.port = probe_addr.port();
        member
            .health
            .preemption_signal(preemption::Signal::ConnectionClose);
        let emitted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = emitted.clone();
        let (poll, _) = member.poll_preemption(
            &Cancellation::default(),
            // Q34 only consults statusFlags while RTP is unhealthy; fail-open
            // applies on that branch.
            Instant::now() + Duration::from_secs(3),
            &|json| seen.lock().unwrap().push(json),
        );
        assert!(matches!(
            poll,
            PreemptionPoll::Yield(ref fault) if fault.code == "ownership_unconfirmed" && !fault.retryable
        ));
        let events = emitted.lock().unwrap();
        let probe = events
            .iter()
            .find(|event| event["code"] == "preemption_probe")
            .expect("probe outcome must be logged");
        assert_eq!(probe["outcome"], "unknown");
        assert_eq!(probe["status_flags_state"], "missing");
        assert!(probe["status_flags"].is_null());
        assert_eq!(probe["tcp_reachable"], true);
        assert!(
            probe["message"]
                .as_str()
                .is_some_and(|message| message.contains("omitted statusFlags")),
            "{probe}"
        );
        drop(events);
        drop(member);
        worker.join().unwrap();
        probe_server.join().unwrap();
    }
    #[test]
    fn healthy_media_with_a_reachable_receiver_ignores_a_free_status_flags() {
        // Q34's combine table, end to end: `(media healthy, Alive) => OursActive`
        // even when statusFlags says no session is active. The TCP probe is the
        // receiver-side liveness dimension; a clean `statusFlags=0` alone does
        // not displace a session whose media is still flowing.
        let (probe_addr, probe_server) = status_probe_server(Some(0));
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut member, worker, methods) =
            local_member_with_health(receiver.local_addr().unwrap(), None, Health::default());
        member.peer.port = probe_addr.port();
        member
            .health
            .preemption_signal(preemption::Signal::ConnectionClose);
        let emitted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = emitted.clone();
        let (poll, healthy) =
            member.poll_preemption(&Cancellation::default(), Instant::now(), &|json| {
                seen.lock().unwrap().push(json)
            });
        assert!(healthy);
        assert!(
            matches!(poll, PreemptionPoll::None),
            "healthy media + a reachable receiver is OursActive, not a reclaim"
        );
        assert!(!member.preempted);
        assert!(!member.conn.lock().unwrap().is_poisoned());
        {
            let events = emitted.lock().unwrap();
            let probe = events
                .iter()
                .find(|event| event["code"] == "preemption_probe")
                .expect("the probe must still be logged");
            assert_eq!(probe["outcome"], "ours_active");
            assert_eq!(probe["status_flags"], 0, "the raw flags are still logged");
            assert_eq!(probe["tcp_reachable"], true);
            assert!(events.iter().all(|event| event["code"] != "preempted"));
        }
        drop(member);
        worker.join().unwrap();
        assert_eq!(
            methods
                .lock()
                .unwrap()
                .iter()
                .filter(|m| *m == "TEARDOWN")
                .count(),
            1,
            "the session was never displaced and closes normally"
        );
        probe_server.join().unwrap();
    }
    #[test]
    fn an_unreachable_control_port_requires_manual_reconnect_without_claiming_takeover() {
        // A closed port can return an RST (`refused`) or time out (`dead`).
        // Both outcomes must pause automatic recovery without claiming a
        // takeover, while diagnostics describe the actual raw probe state.
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead = probe.local_addr().unwrap();
        drop(probe);
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut member, worker, _methods) =
            local_member_with_health(receiver.local_addr().unwrap(), None, Health::default());
        member.peer.port = dead.port();
        member
            .health
            .preemption_signal(preemption::Signal::ConnectionClose);
        let emitted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = emitted.clone();
        let (poll, _) = member.poll_preemption(&Cancellation::default(), Instant::now(), &|json| {
            seen.lock().unwrap().push(json)
        });
        assert!(
            matches!(poll, PreemptionPoll::Yield(ref fault) if fault.code == "ownership_unconfirmed" && !fault.retryable),
            "an unreachable receiver must not authorize automatic recovery"
        );
        let events = emitted.lock().unwrap();
        let probe = events
            .iter()
            .find(|event| event["code"] == "preemption_probe")
            .expect("the unreachable receiver must be logged");
        assert_eq!(probe["outcome"], "gone");
        assert_eq!(probe["tcp_reachable"], false);
        assert_eq!(probe["liveness_verdict"], "dead");
        let message = probe["message"].as_str().unwrap();
        assert!(message.contains("ownership is unconfirmed"), "{message}");
        match probe["tcp_liveness"].as_str() {
            Some("refused") => {
                assert!(message.contains("refused"), "{message}");
                assert!(message.contains("alive"), "{message}");
            }
            Some("dead") => assert!(message.contains("not reachable"), "{message}"),
            state => panic!("the raw probe state must be refused or dead, got {state:?}"),
        }
        assert!(
            events.iter().all(|event| event["code"] != "preempted"),
            "an unreachable device is not reported as another controller's takeover"
        );
        drop(events);
        drop(member);
        worker.join().unwrap();
    }
    /// One synthetic verdict round, so the escalation and group-wide rules can
    /// be tested without depending on which errno the local stack returns.
    fn synthetic_round(
        media_healthy: bool,
        liveness: preemption::ReceiverLiveness,
        result: Result<preemption::ProbeReport>,
        signals: Vec<preemption::Signal>,
    ) -> PreemptionRound {
        PreemptionRound {
            media_healthy,
            signals,
            probe: Some(RoundProbe {
                liveness,
                result,
                we_hold_session: true,
            }),
        }
    }
    #[test]
    fn a_refused_control_port_is_logged_as_refused_and_never_as_dead() {
        // A returned RST is not a dead device (Q42): the host is alive, it just
        // is not serving the control port. The action is the same fail-open
        // reclaim; the reported state must not be.
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut member, worker, _methods) =
            local_member_with_health(receiver.local_addr().unwrap(), None, Health::default());
        let emitted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = emitted.clone();
        let round = synthetic_round(
            true,
            preemption::ReceiverLiveness::Refused,
            Ok(preemption::ProbeReport {
                outcome: preemption::ProbeOutcome::Gone,
                status_flags: None,
                status_flags_state: preemption::StatusFlagsState::NotRead,
            }),
            vec![preemption::Signal::ConnectionClose],
        );
        let (poll, _) = member.apply_preemption(
            round,
            Instant::now(),
            &|json| seen.lock().unwrap().push(json),
            false,
        );
        assert!(
            matches!(poll, PreemptionPoll::Yield(ref fault) if fault.code == "ownership_unconfirmed" && !fault.retryable)
        );
        let events = emitted.lock().unwrap();
        let probe = events
            .iter()
            .find(|event| event["code"] == "preemption_probe")
            .expect("the refused receiver must be logged");
        assert_eq!(probe["tcp_liveness"], "refused");
        assert_eq!(probe["liveness_verdict"], "dead");
        assert_eq!(probe["tcp_reachable"], false);
        assert_eq!(probe["outcome"], "gone");
        let message = probe["message"].as_str().unwrap();
        assert!(message.contains("refused"), "{message}");
        assert!(message.contains("alive"), "{message}");
        assert!(
            !message.contains("device is gone"),
            "a refusal must never be labelled dead: {message}"
        );
        let evidence = events
            .iter()
            .find(|event| event["code"] == "preemption_evidence")
            .expect("the evidence line keeps the same state");
        assert_eq!(evidence["tcp_liveness"], "refused");
        assert_eq!(evidence["liveness_verdict"], "dead");
        assert_eq!(evidence["local_network_suspected"], false);
        assert!(
            events.iter().all(|event| event["code"] != "preempted"),
            "refused is not reported as another controller's takeover"
        );
        drop(events);
        drop(member);
        worker.join().unwrap();
    }
    #[test]
    fn an_escalating_unknown_liveness_pauses_automatic_recovery_after_patience() {
        // Q42: `Unknown` is "temporarily unknown", not "mine forever". Media is
        // healthy — the UDP sends keep succeeding even when the device is
        // unreachable, which is exactly why MEDIA_HEALTH_WINDOW cannot decide
        // this on its own and the escalation timer has to.
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut member, worker, _methods) =
            local_member_with_health(receiver.local_addr().unwrap(), None, Health::default());
        let emitted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = emitted.clone();
        let now = Instant::now();
        let unknown_round = || {
            synthetic_round(
                true,
                preemption::ReceiverLiveness::Unknown,
                Ok(preemption::ProbeReport {
                    outcome: preemption::ProbeOutcome::OursActive,
                    status_flags: None,
                    status_flags_state: preemption::StatusFlagsState::NotRead,
                }),
                Vec::new(),
            )
        };
        for step in 0..preemption::LIVENESS_PATIENCE - 1 {
            let at = now + Duration::from_secs(u64::from(step) * 3);
            let (poll, _) = member.apply_preemption(
                unknown_round(),
                at,
                &|json| seen.lock().unwrap().push(json),
                false,
            );
            assert!(
                matches!(poll, PreemptionPoll::None),
                "unknown is not a death yet"
            );
            assert_eq!(member.preemption.liveness_failures(), step + 1);
            assert_eq!(
                member.preemption.scheduled(),
                Some(at + preemption::LIVENESS_RETRY),
                "another liveness sample is scheduled while the verdict is undecided"
            );
            assert!(!member.preempted);
        }
        let at = now + Duration::from_secs(u64::from(preemption::LIVENESS_PATIENCE) * 3);
        let (poll, _) = member.apply_preemption(
            unknown_round(),
            at,
            &|json| seen.lock().unwrap().push(json),
            false,
        );
        assert!(
            matches!(poll, PreemptionPoll::Yield(ref fault) if fault.code == "ownership_unconfirmed" && !fault.retryable),
            "the fifth consecutive unknown escalates to a reclaim"
        );
        assert!(member.preempted);
        let events = emitted.lock().unwrap();
        let last = events
            .iter()
            .rfind(|event| event["code"] == "preemption_probe")
            .expect("the escalated probe is logged");
        assert_eq!(last["tcp_liveness"], "unknown");
        assert_eq!(last["liveness_verdict"], "dead");
        assert_eq!(last["liveness_failures"], preemption::LIVENESS_PATIENCE);
        assert_eq!(last["outcome"], "gone");
        drop(events);
        drop(member);
        worker.join().unwrap();
    }
    #[test]
    fn a_group_wide_liveness_failure_does_not_mark_the_device_dead() {
        // Every receiver failed at once and the gateway reference did not clear
        // them, so the failure belongs to our own side (Q42 + Q46). The dead
        // verdict is downgraded to unknown and a healthy session keeps playing
        // instead of being reclaimed.
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut member, worker, _methods) =
            local_member_with_health(receiver.local_addr().unwrap(), None, Health::default());
        let emitted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = emitted.clone();
        let round = synthetic_round(
            true,
            preemption::ReceiverLiveness::Dead,
            Ok(preemption::ProbeReport {
                outcome: preemption::ProbeOutcome::Gone,
                status_flags: None,
                status_flags_state: preemption::StatusFlagsState::NotRead,
            }),
            Vec::new(),
        );
        let now = Instant::now();
        let (poll, media_healthy) =
            member.apply_preemption(round, now, &|json| seen.lock().unwrap().push(json), true);
        assert!(
            matches!(poll, PreemptionPoll::Waiting),
            "a group-wide failure must not reclaim any single device"
        );
        assert!(media_healthy);
        assert!(!member.preempted);
        assert!(member.ownership_uncertain);
        assert!(!member.conn.lock().unwrap().is_poisoned());
        assert_eq!(
            member.preemption.liveness_failures(),
            0,
            "a local round is not evidence about this device"
        );
        assert_eq!(
            member.preemption.scheduled(),
            Some(now + preemption::LIVENESS_RETRY),
            "the reference is re-evaluated: a recovered gateway has to end the suppression"
        );
        let events = emitted.lock().unwrap();
        let probe = events
            .iter()
            .find(|event| event["code"] == "preemption_probe")
            .expect("the local-suspect round is still logged");
        assert_eq!(probe["tcp_liveness"], "dead", "the raw probe is kept");
        assert_eq!(probe["liveness_verdict"], "unknown", "the verdict is local");
        assert_eq!(probe["local_network_suspected"], true);
        assert_eq!(probe["outcome"], "ours_active");
        assert!(
            probe["message"].as_str().unwrap().contains("local network"),
            "the line must say it is a local problem, got {}",
            probe["message"]
        );
        drop(events);
        drop(member);
        worker.join().unwrap();
    }
    #[test]
    fn the_local_network_warning_names_every_failed_probe_and_the_reference() {
        let event = preemption_local_network(
            2,
            &[
                preemption::ReceiverLiveness::Dead,
                preemption::ReceiverLiveness::Unknown,
            ],
            preemption::AllFailed::LocalNetwork,
            Some(preemption::GatewayReachability::Silent),
            Duration::from_secs(4),
        );
        assert_eq!(event["code"], "preemption_local_network");
        assert_eq!(event["channel"], "preemption");
        assert_eq!(event["receivers"], 2);
        assert_eq!(event["probes"], json!(["dead", "unknown"]));
        assert_eq!(event["verdict"], "local_network");
        assert_eq!(event["gateway"], "unreachable");
        assert_eq!(event["gateway_probed"], true);
        assert_eq!(event["all_failed_for_ms"], 4_000);
        assert!(event["message"].as_str().unwrap().contains("local network"));
        // No default route at all: the fallback is time-boxed and the message
        // says so instead of pretending a reference answered.
        let unproven = preemption_local_network(
            2,
            &[
                preemption::ReceiverLiveness::Dead,
                preemption::ReceiverLiveness::Dead,
            ],
            preemption::AllFailed::LocalNetworkUnproven,
            None,
            Duration::from_secs(3),
        );
        assert_eq!(unproven["verdict"], "local_network_unproven");
        assert_eq!(unproven["gateway"], json!(null));
        assert_eq!(unproven["gateway_probed"], false);
        assert!(
            unproven["message"]
                .as_str()
                .unwrap()
                .contains("no default gateway"),
            "got {}",
            unproven["message"]
        );
    }
    #[test]
    fn the_all_failed_episode_warns_once_and_re_arms_after_recovery() {
        let base = Instant::now();
        let mut episode = AllFailedEpisode::new();
        let discover = || Some("10.0.0.1".parse().unwrap());
        let silent = |_gateway| preemption::GatewayReachability::Silent;
        let dead = [
            preemption::ReceiverLiveness::Dead,
            preemption::ReceiverLiveness::Dead,
        ];
        let alive = [
            preemption::ReceiverLiveness::Alive,
            preemption::ReceiverLiveness::Dead,
        ];
        let (suppress, warning) = episode.observe(&dead, 2, base, &discover, &silent);
        assert!(suppress);
        let event = warning.expect("the first suppressed round warns");
        assert_eq!(event["verdict"], "local_network");
        assert_eq!(event["gateway"], "unreachable");
        assert_eq!(event["all_failed_for_ms"], 0);
        // The same episode on a later round: still suppressed, no second line.
        let (suppress, warning) =
            episode.observe(&dead, 2, base + Duration::from_secs(3), &discover, &silent);
        assert!(suppress);
        assert!(
            warning.is_none(),
            "the warning is a state change, not a heartbeat"
        );
        // One receiver answers again: the episode ends.
        let (suppress, warning) =
            episode.observe(&alive, 2, base + Duration::from_secs(6), &discover, &silent);
        assert!(!suppress);
        assert!(warning.is_none());
        // A later all-failed run is a new episode and warns again.
        let (suppress, warning) =
            episode.observe(&dead, 2, base + Duration::from_secs(9), &discover, &silent);
        assert!(suppress);
        assert_eq!(
            warning.expect("a new episode warns again")["all_failed_for_ms"],
            0
        );
    }
    #[test]
    fn a_partial_round_never_resets_the_all_failed_episode() {
        let base = Instant::now();
        let mut episode = AllFailedEpisode::new();
        let discover = || Some("10.0.0.1".parse().unwrap());
        let silent = |_gateway| preemption::GatewayReachability::Silent;
        let dead = [
            preemption::ReceiverLiveness::Dead,
            preemption::ReceiverLiveness::Dead,
        ];
        assert!(
            episode
                .observe(&dead, 2, base, &discover, &silent)
                .1
                .is_some()
        );
        // Only one member was due this round: no group judgement, and the
        // episode clock has to survive it.
        let (suppress, warning) = episode.observe(
            &dead[..1],
            2,
            base + Duration::from_secs(3),
            &discover,
            &silent,
        );
        assert!(!suppress);
        assert!(warning.is_none());
        assert_eq!(episode.since, Some(base), "the episode clock was not reset");
        let (suppress, warning) =
            episode.observe(&dead, 2, base + Duration::from_secs(9), &discover, &silent);
        assert!(suppress);
        assert!(warning.is_none());
    }
    #[test]
    fn the_all_failed_fallback_expires_after_the_window_without_a_gateway() {
        let base = Instant::now();
        let mut episode = AllFailedEpisode::new();
        // No default route at all: Q46's last resort applies.
        let discover = || None;
        let unanswered = |_gateway| preemption::GatewayReachability::Silent;
        let dead = [
            preemption::ReceiverLiveness::Dead,
            preemption::ReceiverLiveness::Dead,
        ];
        let (suppress, warning) = episode.observe(&dead, 2, base, &discover, &unanswered);
        assert!(suppress);
        assert_eq!(
            warning.expect("the unproven suppression warns")["verdict"],
            "local_network_unproven"
        );
        let (suppress, _) = episode.observe(
            &dead,
            2,
            base + preemption::GATEWAY_FALLBACK_WINDOW - Duration::from_millis(1),
            &discover,
            &unanswered,
        );
        assert!(
            suppress,
            "inside the window the failure is still suppressed"
        );
        let (suppress, warning) = episode.observe(
            &dead,
            2,
            base + preemption::GATEWAY_FALLBACK_WINDOW,
            &discover,
            &unanswered,
        );
        assert!(
            !suppress,
            "the fallback window is a limit, not another guess"
        );
        assert!(warning.is_none());
    }
    #[test]
    fn a_reachable_gateway_makes_the_episode_reclaim_instead_of_warning() {
        let base = Instant::now();
        let mut episode = AllFailedEpisode::new();
        let discover = || Some("10.0.0.1".parse().unwrap());
        let answered = |_gateway| preemption::GatewayReachability::Answered;
        let dead = [
            preemption::ReceiverLiveness::Dead,
            preemption::ReceiverLiveness::Dead,
        ];
        let (suppress, warning) = episode.observe(&dead, 2, base, &discover, &answered);
        assert!(!suppress, "the devices really are gone");
        assert!(warning.is_none(), "no local-network warning");
        // The per-device verdicts now stand, so the loop reclaims them.
        for probe in dead {
            let mut tracker = preemption::Tracker::default();
            let note = tracker.observe_liveness(preemption::LivenessSample::Probe(probe), base);
            assert_eq!(note.verdict, preemption::Verdict::Dead);
        }
    }
    fn gateway_task_for(outcome: GatewayProbeOutcome) -> GatewayProbeTask {
        let stop = Cancellation::default();
        let worker = thread::spawn(move || outcome);
        let deadline = Instant::now() + Duration::from_secs(1);
        while !worker.is_finished() {
            assert!(
                Instant::now() < deadline,
                "fake gateway task did not finish"
            );
            thread::yield_now();
        }
        GatewayProbeTask {
            stop,
            worker: Some(worker),
        }
    }
    fn blocking_gateway_task(
        finished: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> GatewayProbeTask {
        let stop = Cancellation::default();
        let done = stop.clone();
        let worker = thread::spawn(move || {
            while !done.is_cancelled() {
                thread::sleep(Duration::from_millis(1));
            }
            thread::sleep(Duration::from_millis(20));
            finished.store(true, Ordering::Release);
            GatewayProbeOutcome::Failed
        });
        GatewayProbeTask {
            stop,
            worker: Some(worker),
        }
    }
    fn queued_gateway_launcher(
        outcomes: Vec<GatewayProbeOutcome>,
    ) -> (
        GatewayLauncher,
        std::rc::Rc<std::cell::RefCell<Vec<GatewayProbeRequest>>>,
    ) {
        let requests = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = requests.clone();
        let outcomes = std::rc::Rc::new(std::cell::RefCell::new(
            outcomes
                .into_iter()
                .collect::<std::collections::VecDeque<_>>(),
        ));
        let launcher: GatewayLauncher = Box::new(move |request| {
            seen.borrow_mut().push(request);
            let outcome = outcomes
                .borrow_mut()
                .pop_front()
                .unwrap_or(GatewayProbeOutcome::Failed);
            gateway_task_for(outcome)
        });
        (launcher, requests)
    }
    fn failed_probe_round(liveness: preemption::ReceiverLiveness) -> PreemptionRound {
        synthetic_round(
            false,
            liveness,
            Ok(preemption::ProbeReport {
                outcome: preemption::ProbeOutcome::Gone,
                status_flags: None,
                status_flags_state: preemption::StatusFlagsState::NotRead,
            }),
            Vec::new(),
        )
    }
    #[test]
    fn all_failed_wave_with_a_reachable_gateway_keeps_normal_per_member_reclaim() {
        let base = Instant::now();
        let gateway: IpAddr = "10.0.0.1".parse().unwrap();
        let (launcher, requests) = queued_gateway_launcher(vec![GatewayProbeOutcome::Gateway {
            gateway,
            reachability: preemption::GatewayReachability::Answered,
        }]);
        let mut group = GroupPreemption::with_launcher(2, launcher);
        let cancel = Cancellation::default();
        let events = std::cell::RefCell::new(Vec::new());
        let emit = |event: Json| events.borrow_mut().push(event);
        group.hold_round(
            0,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            base,
        );
        group.hold_round(
            1,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            base,
        );
        let pending = group.decide(base, &[false, false], &cancel, &emit);
        assert!(
            pending
                .actions
                .iter()
                .all(|action| matches!(action, GroupAction::Hold))
        );
        assert!(requests.borrow().contains(&GatewayProbeRequest::Discover));
        assert!(!group.episode.suppressing);
        let decision = group.decide(
            base + Duration::from_millis(10),
            &[false, false],
            &cancel,
            &emit,
        );
        assert!(
            events.borrow().is_empty(),
            "reachable gateway must not warn"
        );
        assert!(!group.episode.suppressing);
        assert_eq!(decision.actions.len(), 2);
        for action in decision.actions {
            let GroupAction::Apply(round, local_suspected) = action else {
                panic!("a completed full wave must flush");
            };
            assert!(!local_suspected, "the devices really are gone");
            let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
            let (mut member, worker, _methods) =
                local_member_with_health(receiver.local_addr().unwrap(), None, Health::default());
            let (poll, _) = member.apply_preemption(round, base, &|_| {}, local_suspected);
            assert!(matches!(
                poll,
                PreemptionPoll::Yield(ref fault)
                    if fault.code == "ownership_unconfirmed" && !fault.retryable
            ));
            drop(member);
            worker.join().unwrap();
        }
    }
    #[test]
    fn a_silent_gateway_suppresses_the_wave_and_warns_once() {
        let base = Instant::now();
        let gateway: IpAddr = "10.0.0.1".parse().unwrap();
        let silent = GatewayProbeOutcome::Gateway {
            gateway,
            reachability: preemption::GatewayReachability::Silent,
        };
        let (launcher, requests) = queued_gateway_launcher(vec![silent, silent]);
        let mut group = GroupPreemption::with_launcher(2, launcher);
        let cancel = Cancellation::default();
        let events = std::cell::RefCell::new(Vec::new());
        let emit = |event: Json| events.borrow_mut().push(event);
        group.hold_round(
            0,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            base,
        );
        group.hold_round(
            1,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            base,
        );
        let pending = group.decide(base, &[false, false], &cancel, &emit);
        assert!(
            pending
                .actions
                .iter()
                .all(|action| matches!(action, GroupAction::Hold))
        );
        assert!(events.borrow().is_empty());
        let decision = group.decide(
            base + Duration::from_millis(10),
            &[false, false],
            &cancel,
            &emit,
        );
        assert!(group.episode.suppressing);
        assert_eq!(group.episode.since, Some(base));
        assert_eq!(events.borrow().len(), 1);
        let warning = events.borrow()[0].clone();
        assert_eq!(warning["code"], "preemption_local_network");
        assert_eq!(warning["verdict"], "local_network");
        assert_eq!(warning["gateway"], "unreachable");
        assert_eq!(warning["gateway_probed"], true);
        assert_eq!(warning["all_failed_for_ms"], 10);
        assert_eq!(decision.actions.len(), 2);
        for action in decision.actions {
            let GroupAction::Apply(_, local_suspected) = action else {
                panic!("a suppressed wave must flush");
            };
            assert!(local_suspected);
        }
        // No-probe ticks while the episode is active stay suppressed too.
        let quiet = group.decide(
            base + Duration::from_secs(1),
            &[false, false],
            &cancel,
            &emit,
        );
        assert!(quiet.actions.iter().all(|action| matches!(
            action,
            GroupAction::Empty {
                local_suspected: true
            }
        )));
        let later = base + Duration::from_secs(3);
        group.hold_round(
            0,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            later,
        );
        group.hold_round(
            1,
            failed_probe_round(preemption::ReceiverLiveness::Unknown),
            later,
        );
        let pending = group.decide(later, &[false, false], &cancel, &emit);
        assert!(
            pending
                .actions
                .iter()
                .all(|action| matches!(action, GroupAction::Hold))
        );
        let decision = group.decide(
            later + Duration::from_millis(5),
            &[false, false],
            &cancel,
            &emit,
        );
        assert_eq!(events.borrow().len(), 1, "the episode warns once");
        assert!(group.episode.suppressing);
        assert_eq!(group.episode.since, Some(base));
        assert_eq!(decision.actions.len(), 2);
        for action in decision.actions {
            let GroupAction::Apply(_, local_suspected) = action else {
                panic!("the rerun wave must flush");
            };
            assert!(local_suspected);
        }
        assert_eq!(
            *requests.borrow(),
            vec![
                GatewayProbeRequest::Discover,
                GatewayProbeRequest::Probe(gateway)
            ]
        );
        // A later full wave where one member answered is not all-failed: the
        // suppression ends and the held rounds settle with normal verdicts.
        let recovered = later + Duration::from_secs(3);
        group.hold_round(
            0,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            recovered,
        );
        group.hold_round(
            1,
            failed_probe_round(preemption::ReceiverLiveness::Alive),
            recovered,
        );
        let decision = group.decide(recovered, &[false, false], &cancel, &emit);
        assert!(!group.episode.suppressing);
        assert!(decision.suppression_ended);
        assert!(
            decision
                .actions
                .iter()
                .all(|action| matches!(action, GroupAction::Apply(_, false)))
        );
        assert_eq!(events.borrow().len(), 1);
        assert_eq!(requests.borrow().len(), 2);
    }
    #[test]
    fn no_route_fallback_expires_and_stops_suppressing() {
        let base = Instant::now();
        let (launcher, requests) = queued_gateway_launcher(vec![GatewayProbeOutcome::NoRoute]);
        let mut group = GroupPreemption::with_launcher(2, launcher);
        let cancel = Cancellation::default();
        let events = std::cell::RefCell::new(Vec::new());
        let emit = |event: Json| events.borrow_mut().push(event);
        group.hold_round(
            0,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            base,
        );
        group.hold_round(
            1,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            base,
        );
        let pending = group.decide(base, &[false, false], &cancel, &emit);
        assert!(
            pending
                .actions
                .iter()
                .all(|action| matches!(action, GroupAction::Hold))
        );
        assert_eq!(requests.borrow().len(), 1);
        let decision = group.decide(
            base + Duration::from_millis(10),
            &[false, false],
            &cancel,
            &emit,
        );
        assert!(group.episode.suppressing);
        assert_eq!(group.episode.since, Some(base));
        assert_eq!(events.borrow().len(), 1);
        assert_eq!(events.borrow()[0]["verdict"], "local_network_unproven");
        assert_eq!(events.borrow()[0]["gateway_probed"], false);
        assert!(
            decision
                .actions
                .iter()
                .all(|action| matches!(action, GroupAction::Apply(_, true)))
        );
        let inside = base + preemption::GATEWAY_FALLBACK_WINDOW - Duration::from_millis(1);
        group.hold_round(
            0,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            inside,
        );
        group.hold_round(
            1,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            inside,
        );
        let decision = group.decide(inside, &[false, false], &cancel, &emit);
        assert!(group.episode.suppressing);
        assert_eq!(events.borrow().len(), 1);
        assert!(
            decision
                .actions
                .iter()
                .all(|action| matches!(action, GroupAction::Apply(_, true)))
        );
        let expired = base + preemption::GATEWAY_FALLBACK_WINDOW;
        group.hold_round(
            0,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            expired,
        );
        group.hold_round(
            1,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            expired,
        );
        let decision = group.decide(expired, &[false, false], &cancel, &emit);
        assert!(!group.episode.suppressing);
        assert!(decision.suppression_ended);
        assert_eq!(events.borrow().len(), 1, "expiry does not warn again");
        assert!(
            decision
                .actions
                .iter()
                .all(|action| matches!(action, GroupAction::Apply(_, false)))
        );
        assert_eq!(
            requests.borrow().len(),
            1,
            "discovery runs once per episode"
        );
    }
    #[test]
    fn no_route_fallback_expires_even_without_another_complete_wave() {
        let base = Instant::now();
        let cancel = Cancellation::default();
        for partial in [false, true] {
            let (launcher, requests) = queued_gateway_launcher(vec![GatewayProbeOutcome::NoRoute]);
            let mut group = GroupPreemption::with_launcher(2, launcher);
            let failed = || failed_probe_round(preemption::ReceiverLiveness::Dead);
            group.hold_round(0, failed(), base);
            group.hold_round(1, failed(), base);
            group.decide(base, &[false, false], &cancel, &|_| {});
            group.decide(base, &[false, false], &cancel, &|_| {});
            assert!(group.episode.suppressing);
            let expires = base + preemption::GATEWAY_FALLBACK_WINDOW;
            if partial {
                group.hold_round(0, failed(), expires);
            }
            let decision = group.decide(expires, &[false, true], &cancel, &|_| {});
            assert!(decision.suppression_ended);
            assert!(!group.episode.suppressing);
            assert_eq!(group.episode.since, Some(base));
            assert_eq!(
                matches!(decision.actions.first(), Some(GroupAction::Apply(_, false))),
                partial
            );
            assert!(matches!(
                decision.actions.get(1),
                Some(GroupAction::Empty {
                    local_suspected: false
                })
            ));
            group.hold_round(0, failed(), expires);
            group.hold_round(1, failed(), expires);
            let next = group.decide(expires, &[false, false], &cancel, &|_| {});
            assert!(!next.suppression_ended);
            assert!(
                next.actions
                    .iter()
                    .all(|action| matches!(action, GroupAction::Apply(_, false)))
            );
            assert_eq!(requests.borrow().len(), 1);
        }
    }
    #[test]
    fn recovered_peer_at_fallback_expiry_rearms_gateway_discovery() {
        use preemption::ReceiverLiveness::{Alive, Dead};
        let base = Instant::now();
        let cancel = Cancellation::default();
        let (launcher, requests) = queued_gateway_launcher(vec![
            GatewayProbeOutcome::NoRoute,
            GatewayProbeOutcome::NoRoute,
        ]);
        let mut group = GroupPreemption::with_launcher(2, launcher);
        group.hold_round(0, failed_probe_round(Dead), base);
        group.hold_round(1, failed_probe_round(Dead), base);
        group.decide(base, &[false, false], &cancel, &|_| {});
        group.decide(base, &[false, false], &cancel, &|_| {});
        assert!(group.episode.suppressing);

        let expires = base + preemption::GATEWAY_FALLBACK_WINDOW;
        group.hold_round(0, failed_probe_round(Alive), expires);
        group.hold_round(1, failed_probe_round(Dead), expires);
        let recovered = group.decide(expires, &[false, false], &cancel, &|_| {});
        assert!(recovered.suppression_ended);
        assert!(group.episode.since.is_none());
        assert!(
            recovered
                .actions
                .iter()
                .all(|action| matches!(action, GroupAction::Apply(_, false)))
        );

        let next = expires + preemption::LIVENESS_RETRY;
        group.hold_round(0, failed_probe_round(Dead), next);
        group.hold_round(1, failed_probe_round(Dead), next);
        let pending = group.decide(next, &[false, false], &cancel, &|_| {});
        assert!(
            pending
                .actions
                .iter()
                .all(|action| matches!(action, GroupAction::Hold))
        );
        assert_eq!(*requests.borrow(), vec![GatewayProbeRequest::Discover; 2]);
        group.decide(next, &[false, false], &cancel, &|_| {});
        assert!(group.episode.suppressing);
        assert_eq!(group.episode.since, Some(next));
    }
    #[test]
    fn held_probe_rechecks_media_health_when_the_group_releases_it() {
        let cancel = Cancellation::default();
        for recovered in [false, true] {
            let (mut member, _receiver, worker) = local_member();
            let start = Instant::now();
            member.media.reset_watchdog(start);
            let held_at = if recovered {
                start + MEDIA_HEALTH_WINDOW
            } else {
                start
            };
            let released_at = held_at + MEDIA_HEALTH_WINDOW;
            let stale = synthetic_round(
                false,
                preemption::ReceiverLiveness::Alive,
                Ok(preemption::ProbeReport {
                    outcome: preemption::ProbeOutcome::Free,
                    status_flags: Some(0),
                    status_flags_state: preemption::StatusFlagsState::Present,
                }),
                vec![preemption::Signal::FeedbackLost],
            );
            let round = member.refresh_probe_round(stale, held_at);
            assert_eq!(round.media_healthy, !recovered);
            let (launcher, _) = queued_gateway_launcher(vec![]);
            let mut group = GroupPreemption::with_launcher(2, launcher);
            group.hold_round(0, round, held_at);
            let pending = group.decide(held_at, &[false, true], &cancel, &|_| {});
            assert!(matches!(pending.actions.first(), Some(GroupAction::Hold)));
            if recovered {
                member.media.reset_watchdog(released_at);
            }
            group.hold_round(
                1,
                failed_probe_round(preemption::ReceiverLiveness::Dead),
                released_at,
            );
            let decision = group.decide(released_at, &[false, false], &cancel, &|_| {});
            let Some(GroupAction::Apply(round, false)) = decision.actions.into_iter().next() else {
                panic!("the reachable member must end the wait");
            };
            let (poll, healthy) = member.apply_held_preemption(round, released_at, &|_| {}, false);
            assert_eq!(healthy, recovered);
            assert_eq!(
                member.preemption.scheduled(),
                (!recovered).then_some(released_at + preemption::CONFIRM_DELAY)
            );
            if recovered {
                assert!(matches!(poll, PreemptionPoll::None));
            } else {
                assert!(matches!(poll, PreemptionPoll::Waiting));
            }
            drop(member);
            worker.join().unwrap();
        }
    }
    #[test]
    fn single_member_and_partial_waves_never_suppress_and_keep_the_episode() {
        let base = Instant::now();
        let cancel = Cancellation::default();
        let events = std::cell::RefCell::new(Vec::new());
        let emit = |event: Json| events.borrow_mut().push(event);
        let (launcher, requests) = queued_gateway_launcher(vec![]);
        let mut single = GroupPreemption::with_launcher(1, launcher);
        single.hold_round(
            0,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            base,
        );
        let decision = single.decide(base, &[false], &cancel, &emit);
        assert!(matches!(
            decision.actions.first(),
            Some(GroupAction::Apply(_, false))
        ));
        assert!(requests.borrow().is_empty());
        assert!(events.borrow().is_empty());
        assert_eq!(single.episode.since, None);
        assert!(!single.episode.suppressing);

        let (launcher, requests) = queued_gateway_launcher(vec![]);
        let mut partial = GroupPreemption::with_launcher(2, launcher);
        partial.hold_round(
            0,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            base,
        );
        let decision = partial.decide(base, &[false, false], &cancel, &emit);
        assert!(matches!(
            decision.actions.first(),
            Some(GroupAction::Apply(_, false))
        ));
        assert!(matches!(
            decision.actions.get(1),
            Some(GroupAction::Empty {
                local_suspected: false
            })
        ));
        assert!(requests.borrow().is_empty());
        assert!(events.borrow().is_empty());
        assert_eq!(partial.episode.since, None);

        let silent = GatewayProbeOutcome::Gateway {
            gateway: "10.0.0.1".parse().unwrap(),
            reachability: preemption::GatewayReachability::Silent,
        };
        let (launcher, _requests) = queued_gateway_launcher(vec![silent]);
        let mut group = GroupPreemption::with_launcher(2, launcher);
        group.hold_round(
            0,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            base,
        );
        group.hold_round(
            1,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            base,
        );
        let _ = group.decide(base, &[false, false], &cancel, &emit);
        let _ = group.decide(
            base + Duration::from_millis(5),
            &[false, false],
            &cancel,
            &emit,
        );
        assert!(group.episode.suppressing);
        let partial_at = base + Duration::from_secs(3);
        group.hold_round(
            0,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            partial_at,
        );
        let decision = group.decide(partial_at, &[false, false], &cancel, &emit);
        assert!(matches!(
            decision.actions.first(),
            Some(GroupAction::Apply(_, true))
        ));
        assert!(matches!(
            decision.actions.get(1),
            Some(GroupAction::Empty {
                local_suspected: true
            })
        ));
        assert_eq!(
            group.episode.since,
            Some(base),
            "a partial wave does not reset the episode"
        );
        assert!(
            group.episode.suppressing,
            "the ongoing episode stays active for the next full wave"
        );
    }
    #[test]
    fn steady_state_decisions_reuse_the_action_buffer() {
        let cancel = Cancellation::default();
        let events = std::cell::RefCell::new(Vec::new());
        let emit = |event: Json| events.borrow_mut().push(event);
        let mut group = GroupPreemption::new(2);
        let decision = group.decide(Instant::now(), &[false, false], &cancel, &emit);
        assert_eq!(decision.actions.len(), 2);
        assert!(decision.actions.iter().all(|action| matches!(
            action,
            GroupAction::Empty {
                local_suspected: false
            }
        )));
        let pointer = decision.actions.as_ptr();
        let capacity = decision.actions.capacity();
        group.recycle_actions(decision.actions);
        let second = group.decide(Instant::now(), &[false, false], &cancel, &emit);
        assert_eq!(second.actions.as_ptr(), pointer);
        assert_eq!(second.actions.capacity(), capacity);
        assert!(matches!(
            second.actions.as_slice(),
            [
                GroupAction::Empty {
                    local_suspected: false
                },
                GroupAction::Empty {
                    local_suspected: false
                }
            ]
        ));
    }
    #[test]
    fn a_slow_wave_flushes_partially_when_the_window_expires() {
        let base = Instant::now();
        let cancel = Cancellation::default();
        let events = std::cell::RefCell::new(Vec::new());
        let emit = |event: Json| events.borrow_mut().push(event);
        let (launcher, requests) = queued_gateway_launcher(vec![]);
        let mut group = GroupPreemption::with_launcher(2, launcher);
        group.hold_round(
            0,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            base,
        );
        assert!(
            GROUP_ROUND_WINDOW
                > preemption::LIVENESS_TIMEOUT
                    + crate::rtsp::CONNECT_TIMEOUT
                    + preemption::PROBE_TIMEOUT
        );
        let held = group.decide(
            base + GROUP_ROUND_WINDOW - Duration::from_millis(1),
            &[false, true],
            &cancel,
            &emit,
        );
        assert!(matches!(held.actions.first(), Some(GroupAction::Hold)));
        assert!(matches!(
            held.actions.get(1),
            Some(GroupAction::Empty {
                local_suspected: false
            })
        ));
        assert!(requests.borrow().is_empty());
        let expired = group.decide(base + GROUP_ROUND_WINDOW, &[false, true], &cancel, &emit);
        assert!(matches!(
            expired.actions.first(),
            Some(GroupAction::Apply(_, false))
        ));
        assert!(matches!(
            expired.actions.get(1),
            Some(GroupAction::Empty {
                local_suspected: false
            })
        ));
        assert!(requests.borrow().is_empty());
        assert!(events.borrow().is_empty());
        assert_eq!(group.episode.since, None);
    }
    #[test]
    fn a_slow_wave_during_suppression_stays_suppressed_across_the_window() {
        let base = Instant::now();
        let cancel = Cancellation::default();
        let events = std::cell::RefCell::new(Vec::new());
        let emit = |event: Json| events.borrow_mut().push(event);
        let silent = GatewayProbeOutcome::Gateway {
            gateway: "10.0.0.1".parse().unwrap(),
            reachability: preemption::GatewayReachability::Silent,
        };
        let (launcher, requests) = queued_gateway_launcher(vec![silent]);
        let mut group = GroupPreemption::with_launcher(2, launcher);
        group.hold_round(
            0,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            base,
        );
        group.hold_round(
            1,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            base,
        );
        let _ = group.decide(base, &[false, false], &cancel, &emit);
        let _ = group.decide(
            base + Duration::from_millis(10),
            &[false, false],
            &cancel,
            &emit,
        );
        assert!(group.episode.suppressing);
        assert_eq!(events.borrow().len(), 1);

        let wave = base + Duration::from_secs(3);
        group.hold_round(
            0,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            wave,
        );
        let held = group.decide(wave, &[false, true], &cancel, &emit);
        assert!(matches!(
            held.actions.as_slice(),
            [
                GroupAction::Hold,
                GroupAction::Empty {
                    local_suspected: true
                }
            ]
        ));
        let expired = group.decide(wave + GROUP_ROUND_WINDOW, &[false, true], &cancel, &emit);
        assert!(matches!(
            expired.actions.first(),
            Some(GroupAction::Apply(_, true))
        ));
        assert!(matches!(
            expired.actions.get(1),
            Some(GroupAction::Empty {
                local_suspected: true
            })
        ));
        assert!(group.episode.suppressing);
        assert_eq!(group.episode.since, Some(base));
        assert_eq!(events.borrow().len(), 1);
        assert_eq!(requests.borrow().len(), 1);
    }
    #[test]
    fn a_refused_member_prevents_all_failed_and_gateway_suppression() {
        let base = Instant::now();
        let (launcher, requests) = queued_gateway_launcher(vec![]);
        let mut group = GroupPreemption::with_launcher(2, launcher);
        let cancel = Cancellation::default();
        let events = std::cell::RefCell::new(Vec::new());
        let emit = |event: Json| events.borrow_mut().push(event);
        group.hold_round(
            0,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            base,
        );
        group.hold_round(
            1,
            failed_probe_round(preemption::ReceiverLiveness::Refused),
            base,
        );
        let decision = group.decide(base, &[false, false], &cancel, &emit);
        assert!(matches!(
            decision.actions.first(),
            Some(GroupAction::Apply(_, false))
        ));
        assert!(matches!(
            decision.actions.get(1),
            Some(GroupAction::Apply(_, false))
        ));
        assert!(
            requests.borrow().is_empty(),
            "a refused host answered, so no gateway probe runs"
        );
        assert!(events.borrow().is_empty());
        assert!(!group.episode.suppressing);
        assert_eq!(group.episode.since, None);
    }
    #[test]
    fn a_failed_gateway_discovery_uses_no_route_fallback() {
        let base = Instant::now();
        let (launcher, requests) = queued_gateway_launcher(vec![GatewayProbeOutcome::Failed]);
        let mut group = GroupPreemption::with_launcher(2, launcher);
        let cancel = Cancellation::default();
        let events = std::cell::RefCell::new(Vec::new());
        let emit = |event: Json| events.borrow_mut().push(event);
        group.hold_round(
            0,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            base,
        );
        group.hold_round(
            1,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            base,
        );
        let _ = group.decide(base, &[false, false], &cancel, &emit);
        let decision = group.decide(
            base + Duration::from_millis(5),
            &[false, false],
            &cancel,
            &emit,
        );
        assert!(group.episode.suppressing);
        assert_eq!(group.episode.since, Some(base));
        assert_eq!(group.episode.gateway, None);
        assert!(group.episode.discovered);
        assert_eq!(events.borrow().len(), 1);
        assert_eq!(events.borrow()[0]["verdict"], "local_network_unproven");
        assert_eq!(requests.borrow().len(), 1);
        assert!(
            decision
                .actions
                .iter()
                .all(|action| matches!(action, GroupAction::Apply(_, true)))
        );
        // A panicking gateway worker joins as Failed, never as suppression.
        let worker = thread::spawn(|| -> GatewayProbeOutcome { panic!("gateway probe panic") });
        let task = GatewayProbeTask {
            stop: Cancellation::default(),
            worker: Some(worker),
        };
        assert_eq!(task.join(), GatewayProbeOutcome::Failed);
    }
    #[test]
    fn a_failed_gateway_recheck_keeps_active_suppression() {
        let base = Instant::now();
        let gateway: IpAddr = "10.0.0.1".parse().unwrap();
        let silent = GatewayProbeOutcome::Gateway {
            gateway,
            reachability: preemption::GatewayReachability::Silent,
        };
        let (launcher, requests) =
            queued_gateway_launcher(vec![silent, GatewayProbeOutcome::Failed]);
        let mut group = GroupPreemption::with_launcher(2, launcher);
        let cancel = Cancellation::default();
        let events = std::cell::RefCell::new(Vec::new());
        let emit = |event: Json| events.borrow_mut().push(event);
        group.hold_round(
            0,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            base,
        );
        group.hold_round(
            1,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            base,
        );
        let _ = group.decide(base, &[false, false], &cancel, &emit);
        let _ = group.decide(
            base + Duration::from_millis(10),
            &[false, false],
            &cancel,
            &emit,
        );
        assert!(group.episode.suppressing);
        assert_eq!(events.borrow().len(), 1);

        let later = base + Duration::from_secs(3);
        group.hold_round(
            0,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            later,
        );
        group.hold_round(
            1,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            later,
        );
        let pending = group.decide(later, &[false, false], &cancel, &emit);
        assert!(
            pending
                .actions
                .iter()
                .all(|action| matches!(action, GroupAction::Hold))
        );
        let decision = group.decide(
            later + Duration::from_millis(5),
            &[false, false],
            &cancel,
            &emit,
        );
        assert!(group.episode.suppressing);
        assert_eq!(group.episode.since, Some(base));
        assert_eq!(group.episode.gateway, Some(gateway));
        assert!(!decision.suppression_ended);
        assert_eq!(events.borrow().len(), 1);
        assert!(
            decision
                .actions
                .iter()
                .all(|action| matches!(action, GroupAction::Apply(_, true)))
        );
        assert_eq!(
            *requests.borrow(),
            vec![
                GatewayProbeRequest::Discover,
                GatewayProbeRequest::Probe(gateway)
            ]
        );
    }
    #[test]
    fn a_local_suspect_round_does_not_advance_failures_or_hit_the_timeout() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut member, worker, _methods) =
            local_member_with_health(receiver.local_addr().unwrap(), None, Health::default());
        let base = Instant::now();
        member.ownership_check_started = Some(base);
        member.ownership_uncertain = true;
        let emitted = std::sync::Mutex::new(Vec::new());
        let now = base + OWNERSHIP_CHECK_TIMEOUT + Duration::from_secs(5);
        let pending = member.preemption.note_result(
            &Ok(preemption::ProbeReport {
                outcome: preemption::ProbeOutcome::BusyElsewhere,
                status_flags: Some(0),
                status_flags_state: preemption::StatusFlagsState::Present,
            }),
            now,
        );
        assert_eq!(pending.action, preemption::ProbeAction::Confirm);
        assert!(member.preemption.queueing());
        let (poll, healthy) = member.apply_preemption(
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            now,
            &|event| emitted.lock().unwrap().push(event),
            true,
        );
        assert!(matches!(poll, PreemptionPoll::Waiting));
        assert!(!healthy, "suppression holds even when media is unhealthy");
        assert!(!member.preempted);
        assert!(member.ownership_uncertain);
        assert!(!member.preemption.queueing());
        assert_eq!(member.preemption.liveness_failures(), 0);
        assert_eq!(
            member.preemption.scheduled(),
            Some(now + preemption::LIVENESS_RETRY)
        );
        {
            let events = emitted.lock().unwrap();
            assert!(
                events
                    .iter()
                    .all(|event| event["code"] != "ownership_timeout")
            );
            let probe = events
                .iter()
                .find(|event| event["code"] == "preemption_probe")
                .expect("the suppressed probe is logged");
            assert_eq!(probe["local_network_suspected"], true);
            assert_eq!(probe["outcome"], "ours_active");
            assert_eq!(probe["liveness_verdict"], "unknown");
            assert_eq!(probe["tcp_liveness"], "dead");
            assert_eq!(probe["liveness_failures"], 0);
        }
        drop(member);
        worker.join().unwrap();

        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut member, worker, _methods) =
            local_member_with_health(receiver.local_addr().unwrap(), None, Health::default());
        let base = Instant::now();
        member.ownership_check_started = Some(base);
        member.ownership_uncertain = true;
        let emitted = std::sync::Mutex::new(Vec::new());
        let now = base + OWNERSHIP_CHECK_TIMEOUT;
        let empty = PreemptionRound {
            media_healthy: false,
            signals: Vec::new(),
            probe: None,
        };
        let (poll, healthy) = member.apply_preemption(
            empty,
            now,
            &|event| emitted.lock().unwrap().push(event),
            true,
        );
        assert!(matches!(poll, PreemptionPoll::Waiting));
        assert!(!healthy);
        assert_eq!(member.preemption.liveness_failures(), 0);
        assert_eq!(
            member.preemption.scheduled(),
            Some(now + preemption::LIVENESS_RETRY)
        );
        let events = emitted.lock().unwrap();
        assert!(
            events
                .iter()
                .all(|event| event["code"] != "ownership_timeout")
        );
        let probe = events
            .iter()
            .find(|event| event["code"] == "preemption_probe")
            .expect("a no-probe suppression tick still logs");
        assert_eq!(probe["local_network_suspected"], true);
        assert_eq!(probe["outcome"], "ours_active");
        assert_eq!(probe["tcp_liveness"], "unknown");
        drop(events);
        drop(member);
        worker.join().unwrap();
    }
    #[test]
    fn suppression_ending_restores_a_bounded_ownership_deadline() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut member, worker, _methods) =
            local_member_with_health(receiver.local_addr().unwrap(), None, Health::default());
        let base = Instant::now();
        member.ownership_check_started = Some(base);
        member.ownership_uncertain = true;
        member
            .health
            .preemption_signal(preemption::Signal::ClockLost);
        let suppressed_at = base + Duration::from_secs(30);
        let (poll, _) = member.apply_preemption(
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            suppressed_at,
            &|_| {},
            true,
        );
        assert!(matches!(poll, PreemptionPoll::Waiting));
        assert_eq!(member.ownership_check_started, Some(base));
        member.reset_ownership_check_deadline(suppressed_at);
        assert_eq!(member.ownership_check_started, Some(suppressed_at));
        member
            .health
            .preemption_signal(preemption::Signal::ClockLost);
        let ours = synthetic_round(
            true,
            preemption::ReceiverLiveness::Alive,
            Ok(preemption::ProbeReport {
                outcome: preemption::ProbeOutcome::OursActive,
                status_flags: Some(preemption::RECEIVER_SESSION_ACTIVE),
                status_flags_state: preemption::StatusFlagsState::Present,
            }),
            Vec::new(),
        );
        let emitted = std::sync::Mutex::new(Vec::new());
        let (poll, _) = member.apply_preemption(
            ours,
            suppressed_at + Duration::from_secs(14),
            &|event| emitted.lock().unwrap().push(event),
            false,
        );
        assert!(matches!(poll, PreemptionPoll::Waiting));
        assert_eq!(member.ownership_check_started, Some(suppressed_at));
        let lost = synthetic_round(
            false,
            preemption::ReceiverLiveness::Unknown,
            Ok(preemption::ProbeReport {
                outcome: preemption::ProbeOutcome::Gone,
                status_flags: None,
                status_flags_state: preemption::StatusFlagsState::NotRead,
            }),
            Vec::new(),
        );
        let (poll, _) = member.apply_preemption(
            lost,
            suppressed_at + OWNERSHIP_CHECK_TIMEOUT,
            &|event| emitted.lock().unwrap().push(event),
            false,
        );
        assert!(matches!(
            poll,
            PreemptionPoll::Yield(ref fault)
                if fault.code == "ownership_unconfirmed" && !fault.retryable
        ));
        let events = emitted.lock().unwrap();
        let timeout = events
            .iter()
            .find(|event| event["code"] == "ownership_timeout")
            .expect("the restored deadline still times out");
        assert_eq!(timeout["elapsed_ms"], 15000);
        drop(events);
        drop(member);
        worker.join().unwrap();
    }
    #[test]
    fn stopping_mid_wave_joins_the_gateway_worker_and_discards_stale_yield() {
        let base = Instant::now();
        let cancel = Cancellation::default();
        let events = std::cell::RefCell::new(Vec::new());
        let emit = |event: Json| events.borrow_mut().push(event);
        let finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = finished.clone();
        let launcher: GatewayLauncher = Box::new(move |_| blocking_gateway_task(flag.clone()));
        let mut group = GroupPreemption::with_launcher(2, launcher);
        group.hold_round(
            0,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            base,
        );
        group.hold_round(
            1,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            base,
        );
        let pending = group.decide(base, &[false, false], &cancel, &emit);
        assert!(
            pending
                .actions
                .iter()
                .all(|action| matches!(action, GroupAction::Hold))
        );
        assert!(!finished.load(Ordering::Acquire));
        assert!(group.gateway_task.is_some());
        let stopping = Cancellation::default();
        stopping.cancel();
        let stopped = group.decide(
            base + Duration::from_millis(1),
            &[false, false],
            &stopping,
            &emit,
        );
        assert!(
            finished.load(Ordering::Acquire),
            "stopping cancels and joins the gateway worker"
        );
        assert!(
            stopped
                .actions
                .iter()
                .all(|action| matches!(action, GroupAction::Hold)),
            "no stale preemption yield is emitted"
        );
        assert!(group.gateway_task.is_none());
        assert!(!group.is_holding(0));
        assert!(!group.is_holding(1));
        assert!(events.borrow().is_empty());

        let finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = finished.clone();
        let launcher: GatewayLauncher = Box::new(move |_| blocking_gateway_task(flag.clone()));
        let mut group = GroupPreemption::with_launcher(2, launcher);
        group.hold_round(
            0,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            base,
        );
        group.hold_round(
            1,
            failed_probe_round(preemption::ReceiverLiveness::Dead),
            base,
        );
        let _ = group.decide(base, &[false, false], &cancel, &emit);
        assert!(!finished.load(Ordering::Acquire));
        drop(group);
        assert!(
            finished.load(Ordering::Acquire),
            "dropping the coordinator joins the gateway worker"
        );
    }
    #[test]
    fn setup_rejections_are_terminal_while_running_feedback_rejections_degrade() {
        // Q16 boundary: 401/403/454 before streaming starts cannot be fixed on
        // this connection, so they stay terminal authentication failures. The
        // classifier is never run on the preemption path.
        for status in [401, 403, 454] {
            let error = anyhow::anyhow!("SETUP rtsp://127.0.0.1/test: RTSP/1.0 {status} Rejected");
            let fault = Fault::from_setup_error("127.0.0.1", &error);
            assert_eq!(fault.channel, "setup");
            assert_eq!(fault.code, "authentication_failed");
            assert!(!fault.retryable);
            assert_ne!(fault.code, "preempted");
        }
        // Q34: the same status on a *running* `/feedback` probe is a different
        // path — a retryable control-plane degradation, not an auth fault.
        let feedback = Fault::feedback_rejected("127.0.0.1", 403, "RTSP/1.0 403 Forbidden");
        assert_eq!(feedback.channel, "feedback");
        assert_eq!(feedback.code, "feedback_rejected");
        assert!(feedback.retryable);
        assert!(feedback.message.contains("keeping healthy media session"));
        // Non-status setup failures keep their existing generic classification.
        let generic =
            Fault::from_setup_error("127.0.0.1", &anyhow::anyhow!("missing stream response"));
        assert_eq!(generic.code, "protocol_error");
        assert!(!generic.retryable);
    }
    #[test]
    fn interrupted_gap_fill_counts_only_completed_slots() {
        let start = Instant::now();
        let mut schedule = MediaSchedule::new(start, 44_100);
        let mut telemetry = crate::telemetry::SessionTelemetry::new();
        let mut remaining = 0;
        let action = plan_recovery(
            &mut schedule,
            &mut remaining,
            start + Duration::from_millis(20),
            start + Duration::from_millis(120),
        );
        assert_eq!(action, crate::transport::LateAction::Silence(2));
        assert_eq!(schedule.recoveries, 1);
        assert_eq!(telemetry.snapshot()["timeline_gap_filled"], 0);
        assert_eq!(remaining, 2);
        complete_media_slot(&mut schedule, &mut remaining, &mut telemetry);
        let interrupted = telemetry.snapshot();
        assert_eq!(interrupted["timeline_gap_filled"], 1);
        assert_eq!(remaining, 1);
        complete_media_slot(&mut schedule, &mut remaining, &mut telemetry);
        complete_media_slot(&mut schedule, &mut remaining, &mut telemetry);
        assert_eq!(telemetry.snapshot()["timeline_gap_filled"], 2);
        assert_eq!(schedule.frames, 3 * FRAMES as u64);
    }

    #[test]
    fn live_reanchor_preserves_capture_when_unwinding_the_shift() {
        use crate::live::tests::{enqueue, queue_target, source_with};

        // Simulate continuous ten-millisecond capture blocks following a late
        // wake. The unguarded schedule is the control, with the same producer.
        for rate in [44_100, 48_000] {
            for guarded in [false, true] {
                let source = source_with(rate, crate::equalizer::Settings::default());
                let start = Instant::now();
                let mut schedule = MediaSchedule::new(start, rate);
                let wake = start + Duration::from_micros(73_236);
                assert_eq!(
                    schedule.late_action(wake, start + Duration::from_millis(120)),
                    crate::transport::LateAction::Reanchor
                );
                let applied = schedule.reanchor(wake).unwrap();
                // Begin with a full target after the trim. Test subsequent
                // starvation independently of any missing input during the stall.
                enqueue(&source, queue_target(&source), 0.25);
                source.packet(1.0).unwrap();
                schedule.sent();
                let block = Duration::from_millis(10);
                let mut capture = wake + block;
                let mut removed = Duration::ZERO;
                while schedule.deadline() < wake + Duration::from_secs(12) {
                    let now = schedule.deadline();
                    while capture <= now {
                        enqueue(&source, rate as usize / 100, 0.25);
                        capture += block;
                    }
                    if let Some(step) = relax_after_stall(
                        &mut schedule,
                        now,
                        Duration::ZERO,
                        guarded.then_some(&source),
                        0,
                    ) {
                        removed += step;
                    }
                    source.packet(1.0).unwrap();
                    schedule.sent();
                }
                assert_eq!(
                    removed + Duration::from_nanos(schedule.anchor_shift_ns()),
                    applied
                );
                let metrics = source.metrics();
                assert_eq!(metrics.dropped_frames, 0);
                if guarded {
                    assert_eq!(metrics.underrun_packets, 0);
                } else {
                    assert!(metrics.underrun_packets > 0);
                }
                assert_eq!(schedule.shift, Duration::ZERO);
            }
        }
    }

    #[test]
    fn sparse_live_stalls_do_not_exhaust_the_recovery_budget() {
        let source = crate::live::tests::source();
        crate::live::tests::enqueue(&source, crate::live::tests::queue_target(&source), 0.25);
        let start = Instant::now();
        let mut schedule = MediaSchedule::new(start, crate::rtp::RATE);
        schedule.playout_lead = Duration::from_millis(30);
        for _ in 0..30 {
            let wake = schedule.deadline() + Duration::from_micros(73_236);
            let applied = schedule.reanchor(wake).expect("independent stall");
            let later = wake + Duration::from_secs(12);
            schedule.settle_live_shift(later, Duration::ZERO);
            assert_eq!(schedule.shift, applied, "a pause cannot clear the cap");
            while schedule.deadline() < later {
                schedule.sent();
            }
            let due = schedule.deadline();
            let render = schedule.playout_deadline();
            let anchor = schedule.anchor_shift_ns();
            assert_eq!(
                relax_after_stall(&mut schedule, due, Duration::ZERO, Some(&source), 0),
                None
            );
            assert_eq!(schedule.shift, Duration::ZERO);
            assert_eq!(schedule.deadline(), due);
            assert_eq!(schedule.playout_deadline(), render);
            assert_eq!(schedule.anchor_shift_ns(), anchor);
            assert_eq!(schedule.start, start);
        }
        assert_eq!(schedule.reanchored, 30);
    }

    #[test]
    fn live_relax_waits_for_surplus_without_spending_the_interval_or_adaptive_lead() {
        use crate::live::tests::{enqueue, queue_target, source};

        let live = source();
        let now = Instant::now();
        let mut schedule = MediaSchedule::new(now, crate::rtp::RATE);
        schedule.shift = Duration::from_millis(12);
        schedule.playout_lead = Duration::from_millis(30);
        let step = |schedule: &mut MediaSchedule, at, remaining| {
            relax_after_stall(schedule, at, Duration::ZERO, Some(&live), remaining)
        };
        enqueue(&live, queue_target(&live) + FRAMES - 1, 0.25);
        assert_eq!(step(&mut schedule, now, 0), None);
        enqueue(&live, 1, 0.25);
        assert_eq!(step(&mut schedule, now, 1), None);
        let first = step(&mut schedule, now, 0).unwrap();
        assert_eq!(step(&mut schedule, now, 0), None);
        live.packet(1.0).unwrap();
        let next = now + Duration::from_secs(1);
        assert_eq!(step(&mut schedule, next, 0), None);
        enqueue(&live, FRAMES, 0.25);
        let last = step(&mut schedule, next, 0).unwrap();
        assert_eq!(first + last, Duration::from_millis(12));
        assert_eq!(schedule.shift, Duration::ZERO);
        assert_eq!(schedule.playout_lead, Duration::from_millis(30));
    }

    #[test]
    fn stalled_sender_reanchors_instead_of_rebuilding_and_keeps_seq_linear() {
        // Protocol-level version of the roadmap acceptance check: after a 300 ms
        // stall the sender must move its timeline, not tear the session down.
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let audio = UdpSocket::bind("127.0.0.1:0").unwrap();
        let control = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut media = MediaTransport::new(
            Packetizer::new([7; 32], 100, 0, 1),
            audio,
            control,
            receiver.local_addr().unwrap(),
        )
        .unwrap();
        media.connect_audio(receiver.local_addr().unwrap()).unwrap();
        media.configure_latency(Duration::from_millis(200), false);
        let rate = 44_100u32;
        let start = Instant::now();
        let mut schedule = MediaSchedule::new(start, rate);
        let pcm = vec![0u8; rtp::PCM_BYTES];
        let mut sends = 0usize;
        let mut pending_silence = 0u64;
        let mut stalls = 0usize;
        for step in 0..40 {
            if step == 10 || step == 25 {
                // Simulate the sender thread being descheduled.
                thread::sleep(Duration::from_millis(300));
                stalls += 1;
            }
            let now = Instant::now();
            let earliest_render = schedule.deadline() + Duration::from_millis(200);
            match schedule.late_action(now, earliest_render) {
                crate::transport::LateAction::OnTime => {}
                crate::transport::LateAction::Silence(fill) => {
                    // Covering the gap in place is still the cheapest recovery.
                    assert_eq!(
                        schedule.recovery_silence(now, earliest_render).unwrap(),
                        fill
                    );
                    schedule.recoveries += 1;
                    pending_silence += fill;
                }
                crate::transport::LateAction::Reanchor => {
                    // The pre-change code returned `timeline_expired` here.
                    assert!(
                        schedule.recovery_silence(now, earliest_render).is_err(),
                        "a session-wide expiry is what this test avoids"
                    );
                    let shift = schedule.reanchor(now).expect("re-anchor budget");
                    assert!(!shift.is_zero());
                }
            }
            for _ in 0..pending_silence {
                while Instant::now() < schedule.deadline() {
                    thread::sleep(Duration::from_micros(200));
                }
                media
                    .send(
                        &pcm,
                        false,
                        Instant::now(),
                        schedule.deadline(),
                        &Health::default(),
                    )
                    .expect("concealment must not fail the session");
                schedule.sent();
                sends += 1;
            }
            pending_silence = 0;
            while Instant::now() < schedule.deadline() {
                thread::sleep(
                    schedule
                        .deadline()
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(1)),
                );
            }
            media
                .send(
                    &pcm,
                    step == 0,
                    Instant::now(),
                    schedule.deadline(),
                    &Health::default(),
                )
                .expect("a stalled sender must recover without a fresh session");
            schedule.sent();
            sends += 1;
        }
        assert_eq!(stalls, 2);
        assert!(
            schedule.reanchored >= 1,
            "the stall must have been absorbed by a re-anchor"
        );
        assert!(schedule.shift > Duration::ZERO);
        // Every received packet is contiguous and steps exactly one frame block:
        // re-anchoring moves the anchor, never the sequence.
        let mut packets = Vec::new();
        let mut buffer = [0u8; 1600];
        while let Ok(n) = receiver.recv(&mut buffer) {
            packets.push(buffer[..n].to_vec());
        }
        assert_eq!(packets.len(), sends);
        for pair in packets.windows(2) {
            let seq = u16::from_be_bytes([pair[0][2], pair[0][3]]);
            let next = u16::from_be_bytes([pair[1][2], pair[1][3]]);
            assert_eq!(next, seq.wrapping_add(1), "sequence must stay linear");
            let rtp = u32::from_be_bytes(pair[0][4..8].try_into().unwrap());
            let next_rtp = u32::from_be_bytes(pair[1][4..8].try_into().unwrap());
            assert_eq!(next_rtp.wrapping_sub(rtp), rtp::FRAMES as u32);
        }
        assert_eq!(schedule.skipped_packets, 0, "no slots were dropped");
    }

    #[test]
    fn silence_releases_both_members_and_activity_resumes_current_audio() {
        silence_release(false, false);
    }
    #[test]
    fn software_stereo_releases_both_members_and_activity_resumes_current_audio() {
        silence_release(true, false);
    }
    #[test]
    fn activity_during_native_stereo_drain_resumes_without_another_capture_packet() {
        silence_release(false, true);
    }
    #[test]
    fn activity_during_software_stereo_drain_resumes_without_another_capture_packet() {
        silence_release(true, true);
    }
    fn silence_release(software: bool, activity_during_drain: bool) {
        use std::sync::atomic::{AtomicU64, Ordering};
        let options: ProbeOptions = serde_json::from_value(json!({"peers":[{"host":"127.0.0.1"}],"source":"loopback","duration_ms":0,"latency_ms":120,"gain":0.0})).unwrap();
        let options = ProbeOptions {
            sound_glow: crate::sound_glow::Control::default(),
            group_mode: if software {
                "software_stereo"
            } else {
                "native_stereo"
            }
            .into(),
            ..options
        };
        // Accelerated policy used only with synthetic audio and localhost peers.
        let standby = crate::standby::Control::new(crate::standby::Settings {
            enabled: true,
            silence_seconds: 0.08,
        });
        let source = crate::live::tests::source();
        let gain = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0.0f32.to_bits()));
        for _ in 0..2 {
            let (a, rx_a, server_a) = local_member();
            let (b, rx_b, server_b) = local_member();
            let mut members = vec![a, b];
            if software {
                members[0].peer.profile.channel = crate::profile::Channel::Left;
                members[1].peer.profile.channel = crate::profile::Channel::Right;
            }
            // Connect each member to its own UDP peer.
            members[0]
                .media
                .connect_audio(rx_a.local_addr().unwrap())
                .unwrap();
            members[1]
                .media
                .connect_audio(rx_b.local_addr().unwrap())
                .unwrap();
            // The quiet case has no producer running through the pause decision.
            // In the other case, inject activity at the actual drain boundary.
            crate::live::tests::feed(&source, 0.02);
            let activity = source.last_audio();
            assert!(activity > 0);
            let drained = AtomicU64::new(0);
            let drain_activity = AtomicU64::new(0);
            let outcome = send_packets(
                &options,
                &Cancellation::default(),
                &gain,
                crate::volume::Control::default(),
                Some(&source),
                &standby,
                &Clock::new(),
                None,
                &mut members,
                None,
                &[],
                None,
                &|event| {
                    if event["event"] == "timeline_drained" {
                        assert_eq!(drained.fetch_add(1, Ordering::SeqCst), 0);
                        assert_eq!(source.last_audio(), activity);
                        // The sender already left its live loop. A capture overflow
                        // during the final drain belongs only to the worker total.
                        let before = json!(source.capture_metrics_report());
                        crate::live::tests::enqueue(&source, source.depth().1 + 1, 0.0);
                        let after = json!(source.capture_metrics_report());
                        assert!(
                            after["dropped_frames"].as_u64().unwrap()
                                > before["dropped_frames"].as_u64().unwrap()
                        );
                        assert_eq!(
                            after["playback_dropped_frames"],
                            before["playback_dropped_frames"]
                        );
                        if activity_during_drain {
                            crate::live::tests::feed(&source, 0.02);
                            drain_activity.store(source.last_audio(), Ordering::SeqCst);
                        }
                    }
                },
            )
            .unwrap();
            let StreamEnd::Silence(at) = outcome else {
                panic!("transport did not enter standby")
            };
            assert_eq!(drained.load(Ordering::SeqCst), 1);
            assert!(at.saturating_sub(activity) >= 80_000_000);
            if activity_during_drain {
                assert!(drain_activity.load(Ordering::SeqCst) > at);
                assert_eq!(source.last_audio(), drain_activity.load(Ordering::SeqCst));
            } else {
                assert_eq!(
                    source.last_audio(),
                    activity,
                    "gain zero preserves capture activity"
                );
            }
            assert!(members.iter().all(|m| m.closed && m.feedback.is_none()));
            server_a.join().unwrap();
            server_b.join().unwrap();
            for receiver in [&rx_a, &rx_b] {
                let mut data = [0u8; 4096];
                let mut packets = 0;
                while receiver.recv(&mut data).is_ok() {
                    packets += 1;
                }
                assert!(packets > 0, "both receivers must get media before standby");
                assert!(receiver.recv(&mut data).is_err(), "standby must stop media");
            }
            assert_eq!(
                standby.should_resume(source.last_audio(), at),
                activity_during_drain
            );
            crate::live::tests::feed(&source, 0.02);
            assert!(standby.should_resume(source.last_audio(), at));
            source.discard_stale();
        }
    }
    /// A session shaped for the summary tests: one loopback peer, no audio
    /// device, and an optional IPC identity (empty means "do not touch the file").
    fn summary_options(report_id: &str, group_mode: &str, duration_ms: u32) -> ProbeOptions {
        let mut options: ProbeOptions = serde_json::from_value(json!({
            "peers": [{"host": "127.0.0.1"}],
            "source": "loopback",
            "duration_ms": duration_ms,
            "latency_ms": 120,
            "gain": 0.0
        }))
        .unwrap();
        options.group_mode = group_mode.into();
        options.report_session_id = report_id.into();
        options
    }

    #[test]
    fn playback_joins_pending_metadata_before_closing_its_receiver() {
        // IPC metadata is process-wide. Run the actual media loop in its own
        // test process so its track cannot reach another parallel loopback test.
        const CHILD: &str = "AIRFLASH_TEST_PENDING_METADATA";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "session::tests::playback_joins_pending_metadata_before_closing_its_receiver",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }

        let (mut member, _media, initial_server) = local_member();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let connection =
            Connection::connect(listener.local_addr().unwrap(), Cancellation::default()).unwrap();
        member.receiver_ended = connection.receiver_ended();
        member.conn = std::sync::Arc::new(std::sync::Mutex::new(connection));
        initial_server.join().unwrap();
        let (socket, _) = listener.accept().unwrap();
        let cancel = Cancellation::default();
        let stop = cancel.clone();
        let server = thread::spawn(move || {
            let mut receiver = Connection::from_stream(socket, Cancellation::default()).unwrap();
            let mut progress = None;
            loop {
                let request = receiver
                    .read_for(Duration::from_secs(3), None)
                    .unwrap()
                    .expect("next control request");
                let sequence = &request.headers["cseq"];
                if request.body.starts_with(b"progress: ") {
                    // Stop while the worker holds the shared connection awaiting this reply.
                    progress = Some(sequence.clone());
                    stop.cancel();
                    continue;
                }
                if progress.is_some() {
                    assert_ne!(
                        request.method(),
                        Some("SET_PARAMETER"),
                        "metadata after stop"
                    );
                }
                if request.method() == Some("TEARDOWN")
                    && let Some(pending) = &progress
                {
                    receiver
                        .write(
                            format!(
                                "RTSP/1.0 200 OK\r\nCSeq: {pending}\r\nContent-Length: 0\r\n\r\n"
                            )
                            .as_bytes(),
                        )
                        .unwrap();
                }
                let reply =
                    format!("RTSP/1.0 200 OK\r\nCSeq: {sequence}\r\nContent-Length: 0\r\n\r\n");
                receiver.write(reply.as_bytes()).unwrap();
                if request.method() == Some("TEARDOWN") {
                    assert!(progress.is_some());
                    break;
                }
            }
        });
        crate::metadata::global().set(
            1,
            crate::metadata::NowPlaying {
                title: "Synthetic track".into(),
                ..Default::default()
            },
        );
        let options = summary_options("", "single", 3000);
        let gain = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0.0f32.to_bits()));
        let mut members = [member];
        let _ = send_packets(
            &options,
            &cancel,
            &gain,
            crate::volume::Control::default(),
            None,
            &crate::standby::Control::default(),
            &Clock::new(),
            None,
            &mut members,
            None,
            &[],
            None,
            &|_| {},
        );
        server.join().unwrap();
        assert!(members[0].closed);
    }

    fn summary_events(events: &std::sync::Arc<std::sync::Mutex<Vec<Json>>>) -> Vec<Json> {
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| event["event"] == "session_summary")
            .cloned()
            .collect()
    }

    #[test]
    fn a_buffered_link_expires_instead_of_shifting_an_unpublished_anchor() {
        buffered_expiry(false);
    }
    #[test]
    fn forced_buffered_playback_also_rebuilds_instead_of_shifting_the_anchor() {
        buffered_expiry(true);
    }
    fn buffered_expiry(forced: bool) {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let tcp = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut bytes = [0; 4096];
            while socket.read(&mut bytes).unwrap_or(0) > 0 {}
        });
        let (mut member, _receiver, server) = local_member();
        member.media.connect_buffered(address).unwrap();
        let mut members = vec![member];
        let mut options = summary_options("", "single", 0);
        options.force_latency = forced;
        let gain = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0.0f32.to_bits()));
        let events = std::sync::Mutex::new(Vec::new());
        let outcome = send_packets(
            &options,
            &Cancellation::default(),
            &gain,
            crate::volume::Control::default(),
            None,
            &crate::standby::Control::default(),
            &Clock::new(),
            None,
            &mut members,
            None,
            &[],
            None,
            &|event| {
                if event["event"] == "streaming" {
                    thread::sleep(Duration::from_millis(200));
                }
                events.lock().unwrap().push(event);
            },
        );
        let error = outcome.unwrap_err();
        assert_eq!(
            error.downcast_ref::<Fault>().unwrap().code,
            "timeline_expired"
        );
        assert!(
            events
                .lock()
                .unwrap()
                .iter()
                .all(|event| event["code"] != "timeline_reanchored")
        );
        drop(members);
        server.join().unwrap();
        tcp.join().unwrap();
    }
    #[test]
    fn forced_udp_expires_without_moving_the_timeline_after_a_large_stall() {
        let (mut member, receiver, server) = local_member();
        member
            .media
            .connect_audio(receiver.local_addr().unwrap())
            .unwrap();
        let mut members = vec![member];
        let mut options = summary_options("", "single", 0);
        options.force_latency = true;
        let gain = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0.0f32.to_bits()));
        let events = std::sync::Mutex::new(Vec::new());
        let result = send_packets(
            &options,
            &Cancellation::default(),
            &gain,
            crate::volume::Control::default(),
            None,
            &crate::standby::Control::default(),
            &Clock::new(),
            None,
            &mut members,
            None,
            &[],
            None,
            &|event| {
                if event["event"] == "streaming" {
                    thread::sleep(Duration::from_millis(200));
                }
                events.lock().unwrap().push(event);
            },
        );
        assert_eq!(
            result.unwrap_err().downcast_ref::<Fault>().unwrap().code,
            "timeline_expired"
        );
        let events = events.lock().unwrap();
        assert!(
            events
                .iter()
                .all(|e| e["code"] != "timeline_reanchored" && e["event"] != "lead_changed")
        );
        let summary = events
            .iter()
            .find(|e| e["event"] == "transport_metrics")
            .unwrap();
        assert_eq!(summary["timeline_reanchored"], 0);
        drop(members);
        server.join().unwrap();
    }
    #[test]
    fn a_zero_forced_target_expires_promptly_instead_of_spinning_or_adding_delay() {
        let (mut member, receiver, server) = local_member();
        member
            .media
            .connect_audio(receiver.local_addr().unwrap())
            .unwrap();
        member.media.configure_latency(Duration::ZERO, true);
        let mut members = vec![member];
        let mut options = summary_options("", "single", 0);
        options.force_latency = true;
        options.latency_ms = 0;
        let gain = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0.0f32.to_bits()));
        let began = Instant::now();
        let result = send_packets(
            &options,
            &Cancellation::default(),
            &gain,
            crate::volume::Control::default(),
            None,
            &crate::standby::Control::default(),
            &Clock::new(),
            None,
            &mut members,
            None,
            &[],
            None,
            &|_| {},
        );
        assert_eq!(
            result.unwrap_err().downcast_ref::<Fault>().unwrap().code,
            "timeline_expired"
        );
        assert!(began.elapsed() < Duration::from_secs(3));
        assert_eq!(members[0].media.metrics.packets_sent, 0);
        drop(members);
        server.join().unwrap();
    }
    #[test]
    fn a_normal_stop_emits_exactly_one_session_summary() {
        let options = summary_options("", "single", 40);
        let (mut member, receiver, server) = local_member();
        member
            .media
            .connect_audio(receiver.local_addr().unwrap())
            .unwrap();
        let gain = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0.0f32.to_bits()));
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = events.clone();
        let mut members = vec![member];
        let outcome = send_packets(
            &options,
            &Cancellation::default(),
            &gain,
            crate::volume::Control::default(),
            None,
            &crate::standby::Control::default(),
            &Clock::new(),
            None,
            &mut members,
            None,
            &[],
            None,
            &|event| sink.lock().unwrap().push(event),
        );
        assert!(matches!(&outcome, Ok(StreamEnd::Finished)), "{outcome:?}");
        let summaries = summary_events(&events);
        assert_eq!(
            summaries.len(),
            1,
            "a normal stop must emit exactly one summary: {summaries:?}"
        );
        for column in crate::telemetry::SUMMARY_COLUMNS {
            if column.starts_with("timeline_resets_") {
                continue;
            }
            assert!(summaries[0].get(column).is_some(), "missing {column}");
        }
        // A normal stop has no reset: every bucket is zero and the last reason is
        // the sentinel, not an empty string and not a fabricated `start`.
        let resets = summaries[0]["timeline_resets"].as_object().unwrap();
        for reason in crate::telemetry::TimelineResetReason::ALL {
            assert_eq!(resets[reason.name()], json!(0), "{}", reason.name());
        }
        assert_eq!(
            summaries[0]["last_timeline_reset_reason"],
            crate::telemetry::NO_TIMELINE_RESET
        );
        // No stall happened, so the severity counters stay at zero (Q44 §一).
        assert_eq!(summaries[0]["stall_rtx_drained"], json!(0));
        assert_eq!(summaries[0]["stall_rtx_drained_max"], json!(0));
        assert_eq!(summaries[0]["stall_rtx_drained_capped"], json!(0));
        assert!(summaries[0].get("rebuild_count").is_none());
        drop(members);
        server.join().unwrap();
    }

    #[test]
    fn one_summary_on_the_fault_path_and_teardown_adds_none() {
        let options = summary_options("", "single", 0);
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let health = Health::default();
        let (mut member, server, methods) =
            local_member_with_health(receiver.local_addr().unwrap(), None, health.clone());
        member
            .media
            .connect_audio(receiver.local_addr().unwrap())
            .unwrap();
        // The media loop checks this on its first iteration and fails exactly like
        // a worker-detected fault would.
        health.fail_for_test(Fault::new(
            "127.0.0.1",
            "control",
            "synthetic_fault",
            true,
            "synthetic fault",
        ));
        let gain = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0.0f32.to_bits()));
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = events.clone();
        let mut members = vec![member];
        let outcome = send_packets(
            &options,
            &Cancellation::default(),
            &gain,
            crate::volume::Control::default(),
            None,
            &crate::standby::Control::default(),
            &Clock::new(),
            None,
            &mut members,
            None,
            &[],
            None,
            &|event| sink.lock().unwrap().push(event),
        );
        assert!(outcome.is_err(), "the injected fault must end the session");
        let summaries = summary_events(&events);
        assert_eq!(
            summaries.len(),
            1,
            "the fault path must emit exactly one summary: {summaries:?}"
        );
        drop(members);
        server.join().unwrap();
        // The normal teardown still ran after the fault; it must not add a row.
        assert!(
            methods
                .lock()
                .unwrap()
                .iter()
                .any(|method| method == "TEARDOWN"),
            "normal teardown did not run"
        );
    }

    #[test]
    fn capture_metrics_report_matches_the_aggregation_snapshot() {
        let source = crate::live::tests::source();
        let mut baseline = None;
        let mut telemetry = crate::telemetry::SessionTelemetry::new();
        let initial = sample_capture(&source, &mut baseline, &mut telemetry);
        assert_eq!(
            serde_json::to_value(&initial.metrics).unwrap(),
            serde_json::to_value(baseline.as_ref().unwrap()).unwrap()
        );

        source.packet(0.0).unwrap();
        let sampled = sample_capture(&source, &mut baseline, &mut telemetry);
        assert_eq!(telemetry.underruns_idle, 1);
        assert_eq!(telemetry.underruns_active, 0);
        // Capture can change after aggregation, before the report is serialized.
        source.packet(0.0).unwrap();
        assert_eq!(
            serde_json::to_value(&sampled.metrics).unwrap(),
            serde_json::to_value(baseline.as_ref().unwrap()).unwrap()
        );
        let event = json!({"event":"capture_metrics","metrics":sampled});
        assert_eq!(event["metrics"]["underrun_packets"], 1);
        assert_eq!(event["metrics"]["fully_padded_packets"], 1);
        assert_eq!(source.metrics().underrun_packets, 2);

        let final_sample = sample_capture(&source, &mut baseline, &mut telemetry);
        assert_eq!(telemetry.underruns_idle, 2);
        assert_eq!(final_sample.metrics.underrun_packets, 2);
        assert_eq!(
            serde_json::to_value(final_sample.metrics).unwrap(),
            serde_json::to_value(baseline.as_ref().unwrap()).unwrap()
        );
    }
    #[test]
    fn capture_baseline_counts_pre_first_sample_deltas_once() {
        let source = crate::live::tests::source();
        let mut baseline = Some(source.capture_metrics_report().metrics);
        let mut telemetry = crate::telemetry::SessionTelemetry::new();
        let capacity = source.depth().1;
        crate::live::tests::enqueue(&source, capacity + 3, 0.01);
        crate::live::tests::note_discontinuity(&source, "endpoint_lost");
        let first = sample_capture(&source, &mut baseline, &mut telemetry);
        assert_eq!(first.metrics.overflow_events, 1);
        assert_eq!(first.metrics.discontinuities, 1);
        assert_eq!(telemetry.input_drops, 3);
        assert_eq!(telemetry.capture_glitches, 2);
        let drops = telemetry.input_drops;
        let glitches = telemetry.capture_glitches;
        let _ = sample_capture(&source, &mut baseline, &mut telemetry);
        assert_eq!(telemetry.input_drops, drops);
        assert_eq!(telemetry.capture_glitches, glitches);
    }
    #[test]
    fn capture_baseline_excludes_intentional_startup_trim() {
        let source = crate::live::tests::source();
        let capacity = source.depth().1;
        let target = crate::live::tests::queue_target(&source);
        let mut baseline = Some(source.capture_metrics_report().metrics);
        let mut telemetry = crate::telemetry::SessionTelemetry::new();
        crate::live::tests::enqueue(&source, capacity, -0.25);
        let now = source.last_audio();
        let _ = source.first_live_packet(1.0, now).unwrap();
        let report = sample_capture(&source, &mut baseline, &mut telemetry);
        assert_eq!(report.metrics.dropped_frames, (capacity - target) as u64);
        assert_eq!(
            report.metrics.startup_trim_frames,
            (capacity - target) as u64
        );
        assert_eq!(telemetry.input_drops, 0);
        assert_eq!(telemetry.capture_glitches, 0);
    }
    #[test]
    fn session_summary_copies_every_number_from_its_existing_counter() {
        let options = summary_options("abc", "software_stereo", 0);
        let (mut member, _receiver, _server) = local_member();
        member.media.metrics.retransmit_requests = 7;
        member.media.metrics.retransmits_sent = 5;
        let mut telemetry = crate::telemetry::SessionTelemetry::new();
        for lateness_ms in [1.0, 2.0, 3.0] {
            telemetry.observe_lateness(lateness_ms);
        }
        telemetry.gap_filled = 11;
        telemetry.reanchored = 2;
        // Q44 §一: stall severity is copied verbatim, separately from the count.
        telemetry.stall_rtx_drained = 12;
        telemetry.stall_rtx_drained_max = 7;
        // Q47 §三: drains the 250 ms window could not prove exact are counted
        // separately so a distribution over `_max` never mixes in lower bounds.
        telemetry.stall_rtx_drained_capped = 2;
        telemetry.underruns_active = 4;
        telemetry.underruns_idle = 9;
        telemetry.servo_engagements = 3;
        telemetry.servo_step_resets = 6;
        // `expired` stays a telemetry counter (the `timeline_expired` symptom),
        // but it is no longer a summary column: only the reason buckets are.
        telemetry.expired = 1;
        telemetry.lead_extra_ms = 45.0;
        telemetry.lead_shift_count = 2;
        telemetry.lead_shift_total_us = 3_000;
        telemetry.record_timeline_reset(TimelineResetReason::ConfirmedTransportFailure);
        telemetry.record_timeline_reset(TimelineResetReason::LatencyChange);
        telemetry.record_timeline_reset(TimelineResetReason::LatencyChange);
        let summary = session_summary(
            &options,
            std::slice::from_ref(&member),
            &telemetry,
            45,
            Duration::from_millis(12_500),
        );
        assert_eq!(
            summary.session_id,
            format!("abc-{}", telemetry.session_epoch)
        );
        assert_eq!(summary.topology, "software_stereo");
        // `unnegotiated()` is the NTP/PCM profile used by these local peers.
        assert_eq!(summary.codec, "pcm");
        assert_eq!(summary.timing, "ntp");
        assert_eq!(summary.applied_lead_ms, 45);
        // Lead-shift counters are copied verbatim and stay outside the buckets.
        assert_eq!(summary.lead_shift_count, 2);
        assert_eq!(summary.lead_shift_total_us, 3_000);
        assert_eq!(summary.packets, 3);
        assert_eq!(summary.rtx_req, 7);
        assert_eq!(summary.rtx_resent, 5);
        // Idle keepalive underruns are not dropouts and must not be counted.
        assert_eq!(summary.underruns, 4);
        assert_eq!(summary.gap_filled, 11);
        assert_eq!(summary.reanchored, 2);
        assert_eq!(summary.stall_rtx_drained, 12);
        assert_eq!(summary.stall_rtx_drained_max, 7);
        assert_eq!(summary.stall_rtx_drained_capped, 2);
        assert_eq!(summary.servo_engagements, 3);
        assert_eq!(summary.baseline_resets, 6);
        assert_eq!(summary.mean_lateness_ms, 2.0);
        assert_eq!(
            summary.p99_lateness_ms,
            round3(telemetry.lateness.percentile_ms(0.99))
        );
        assert_eq!(summary.max_lateness_ms, 3.0);
        assert_eq!(summary.duration_s, 12.5);
        // Q40: the buckets come from the reason sites, never from `expired`.
        assert_eq!(summary.timeline_resets.confirmed_transport_failure, 1);
        assert_eq!(summary.timeline_resets.latency_change, 2);
        assert_eq!(summary.timeline_resets.silence_resume, 0);
        assert_eq!(summary.timeline_resets.total(), 3);
        assert_eq!(summary.last_timeline_reset_reason, "latency_change");
        let event = summary.event();
        assert!(event.get("rebuild_count").is_none());
        assert_eq!(event["stall_rtx_drained"], json!(12));
        assert_eq!(event["stall_rtx_drained_max"], json!(7));
        assert_eq!(event["stall_rtx_drained_capped"], json!(2));
        assert_eq!(
            event["timeline_resets"]["confirmed_transport_failure"],
            json!(1)
        );
        assert_eq!(event["last_timeline_reset_reason"], json!("latency_change"));
    }

    #[test]
    fn a_resumed_attempt_records_the_cause_it_was_started_with() {
        // The standby pause ends the previous attempt; the resume builds a fresh
        // timeline and must report `silence_resume`, not a transport failure.
        let options = summary_options("", "single", 40);
        let (mut member, receiver, server) = local_member();
        member
            .media
            .connect_audio(receiver.local_addr().unwrap())
            .unwrap();
        let gain = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0.0f32.to_bits()));
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = events.clone();
        let mut members = vec![member];
        let outcome = send_packets(
            &options,
            &Cancellation::default(),
            &gain,
            crate::volume::Control::default(),
            None,
            &crate::standby::Control::default(),
            &Clock::new(),
            None,
            &mut members,
            None,
            &[],
            Some(TimelineResetReason::SilenceResume),
            &|event| sink.lock().unwrap().push(event),
        );
        assert!(matches!(&outcome, Ok(StreamEnd::Finished)), "{outcome:?}");
        let summaries = summary_events(&events);
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0]["timeline_resets"]["silence_resume"], json!(1));
        assert_eq!(
            summaries[0]["timeline_resets"]["confirmed_transport_failure"],
            json!(0)
        );
        assert_eq!(
            summaries[0]["last_timeline_reset_reason"],
            json!("silence_resume")
        );
        drop(members);
        server.join().unwrap();
    }

    #[test]
    fn a_capture_source_reopen_records_source_restart_not_start() {
        // Q43 §四: the first timeline of a row is the baseline (never `start`),
        // and a reopened capture source gets its own bucket.
        assert_eq!(source_restart_reason(), TimelineResetReason::SourceRestart);
        let options = summary_options("", "single", 40);
        let (mut member, receiver, server) = local_member();
        member
            .media
            .connect_audio(receiver.local_addr().unwrap())
            .unwrap();
        let gain = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0.0f32.to_bits()));
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = events.clone();
        let mut members = vec![member];
        let outcome = send_packets(
            &options,
            &Cancellation::default(),
            &gain,
            crate::volume::Control::default(),
            None,
            &crate::standby::Control::default(),
            &Clock::new(),
            None,
            &mut members,
            None,
            &[],
            Some(source_restart_reason()),
            &|event| sink.lock().unwrap().push(event),
        );
        assert!(matches!(&outcome, Ok(StreamEnd::Finished)), "{outcome:?}");
        let summaries = summary_events(&events);
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0]["timeline_resets"]["source_restart"], json!(1));
        assert_eq!(
            summaries[0]["timeline_resets"]["start"],
            json!(0),
            "a capture-source reopen must never be recorded as a session start"
        );
        assert_eq!(
            summaries[0]["last_timeline_reset_reason"],
            json!("source_restart")
        );
        drop(members);
        server.join().unwrap();
    }

    #[test]
    fn a_lead_shift_below_the_splice_ramp_is_counted_without_a_latency_change_reset() {
        let mut schedule = MediaSchedule::new(Instant::now(), 44_100);
        let mut telemetry = crate::telemetry::SessionTelemetry::new();
        // 3 ms is shorter than the 5 ms continuity splice ramp: audible lead
        // activity, not a timeline event.
        let applied = schedule.add_shift_us(3_000);
        assert_eq!(applied, 3_000, "a microsecond shift must survive exactly");
        telemetry.record_lead_shift(applied);
        assert_eq!(telemetry.lead_shift_count, 1);
        assert_eq!(telemetry.lead_shift_total_us, 3_000);
        assert_eq!(
            telemetry.timeline_resets.latency_change, 0,
            "a shift inside the splice ramp must not fill the reset bucket"
        );
        // 5 ms is exactly the ramp length and 7 ms is past it; both are resets.
        let applied = schedule.add_shift_us(5_000);
        telemetry.record_lead_shift(applied);
        assert_eq!(telemetry.timeline_resets.latency_change, 1);
        let applied = schedule.add_shift_us(7_000);
        telemetry.record_lead_shift(applied);
        assert_eq!(telemetry.timeline_resets.latency_change, 2);
        assert_eq!(telemetry.lead_shift_count, 3);
        assert_eq!(telemetry.lead_shift_total_us, 15_000);
    }

    #[test]
    fn a_summary_file_failure_never_fails_the_session() {
        let options = summary_options("", "single", 0);
        let (member, _receiver, _server) = local_member();
        let telemetry = crate::telemetry::SessionTelemetry::new();
        let summary = session_summary(
            &options,
            std::slice::from_ref(&member),
            &telemetry,
            0,
            Duration::from_secs(1),
        );
        let root =
            std::env::temp_dir().join(format!("airflash-blocked-summary-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        // A regular file where the logs directory should be makes create_dir_all
        // and the append fail deterministically.
        let blocker = root.join("logs");
        std::fs::write(&blocker, b"not a directory").unwrap();
        let path = blocker.join("session-summary.csv");
        assert!(
            crate::telemetry::append_summary_row(&path, &summary).is_err(),
            "the fixture must make the append fail"
        );
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = events.clone();
        // The wrapper returns (), so no I/O failure can propagate into the audio
        // or control path; the event is still emitted.
        emit_session_summary(&summary, Some(&path), &|event| {
            sink.lock().unwrap().push(event)
        });
        assert_eq!(summary_events(&events).len(), 1);
        let _ = std::fs::remove_dir_all(root);
    }

    struct TemporaryRoot(PathBuf);
    impl TemporaryRoot {
        fn new() -> Self {
            let root = std::env::temp_dir()
                .join(format!("airflash-authentication-tests-{}", Uuid::new_v4()));
            std::fs::create_dir(&root).unwrap();
            Self(root)
        }
    }
    impl Drop for TemporaryRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    #[derive(Default)]
    struct AuthenticationCalls {
        verify: usize,
        transient: usize,
    }
    fn synthetic_credentials() -> auth::Credentials {
        auth::Credentials {
            accessory_id: b"synthetic-accessory".to_vec(),
            accessory_public: [11; 32],
            controller_id: b"synthetic-controller".to_vec(),
            controller_secret: [22; 32],
        }
    }
    fn select_authentication(
        calls: &mut AuthenticationCalls,
        saved: Result<Option<auth::Credentials>>,
        fail_verify: bool,
    ) -> Result<()> {
        authenticate_with(
            "127.0.0.1".parse().unwrap(),
            calls,
            "synthetic-accessory",
            |_| saved,
            |_| Ok(None),
            |calls, credentials| {
                calls.verify += 1;
                assert_eq!(credentials.accessory_id, b"synthetic-accessory");
                if fail_verify {
                    anyhow::bail!("synthetic verification failure");
                }
                Ok(())
            },
            |calls, password| {
                assert!(password.is_none());
                calls.transient += 1;
                Ok(())
            },
        )
    }
    #[test]
    fn absent_and_saved_credentials_select_exactly_one_authentication_method() {
        let root = TemporaryRoot::new();
        let id = "synthetic-accessory";
        let mut calls = AuthenticationCalls::default();
        let saved = crate::credentials::load(&root.0, id);
        select_authentication(&mut calls, saved, false).unwrap();
        assert_eq!((calls.verify, calls.transient), (0, 1));
        crate::credentials::save(&root.0, id, &synthetic_credentials()).unwrap();
        let saved = crate::credentials::load(&root.0, id);
        let mut calls = AuthenticationCalls::default();
        select_authentication(&mut calls, saved, false).unwrap();
        assert_eq!((calls.verify, calls.transient), (1, 0));
    }
    #[test]
    fn credential_io_errors_precede_both_authentication_methods_and_keep_setup_classification() {
        for kind in [
            std::io::ErrorKind::NotFound,
            std::io::ErrorKind::PermissionDenied,
            std::io::ErrorKind::Other,
        ] {
            let mut calls = AuthenticationCalls::default();
            let error = select_authentication(
                &mut calls,
                Err(std::io::Error::new(kind, "synthetic credential read failure").into()),
                false,
            )
            .unwrap_err();
            assert_eq!((calls.verify, calls.transient), (0, 0));
            assert_eq!(error.downcast_ref::<std::io::Error>().unwrap().kind(), kind);
            let fault = Fault::from_error("127.0.0.1", "setup", &error);
            assert_eq!(fault.channel, "setup");
            assert_eq!(fault.code, "socket_error");
            assert!(fault.retryable);
        }
    }
    #[test]
    fn invalid_loaded_credentials_precede_both_authentication_methods() {
        let root = TemporaryRoot::new();
        let id = "synthetic-accessory";
        for invalid in [
            "unsupported",
            "tampered",
            "malformed-json",
            "empty-accessory",
            "empty-controller",
            "oversized-accessory",
            "oversized-controller",
        ] {
            let mut credentials = synthetic_credentials();
            match invalid {
                "empty-accessory" => credentials.accessory_id.clear(),
                "empty-controller" => credentials.controller_id.clear(),
                "oversized-accessory" => {
                    credentials.accessory_id = vec![b'a'; crate::auth::MAX_IDENTITY_BYTES + 1];
                }
                "oversized-controller" => {
                    credentials.controller_id = vec![b'c'; crate::auth::MAX_IDENTITY_BYTES + 1];
                }
                _ => {}
            }
            let target = crate::credentials::path(&root.0, id);
            match invalid {
                "empty-accessory"
                | "empty-controller"
                | "oversized-accessory"
                | "oversized-controller" => {
                    crate::credentials::write_test_payload(
                        &root.0,
                        id,
                        &serde_json::to_vec(&credentials).unwrap(),
                    )
                    .unwrap();
                }
                _ => crate::credentials::save(&root.0, id, &credentials).unwrap(),
            }
            if invalid == "unsupported" {
                std::fs::write(&target, b"W2AP\x02").unwrap();
            } else if invalid == "tampered" {
                let mut data = std::fs::read(&target).unwrap();
                let last = data.len() - 1;
                data[last] ^= 1;
                std::fs::write(&target, data).unwrap();
            } else if invalid == "malformed-json" {
                crate::credentials::write_test_payload(&root.0, id, b"not-json").unwrap();
            }
            let saved = crate::credentials::load(&root.0, id);
            assert!(saved.is_err(), "fixture must fail credential loading");
            if invalid == "malformed-json" {
                assert!(saved.as_ref().err().unwrap().is::<serde_json::Error>());
            }
            let mut calls = AuthenticationCalls::default();
            let error = select_authentication(&mut calls, saved, false).unwrap_err();
            assert_eq!((calls.verify, calls.transient), (0, 0));
            let fault = Fault::from_error("127.0.0.1", "setup", &error);
            assert_eq!(fault.channel, "setup");
            assert_eq!(fault.code, "protocol_error");
            assert!(!fault.retryable);
        }
    }
    #[test]
    fn failed_verification_never_falls_back_to_transient() {
        let mut calls = AuthenticationCalls::default();
        let error =
            select_authentication(&mut calls, Ok(Some(synthetic_credentials())), true).unwrap_err();
        assert_eq!((calls.verify, calls.transient), (1, 0));
        let fault = error.downcast_ref::<Fault>().unwrap();
        assert_eq!(fault.channel, "authentication");
        assert_eq!(fault.code, "authentication_failed");
        assert_eq!(fault.message, "synthetic verification failure");
        assert!(!fault.retryable);
    }
    const SYNTHETIC_PASSWORD: &str = " exact-pässword-12-34 \t";

    fn trace_authentication(
        id: &str,
        saved: Result<Option<auth::Credentials>>,
        password: Result<Option<zeroize::Zeroizing<String>>>,
        exchange: impl Fn() -> Result<()>,
    ) -> (Result<()>, Vec<&'static str>) {
        let calls = std::cell::RefCell::new(Vec::new());
        let result = authenticate_with(
            "127.0.0.1".parse().unwrap(),
            &mut (),
            id,
            |lookup_id| {
                assert_eq!(lookup_id, id);
                calls.borrow_mut().push("load HAP");
                saved
            },
            |lookup_id| {
                assert_eq!(lookup_id, id);
                calls.borrow_mut().push("load password");
                password
            },
            |_, credentials| {
                assert_eq!(credentials.accessory_id, b"synthetic-accessory");
                calls.borrow_mut().push("verify");
                exchange()
            },
            |_, password| {
                if let Some(password) = password {
                    assert_eq!(password, SYNTHETIC_PASSWORD);
                    calls.borrow_mut().push("password");
                } else {
                    calls.borrow_mut().push("transient");
                }
                exchange()
            },
        );
        (result, calls.into_inner())
    }

    #[test]
    fn accessory_storage_is_lazy_and_selects_one_authentication_exchange() {
        for (id, hap, password, expected) in [
            ("", true, true, &["transient"][..]),
            (
                "synthetic-accessory",
                true,
                true,
                &["load HAP", "verify"][..],
            ),
            (
                "synthetic-accessory",
                true,
                false,
                &["load HAP", "verify"][..],
            ),
            (
                "synthetic-accessory",
                false,
                true,
                &["load HAP", "load password", "password"][..],
            ),
            (
                "synthetic-accessory",
                false,
                false,
                &["load HAP", "load password", "transient"][..],
            ),
        ] {
            let (result, calls) = trace_authentication(
                id,
                Ok(hap.then(synthetic_credentials)),
                Ok(password.then(|| zeroize::Zeroizing::new(SYNTHETIC_PASSWORD.to_owned()))),
                || Ok(()),
            );
            result.unwrap();
            assert_eq!(calls, expected);
        }
    }

    #[test]
    fn storage_failure_stops_selection_before_an_exchange_or_alternate_lookup() {
        use std::io::{Error, ErrorKind};
        for fails_hap in [false, true] {
            for kind in [
                None,
                Some(ErrorKind::NotFound),
                Some(ErrorKind::PermissionDenied),
                Some(ErrorKind::Other),
            ] {
                let error = || -> anyhow::Error {
                    match kind {
                        Some(kind) => Error::new(kind, "synthetic storage failure").into(),
                        None => anyhow::anyhow!("synthetic storage failure"),
                    }
                };
                let (result, calls) = trace_authentication(
                    "synthetic-accessory",
                    if fails_hap { Err(error()) } else { Ok(None) },
                    Err(error()),
                    || panic!("storage failure must prevent every exchange"),
                );
                let expected = if fails_hap {
                    &["load HAP"][..]
                } else {
                    &["load HAP", "load password"][..]
                };
                assert_eq!(calls, expected);
                let error = result.unwrap_err();
                assert!(error.downcast_ref::<Fault>().is_none());
                assert_eq!(error.downcast_ref::<Error>().map(Error::kind), kind);
                let fault = Fault::from_setup_error("127.0.0.1", &error);
                let reply = fault.event();
                assert_eq!(reply["channel"], "setup");
                assert_eq!(
                    reply["code"],
                    if kind.is_some() {
                        "socket_error"
                    } else {
                        "protocol_error"
                    }
                );
                assert_eq!(reply["retryable"], kind.is_some());
                assert_eq!(reply["message"], "synthetic storage failure");
            }
        }
    }

    #[test]
    fn exchange_failure_keeps_its_classification_and_never_selects_another_method() {
        for (hap, password, expected) in [
            (true, true, &["load HAP", "verify"][..]),
            (false, true, &["load HAP", "load password", "password"][..]),
            (
                false,
                false,
                &["load HAP", "load password", "transient"][..],
            ),
        ] {
            for timed_out in [false, true] {
                let (result, calls) = trace_authentication(
                    "synthetic-accessory",
                    Ok(hap.then(synthetic_credentials)),
                    Ok(password.then(|| zeroize::Zeroizing::new(SYNTHETIC_PASSWORD.to_owned()))),
                    || {
                        if timed_out {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "synthetic exchange failure",
                            )
                            .into());
                        }
                        anyhow::bail!("synthetic exchange failure")
                    },
                );
                assert_eq!(calls, expected);
                let error = result.unwrap_err();
                let fault = error.downcast_ref::<Fault>().unwrap();
                let reply = fault.event();
                assert_eq!(reply["channel"], "authentication");
                assert_eq!(
                    reply["code"],
                    if timed_out {
                        "socket_error"
                    } else {
                        "authentication_failed"
                    }
                );
                assert_eq!(reply["retryable"], timed_out);
                assert_eq!(reply["message"], "synthetic exchange failure");
            }
        }
    }

    #[test]
    fn unsafe_probe_rejected() {
        let mut parameters =
            json!({"peers":[{"host":"127.0.0.1"}],"duration_ms":0,"latency_ms":120,"gain":0.1});
        assert_eq!(
            serde_json::from_value::<ProbeOptions>(parameters.clone())
                .unwrap()
                .intent,
            StartIntent::Manual
        );
        parameters["intent"] = json!("automatic");
        assert_eq!(
            serde_json::from_value::<ProbeOptions>(parameters.clone())
                .unwrap()
                .intent,
            StartIntent::Automatic
        );
        parameters["intent"] = json!("unknown");
        assert!(serde_json::from_value::<ProbeOptions>(parameters).is_err());
        let mut o = ProbeOptions {
            intent: StartIntent::Manual,
            sound_glow: crate::sound_glow::Control::default(),
            peers: vec![Peer {
                receiver_id: String::new(),
                group_id: None,
                host: "127.0.0.1".parse().unwrap(),
                port: 7000,
                codecs: Vec::new(),
                profile: crate::profile::Profile::default(),
                volume: None,
            }],
            wav_path: PathBuf::new(),
            source: "wav".into(),
            capture_endpoint: None,
            capture_application_path: None,
            capture_process_id: None,
            capture_process_started_at: None,
            standby: crate::standby::Settings::default(),
            duration_ms: 5001,
            latency_ms: 200,
            force_latency: false,
            adaptive_latency: false,
            adaptive_initial_latency_ms: None,
            gain: 0.1,
            equalizer: crate::equalizer::Settings::default(),
            bit_exact: true,
            sample_rate: 44100,
            timing: "ptp".into(),
            group_id: None,
            group_mode: String::new(),
            handshake_only: false,
            record_mic_path: None,
            report_session_id: String::new(),
        };
        assert!(o.validate().is_err());
        o.duration_ms = 5000;
        o.gain = 1.0;
        assert!(o.validate().is_err());
        o.gain = f32::NAN;
        assert!(o.validate().is_err());
        o.gain = 0.1;
        assert!(o.validate().is_ok());
        o.peers[0].volume = Some(101);
        assert!(o.validate().is_err());
        o.peers[0].volume = Some(100);
        assert!(o.validate().is_ok());
        o.peers[0].volume = None;
        o.equalizer.enabled = true;
        assert!(o.validate().is_err());
        o.source = "loopback".into();
        o.duration_ms = 0;
        assert!(o.validate_start().is_ok());
        o.equalizer.preamp_db = f64::NAN;
        assert!(o.validate_start().is_err());
        o.equalizer = crate::equalizer::Settings::default();
        o.source = "wav".into();
        o.duration_ms = 5000;
        o.latency_ms = 0;
        assert!(o.validate().is_ok());
        o.sample_rate = 48000;
        assert!(o.validate().is_ok());
        o.sample_rate = 96000;
        assert!(o.validate().is_err());
    }

    #[test]
    fn multi_room_options_validation() {
        let make_peer = |ip: &str, ch: crate::profile::Channel| Peer {
            receiver_id: "pod".into(),
            group_id: None,
            host: ip.parse().unwrap(),
            port: 7000,
            codecs: vec![],
            profile: crate::profile::Profile {
                channel: ch,
                sync_offset_ms: 0,
                latency_ms: None,
                timing: crate::profile::Timing::Auto,
                codec: crate::profile::Codec::Auto,
                follow_receiver_clock: false,
                transport: crate::profile::Transport::Auto,
                features: None,
            },
            volume: None,
        };
        let mut o = summary_options("test", "multi_room", 100);
        o.source = "wav".into();
        o.wav_path = PathBuf::from("test.wav");
        o.peers = vec![
            make_peer("192.168.1.10", crate::profile::Channel::Stereo),
            make_peer("192.168.1.11", crate::profile::Channel::Stereo),
            make_peer("192.168.1.12", crate::profile::Channel::Stereo),
        ];
        assert!(o.validate().is_ok());

        let (member, _receiver, _server) = local_member();
        let telemetry = crate::telemetry::SessionTelemetry::new();
        let summary = session_summary(
            &o,
            std::slice::from_ref(&member),
            &telemetry,
            45,
            Duration::from_millis(100),
        );
        assert_eq!(summary.topology, "multi_room");

        // Duplicate IP should fail
        o.peers[2].host = "192.168.1.10".parse().unwrap();
        assert!(o.validate().is_err());
        o.peers[2].host = "192.168.1.12".parse().unwrap();

        // Non-stereo channel in multi_room should fail
        o.peers[0].profile.channel = crate::profile::Channel::Left;
        assert!(o.validate().is_err());
        o.peers[0].profile.channel = crate::profile::Channel::Stereo;

        // Less than 2 peers in multi_room should fail
        o.peers.truncate(1);
        assert!(o.validate().is_err());
    }
    #[test]
    fn final_drain_deadline_caps_large_latency() {
        let started = Instant::now();
        assert_eq!(
            final_drain_deadline(started + Duration::from_secs(10), started),
            started + MAX_FINAL_DRAIN
        );
        let short = started + Duration::from_millis(300);
        assert_eq!(final_drain_deadline(short, started), short);
        let exact = started + MAX_FINAL_DRAIN;
        assert_eq!(final_drain_deadline(exact, started), exact);
    }
    #[test]
    fn final_drain_is_bounded_for_large_receiver_latency() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut member, server, _methods) =
            local_member_with(receiver.local_addr().unwrap(), None);
        member
            .media
            .connect_audio(receiver.local_addr().unwrap())
            .unwrap();
        member
            .media
            .configure_latency(Duration::from_secs(10), false);
        let source = crate::live::tests::source();
        let cancel = Cancellation::default();
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = events.clone();
        let started = Instant::now();
        let mut members = vec![member];
        let ended = send_packets(
            &summary_options("", "single", 0),
            &cancel,
            &std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0.0f32.to_bits())),
            crate::volume::Control::default(),
            Some(&source),
            &crate::standby::Control::default(),
            &Clock::new(),
            None,
            &mut members,
            None,
            &[],
            None,
            &|event| {
                if event["event"] == "streaming" {
                    cancel.cancel();
                }
                sink.lock().unwrap().push(event);
            },
        )
        .unwrap();
        assert!(matches!(ended, StreamEnd::Finished));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "large receiver latency must not stretch the final drain"
        );
        let events = events.lock().unwrap();
        let drained: Vec<_> = events
            .iter()
            .filter(|event| event["event"] == "timeline_drained")
            .collect();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0]["faded"], true);
        assert_eq!(drained[0]["truncated"], true);
        assert_eq!(
            events
                .iter()
                .filter(|event| event["event"] == "session_summary")
                .count(),
            1
        );
        drop(events);
        drop(members);
        server.join().unwrap();
    }
    #[test]
    fn final_drain_stops_promptly_when_cancel_arrives_during_wait() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let watcher_socket = receiver.try_clone().unwrap();
        let (mut member, server, _methods) =
            local_member_with(receiver.local_addr().unwrap(), None);
        member
            .media
            .connect_audio(receiver.local_addr().unwrap())
            .unwrap();
        member
            .media
            .configure_latency(Duration::from_secs(10), true);
        let source = crate::live::tests::source();
        for _ in 0..5 {
            crate::live::tests::feed(&source, 0.1);
        }
        let cancel = Cancellation::default();
        let watcher_cancel = cancel.clone();
        let canceled_at = std::sync::Arc::new(std::sync::Mutex::new(None));
        let stamp = canceled_at.clone();
        let watcher_stats = std::sync::Arc::new(std::sync::Mutex::new((0usize, 0usize, 0usize)));
        let stats = watcher_stats.clone();
        let watcher = thread::spawn(move || {
            let mut cipher = crate::crypto::Cipher::new([7; 32]);
            let mut buf = [0u8; 2048];
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                let n = match watcher_socket.recv(&mut buf) {
                    Ok(n) => n,
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock
                                | std::io::ErrorKind::TimedOut
                                | std::io::ErrorKind::Interrupted
                        ) =>
                    {
                        continue;
                    }
                    Err(_) => break,
                };
                stats.lock().unwrap().0 += 1;
                if n < 20 || buf[1] & 0x7f != 96 {
                    continue;
                }
                stats.lock().unwrap().1 += 1;
                let Ok(clear) = cipher.decrypt(&buf[12..n - 8], &buf[4..12]) else {
                    continue;
                };
                stats.lock().unwrap().2 += 1;
                let zero_tail = clear[clear.len() * 3 / 4..].iter().all(|byte| *byte == 0);
                if zero_tail {
                    *stamp.lock().unwrap() = Some(Instant::now());
                    watcher_cancel.cancel();
                    break;
                }
            }
        });
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = events.clone();
        let mut members = vec![member];
        let ended = send_packets(
            &summary_options("", "single", 1),
            &cancel,
            &std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0.1f32.to_bits())),
            crate::volume::Control::default(),
            Some(&source),
            &crate::standby::Control::default(),
            &Clock::new(),
            None,
            &mut members,
            None,
            &[],
            None,
            &|event| sink.lock().unwrap().push(event),
        )
        .unwrap();
        watcher.join().unwrap();
        assert!(matches!(ended, StreamEnd::Finished));
        let stats = watcher_stats.lock().unwrap();
        let stamped = canceled_at.lock().unwrap().unwrap_or_else(|| {
            panic!(
                "the final faded packet must be observed (datagrams={}, audio={}, decrypted={})",
                stats.0, stats.1, stats.2
            )
        });
        assert!(
            stamped.elapsed() < Duration::from_millis(400),
            "a late stop must interrupt the drain wait promptly"
        );
        let events = events.lock().unwrap();
        let drained = events
            .iter()
            .find(|event| event["event"] == "timeline_drained")
            .expect("the drain must still be reported");
        assert_eq!(drained["faded"], true);
        assert_eq!(drained["truncated"], true);
        drop(events);
        drop(members);
        server.join().unwrap();
    }
    #[test]
    fn probe_and_event_tasks_cancel_before_joining() {
        let stop = Cancellation::default();
        let done = stop.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            ready_tx.send(()).unwrap();
            while !done.is_cancelled() {
                thread::sleep(Duration::from_millis(1));
            }
            PreemptionRound {
                media_healthy: false,
                signals: Vec::new(),
                probe: None,
            }
        });
        ready_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let mut probe = Some(ProbeTask {
            stop,
            worker: Some(worker),
            signals: Vec::new(),
        });
        let started = Instant::now();
        drop(probe.take());
        assert!(started.elapsed() < Duration::from_millis(500));

        let stop = Cancellation::default();
        let done = stop.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || -> Result<EventWorker> {
            ready_tx.send(()).unwrap();
            while !done.is_cancelled() {
                thread::sleep(Duration::from_millis(1));
            }
            anyhow::bail!("cancelled")
        });
        ready_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let mut event = Some(EventTask {
            stop,
            worker: Some(worker),
        });
        let started = Instant::now();
        drop(event.take());
        assert!(started.elapsed() < Duration::from_millis(500));
    }
    #[test]
    fn member_close_cancels_an_in_flight_event_task() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut member, server, methods) = local_member_with(receiver.local_addr().unwrap(), None);
        let stop = Cancellation::default();
        let done = stop.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || -> Result<EventWorker> {
            ready_tx.send(()).unwrap();
            while !done.is_cancelled() {
                thread::sleep(Duration::from_millis(1));
            }
            anyhow::bail!("cancelled")
        });
        ready_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        member.event_task = Some(EventTask {
            stop,
            worker: Some(worker),
        });
        member.preempted = true;
        let started = Instant::now();
        member.close();
        assert!(started.elapsed() < Duration::from_millis(500));
        assert!(member.event_task.is_none());
        drop(member);
        server.join().unwrap();
        assert!(
            !methods
                .lock()
                .unwrap()
                .iter()
                .any(|method| method == "TEARDOWN")
        );
    }
    #[test]
    fn member_close_is_bounded_while_the_connection_lock_is_held() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut member, server, methods) = local_member_with(receiver.local_addr().unwrap(), None);
        let connection = member.conn.clone();
        let guard = connection.lock().unwrap();
        let started = Instant::now();
        member.close();
        assert!(started.elapsed() < Duration::from_millis(500));
        drop(guard);
        drop(connection);
        drop(member);
        server.join().unwrap();
        assert!(
            !methods
                .lock()
                .unwrap()
                .iter()
                .any(|method| method == "TEARDOWN")
        );
    }
    #[test]
    fn group_drop_skips_queued_signal_observation_when_the_connection_lock_is_held() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (member, server, methods) = local_member_with(receiver.local_addr().unwrap(), None);
        let connection = member.conn.clone();
        let guard = connection.lock().unwrap();
        let (done, finished) = std::sync::mpsc::channel();
        let closer = thread::spawn(move || {
            let mut members = vec![member];
            let started = Instant::now();
            drop(GroupCleanup(&mut members));
            let elapsed = started.elapsed();
            drop(members);
            let _ = done.send(elapsed);
        });
        let elapsed = match finished.recv_timeout(Duration::from_millis(1200)) {
            Ok(elapsed) => elapsed,
            Err(_) => {
                drop(guard);
                drop(connection);
                let _ = closer.join();
                panic!("group close blocked on the held connection lock");
            }
        };
        assert!(
            elapsed < Duration::from_millis(700),
            "group close waited {elapsed:?} on a held connection lock"
        );
        drop(guard);
        drop(connection);
        closer.join().unwrap();
        server.join().unwrap();
        assert!(
            !methods
                .lock()
                .unwrap()
                .iter()
                .any(|method| method == "TEARDOWN")
        );
    }
    #[test]
    fn poisoned_connection_lock_is_not_used_for_teardown() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut member, server, methods) = local_member_with(receiver.local_addr().unwrap(), None);
        let connection = member.conn.clone();
        let _ = thread::spawn(move || {
            let _guard = connection.lock().unwrap();
            panic!("poison connection mutex");
        })
        .join();
        assert!(member.conn.is_poisoned());
        let started = Instant::now();
        member.close();
        assert!(started.elapsed() < Duration::from_millis(500));
        drop(member);
        server.join().unwrap();
        assert!(
            !methods
                .lock()
                .unwrap()
                .iter()
                .any(|method| method == "TEARDOWN")
        );
    }
    #[test]
    fn cancelling_during_member_setup_retry_sleep_stops_promptly() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            drop(socket);
        });
        let peer = Peer {
            receiver_id: String::new(),
            group_id: None,
            host: address.ip(),
            port: address.port(),
            codecs: Vec::new(),
            profile: crate::profile::Profile::default(),
            volume: None,
        };
        let cancel = Cancellation::default();
        let started = Instant::now();
        let result = probe_member(&peer, &cancel, &|event| {
            if event["code"] == "member_setup_retry" {
                cancel.cancel();
            }
        });
        let error = result.err().expect("cancellation must end the retry");
        assert!(started.elapsed() < Duration::from_millis(200));
        let fault = error.downcast_ref::<Fault>().unwrap();
        assert_eq!(fault.code, "cancelled");
        assert_eq!(fault.channel, "setup");
        server.join().unwrap();
    }
    #[test]
    fn pre_cancelled_member_probe_does_not_retry() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let peer = Peer {
            receiver_id: String::new(),
            group_id: None,
            host: address.ip(),
            port: address.port(),
            codecs: Vec::new(),
            profile: crate::profile::Profile::default(),
            volume: None,
        };
        let cancel = Cancellation::default();
        cancel.cancel();
        let started = Instant::now();
        let error = probe_member(&peer, &cancel, &|event| {
            panic!("pre-cancelled probe must not emit a retry: {event}")
        })
        .err()
        .expect("pre-cancelled probe must fail");
        assert!(started.elapsed() < Duration::from_millis(100));
        let fault = error.downcast_ref::<Fault>().unwrap();
        assert_eq!(fault.code, "cancelled");
        assert_eq!(fault.channel, "setup");
    }
    #[test]
    fn cancelled_retry_guard_classifies_setup_failure_as_cancelled() {
        let peer = Peer {
            receiver_id: String::new(),
            group_id: None,
            host: "127.0.0.1".parse().unwrap(),
            port: 7000,
            codecs: Vec::new(),
            profile: crate::profile::Profile::default(),
            volume: None,
        };
        let cancel = Cancellation::default();
        let error: anyhow::Error =
            std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset").into();
        let fault = setup_failure(&peer, &cancel, &error);
        assert_eq!(fault.code, "connection_reset");
        assert!(fault.retryable);
        cancel.cancel();
        let fault = setup_failure(&peer, &cancel, &error);
        assert_eq!(fault.code, "cancelled");
        assert_eq!(fault.channel, "setup");
        assert!(!fault.retryable);
    }
    #[test]
    fn event_rebuild_budget_resets_only_after_stable_health() {
        let start = Instant::now();
        let mut budget = EventRebuildBudget::new(start);
        for attempt in 0..MAX_EVENT_REBUILD_ATTEMPTS {
            let now = start + EVENT_REBUILD_INTERVAL * u32::from(attempt);
            assert!(budget.due(now, true), "attempt {attempt}");
            budget.start_attempt(now);
            assert_eq!(budget.failures, attempt + 1);
            assert!(!budget.due(now, true), "interval must gate retries");
        }
        assert!(!budget.due(start + Duration::from_secs(30), true));
        let success = start + Duration::from_secs(40);
        budget.rebuilt(success, true);
        budget.observe(success + Duration::from_secs(4), false);
        assert_eq!(budget.failures, MAX_EVENT_REBUILD_ATTEMPTS);
        budget.observe(success + EVENT_REBUILD_STABLE, false);
        assert_eq!(budget.failures, 0);
        assert!(budget.due(success + EVENT_REBUILD_STABLE, true));

        let mut short = EventRebuildBudget::new(start);
        short.start_attempt(start);
        let success = start + Duration::from_secs(1);
        short.rebuilt(success, true);
        short.observe(success + Duration::from_secs(2), true);
        assert_eq!(short.failures, 1);
        assert!(short.healthy_since.is_none());
    }
    #[test]
    fn event_channel_rebuild_uses_worker_clear_and_resets_after_stable_health() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let health = degraded_events_health();
        let (mut member, server, _methods) =
            local_member_with_health(receiver.local_addr().unwrap(), None, health);
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        member.event_addr = Some(closed.local_addr().unwrap());
        drop(closed);
        let events = std::sync::Mutex::new(Vec::new());
        let mut now = Instant::now();
        for _ in 0..MAX_EVENT_REBUILD_ATTEMPTS {
            member.poll_event_rebuild(now, &|event| events.lock().unwrap().push(event));
            assert!(member.event_task.is_some());
            wait_for_event_task(&member);
            member.poll_event_rebuild(now, &|event| events.lock().unwrap().push(event));
            assert!(member.event_task.is_none());
            now += EVENT_REBUILD_INTERVAL;
        }
        assert_eq!(member.event_rebuild.failures, MAX_EVENT_REBUILD_ATTEMPTS);
        member.poll_event_rebuild(now + Duration::from_secs(30), &|event| {
            events.lock().unwrap().push(event)
        });
        assert!(member.event_task.is_none());
        assert_eq!(
            events
                .lock()
                .unwrap()
                .iter()
                .filter(|event| event["code"] == "event_channel_rebuild_failed")
                .count(),
            usize::from(MAX_EVENT_REBUILD_ATTEMPTS)
        );
        drop(member);
        server.join().unwrap();

        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let health = degraded_events_health();
        let (mut recover, server, _methods) =
            local_member_with_health(receiver.local_addr().unwrap(), None, health);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        recover.event_addr = Some(listener.local_addr().unwrap());
        recover.event_key = vec![9; 32];
        let events = std::sync::Mutex::new(Vec::new());
        let started = Instant::now();
        recover.poll_event_rebuild(started, &|event| events.lock().unwrap().push(event));
        assert!(recover.event_task.is_some());
        wait_for_event_task(&recover);
        recover.poll_event_rebuild(started, &|event| events.lock().unwrap().push(event));
        assert!(recover.health.degraded_channel("events").is_none());
        assert_eq!(recover.event_rebuild.failures, 1);
        assert!(recover.events.is_some());
        assert!(
            events
                .lock()
                .unwrap()
                .iter()
                .any(|event| event["code"] == "event_channel_rebuilt")
        );
        let mut command = Dictionary::new();
        command.insert("command".into(), Value::String("play".into()));
        let mut body = Vec::new();
        Value::Dictionary(command)
            .to_writer_binary(&mut body)
            .unwrap();
        let (socket, _) = listener.accept().unwrap();
        let mut receiver = Connection::from_stream(socket, Cancellation::default()).unwrap();
        receiver.set_timeout(Duration::from_millis(500)).unwrap();
        receiver.encrypt(
            derive(&[9; 32], "Events-Salt", "Events-Write-Encryption-Key"),
            derive(&[9; 32], "Events-Salt", "Events-Read-Encryption-Key"),
        );
        let mut request = format!(
            "POST /event HTTP/1.1\r\nCSeq: 1\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        request.extend(body);
        receiver.write(&request).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut delivered = Vec::new();
        while delivered.is_empty() {
            delivered = recover.health.commands();
            assert!(
                Instant::now() < deadline,
                "rebuilt event channel stopped before delivering a command"
            );
            if delivered.is_empty() {
                thread::sleep(Duration::from_millis(2));
            }
        }
        assert_eq!(
            delivered[0].commands,
            vec![crate::events::RemoteCommand::Play]
        );
        let reply = receiver.read().unwrap();
        assert_eq!(reply.status().unwrap(), 200);
        recover.poll_event_rebuild(started + EVENT_REBUILD_STABLE, &|event| {
            events.lock().unwrap().push(event)
        });
        assert_eq!(recover.event_rebuild.failures, 0);
        drop(receiver);
        drop(recover);
        drop(listener);
        server.join().unwrap();
    }
    #[test]
    fn automatic_start_probe_distinguishes_missing_invalid_and_busy_evidence() {
        let free = || Some(Value::Integer(0u64.into()));
        for (field, outcome, state, reason, present) in [
            (None, "unknown", "missing", "status_flags_missing", false),
            (
                Some(Value::String("not-a-number".into())),
                "unknown",
                "invalid",
                "status_flags_invalid",
                false,
            ),
            (
                Some(Value::Integer((-1i64).into())),
                "unknown",
                "invalid",
                "status_flags_invalid",
                false,
            ),
            (
                Some(Value::Integer(preemption::RECEIVER_SESSION_ACTIVE.into())),
                "busy_elsewhere",
                "present",
                "busy_elsewhere",
                true,
            ),
        ] {
            let (left_addr, left_server) = status_probe_server_fields(vec![free(), free()]);
            let (right_addr, right_server) = status_probe_server_fields(vec![free(), field]);
            let peers: Vec<Peer> = [left_addr, right_addr]
                .into_iter()
                .map(|addr| Peer {
                    receiver_id: String::new(),
                    group_id: None,
                    host: addr.ip(),
                    port: addr.port(),
                    codecs: Vec::new(),
                    profile: Default::default(),
                    volume: None,
                })
                .collect();
            let emitted = std::sync::Mutex::new(Vec::new());
            let result = require_free_receivers(&peers, &Cancellation::default(), &|event| {
                emitted.lock().unwrap().push(event)
            });
            let fault = result
                .expect_err("unreadable or busy flags must not authorize automatic start")
                .downcast::<Fault>()
                .unwrap();
            assert_eq!(fault.code, "ownership_unconfirmed");
            assert!(!fault.retryable);
            assert_eq!(fault.reason.as_deref(), Some(reason));
            assert!(fault.message.contains(reason), "{}", fault.message);
            let events = emitted.lock().unwrap();
            assert_eq!(events.len(), 4);
            assert!(
                events
                    .iter()
                    .all(|event| event["automatic_recovery_allowed"] == false)
            );
            let warning = events
                .iter()
                .find(|event| {
                    event["code"] == "automatic_start_probe"
                        && event["round"] == 2
                        && event["outcome"] == outcome
                })
                .expect("the blocked round must keep structured evidence");
            assert_eq!(warning["status_flags_state"], state);
            assert_eq!(warning["status_flags_present"], present);
            assert_eq!(warning["recovered"], false);
            assert_eq!(warning["automatic_recovery_allowed"], false);
            assert_eq!(warning["reason"], reason);
            drop(events);
            left_server.join().unwrap();
            right_server.join().unwrap();
        }

        let (left_addr, left_server) = status_probe_server_fields(vec![free(), free()]);
        let (right_addr, right_server) = status_probe_server_fields(vec![free(), free()]);
        let peers: Vec<Peer> = [left_addr, right_addr]
            .into_iter()
            .map(|addr| Peer {
                receiver_id: String::new(),
                group_id: None,
                host: addr.ip(),
                port: addr.port(),
                codecs: Vec::new(),
                profile: Default::default(),
                volume: None,
            })
            .collect();
        let emitted = std::sync::Mutex::new(Vec::new());
        require_free_receivers(&peers, &Cancellation::default(), &|event| {
            emitted.lock().unwrap().push(event)
        })
        .unwrap();
        let events = emitted.lock().unwrap();
        assert_eq!(events.len(), 4);
        assert!(events.iter().all(|event| {
            event["outcome"] == "free"
                && event["status_flags_state"] == "present"
                && event["status_flags_present"] == true
                && event["recovered"] == true
                && event["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("present"))
        }));
        assert!(
            events
                .iter()
                .filter(|event| event["round"] == 2)
                .all(|event| event["automatic_recovery_allowed"] == true)
        );
        drop(events);
        left_server.join().unwrap();
        right_server.join().unwrap();
    }
    #[test]
    fn automatic_start_probe_error_emits_not_read_evidence() {
        let (left_addr, left_server) =
            status_probe_server_fields(vec![Some(Value::Integer(0u64.into()))]);
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead = closed.local_addr().unwrap();
        drop(closed);
        let peers: Vec<Peer> = [left_addr, dead]
            .into_iter()
            .map(|addr| Peer {
                receiver_id: String::new(),
                group_id: None,
                host: addr.ip(),
                port: addr.port(),
                codecs: Vec::new(),
                profile: Default::default(),
                volume: None,
            })
            .collect();
        let emitted = std::sync::Mutex::new(Vec::new());
        let result = require_free_receivers(&peers, &Cancellation::default(), &|event| {
            emitted.lock().unwrap().push(event)
        });
        let fault = result.unwrap_err().downcast::<Fault>().unwrap();
        assert_eq!(fault.code, "ownership_unconfirmed");
        assert!(!fault.retryable);
        assert_eq!(fault.reason.as_deref(), Some("probe_failed"));
        let events = emitted.lock().unwrap();
        let warning = events
            .iter()
            .find(|event| event["outcome"] == "error")
            .expect("the failed probe must be reported");
        assert_eq!(warning["status_flags_state"], "not_read");
        assert_eq!(warning["status_flags_present"], false);
        assert!(warning["status_flags"].is_null());
        assert!(warning["probe_error"].as_str().is_some());
        assert_eq!(warning["reason"], "probe_failed");
        drop(events);
        left_server.join().unwrap();
    }
    #[test]
    fn ownership_timeout_emits_evidence_before_yielding() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut member, server, _methods) =
            local_member_with(receiver.local_addr().unwrap(), None);
        let now = Instant::now();
        member.ownership_check_started = Some(now);
        member.ownership_uncertain = true;
        member
            .health
            .preemption_signal(preemption::Signal::FeedbackLost);
        let signals = member.health.take_preemption_signals();
        let round = PreemptionRound {
            media_healthy: false,
            signals,
            probe: Some(RoundProbe {
                liveness: preemption::ReceiverLiveness::Alive,
                result: Ok(preemption::ProbeReport {
                    outcome: preemption::ProbeOutcome::Unknown,
                    status_flags: None,
                    status_flags_state: preemption::StatusFlagsState::Missing,
                }),
                we_hold_session: false,
            }),
        };
        let emitted = std::sync::Mutex::new(Vec::new());
        let (poll, _) = member.apply_preemption(
            round,
            now + OWNERSHIP_CHECK_TIMEOUT,
            &|event| emitted.lock().unwrap().push(event),
            false,
        );
        let fault = match poll {
            PreemptionPoll::Yield(fault) => fault,
            other => panic!("timeout must yield ownership_unconfirmed: {other:?}"),
        };
        assert_eq!(fault.code, "ownership_unconfirmed");
        assert!(!fault.retryable);
        assert_eq!(fault.reason.as_deref(), Some("ownership_timeout"));
        let events = emitted.lock().unwrap();
        let timeout = events
            .iter()
            .find(|event| event["code"] == "ownership_timeout")
            .expect("the timeout must emit evidence");
        assert_eq!(timeout["channel"], "preemption");
        assert_eq!(timeout["host"], "127.0.0.1");
        assert_eq!(timeout["recovered"], false);
        assert_eq!(timeout["timeout_ms"], 15000);
        assert_eq!(timeout["elapsed_ms"], 15000);
        assert_eq!(timeout["media_healthy"], false);
        assert_eq!(timeout["signals"], json!(["feedback_lost"]));
        assert_eq!(timeout["outcome"], "unknown");
        assert!(timeout["status_flags"].is_null());
        assert_eq!(timeout["status_flags_state"], "missing");
        assert_eq!(timeout["tcp_liveness"], "alive");
        assert_eq!(timeout["we_hold_session"], false);
        assert_eq!(timeout["probe_in_flight"], false);
        assert_eq!(timeout["ownership_uncertain"], true);
        assert_eq!(timeout["queueing"], false);
        drop(events);
        drop(member);
        server.join().unwrap();
    }
    #[test]
    fn ownership_timeout_error_probe_emits_not_read_status_fields() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut member, server, _methods) =
            local_member_with(receiver.local_addr().unwrap(), None);
        let now = Instant::now();
        member.ownership_check_started = Some(now);
        member.ownership_uncertain = true;
        member
            .health
            .preemption_signal(preemption::Signal::FeedbackLost);
        let signals = member.health.take_preemption_signals();
        let round = PreemptionRound {
            media_healthy: false,
            signals,
            probe: Some(RoundProbe {
                liveness: preemption::ReceiverLiveness::Alive,
                result: Err(anyhow::anyhow!("status probe failed")),
                we_hold_session: false,
            }),
        };
        let emitted = std::sync::Mutex::new(Vec::new());
        let (poll, _) = member.apply_preemption(
            round,
            now + OWNERSHIP_CHECK_TIMEOUT,
            &|event| emitted.lock().unwrap().push(event),
            false,
        );
        let fault = match poll {
            PreemptionPoll::Yield(fault) => fault,
            other => panic!("timeout must yield ownership_unconfirmed: {other:?}"),
        };
        assert_eq!(fault.code, "ownership_unconfirmed");
        assert!(!fault.retryable);
        let events = emitted.lock().unwrap();
        let timeout = events
            .iter()
            .find(|event| event["code"] == "ownership_timeout")
            .expect("the timeout must emit evidence");
        assert_eq!(timeout["outcome"], "error");
        assert!(timeout["status_flags"].is_null());
        assert_eq!(timeout["status_flags_state"], "not_read");
        assert!(
            timeout["probe_error"]
                .as_str()
                .unwrap()
                .contains("status probe failed")
        );
        drop(events);
        drop(member);
        server.join().unwrap();
    }
    #[test]
    fn ownership_timeout_reports_in_flight_probe_without_completed_evidence() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut member, server, _methods) =
            local_member_with(receiver.local_addr().unwrap(), None);
        let stop = Cancellation::default();
        let done = stop.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            ready_tx.send(()).unwrap();
            while !done.is_cancelled() {
                thread::sleep(Duration::from_millis(1));
            }
            PreemptionRound {
                media_healthy: false,
                signals: Vec::new(),
                probe: None,
            }
        });
        ready_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        member.probe_task = Some(ProbeTask {
            stop,
            worker: Some(worker),
            signals: vec![preemption::Signal::ClockLost],
        });
        member
            .health
            .preemption_signal(preemption::Signal::FeedbackLost);
        let now = Instant::now();
        member.ownership_check_started = Some(now);
        member.ownership_uncertain = true;
        let round = member.prepare_preemption(&Cancellation::default(), now);
        assert!(round.signals.is_empty());
        let emitted = std::sync::Mutex::new(Vec::new());
        let (poll, _) = member.apply_preemption(
            round,
            now + OWNERSHIP_CHECK_TIMEOUT,
            &|event| emitted.lock().unwrap().push(event),
            false,
        );
        assert!(
            matches!(poll, PreemptionPoll::Yield(ref fault) if fault.code == "ownership_unconfirmed")
        );
        let events = emitted.lock().unwrap();
        let timeout = events
            .iter()
            .find(|event| event["code"] == "ownership_timeout")
            .expect("the timeout must emit evidence");
        assert_eq!(timeout["signals"], json!(["clock_lost", "feedback_lost"]));
        assert_eq!(timeout["probe_in_flight"], true);
        assert!(timeout.get("outcome").is_none());
        drop(events);
        drop(member);
        server.join().unwrap();
    }

    #[test]
    fn ownership_timeout_includes_pending_tracker_signals() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut member, server, _methods) =
            local_member_with(receiver.local_addr().unwrap(), None);
        let now = Instant::now();
        member.ownership_check_started = Some(now);
        member.ownership_uncertain = true;
        member
            .preemption
            .observe(preemption::Signal::ClockLost, now);
        member.preemption.suspend();
        let round = member.prepare_preemption(&Cancellation::default(), now);
        assert!(round.signals.is_empty());
        let emitted = std::sync::Mutex::new(Vec::new());
        let (poll, _) = member.apply_preemption(
            round,
            now + OWNERSHIP_CHECK_TIMEOUT,
            &|event| emitted.lock().unwrap().push(event),
            false,
        );
        assert!(
            matches!(poll, PreemptionPoll::Yield(ref fault) if fault.code == "ownership_unconfirmed")
        );
        let events = emitted.lock().unwrap();
        let timeout = events
            .iter()
            .find(|event| event["code"] == "ownership_timeout")
            .expect("the timeout must emit evidence");
        assert_eq!(timeout["signals"], json!(["clock_lost"]));
        drop(events);
        drop(member);
        server.join().unwrap();
    }
    #[test]
    fn invalid_status_flags_require_manual_reconnect() {
        let (probe_addr, probe_server) =
            status_probe_server_fields(vec![Some(Value::String("oops".into()))]);
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut member, worker, _methods) =
            local_member_with_health(receiver.local_addr().unwrap(), None, Health::default());
        member.peer.port = probe_addr.port();
        member
            .health
            .preemption_signal(preemption::Signal::ConnectionClose);
        let emitted = std::sync::Mutex::new(Vec::new());
        let (poll, _) = member.poll_preemption(
            &Cancellation::default(),
            Instant::now() + Duration::from_secs(3),
            &|event| emitted.lock().unwrap().push(event),
        );
        assert!(matches!(
            poll,
            PreemptionPoll::Yield(ref fault) if fault.code == "ownership_unconfirmed" && !fault.retryable
        ));
        let events = emitted.lock().unwrap();
        let probe = events
            .iter()
            .find(|event| event["code"] == "preemption_probe")
            .expect("the invalid probe must be logged");
        assert_eq!(probe["outcome"], "unknown");
        assert_eq!(probe["status_flags_state"], "invalid");
        assert!(probe["status_flags"].is_null());
        let message = probe["message"].as_str().unwrap();
        assert!(message.contains("not an unsigned integer"), "{message}");
        drop(events);
        drop(member);
        worker.join().unwrap();
        probe_server.join().unwrap();
    }
    #[test]
    fn completed_preemption_probe_refreshes_stale_media_health() {
        let (mut member, _receiver, worker) = local_member();
        let now = Instant::now();
        member.media.reset_watchdog(now);
        let stale = PreemptionRound {
            media_healthy: false,
            signals: vec![preemption::Signal::FeedbackLost],
            probe: Some(RoundProbe {
                liveness: preemption::ReceiverLiveness::Alive,
                result: Ok(preemption::ProbeReport {
                    outcome: preemption::ProbeOutcome::Unknown,
                    status_flags: Some(0),
                    status_flags_state: preemption::StatusFlagsState::Present,
                }),
                we_hold_session: false,
            }),
        };
        member.probe_task = Some(finished_probe_task(stale));
        let round = member.prepare_preemption(&Cancellation::default(), now);
        assert!(round.media_healthy);
        let probe = round
            .probe
            .as_ref()
            .expect("the finished probe must be returned");
        assert!(probe.we_hold_session);
        assert_eq!(
            probe.result.as_ref().unwrap().outcome,
            preemption::ProbeOutcome::OursActive
        );
        let emitted = std::sync::Mutex::new(Vec::new());
        let (poll, healthy) = member.apply_preemption(
            round,
            now,
            &|event| emitted.lock().unwrap().push(event),
            false,
        );
        assert!(matches!(poll, PreemptionPoll::None));
        assert!(healthy);
        assert!(!member.preempted);
        drop(emitted);
        drop(member);
        worker.join().unwrap();

        let (mut member, _receiver, worker) = local_member();
        let now = Instant::now();
        member.media.reset_watchdog(now);
        let stale_error = PreemptionRound {
            media_healthy: false,
            signals: Vec::new(),
            probe: Some(RoundProbe {
                liveness: preemption::ReceiverLiveness::Alive,
                result: Err(anyhow::anyhow!("stale probe timeout")),
                we_hold_session: false,
            }),
        };
        member.probe_task = Some(finished_probe_task(stale_error));
        let round = member.prepare_preemption(&Cancellation::default(), now);
        let probe = round
            .probe
            .expect("the failed probe must still be returned");
        let report = probe.result.expect("healthy media keeps the session");
        assert_eq!(report.outcome, preemption::ProbeOutcome::OursActive);
        assert_eq!(
            report.status_flags_state,
            preemption::StatusFlagsState::NotRead
        );
        drop(member);
        worker.join().unwrap();
    }
    #[test]
    fn reanchor_and_relax_shift_cached_packet_deadlines() {
        let (mut member, _receiver, worker) = local_member();
        let start = Instant::now();
        let mut schedule = MediaSchedule::new(start, 44_100);
        let initial_deadline = start + Duration::from_millis(100);
        let pcm = vec![0u8; PCM_BYTES];
        member
            .media
            .packetizer
            .packet_at(&pcm, false, start, initial_deadline)
            .unwrap();
        let seq = member.media.packetizer.seq;
        let timestamp = member.media.packetizer.timestamp;
        let before = match member
            .media
            .packetizer
            .retransmit_packet(1, start + Duration::from_millis(50))
        {
            rtp::Retransmit::Packet(packet) => packet,
            _ => panic!("cached packet must be retransmittable before its deadline"),
        };
        let mut members = [member];
        let shift = schedule
            .reanchor(start + Duration::from_millis(300))
            .expect("re-anchor within budget");
        assert!(!shift.is_zero());
        let delta_ns = i64::try_from(shift.as_nanos()).unwrap();
        shift_cached_playout(
            &mut members,
            delta_ns,
            schedule.shift.saturating_add(schedule.playout_lead),
        );
        let shifted_deadline = initial_deadline + shift;
        let before_shifted = shifted_deadline - Duration::from_millis(80);
        let packet = match members[0]
            .media
            .packetizer
            .retransmit_packet(1, before_shifted)
        {
            rtp::Retransmit::Packet(packet) => packet,
            _ => panic!("a positive re-anchor must extend the cached deadline"),
        };
        assert_eq!(
            packet, before,
            "ciphertext, seq and timestamp stay unchanged"
        );
        assert!(matches!(
            members[0]
                .media
                .packetizer
                .retransmit_packet(1, shifted_deadline),
            rtp::Retransmit::Expired
        ));
        assert_eq!(members[0].media.packetizer.seq, seq);
        assert_eq!(members[0].media.packetizer.timestamp, timestamp);
        let before_relax = schedule.shift;
        let removed = schedule
            .relax_step(
                start + Duration::from_secs(5),
                Duration::ZERO,
                Duration::ZERO,
            )
            .expect("one frame of relaxation");
        assert_eq!(removed, before_relax - schedule.shift);
        let removed_ns = i64::try_from(removed.as_nanos()).unwrap();
        shift_cached_playout(
            &mut members,
            -removed_ns,
            schedule.shift.saturating_add(schedule.playout_lead),
        );
        let relaxed_deadline = shifted_deadline - removed;
        assert!(matches!(
            members[0]
                .media
                .packetizer
                .retransmit_packet(1, relaxed_deadline - Duration::from_millis(1)),
            rtp::Retransmit::Packet(_)
        ));
        assert!(matches!(
            members[0]
                .media
                .packetizer
                .retransmit_packet(1, relaxed_deadline),
            rtp::Retransmit::Expired
        ));
        drop(members);
        worker.join().unwrap();
    }
    #[test]
    fn sync_timeline_uses_non_overflowing_schedule_ns() {
        let start = Instant::now();
        let mut schedule = MediaSchedule::new(start, 44_100);
        let seconds = 5 * 24 * 3600;
        schedule.frames = seconds * 44_100;
        assert_eq!(schedule.timeline_ns(), seconds * 1_000_000_000);
        assert_eq!(schedule.deadline(), start + Duration::from_secs(seconds));
        let base_ns = 1_000_000_000u64;
        let network = offset_time(
            base_ns + schedule.anchor_shift_ns() + schedule.timeline_ns(),
            Duration::from_millis(200),
            Duration::from_millis(200),
            0,
        )
        .unwrap();
        assert_eq!(network, base_ns + seconds * 1_000_000_000);
    }
    #[test]
    fn peer_info_event_reports_fingerprint_and_negotiated_without_identity() {
        use crate::profile::{Codec, CompatFingerprint, Profile, Timing, Transport};
        let profile = Profile {
            codec: Codec::Auto,
            transport: Transport::Realtime,
            timing: Timing::Auto,
            ..Default::default()
        };
        let formats = dictionary(vec![
            (
                "audioStream",
                number(crate::rtp::audio_format(false, 44100)),
            ),
            (
                "bufferStream",
                number(crate::rtp::audio_format(true, 44100)),
            ),
        ]);
        let info = dictionary(vec![
            ("supportedFormats", formats),
            ("features", number(crate::profile::AIRPLAY2_BIT)),
            ("model", string("AudioAccessory5,1")),
            ("sourceVersion", string("366.0")),
            ("name", string("Living Room Speaker")),
            ("deviceID", string("AA:BB:CC:DD:EE:FF")),
        ]);
        let fingerprint = CompatFingerprint::from_info(&info, &profile, &[]);
        let compat = fingerprint.negotiate(&profile, 44100, false).unwrap();
        let event = peer_info_event("127.0.0.1".parse().unwrap(), &fingerprint, &compat);
        assert_eq!(event["event"], "peer_info");
        assert_eq!(event["host"], "127.0.0.1");
        assert_eq!(event["model"], "AudioAccessory5,1");
        assert_eq!(event["source_version"], "366.0");
        assert_eq!(event["features"], crate::profile::AIRPLAY2_BIT);
        assert_eq!(
            event["realtime_formats"],
            crate::rtp::audio_format(false, 44100)
        );
        assert_eq!(
            event["buffered_formats"],
            crate::rtp::audio_format(true, 44100)
        );
        assert_eq!(event["airplay2"], true);
        assert_eq!(event["ptp_expected"], true);
        assert_eq!(event["advertises_audio"], true);
        assert_eq!(event["codec"], "pcm");
        assert_eq!(event["transport"], "realtime");
        assert_eq!(event["timing"], "ptp");
        assert_eq!(event["clock_role"], "sender");
        assert!(event.get("name").is_none());
        assert!(event.get("deviceID").is_none());
    }
}
