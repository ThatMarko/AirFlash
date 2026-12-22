//! Session health and bounded media recovery, shared by production and localhost tests.
use crate::{
    buffered::Error as BufferedError,
    crypto::derive,
    preemption::{self, Signal},
    rtp::{self, FRAMES, Packetizer, Retransmit},
    rtsp::{
        Cancellation, Connection, WORKER_JOIN_BUDGET, WireError, join_bounded, lock_with_cancel,
    },
};
use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    net::{SocketAddr, UdpSocket},
    sync::{Arc, Mutex, TryLockError},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub const FEEDBACK_INTERVAL: Duration = Duration::from_secs(2);
pub const FEEDBACK_SOFT_TIMEOUT: Duration = Duration::from_secs(4);
pub const FAILURE_TIMEOUT: Duration = Duration::from_secs(12);
pub const FEEDBACK_FAILURE_LIMIT: u32 = 3;
pub const LATE_LIMIT: Duration = Duration::from_millis(60);
const POLL: Duration = Duration::from_millis(20);
const RETRANSMIT_BUDGET: Duration = Duration::from_millis(1);
const MAX_REQUESTS: usize = 16;
const MAX_RESENDS: usize = 32;
const MAX_PENDING: usize = 512;
const FEEDBACK_RETRY_CAP: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, Serialize)]
pub struct Fault {
    pub code: String,
    pub host: String,
    pub channel: String,
    pub retryable: bool,
    pub message: String,
    /// Structured sub-reason for faults that share one code. `PREEMPTED` uses
    /// `takeover` and `limit`; the desktop distinguishes the two messages.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}
impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} [{} {}: {}]",
            self.message, self.host, self.channel, self.code
        )
    }
}
impl std::error::Error for Fault {}
impl Fault {
    pub fn new(
        host: impl ToString,
        channel: &str,
        code: &str,
        retryable: bool,
        message: impl ToString,
    ) -> Self {
        Self {
            code: code.into(),
            host: host.to_string(),
            channel: channel.into(),
            retryable,
            message: message.to_string(),
            reason: None,
        }
    }
    pub fn with_reason(mut self, reason: &str) -> Self {
        self.reason = Some(reason.into());
        self
    }
    pub fn from_error(host: impl ToString, channel: &str, error: &anyhow::Error) -> Self {
        if let Some(fault) = error.downcast_ref::<Self>() {
            return fault.clone();
        }
        let (code, retryable) = if let Some(wire) = error.downcast_ref::<WireError>() {
            match wire {
                WireError::Cancelled => ("cancelled", false),
                WireError::PeerClosed => ("peer_closed", true),
                WireError::ReadTimeout => ("read_timeout", true),
                WireError::WriteTimeout | WireError::Poisoned => ("write_failed", true),
                WireError::Authentication => ("authentication_failed", false),
            }
        } else if let Some(io) = error.downcast_ref::<std::io::Error>() {
            match io.kind() {
                std::io::ErrorKind::ConnectionReset => ("connection_reset", true),
                _ => ("socket_error", true),
            }
        } else {
            ("protocol_error", false)
        };
        Self::new(host, channel, code, retryable, format!("{error:#}"))
    }
    /// A failure while opening a session (SETUP, or the `/info` probe before it).
    ///
    /// A 401/403/454 here arrives **before any media flows**: the receiver will
    /// answer the next attempt the same way, so this stays a terminal
    /// authentication failure (Q16). This deliberately does not share the
    /// running-feedback classification: the same status on `/feedback` while
    /// audio is flowing only degrades the control channel (Q34).
    pub fn from_setup_error(host: impl ToString, error: &anyhow::Error) -> Self {
        let mut fault = Self::from_error(host, "setup", error);
        if fault.code == "protocol_error"
            && let Some(status) = rtsp_status(&format!("{error:#}"))
            && matches!(status, 401 | 403 | 454)
        {
            fault.code = "authentication_failed".into();
            fault.retryable = false;
        }
        fault
    }
    /// A running `/feedback` probe rejected by the receiver (any non-200 status).
    ///
    /// Q34/WAC: "feedback failure is not media failure" — while RTP is flowing a
    /// rejected feedback channel is a degraded control channel, never a reason to
    /// end the session. Callers report it through [`Health::degrade`] and keep
    /// sending audio; only the media side can escalate it.
    pub fn feedback_rejected(host: impl ToString, status: u16, first_line: &str) -> Self {
        Self::new(
            host,
            "feedback",
            "feedback_rejected",
            true,
            format!(
                "Receiver rejected feedback with status {status}; keeping healthy media session: {first_line}"
            ),
        )
    }
    pub fn event(&self) -> Value {
        let mut value = serde_json::to_value(self).unwrap();
        value["event"] = json!("error");
        value["qualified"] = json!(false);
        value
    }
}
/// Extract the RTSP status from the context `Connection::request` attaches to a
/// non-200 answer (`"SETUP <uri>: RTSP/1.0 403 Forbidden"`). Only the setup path
/// needs it; a running feedback rejection is classified by its explicit status.
fn rtsp_status(message: &str) -> Option<u16> {
    message
        .split("RTSP/1.0 ")
        .nth(1)?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}
pub fn error_event(error: &anyhow::Error) -> Value {
    if let Some(fault) = error.downcast_ref::<Fault>() {
        return fault.event();
    }
    // Older authentication/capture code carries anyhow context rather than Fault.
    let message = format!("{error:#}");
    let lower = message.to_lowercase();
    let authentication = [
        "pairing",
        "srp",
        "verification",
        "credentials",
        "signature",
        "identity",
        "authentication",
    ]
    .iter()
    .any(|s| lower.contains(s));
    json!({"event":"error", "message":message, "code":if authentication {"authentication_failed"} else {"engine_error"}, "host":null, "channel":null, "retryable":!authentication, "qualified":false})
}
#[derive(Default, Clone, Serialize)]
pub struct HealthSnapshot {
    pub event_messages: u64,
    pub feedback_successes: u64,
    pub feedback_failures: u64,
    pub feedback_rtt_ms: Option<f64>,
    pub feedback_delayed: bool,
    /// A failed feedback channel can retain the RTT of its last successful reply.
    pub feedback_degraded: bool,
}
#[derive(Default)]
enum Ownership {
    #[default]
    Confirmed,
    /// A signal has arrived since the last drain, even if the bounded queue fills.
    Pending,
    /// Drained for a probe. Stop must still skip TEARDOWN until the result arrives.
    Checking,
}
#[derive(Default)]
struct HealthState {
    metrics: HealthSnapshot,
    failure: Option<Fault>,
    /// Control-plane trouble that must not stop healthy media. RTSP/event feedback
    /// and the UDP RTP stream are independent; an AP roam that kills the control
    /// socket should not end playback that is still arriving.
    degraded: std::collections::BTreeMap<String, Fault>,
    notices: VecDeque<Value>,
    commands: crate::events::Inbox,
    /// Control-plane symptoms of a takeover. They are evidence only: the
    /// session thread probes the receiver's live `statusFlags` before deciding.
    preemption_signals: Vec<Signal>,
    ownership: Ownership,
}
impl HealthState {
    fn notice(&mut self, host: &str, channel: &str, code: &str, message: &str, recovered: bool) {
        if self.notices.len() == 16 {
            self.notices.pop_front();
        }
        self.notices.push_back(json!({"event":"warning","host":host,"channel":channel,"code":code,"message":message,"recovered":recovered}));
    }
}
#[derive(Clone, Default)]
pub struct Health(Arc<Mutex<HealthState>>);
impl Health {
    pub fn snapshot(&self) -> HealthSnapshot {
        let state = self.0.lock().unwrap();
        HealthSnapshot {
            feedback_degraded: state.degraded.contains_key("feedback"),
            ..state.metrics.clone()
        }
    }
    pub fn check(&self) -> Result<()> {
        if let Some(error) = &self.0.lock().unwrap().failure {
            return Err(error.clone().into());
        }
        Ok(())
    }
    pub fn notices(&self) -> Vec<Value> {
        self.0.lock().unwrap().notices.drain(..).collect()
    }
    /// Commands the receiver sent on the event channel, in arrival order.
    pub fn commands(&self) -> Vec<crate::events::ParsedEvent> {
        self.0.lock().unwrap().commands.drain()
    }
    /// Event messages evicted from this member's bounded inbox, cumulative for the
    /// member's lifetime (event-channel rebuilds share the same `Health`).
    pub fn commands_dropped(&self) -> u64 {
        self.0.lock().unwrap().commands.dropped()
    }
    #[cfg(test)]
    pub(crate) fn push_command_for_test(&self, event: crate::events::ParsedEvent) {
        self.0.lock().unwrap().commands.push(event);
    }
    fn fail(&self, fault: Fault) {
        let mut state = self.0.lock().unwrap();
        if state.failure.is_none() {
            state.failure = Some(fault);
        }
    }
    /// Deterministic fault injection for the session tests: a media loop built on
    /// this `Health` fails on its first health check, exactly like a worker fault.
    #[cfg(test)]
    pub(crate) fn fail_for_test(&self, fault: Fault) {
        self.fail(fault);
    }
    /// Record a control-plane fault without stopping the media stream.
    fn degrade(&self, fault: Fault) {
        let mut state = self.0.lock().unwrap();
        // A live receiver rejecting feedback is weaker evidence than losing
        // the channel on a later attempt. Keep the first actual loss.
        if state.degraded.get(&fault.channel).is_none_or(|prior| {
            prior.code == "feedback_rejected" && fault.code != "feedback_rejected"
        }) {
            state.degraded.insert(fault.channel.clone(), fault);
        }
    }
    /// Control-plane verdict: a degraded control channel only ends the session when
    /// the media side is unhealthy too, or when the receiver rejected our session
    /// outright (reconnecting is the only fix for that).
    pub fn check_control(&self, media_healthy: bool) -> Result<()> {
        let state = self.0.lock().unwrap();
        if let Some(fault) = state.degraded.values().find(|fault| {
            !media_healthy
                || matches!(
                    fault.code.as_str(),
                    "authentication_failed" | "session_rejected"
                )
        }) {
            return Err(fault.clone().into());
        }
        Ok(())
    }
    pub fn control_degraded(&self) -> Option<Fault> {
        self.0.lock().unwrap().degraded.values().next().cloned()
    }
    pub fn degraded_channel(&self, channel: &str) -> Option<Fault> {
        self.0.lock().unwrap().degraded.get(channel).cloned()
    }
    /// Forget a degraded control channel after it has been rebuilt. The media side
    /// keeps running; only the verdict is cleared.
    pub fn clear_degraded(&self) {
        self.0.lock().unwrap().degraded.clear();
    }
    pub fn clear_degraded_channel(&self, channel: &str) {
        let mut state = self.0.lock().unwrap();
        state.degraded.remove(channel);
    }
    /// Record one control-plane symptom. Symptoms alone never end the session:
    /// the session thread drains them and probes the receiver's live status.
    pub fn preemption_signal(&self, signal: Signal) {
        let mut state = self.0.lock().unwrap();
        if signal.ends_session() || matches!(signal, Signal::FeedbackLost | Signal::ClockLost) {
            state.ownership = Ownership::Pending;
        }
        if state.preemption_signals.len() == 8 {
            state.preemption_signals.remove(0);
        }
        state.preemption_signals.push(signal);
    }
    pub fn ownership_uncertain(&self) -> bool {
        !matches!(self.0.lock().unwrap().ownership, Ownership::Confirmed)
    }
    /// The ownership probe settled on `ours_active`: the receiver is still
    /// serving this session, so a timing or feedback symptom was not a
    /// takeover. A newer, undrained signal still requires its own probe.
    pub fn clear_ownership_uncertain(&self) {
        self.try_clear_ownership_uncertain();
    }
    pub(crate) fn try_clear_ownership_uncertain(&self) -> bool {
        let mut state = self.0.lock().unwrap();
        if matches!(state.ownership, Ownership::Pending) {
            return false;
        }
        state.ownership = Ownership::Confirmed;
        true
    }
    /// Take the symptoms collected since the previous poll.
    pub fn take_preemption_signals(&self) -> Vec<Signal> {
        let mut state = self.0.lock().unwrap();
        if matches!(state.ownership, Ownership::Pending) {
            state.ownership = Ownership::Checking;
        }
        std::mem::take(&mut state.preemption_signals)
    }
    /// Non-destructive signal snapshot for timeout evidence.
    pub fn preemption_signals(&self) -> Vec<Signal> {
        self.0.lock().unwrap().preemption_signals.clone()
    }
    fn notice(&self, host: &str, channel: &str, code: &str, message: &str, recovered: bool) {
        self.0
            .lock()
            .unwrap()
            .notice(host, channel, code, message, recovered);
    }
}
pub struct EventWorker {
    stop: Cancellation,
    worker: Option<JoinHandle<()>>,
}
impl EventWorker {
    pub fn connect(addr: SocketAddr, key: &[u8], health: Health) -> Result<Self> {
        let stop = Cancellation::default();
        Self::connect_with_stop(addr, key, health, stop)
    }
    pub fn connect_with_stop(
        addr: SocketAddr,
        key: &[u8],
        health: Health,
        stop: Cancellation,
    ) -> Result<Self> {
        let mut connection = Connection::connect(addr, stop.clone())?;
        connection.encrypt(
            derive(key, "Events-Salt", "Events-Read-Encryption-Key"),
            derive(key, "Events-Salt", "Events-Write-Encryption-Key"),
        );
        Self::start(connection, addr.ip().to_string(), health, stop)
    }
    pub fn start(
        connection: Connection,
        host: String,
        health: Health,
        stop: Cancellation,
    ) -> Result<Self> {
        Self::start_with_spawner(connection, host, health, stop, spawn_event_loop)
    }
    fn start_with_spawner(
        connection: Connection,
        host: String,
        health: Health,
        stop: Cancellation,
        spawn: impl FnOnce(Connection, String, Health, Cancellation) -> std::io::Result<JoinHandle<()>>,
    ) -> Result<Self> {
        // Clear the previous channel fault before this worker can record a new
        // one; the caller must not erase an immediate reconnect failure. Restore
        // it if the thread cannot start so the rebuild budget keeps retrying.
        let previous = health.degraded_channel("events");
        health.clear_degraded_channel("events");
        let worker = match spawn(connection, host, health.clone(), stop.clone()) {
            Ok(worker) => worker,
            Err(error) => {
                if let Some(fault) = previous {
                    health.degrade(fault);
                }
                return Err(error.into());
            }
        };
        Ok(Self {
            stop,
            worker: Some(worker),
        })
    }
}
fn spawn_event_loop(
    mut connection: Connection,
    host: String,
    health: Health,
    stop: Cancellation,
) -> std::io::Result<JoinHandle<()>> {
    let done = stop.clone();
    thread::Builder::new()
        .name("airplay-events".into())
        .spawn(move || {
            if let Err(error) = event_loop(&mut connection, &health, &done) {
                if !done.is_cancelled() {
                    let fault = Fault::from_error(host, "events", &error);
                    if matches!(
                        fault.code.as_str(),
                        "authentication_failed" | "session_rejected"
                    ) {
                        health.fail(fault);
                    } else {
                        // Losing the event channel silences buttons and metadata;
                        // it does not stop audio that is still flowing.
                        health.degrade(fault);
                    }
                }
            }
        })
}
fn event_loop(connection: &mut Connection, health: &Health, stop: &Cancellation) -> Result<()> {
    while !stop.is_cancelled() {
        let Some(msg) = connection.read_for(POLL, Some(stop))? else {
            continue;
        };
        let protocol = msg
            .first
            .split_whitespace()
            .last()
            .filter(|v| matches!(*v, "HTTP/1.1" | "HTTP/1.0" | "RTSP/1.0"))
            .context("invalid event protocol")?;
        let cseq = msg
            .headers
            .get("cseq")
            .map(|v| format!("CSeq: {v}\r\n"))
            .unwrap_or_default();
        connection.write_cancellable(
            format!("{protocol} 200 OK\r\n{cseq}Content-Length: 0\r\nAudio-Latency: 0\r\n\r\n")
                .as_bytes(),
            Some(stop),
        )?;
        {
            let mut state = health.0.lock().unwrap();
            state.metrics.event_messages += 1;
            // The body carries the actual request: a HomePod pause button shows up
            // here and nowhere else. Keep the channel alive even when the body is
            // something we cannot read.
            let parsed = crate::events::parse(&msg.body);
            if !parsed.commands.is_empty() || parsed.volume.is_some() {
                state.commands.push(parsed);
            }
        }
    }
    Ok(())
}
impl Drop for EventWorker {
    fn drop(&mut self) {
        self.stop.cancel();
        if let Some(worker) = self.worker.take() {
            let _ = join_bounded(worker, WORKER_JOIN_BUDGET);
        }
    }
}

#[derive(Clone, Copy)]
pub struct FeedbackTiming {
    pub interval: Duration,
    pub soft: Duration,
    pub hard: Duration,
}
impl Default for FeedbackTiming {
    fn default() -> Self {
        Self {
            interval: FEEDBACK_INTERVAL,
            soft: FEEDBACK_SOFT_TIMEOUT,
            hard: FAILURE_TIMEOUT,
        }
    }
}
pub struct FeedbackWorker {
    stop: Cancellation,
    worker: Option<JoinHandle<()>>,
}
impl FeedbackWorker {
    pub fn start(
        connection: Arc<Mutex<Connection>>,
        host: String,
        health: Health,
        timing: FeedbackTiming,
    ) -> Result<Self> {
        let stop = Cancellation::default();
        let done = stop.clone();
        let worker = thread::Builder::new()
            .name("airplay-feedback".into())
            .spawn(move || {
                let base = timing.hard.max(timing.interval);
                let mut backoff = base;
                loop {
                    if done.is_cancelled() {
                        break;
                    }
                    let error = match feedback_loop(&connection, &host, &health, &done, timing) {
                        Ok(()) => break,
                        Err(error) => error,
                    };
                    if done.is_cancelled() {
                        break;
                    }
                    let fault = Fault::from_error(&host, "feedback", &error);
                    let previous = health.degraded_channel("feedback");
                    let episode_start = previous.is_none();
                    if episode_start {
                        backoff = base;
                    }
                    let restartable = if matches!(
                        fault.code.as_str(),
                        "authentication_failed" | "session_rejected"
                    ) {
                        health.fail(fault);
                        false
                    } else if fault.code == "feedback_rejected" {
                        // Q34: a running `/feedback` rejection is a control-plane
                        // symptom, never a media failure. WAC keeps the healthy
                        // media session for every rejection status; `degrade()`
                        // lets the live loop escalate only if media also fails.
                        if episode_start {
                            health.notice(
                                &fault.host,
                                "feedback",
                                "feedback_rejected",
                                &fault.message,
                                false,
                            );
                        }
                        health.degrade(fault);
                        true
                    } else {
                        // Feedback is a health probe, not the audio path: keep
                        // sending and let `check_control` decide when to give up.
                        if previous.is_none_or(|prior| prior.code == "feedback_rejected") {
                            health.preemption_signal(Signal::FeedbackLost);
                            health.notice(
                                &fault.host,
                                "feedback",
                                "feedback_lost",
                                &format!(
                                    "Receiver feedback stopped ({}): {}",
                                    fault.code, fault.message
                                ),
                                false,
                            );
                        }
                        health.0.lock().unwrap().metrics.feedback_failures += 1;
                        let restartable = fault.code == "feedback_timeout";
                        health.degrade(fault);
                        restartable
                    };
                    if !restartable {
                        break;
                    }
                    if !wait_until(&done, Instant::now() + backoff) {
                        break;
                    }
                    backoff = backoff.saturating_mul(2).min(FEEDBACK_RETRY_CAP);
                }
            })?;
        Ok(Self {
            stop,
            worker: Some(worker),
        })
    }
}
fn wait_until(stop: &Cancellation, deadline: Instant) -> bool {
    while !stop.is_cancelled() {
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        thread::sleep(POLL.min(deadline.saturating_duration_since(now)));
    }
    false
}
fn feedback_loop(
    connection: &Mutex<Connection>,
    host: &str,
    health: &Health,
    stop: &Cancellation,
    timing: FeedbackTiming,
) -> Result<()> {
    let mut failures = 0;
    let mut next = Instant::now() + timing.interval;
    while !stop.is_cancelled() {
        if let Some(fault) =
            observe_queued_ownership_signals_cancellable(connection, host, health, stop)?
        {
            return Err(fault.into());
        }
        if Instant::now() < next {
            thread::sleep(POLL.min(next.saturating_duration_since(Instant::now())));
            continue;
        }
        let mut connection = lock_with_cancel(connection, stop)?;
        let started = Instant::now();
        connection.begin_request_cancellable("POST", "/feedback", &[], &[], Some(stop))?;
        let response = loop {
            stop.check()?;
            let elapsed = started.elapsed();
            if elapsed >= timing.hard {
                return Err(Fault::new(
                    host,
                    "feedback",
                    "feedback_timeout",
                    true,
                    "Receiver feedback exceeded the recovery deadline",
                )
                .into());
            }
            if elapsed >= timing.soft {
                let notify = {
                    let mut s = health.0.lock().unwrap();
                    let notify = !s.metrics.feedback_delayed;
                    s.metrics.feedback_delayed = true;
                    notify
                };
                if notify {
                    health.notice(
                        host,
                        "feedback",
                        "feedback_delayed",
                        "Receiver feedback is delayed; audio continues",
                        false,
                    );
                }
            }
            if let Some(response) =
                connection.read_for(POLL.min(timing.hard - elapsed), Some(stop))?
            {
                if let Some(method) = response.method() {
                    if preemption::incoming_teardown(Some(method)).is_some() {
                        health.preemption_signal(Signal::UnexpectedTeardown);
                        return Err(Fault::new(
                            host,
                            "feedback",
                            "peer_teardown",
                            true,
                            "Receiver ended the session with an unexpected TEARDOWN",
                        )
                        .into());
                    }
                    // Another receiver-initiated request; keep waiting for the
                    // answer to the feedback probe.
                    continue;
                }
                if !connection.stale_response(&response) {
                    break response;
                }
            }
        };
        let close_requested = connection.take_close_requested();
        connection.validate_cseq(&response)?;
        let status = response.status()?;
        if status == 200 {
            failures = 0;
            let mut s = health.0.lock().unwrap();
            s.metrics.feedback_successes += 1;
            s.metrics.feedback_rtt_ms = Some(started.elapsed().as_secs_f64() * 1000.0);
            let recovered = s.metrics.feedback_delayed;
            s.metrics.feedback_delayed = false;
            let degraded = s.degraded.remove("feedback").is_some();
            if recovered || degraded {
                s.notice(
                    host,
                    "feedback",
                    "feedback_recovered",
                    "Receiver feedback recovered",
                    true,
                );
            }
        } else if matches!(status, 500 | 502 | 503 | 504) {
            failures += 1;
            {
                let mut s = health.0.lock().unwrap();
                s.metrics.feedback_failures += 1;
                s.metrics.feedback_delayed = true;
            }
            if failures >= FEEDBACK_FAILURE_LIMIT {
                return Err(Fault::new(
                    host,
                    "feedback",
                    "feedback_rejected",
                    true,
                    format!("Receiver feedback failed {failures} times (status {status})"),
                )
                .into());
            }
            health.notice(
                host,
                "feedback",
                "feedback_retry",
                &format!("Receiver feedback returned {status}; retrying while audio continues"),
                false,
            );
        } else {
            // 401/403/454 and every other non-200 answer are a *running* rejection.
            // Q34/WAC: feedback rejection is never media failure, so this must not
            // `fail()` the session, must not become preemption evidence, and must
            // not be classified as a terminal SETUP authentication failure. The
            // worker exits through `degrade()`; the RTP loop keeps sending.
            health.0.lock().unwrap().metrics.feedback_failures += 1;
            return Err(Fault::feedback_rejected(host, status, &response.first).into());
        }
        if close_requested {
            health.preemption_signal(Signal::ConnectionClose);
            return Err(Fault::new(
                host,
                "feedback",
                "peer_closed",
                true,
                "Receiver asked to close the control connection",
            )
            .into());
        }
        drop(connection);
        next = Instant::now() + timing.interval;
    }
    Ok(())
}

/// Inspect ownership signals already read by workers sharing this connection.
/// This drains only parsed messages and headers, without reading the socket.
pub(crate) fn observe_queued_ownership_signals(
    connection: &Mutex<Connection>,
    host: &str,
    health: &Health,
) -> Option<Fault> {
    let deadline = Instant::now() + WORKER_JOIN_BUDGET;
    let mut connection = loop {
        match connection.try_lock() {
            Ok(guard) => break guard,
            Err(TryLockError::WouldBlock) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return None;
                }
                thread::sleep(POLL.min(remaining));
            }
            Err(TryLockError::Poisoned(_)) => return None,
        }
    };
    inspect_queued_ownership_signals(&mut connection, host, health)
}
fn observe_queued_ownership_signals_cancellable(
    connection: &Mutex<Connection>,
    host: &str,
    health: &Health,
    stop: &Cancellation,
) -> Result<Option<Fault>> {
    let mut connection = lock_with_cancel(connection, stop)?;
    Ok(inspect_queued_ownership_signals(
        &mut connection,
        host,
        health,
    ))
}
fn inspect_queued_ownership_signals(
    connection: &mut Connection,
    host: &str,
    health: &Health,
) -> Option<Fault> {
    if connection.drain_unsolicited(|| health.preemption_signal(Signal::UnexpectedTeardown)) {
        return Some(Fault::new(
            host,
            "feedback",
            "peer_teardown",
            true,
            "Receiver ended the session with an unexpected TEARDOWN",
        ));
    }
    if connection.take_close_requested() {
        health.preemption_signal(Signal::ConnectionClose);
        return Some(Fault::new(
            host,
            "feedback",
            "peer_closed",
            true,
            "Receiver asked to close the control connection",
        ));
    }
    None
}
impl Drop for FeedbackWorker {
    fn drop(&mut self) {
        self.stop.cancel();
        if let Some(worker) = self.worker.take() {
            let _ = join_bounded(worker, WORKER_JOIN_BUDGET);
        }
    }
}

#[derive(Default, Clone, Serialize)]
pub struct MediaMetrics {
    pub packets_sent: u64,
    pub media_send_errors: u64,
    /// Failed sends that the immediate retry recovered.
    pub media_send_retries: u64,
    pub sync_send_errors: u64,
    pub control_receive_errors: u64,
    pub retransmit_requests: u64,
    pub retransmit_requested_packets: u64,
    pub retransmits_sent: u64,
    pub retransmit_missing: u64,
    pub retransmit_expired: u64,
    pub retransmit_send_errors: u64,
    pub retransmit_queue_drops: u64,
    pub invalid_requests: u64,
    /// Whether the socket accepted the DSCP EF mark (diagnostic only).
    pub qos_marked: bool,
}
/// A failed datagram send is usually a transient local socket condition
/// (`WSAENOBUFS` 10055 or `WouldBlock`) rather than proof that the receiver is
/// gone. One immediate retry recovers most of those without moving the
/// timeline; a second failure follows the existing warning and failure-timeout
/// path, and the original error is what gets reported.
fn send_with_retry<F>(mut send: F, retries: &mut u64) -> std::io::Result<usize>
where
    F: FnMut() -> std::io::Result<usize>,
{
    match send() {
        Ok(written) => Ok(written),
        Err(first) => {
            std::thread::yield_now();
            match send() {
                Ok(written) => {
                    *retries += 1;
                    Ok(written)
                }
                Err(_) => Err(first),
            }
        }
    }
}
fn buffered_fault(host: impl ToString, error: BufferedError) -> Fault {
    let host = host.to_string();
    match error {
        BufferedError::DeadlineMissed => Fault::new(
            host,
            "buffered",
            "timeline_expired",
            true,
            "buffered frame missed its presentation deadline",
        ),
        BufferedError::QueueFull => Fault::new(
            host,
            "buffered",
            "buffered_queue_full",
            true,
            "buffered media queue full",
        ),
        BufferedError::PeerClosed => Fault::new(
            host,
            "buffered",
            "peer_closed",
            true,
            "buffered peer closed connection",
        ),
        BufferedError::FrameTooLarge => Fault::new(
            host,
            "buffered",
            "protocol_error",
            false,
            "buffered frame exceeds the 16-bit length prefix",
        ),
        BufferedError::Io(error) => Fault::from_error(host, "buffered", &anyhow::Error::new(error)),
    }
}
pub struct MediaTransport {
    buffered: Option<crate::buffered::Sender>,
    pub packetizer: Packetizer,
    pub metrics: MediaMetrics,
    /// Age of each nonempty retransmit request behind the live edge (see
    /// [`crate::telemetry::SessionTelemetry::rtx_gap`]); cumulative.
    pub rtx_gap: crate::telemetry::Histogram,
    audio: UdpSocket,
    control: UdpSocket,
    remote: SocketAddr,
    pending: VecDeque<(u16, SocketAddr)>,
    latency: Duration,
    estimated: bool,
    last_success: Instant,
    send_warning: bool,
}
impl MediaTransport {
    pub fn new(
        packetizer: Packetizer,
        audio: UdpSocket,
        control: UdpSocket,
        remote: SocketAddr,
    ) -> Result<Self> {
        audio.set_nonblocking(true)?;
        control.set_nonblocking(true)?;
        Ok(Self {
            buffered: None,
            packetizer,
            metrics: MediaMetrics::default(),
            rtx_gap: crate::telemetry::Histogram::default(),
            audio,
            control,
            remote,
            pending: VecDeque::new(),
            latency: Duration::from_millis(150),
            estimated: true,
            last_success: Instant::now(),
            send_warning: false,
        })
    }
    pub fn configure_latency(&mut self, latency: Duration, estimated: bool) {
        self.latency = latency;
        self.estimated = estimated;
        self.packetizer.configure_latency(latency);
    }
    pub fn control_port(&self) -> Result<u16> {
        Ok(self.control.local_addr()?.port())
    }
    pub fn connect_audio(&mut self, address: SocketAddr) -> Result<()> {
        self.audio.connect(address)?;
        // With no explicit DestAddr, qWAVE requires an already connected socket.
        self.metrics.qos_marked = crate::qos::mark_audio_socket(&self.audio);
        Ok(())
    }
    pub fn connect_buffered(&mut self, address: SocketAddr) -> Result<()> {
        self.connect_buffered_with_cancel(address, &Cancellation::default())
    }
    pub(crate) fn connect_buffered_with_cancel(
        &mut self,
        address: SocketAddr,
        cancel: &Cancellation,
    ) -> Result<()> {
        let socket = crate::rtsp::connect_socket(address, crate::rtsp::CONNECT_TIMEOUT, cancel)?;
        self.buffered = Some(crate::buffered::Sender::from_stream(socket)?);
        self.packetizer.enable_buffered();
        Ok(())
    }
    pub fn latency(&self) -> Duration {
        self.latency
    }
    pub fn supports_timeline_shift(&self) -> bool {
        self.buffered.is_none()
    }
    /// Media health independent of the control channel: have we moved audio to the
    /// receiver recently?
    pub fn media_healthy(&self, now: Instant, window: Duration) -> bool {
        now.saturating_duration_since(self.last_success) < window
    }
    pub fn service_buffered(&mut self, now: Instant) -> Result<()> {
        if let Some(sender) = &mut self.buffered {
            let queued = sender.queued();
            let result = sender.service(now);
            // Only a complete frame leaves the TCP queue. An empty poll,
            // partial write or backpressure gives no new evidence of progress.
            let completed = queued - sender.queued();
            if completed != 0 {
                self.last_success = now;
                self.metrics.packets_sent += completed as u64;
            }
            result.map_err(|e| buffered_fault(self.remote.ip(), e))?;
        }
        Ok(())
    }
    pub fn set_control_port(&mut self, port: u16) {
        self.remote.set_port(port);
    }
    pub fn reset_watchdog(&mut self, now: Instant) {
        self.last_success = now;
    }
    pub fn retransmit_pending(&self) -> usize {
        self.pending.len()
    }
    pub fn metrics(&self) -> Value {
        let mut v = serde_json::to_value(&self.metrics).unwrap();
        v["receiver_latency_ms"] = json!(self.latency.as_secs_f64() * 1000.0);
        v["receiver_latency_estimated"] = json!(self.estimated);
        v["retransmit_pending"] = json!(self.pending.len());
        v["buffered_pending"] = json!(self.buffered.as_ref().map_or(0, |s| s.queued()));
        v
    }
    pub fn sync(&mut self, clock_ns: u64, id: Option<u64>, latency: u32, first: bool) {
        if self.buffered.is_some() {
            return;
        }
        let packet = rtp::sync_packet(self.packetizer.timestamp, latency, clock_ns, id, first);
        if self.control.send_to(&packet, self.remote).is_err() {
            self.metrics.sync_send_errors += 1;
        }
    }
    pub fn send(
        &mut self,
        pcm: &[u8],
        first: bool,
        now: Instant,
        media_time: Instant,
        health: &Health,
    ) -> Result<()> {
        health.check()?;
        if now >= media_time + self.latency {
            return Err(Fault::new(
                self.remote.ip(),
                "media",
                "timeline_expired",
                true,
                "frame missed its presentation deadline",
            )
            .into());
        }
        let packet = self
            .packetizer
            .packet_at(pcm, first, now, media_time + self.latency)?;
        if let Some(sender) = &mut self.buffered {
            sender
                .enqueue(packet, media_time + self.latency)
                .map_err(|e| buffered_fault(self.remote.ip(), e))?;
            self.service_buffered(now)
        } else {
            let audio = &self.audio;
            let retries = &mut self.metrics.media_send_retries;
            let result = send_with_retry(|| audio.send(&packet), retries);
            self.observe_send(result.map(|_| ()), now, health)
        }
    }
    // One failed datagram is media loss, not evidence of a dead RTSP session.
    pub fn observe_send(
        &mut self,
        result: std::io::Result<()>,
        now: Instant,
        health: &Health,
    ) -> Result<()> {
        if let Err(error) = result {
            self.metrics.media_send_errors += 1;
            if !self.send_warning {
                self.send_warning = true;
                health.notice(
                    &self.remote.ip().to_string(),
                    "media",
                    "media_send_delayed",
                    &format!("Audio send failed temporarily: {error}"),
                    false,
                );
            }
            if now.saturating_duration_since(self.last_success) >= FAILURE_TIMEOUT {
                return Err(Fault::new(
                    self.remote.ip(),
                    "media",
                    "media_send_timeout",
                    true,
                    error,
                )
                .into());
            }
        } else {
            self.metrics.packets_sent += 1;
            self.last_success = now;
            if self.send_warning {
                self.send_warning = false;
                health.notice(
                    &self.remote.ip().to_string(),
                    "media",
                    "media_send_recovered",
                    "Audio sending recovered",
                    true,
                );
            }
        }
        Ok(())
    }
    pub fn service_retransmits(&mut self) {
        if self.buffered.is_some() {
            return;
        }
        let until = Instant::now() + RETRANSMIT_BUDGET;
        let mut buffer = [0u8; 128];
        for _ in 0..MAX_REQUESTS {
            if Instant::now() >= until {
                break;
            }
            let (n, addr) = match self.control.recv_from(&mut buffer) {
                Ok(value) => value,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ) =>
                {
                    break;
                }
                Err(_) => {
                    self.metrics.control_receive_errors += 1;
                    break;
                }
            };
            if addr.ip() != self.remote.ip() {
                continue;
            }
            let Some((start, count)) = Packetizer::retransmit_request(&buffer[..n]) else {
                self.metrics.invalid_requests += 1;
                continue;
            };
            self.metrics.retransmit_requests += 1;
            self.metrics.retransmit_requested_packets += u64::from(count);
            // Empty requests and requests at or ahead of the live edge have no gap sample.
            let behind = self.packetizer.seq.wrapping_sub(start);
            if count != 0 && (1..0x8000).contains(&behind) {
                self.rtx_gap.observe(
                    f64::from(behind) * rtp::FRAMES as f64 * 1000.0
                        / f64::from(self.packetizer.rate),
                );
            }
            let accepted = usize::from(count).min(MAX_PENDING - self.pending.len());
            self.metrics.retransmit_queue_drops +=
                usize::from(count).saturating_sub(accepted) as u64;
            for i in 0..accepted {
                self.pending.push_back((start.wrapping_add(i as u16), addr));
            }
        }
        for _ in 0..MAX_RESENDS {
            let now = Instant::now();
            if now >= until {
                break;
            }
            let Some((seq, addr)) = self.pending.pop_front() else {
                break;
            };
            match self.packetizer.retransmit_packet(seq, now) {
                Retransmit::Packet(packet) => {
                    if self.control.send_to(&packet, addr).is_ok() {
                        self.metrics.retransmits_sent += 1;
                    } else {
                        self.metrics.retransmit_send_errors += 1;
                    }
                }
                Retransmit::Missing => self.metrics.retransmit_missing += 1,
                Retransmit::Expired => self.metrics.retransmit_expired += 1,
            }
        }
    }
}

/// What the send loop should do about a packet that woke up late.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LateAction {
    /// Not late enough to matter; send normally.
    OnTime,
    /// The gap still fits a playable buffer: fill this many slots with faded
    /// silence so seq/rtptime stay linear.
    Silence(u64),
    /// The gap is beyond silence coverage: move the timeline forward instead of
    /// tearing the session down.
    Reanchor,
}

/// Exact floor of `frames * 1e9 / rate` without overflowing `u64`.
pub fn frames_duration(frames: u64, rate: u32) -> Duration {
    let rate = u64::from(rate);
    Duration::from_secs(frames / rate)
        + Duration::from_nanos((frames % rate) * 1_000_000_000 / rate)
}
/// The timeline advances for intentionally dropped slots and sent packets alike.
pub struct MediaSchedule {
    pub start: Instant,
    pub frames: u64,
    pub recoveries: u64,
    pub skipped_packets: u64,
    pub max_lateness_us: u128,
    /// Recent re-anchor time that may still be recovered from surplus audio.
    pub shift: Duration,
    /// Elapsed time already incorporated into both pacing and the sync mapping.
    /// The start instant still measures uptime from the actual session start.
    settled_shift: Duration,
    /// Receiver buffering requested by the adaptive controller. Unlike recovery
    /// shift, this never delays capture consumption or the send cadence.
    pub playout_lead: Duration,
    /// Re-anchors are bounded so a permanently stalled sender still expires.
    pub reanchored: u64,
    pub reanchor_shift_us: i64,
    reanchors: VecDeque<(Instant, u64)>,
    next_relax: Option<Instant>,
    rate: u32,
}
/// Beyond eight packets of silence (≈64 ms at 44.1 kHz) the receiver's buffer is
/// already exhausted, so covering the gap in place no longer helps.
const MAX_SILENCE_PACKETS: u64 = 8;
const REANCHOR_LIMIT: usize = 3;
const REANCHOR_WINDOW: Duration = Duration::from_secs(10);
/// A re-anchor buys lead; past this the receiver's declared buffer is exceeded and
/// a fresh session is the honest answer.
const MAX_SHIFT: Duration = Duration::from_millis(2000);
const RELAX_INTERVAL: Duration = Duration::from_secs(1);
impl MediaSchedule {
    pub fn new(start: Instant, rate: u32) -> Self {
        Self {
            start,
            frames: 0,
            recoveries: 0,
            skipped_packets: 0,
            max_lateness_us: 0,
            shift: Duration::ZERO,
            settled_shift: Duration::ZERO,
            playout_lead: Duration::ZERO,
            reanchored: 0,
            reanchor_shift_us: 0,
            reanchors: VecDeque::new(),
            next_relax: None,
            rate,
        }
    }
    fn frame_duration(&self) -> Duration {
        Duration::from_nanos(FRAMES as u64 * 1_000_000_000 / self.rate as u64)
    }
    pub fn deadline(&self) -> Instant {
        self.start + self.settled_shift + self.shift + frames_duration(self.frames, self.rate)
    }
    /// Media-clock span in nanoseconds for the frames sent so far, saturating
    /// instead of overflowing for extremely long-lived schedules.
    pub fn timeline_ns(&self) -> u64 {
        let ns = u128::from(self.frames) * 1_000_000_000 / u128::from(self.rate);
        u64::try_from(ns).unwrap_or(u64::MAX)
    }
    /// The sync anchor moves with the timeline: callers add this to the session's
    /// base network time before publishing `networkTime`.
    pub fn anchor_shift_ns(&self) -> u64 {
        (self.settled_shift + self.shift + self.playout_lead).as_nanos() as u64
    }
    /// The media clock and retransmit expiry use this deadline; pacing uses
    /// `deadline()` instead. Moving both would leave receiver headroom unchanged.
    pub fn playout_deadline(&self) -> Instant {
        self.deadline() + self.playout_lead
    }
    pub fn recover(&mut self, now: Instant, live: bool) -> Result<u64> {
        let late = now.saturating_duration_since(self.deadline());
        self.max_lateness_us = self.max_lateness_us.max(late.as_micros());
        if late < LATE_LIMIT {
            return Ok(0);
        }
        if !live {
            return Err(Fault::new(
                "",
                "scheduler",
                "qualification_late",
                false,
                "sender fell >60ms behind; qualification aborted",
            )
            .into());
        }
        let due = (now.saturating_duration_since(self.start).as_nanos() * u128::from(self.rate)
            / 1_000_000_000) as u64;
        let skipped = due.saturating_sub(self.frames) / FRAMES as u64;
        self.frames += skipped * FRAMES as u64;
        self.skipped_packets += skipped;
        self.recoveries += 1;
        Ok(skipped)
    }
    pub fn sent(&mut self) {
        self.frames += FRAMES as u64;
    }
    /// Classify a late wake-up. `earliest_render` is the receiver's playout
    /// deadline; padding silence past it would be heard as a stall.
    pub fn late_action(&self, now: Instant, earliest_render: Instant) -> LateAction {
        let due = self.due_packets(now);
        if due < 2 {
            return LateAction::OnTime;
        }
        if due > MAX_SILENCE_PACKETS || now + Duration::from_millis(2) >= earliest_render {
            return LateAction::Reanchor;
        }
        LateAction::Silence(due)
    }
    /// How many whole packet slots we are behind the plan.
    pub fn due_packets(&self, now: Instant) -> u64 {
        (now.saturating_duration_since(self.deadline()).as_nanos() * u128::from(self.rate)
            / 1_000_000_000
            / FRAMES as u128) as u64
    }
    /// Keep the original sample timeline: fill only a bounded, still playable gap.
    pub fn recovery_silence(&self, now: Instant, earliest_render: Instant) -> Result<u64> {
        match self.late_action(now, earliest_render) {
            LateAction::OnTime => Ok(0),
            LateAction::Silence(due) => Ok(due),
            LateAction::Reanchor => Err(Fault::new(
                "",
                "scheduler",
                "timeline_expired",
                true,
                "expired audio requires a fresh group timeline",
            )
            .into()),
        }
    }
    /// Move the whole timeline forward so the next packet is due one frame after
    /// `now`, and report the applied shift.
    ///
    /// Crucially this does **not** advance `frames`: seq and rtptime stay exactly
    /// as the receiver expects, and only the `rtptime → networkTime` anchor moves.
    /// Returns `None` when the re-anchor budget or the lead ceiling is reached,
    /// which is the only remaining path to a session rebuild.
    pub fn reanchor(&mut self, now: Instant) -> Option<Duration> {
        while self
            .reanchors
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) >= REANCHOR_WINDOW)
        {
            self.reanchors.pop_front();
        }
        if self.reanchors.len() >= REANCHOR_LIMIT {
            return None;
        }
        let frame = self.frame_duration();
        let deadline = self.deadline();
        let target = now + frame;
        if target <= deadline {
            // Sending already caught the timeline up; nothing to re-anchor.
            return Some(Duration::ZERO);
        }
        let apply = target - deadline;
        if self.shift.saturating_add(apply) > MAX_SHIFT {
            return None;
        }
        self.shift += apply;
        self.reanchored += 1;
        self.reanchor_shift_us = apply.as_micros() as i64;
        self.reanchors.push_back((now, self.frames));
        Some(apply)
    }
    /// Once a full recovery window has played without another re-anchor, a
    /// live source lacking surplus cannot catch up without losing more audio.
    /// Settle the old phase without changing any send, sync or retry deadline.
    /// A stalled thread cannot age out its budget by wall time alone.
    pub(crate) fn settle_live_shift(&mut self, now: Instant, late: Duration) {
        let Some(&(at, frames)) = self.reanchors.back() else {
            return;
        };
        if late < self.frame_duration()
            && now.saturating_duration_since(at) >= REANCHOR_WINDOW
            && frames_duration(self.frames.saturating_sub(frames), self.rate) >= REANCHOR_WINDOW
        {
            self.settled_shift += std::mem::take(&mut self.shift);
        }
    }
    /// Slew the extra lead back to zero one frame per second whenever the sender
    /// is comfortably on time, so a re-anchor does not raise latency forever.
    pub fn relax(&mut self, now: Instant, late: Duration) {
        let _ = self.relax_step(now, late, Duration::ZERO);
    }
    pub fn relax_to(&mut self, now: Instant, late: Duration, floor: Duration) {
        let _ = self.relax_step(now, late, floor);
    }
    /// Apply at most one frame of relaxation and return the exact removed shift
    /// so callers can move cached packet deadlines with the schedule.
    pub fn relax_step(
        &mut self,
        now: Instant,
        late: Duration,
        floor: Duration,
    ) -> Option<Duration> {
        if self.shift.is_zero() || late >= self.frame_duration() {
            return None;
        }
        if self.next_relax.is_some_and(|at| now < at) {
            return None;
        }
        let before = self.shift;
        self.shift = self.shift.saturating_sub(self.frame_duration()).max(floor);
        self.next_relax = Some(now + RELAX_INTERVAL);
        (self.shift < before).then_some(before - self.shift)
    }
    /// Apply an operator-requested lead change (adaptive latency ladder) in whole
    /// milliseconds. Kept for callers that think in the IPC unit; see
    /// [`add_shift_us`](Self::add_shift_us) for the exact version.
    pub fn add_shift(&mut self, delta_ms: i64) -> i64 {
        self.add_shift_us(delta_ms.saturating_mul(1_000)) / 1_000
    }

    /// Apply a receiver lead change without moving the sender's deadline.
    /// Returns the signed change actually applied, in microseconds.
    ///
    /// Microseconds are an internal invariant, not a product capability: the IPC
    /// request is whole milliseconds. The session counts every applied shift, and
    /// only a shift at least as long as the 5 ms splice ramp is a
    /// `latency_change` reset (Q44 §二).
    pub fn add_shift_us(&mut self, delta_us: i64) -> i64 {
        let before = self.playout_lead;
        let target = if delta_us >= 0 {
            self.playout_lead
                .saturating_add(Duration::from_micros(delta_us as u64))
        } else {
            self.playout_lead
                .saturating_sub(Duration::from_micros(delta_us.unsigned_abs()))
        }
        .min(MAX_SHIFT);
        self.playout_lead = target;
        if target >= before {
            (target - before).as_micros() as i64
        } else {
            -((before - target).as_micros() as i64)
        }
    }
}

#[cfg(test)]
mod schedule_tests {
    use super::*;
    #[test]
    fn a_transient_send_failure_is_retried_once() {
        let mut attempts = 0;
        let mut retries = 0;
        let result = send_with_retry(
            || {
                attempts += 1;
                if attempts == 1 {
                    Err(std::io::Error::from(std::io::ErrorKind::WouldBlock))
                } else {
                    Ok(12)
                }
            },
            &mut retries,
        );
        assert_eq!(result.unwrap(), 12);
        assert_eq!((attempts, retries), (2, 1));
        // A persistent failure is reported from the first attempt, once, and
        // never spins: the existing failure-timeout path still owns it.
        let mut attempts = 0;
        let mut retries = 0;
        let result = send_with_retry(
            || {
                attempts += 1;
                Err(std::io::Error::from(std::io::ErrorKind::WouldBlock))
            },
            &mut retries,
        );
        assert!(result.is_err());
        assert_eq!((attempts, retries), (2, 0));
    }
    #[test]
    fn an_immediately_closed_rebuilt_event_channel_keeps_its_new_fault() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || drop(listener.accept().unwrap()));
        let health = Health::default();
        health.degrade(Fault::new(
            "127.0.0.1",
            "events",
            "old_event_fault",
            true,
            "old",
        ));
        health.degrade(Fault::new(
            "127.0.0.1",
            "feedback",
            "feedback_timeout",
            true,
            "timeout",
        ));
        let connection = Connection::connect(address, Cancellation::default()).unwrap();
        let worker = EventWorker::start(
            connection,
            address.ip().to_string(),
            health.clone(),
            Cancellation::default(),
        )
        .unwrap();
        server.join().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while health
            .degraded_channel("events")
            .is_none_or(|f| f.code == "old_event_fault")
        {
            assert!(
                Instant::now() < deadline,
                "the new event failure must remain visible"
            );
            thread::sleep(Duration::from_millis(1));
        }
        assert!(health.degraded_channel("feedback").is_some());
        drop(worker);
    }
    #[test]
    fn feedback_snapshot_distinguishes_current_failure_from_last_success() {
        let health = Health::default();
        {
            let mut state = health.0.lock().unwrap();
            state.metrics.feedback_successes = 1;
            state.metrics.feedback_rtt_ms = Some(12.5);
        }
        health.degrade(Fault::new("test", "events", "event_closed", true, "closed"));
        assert!(!health.snapshot().feedback_degraded);

        health.degrade(Fault::feedback_rejected("test", 403, "RTSP/1.0 403"));
        let failed = serde_json::to_value(health.snapshot()).unwrap();
        assert_eq!(failed["feedback_degraded"], true);
        assert_eq!(failed["feedback_delayed"], false);
        assert_eq!(failed["feedback_successes"], 1);
        assert_eq!(failed["feedback_rtt_ms"], 12.5);
        assert!(health.check_control(true).is_ok());

        health.clear_degraded_channel("feedback");
        assert!(!health.snapshot().feedback_degraded);
        assert!(health.degraded_channel("events").is_some());
    }
    #[test]
    fn rebuilding_events_preserves_independent_feedback_degradation() {
        let health = Health::default();
        health.degrade(Fault::new(
            "127.0.0.1",
            "events",
            "event_closed",
            true,
            "closed",
        ));
        health.degrade(Fault::new(
            "127.0.0.1",
            "feedback",
            "feedback_timeout",
            true,
            "timeout",
        ));
        health.clear_degraded_channel("events");
        assert!(health.degraded_channel("events").is_none());
        assert_eq!(
            health.degraded_channel("feedback").unwrap().code,
            "feedback_timeout"
        );
        assert!(health.check_control(true).is_ok());
        assert!(health.check_control(false).is_err());
    }
    #[test]
    fn unsolicited_overflow_preserves_teardown_for_feedback_exactly_once() {
        use std::io::Write;
        for (first, last) in [
            ("OPTIONS", "OPTIONS"),
            ("OPTIONS", "TEARDOWN"),
            ("TEARDOWN", "OPTIONS"),
            ("TEARDOWN", "TEARDOWN"),
        ] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let mut connection = Connection::connect(address, Cancellation::default()).unwrap();
            let (mut peer, _) = listener.accept().unwrap();
            let association = connection.receiver_ended();
            let methods = [first, "OPTIONS", "OPTIONS", "OPTIONS", last];
            for (i, method) in methods.iter().enumerate() {
                write!(peer, "{method} /stream RTSP/1.0\r\nCSeq: {i}\r\n\r\n").unwrap();
            }
            let error = connection
                .request("SET_PARAMETER", "/stream", &[], &[])
                .unwrap_err();
            assert_eq!(error.to_string(), "unsolicited request flood");

            let ended = methods.contains(&"TEARDOWN");
            let connection = Mutex::new(connection);
            let health = Health::default();
            let fault = observe_queued_ownership_signals(&connection, "test", &health);
            assert_eq!(
                fault.as_ref().map(|f| f.code.as_str()),
                ended.then_some("peer_teardown"),
                "{methods:?}"
            );
            assert!(observe_queued_ownership_signals(&connection, "test", &health).is_none());
            assert_eq!(health.ownership_uncertain(), ended);
            let signals = health.take_preemption_signals();
            if ended {
                assert_eq!(signals, [Signal::UnexpectedTeardown]);
            } else {
                assert!(signals.is_empty());
            }
            assert_eq!(
                association.load(std::sync::atomic::Ordering::Acquire),
                ended
            );
        }
    }
    #[test]
    fn control_plane_faults_keep_playing_while_media_is_healthy() {
        let health = Health::default();
        health.degrade(Fault::new(
            "127.0.0.1",
            "feedback",
            "feedback_timeout",
            true,
            "Receiver feedback exceeded the recovery deadline",
        ));
        // Healthy media: the session continues.
        assert!(health.check_control(true).is_ok());
        assert!(health.check().is_ok(), "nothing failed the media path");
        assert!(health.control_degraded().is_some());
        // Media stopped too: now the degradation is fatal.
        assert!(health.check_control(false).is_err());
    }
    #[test]
    fn authentication_faults_are_fatal_even_with_healthy_media() {
        let health = Health::default();
        health.degrade(Fault::new(
            "127.0.0.1",
            "feedback",
            "authentication_failed",
            false,
            "Receiver rejected the session",
        ));
        assert!(health.check_control(true).is_err());
    }
    #[test]
    fn a_healthy_control_channel_has_nothing_to_report() {
        let health = Health::default();
        assert!(health.check_control(false).is_ok());
        assert!(health.control_degraded().is_none());
    }
    #[test]
    fn cancelled_setup_opens_neither_event_nor_buffered_socket() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut media = MediaTransport::new(
            Packetizer::new([1; 32], 7, 1000, 42),
            UdpSocket::bind("127.0.0.1:0").unwrap(),
            UdpSocket::bind("127.0.0.1:0").unwrap(),
            addr,
        )
        .unwrap();
        let stop = Cancellation::default();
        let event_stop = stop.child();
        stop.cancel();
        let event = EventWorker::connect_with_stop(addr, &[0; 32], Health::default(), event_stop);
        assert!(
            matches!(event, Err(error) if matches!(error.downcast_ref::<WireError>(), Some(WireError::Cancelled)))
        );
        let error = media.connect_buffered_with_cancel(addr, &stop).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<WireError>(),
            Some(WireError::Cancelled)
        ));
        assert!(media.supports_timeline_shift());
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
    #[test]
    fn only_completed_buffered_frames_refresh_media_health() {
        use std::{io::Read, net::TcpListener};

        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = server.local_addr().unwrap();
        let mut media = MediaTransport::new(
            Packetizer::new([1; 32], 7, 1000, 42),
            UdpSocket::bind("127.0.0.1:0").unwrap(),
            UdpSocket::bind("127.0.0.1:0").unwrap(),
            addr,
        )
        .unwrap();
        media.connect_buffered(addr).unwrap();
        let (mut peer, _) = server.accept().unwrap();
        let window = Duration::from_secs(2);
        peer.set_read_timeout(Some(window)).unwrap();
        let start = Instant::now();
        media.reset_watchdog(start);
        let now = start + window;
        media.service_buffered(now).unwrap();
        assert!(!media.media_healthy(now, window));
        assert_eq!(media.metrics.packets_sent, 0);

        let health = Health::default();
        health.degrade(Fault::new(
            "127.0.0.1",
            "feedback",
            "feedback_timeout",
            true,
            "timeout",
        ));
        media
            .send(&[0; rtp::PCM_BYTES], true, now, now, &health)
            .unwrap();
        let drain = |media: &mut MediaTransport, at| {
            let limit = Instant::now() + window;
            while media.buffered.as_ref().unwrap().queued() != 0 {
                assert!(Instant::now() < limit);
                media.service_buffered(at).unwrap();
            }
        };
        drain(&mut media, now);
        assert_eq!(media.metrics.packets_sent, 1);
        let mut size = [0; 2];
        peer.read_exact(&mut size).unwrap();
        let mut body = vec![0; u16::from_be_bytes(size) as usize - 2];
        peer.read_exact(&mut body).unwrap();
        assert_eq!(body[1] & 0x7f, 103);
        assert!(
            health
                .check_control(media.media_healthy(now, window))
                .is_ok()
        );

        // A later service pass can finish a frame that enqueue couldn't write.
        let later = now + window;
        media.service_buffered(later).unwrap();
        assert_eq!(media.metrics.packets_sent, 1);
        media
            .buffered
            .as_mut()
            .unwrap()
            .enqueue(vec![42], later + window)
            .unwrap();
        assert!(!media.media_healthy(later, window));
        drain(&mut media, later);
        assert_eq!(media.metrics.packets_sent, 2);
        assert!(media.media_healthy(later, window));
        let expired = later + window;
        media
            .buffered
            .as_mut()
            .unwrap()
            .enqueue(vec![43], expired)
            .unwrap();
        let error = media.service_buffered(expired).unwrap_err();
        let fault = error.downcast_ref::<Fault>().unwrap();
        assert_eq!(fault.code, "timeline_expired");
        assert!(fault.retryable);
        assert_eq!(media.metrics.packets_sent, 2);
        assert!(
            health
                .check_control(media.media_healthy(expired, window))
                .is_err()
        );
    }

    #[test]
    fn buffered_fault_mapping_preserves_distinct_causes() {
        let cases = vec![
            (
                BufferedError::QueueFull,
                "buffered_queue_full",
                true,
                "buffered media queue full",
            ),
            (
                BufferedError::FrameTooLarge,
                "protocol_error",
                false,
                "16-bit length prefix",
            ),
            (
                BufferedError::DeadlineMissed,
                "timeline_expired",
                true,
                "presentation deadline",
            ),
            (
                BufferedError::PeerClosed,
                "peer_closed",
                true,
                "peer closed",
            ),
            (
                BufferedError::Io(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "reset",
                )),
                "connection_reset",
                true,
                "reset",
            ),
            (
                BufferedError::Io(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "broken",
                )),
                "socket_error",
                true,
                "broken",
            ),
        ];
        for (error, code, retryable, message) in cases {
            let fault = buffered_fault("127.0.0.1", error);
            assert_eq!(fault.host, "127.0.0.1");
            assert_eq!(fault.channel, "buffered");
            assert_eq!(fault.code, code);
            assert_eq!(fault.retryable, retryable);
            assert!(fault.message.contains(message), "{}", fault.message);
        }
    }

    #[test]
    fn buffered_send_reports_queue_full_without_collapsing_to_deadline_expired() {
        use std::net::TcpListener;

        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = server.local_addr().unwrap();
        let mut media = MediaTransport::new(
            Packetizer::new([1; 32], 7, 1000, 42),
            UdpSocket::bind("127.0.0.1:0").unwrap(),
            UdpSocket::bind("127.0.0.1:0").unwrap(),
            addr,
        )
        .unwrap();
        media.connect_buffered(addr).unwrap();
        let _peer = server.accept().unwrap();
        let now = Instant::now();
        let far = now + Duration::from_secs(10);
        while media
            .buffered
            .as_mut()
            .unwrap()
            .enqueue(vec![1], far)
            .is_ok()
        {}
        let error = media
            .send(
                &vec![0; rtp::PCM_BYTES],
                false,
                now,
                now,
                &Health::default(),
            )
            .unwrap_err();
        let fault = error.downcast_ref::<Fault>().unwrap();
        assert_eq!(fault.channel, "buffered");
        assert_eq!(fault.code, "buffered_queue_full");
        assert!(fault.retryable);
        assert!(fault.message.contains("buffered media queue full"));
    }

    #[test]
    fn event_worker_start_clears_events_degradation_before_spawning() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let health = Health::default();
        health.degrade(Fault::new(
            "127.0.0.1",
            "events",
            "old_event_fault",
            true,
            "old",
        ));
        health.degrade(Fault::new(
            "127.0.0.1",
            "feedback",
            "feedback_timeout",
            true,
            "timeout",
        ));
        let connection = Connection::connect(address, Cancellation::default()).unwrap();
        let worker = EventWorker::start(
            connection,
            address.ip().to_string(),
            health.clone(),
            Cancellation::default(),
        )
        .unwrap();
        assert!(health.degraded_channel("events").is_none());
        assert!(health.degraded_channel("feedback").is_some());
        drop(worker);
        drop(listener);
    }

    #[test]
    fn event_worker_start_restores_events_degradation_when_spawn_fails() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let health = Health::default();
        health.degrade(Fault::new(
            "127.0.0.1",
            "events",
            "old_event_fault",
            true,
            "old",
        ));
        health.degrade(Fault::new(
            "127.0.0.1",
            "feedback",
            "feedback_timeout",
            true,
            "timeout",
        ));
        let connection = Connection::connect(address, Cancellation::default()).unwrap();
        let error = EventWorker::start_with_spawner(
            connection,
            address.ip().to_string(),
            health.clone(),
            Cancellation::default(),
            |_: Connection, _: String, _: Health, _: Cancellation| {
                Err(std::io::Error::other("spawn failed"))
            },
        )
        .err()
        .expect("spawn failure must be reported");
        assert!(error.to_string().contains("spawn failed"));
        assert_eq!(
            health.degraded_channel("events").unwrap().code,
            "old_event_fault"
        );
        assert_eq!(
            health.degraded_channel("feedback").unwrap().code,
            "feedback_timeout"
        );
        drop(listener);
    }

    #[test]
    fn media_schedule_deadline_does_not_overflow_after_five_days() {
        let start = Instant::now();
        let five_days = 5 * 24 * 3600u64;
        for rate in [44_100, 48_000] {
            let mut schedule = MediaSchedule::new(start, rate);
            schedule.frames = five_days * u64::from(rate);
            assert_eq!(schedule.deadline(), start + Duration::from_secs(five_days));
            assert_eq!(schedule.timeline_ns(), five_days * 1_000_000_000);
            let lead = Duration::from_millis(120);
            schedule.playout_lead = lead;
            schedule.shift = Duration::from_millis(250);
            assert_eq!(
                schedule.deadline(),
                start + Duration::from_millis(250) + Duration::from_secs(five_days)
            );
            assert_eq!(schedule.playout_deadline(), schedule.deadline() + lead);
        }
        let boundary = u64::MAX / 1_000_000_000 + 1;
        let duration = frames_duration(boundary, 44_100);
        assert!(duration >= Duration::from_secs(boundary / 44_100));
        assert!(duration - Duration::from_secs(boundary / 44_100) < Duration::from_secs(1));
        let mut huge = MediaSchedule::new(start, 44_100);
        huge.frames = u64::MAX;
        assert_eq!(huge.timeline_ns(), u64::MAX);
    }

    #[test]
    fn relax_step_returns_the_exact_removed_shift_once_per_interval() {
        let start = Instant::now();
        let frame = Duration::from_nanos(FRAMES as u64 * 1_000_000_000 / 44_100);
        let mut schedule = MediaSchedule::new(start, 44_100);
        schedule
            .reanchor(start + Duration::from_millis(300))
            .unwrap();
        let before = schedule.shift;
        let now = start + Duration::from_secs(10);
        assert_eq!(
            schedule.relax_step(now, Duration::ZERO, Duration::ZERO),
            Some(frame)
        );
        assert_eq!(schedule.shift, before - frame);
        assert_eq!(
            schedule.relax_step(now, Duration::ZERO, Duration::ZERO),
            None
        );
        let next = now + Duration::from_secs(1);
        assert_eq!(schedule.relax_step(next, frame, Duration::ZERO), None);
        assert_eq!(
            schedule.relax_step(next, Duration::ZERO, Duration::ZERO),
            Some(frame)
        );

        let mut floored = MediaSchedule::new(start, 44_100);
        floored.shift = Duration::from_millis(2);
        let floor = Duration::from_millis(1);
        assert_eq!(
            floored.relax_step(now, Duration::ZERO, floor),
            Some(Duration::from_millis(1))
        );
        assert_eq!(floored.shift, floor);
        let mut zero = MediaSchedule::new(start, 44_100);
        assert_eq!(zero.relax_step(now, Duration::ZERO, Duration::ZERO), None);
    }

    #[test]
    fn expired_udp_media_is_rejected_before_packetization_or_network_write() {
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        peer.set_nonblocking(true).unwrap();
        let audio = UdpSocket::bind("127.0.0.1:0").unwrap();
        audio.connect(peer.local_addr().unwrap()).unwrap();
        let control = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut media = MediaTransport::new(
            Packetizer::new([1; 32], 7, 1000, 42),
            audio,
            control,
            peer.local_addr().unwrap(),
        )
        .unwrap();
        let now = Instant::now();
        let error = media
            .send(
                &vec![0; rtp::PCM_BYTES],
                false,
                now,
                now - Duration::from_secs(1),
                &Health::default(),
            )
            .unwrap_err();
        let fault = error.downcast_ref::<Fault>().unwrap();
        assert!(fault.retryable);
        assert_eq!(fault.code, "timeline_expired");
        assert_eq!(media.packetizer.seq, 7);
        assert_eq!(media.packetizer.timestamp, 1000);
        assert_eq!(media.metrics.packets_sent, 0);
        let mut bytes = [0; 2048];
        assert_eq!(
            peer.recv(&mut bytes).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
    #[test]
    fn live_recovery_fills_valid_slots_without_advancing_or_reanchoring() {
        let start = Instant::now();
        for rate in [44_100, 48_000] {
            let mut schedule = MediaSchedule::new(start, rate);
            let now = start + Duration::from_millis(30);
            let due = schedule
                .recovery_silence(now, start + Duration::from_millis(150))
                .unwrap();
            assert!((2..=8).contains(&due));
            assert_eq!(schedule.frames, 0);
            assert_eq!(schedule.deadline(), start);
            for _ in 0..due {
                schedule.sent();
            }
            assert_eq!(schedule.frames, due * FRAMES as u64);
            assert_eq!(schedule.skipped_packets, 0);
            assert!(
                schedule
                    .recovery_silence(
                        start + Duration::from_millis(250),
                        start + Duration::from_secs(1)
                    )
                    .is_err()
            );
            let schedule = MediaSchedule::new(start, rate);
            let error = schedule
                .recovery_silence(now, now + Duration::from_millis(1))
                .unwrap_err();
            let fault = error.downcast_ref::<Fault>().unwrap();
            assert!(fault.retryable);
            assert_eq!(fault.code, "timeline_expired");
        }
    }
    #[test]
    fn schedule_advances_by_selected_rate() {
        let start = Instant::now();
        let mut s = MediaSchedule::new(start, 48_000);
        for _ in 0..10 {
            s.sent();
        }
        assert_eq!(
            s.deadline().saturating_duration_since(start),
            Duration::from_nanos(10u64 * FRAMES as u64 * 1_000_000_000 / 48_000)
        );
        let mut slow = MediaSchedule::new(start, 44_100);
        for _ in 0..10 {
            slow.sent();
        }
        assert!(s.deadline() < slow.deadline());
    }
    #[test]
    fn forty_eight_k_schedule_skips_expected_slots_after_stall() {
        let start = Instant::now();
        let mut s = MediaSchedule::new(start, 48_000);
        let now = start + Duration::from_millis(500);
        let skipped = s.recover(now, true).unwrap();
        let due = (500_000_000u64 * 48_000) / 1_000_000_000;
        assert_eq!(skipped, due / FRAMES as u64);
        assert_eq!(s.frames, skipped * FRAMES as u64);
        assert_eq!(s.skipped_packets, skipped);
    }
    #[test]
    fn late_wake_up_escalates_from_silence_to_reanchor() {
        let start = Instant::now();
        let s = MediaSchedule::new(start, 44_100);
        // 2..=8 packets of lateness still fits a playable buffer.
        let small = start + Duration::from_millis(30);
        assert_eq!(
            s.late_action(small, start + Duration::from_secs(1)),
            LateAction::Silence(s.due_packets(small))
        );
        // Ten packets late is past silence coverage.
        let large = start + Duration::from_millis(100);
        assert_eq!(
            s.late_action(large, start + Duration::from_secs(1)),
            LateAction::Reanchor
        );
        // Reaching the receiver's playout deadline also escalates, even when the
        // packet count alone would still be coverable.
        assert_eq!(
            s.late_action(small, small + Duration::from_millis(1)),
            LateAction::Reanchor
        );
    }
    #[test]
    fn reanchor_moves_the_whole_timeline_without_touching_the_sequence() {
        let start = Instant::now();
        for rate in [44_100, 48_000] {
            let mut s = MediaSchedule::new(start, rate);
            for _ in 0..10 {
                s.sent();
            }
            let frames = s.frames;
            let now = start + Duration::from_millis(300);
            let shift = s.reanchor(now).unwrap();
            assert!(shift > Duration::ZERO);
            assert_eq!(s.frames, frames, "seq/rtptime must not skip");
            assert_eq!(s.reanchored, 1);
            assert_eq!(s.anchor_shift_ns(), shift.as_nanos() as u64);
            let frame = Duration::from_nanos(FRAMES as u64 * 1_000_000_000 / u64::from(rate));
            assert_eq!(s.deadline(), now + frame, "one frame of phase margin");
            assert_eq!(s.due_packets(now), 0, "the schedule is on time again");
        }
    }
    #[test]
    fn reanchor_budget_expires_a_stalled_sender() {
        let start = Instant::now();
        let mut s = MediaSchedule::new(start, 44_100);
        let mut now;
        for i in 0..REANCHOR_LIMIT {
            now = s.deadline() + Duration::from_millis(120);
            assert!(s.reanchor(now).is_some(), "re-anchor {i} within budget");
        }
        // The fourth stall in the same window must expire the session instead of
        // re-anchoring forever.
        now = s.deadline() + Duration::from_millis(120);
        assert!(s.reanchor(now).is_none());
        assert_eq!(s.reanchored as usize, REANCHOR_LIMIT);
        // Once the window has rolled over the budget is available again; advance
        // the plan so the sender is genuinely behind by the same amount.
        let later = now + REANCHOR_WINDOW;
        while s.deadline() < later {
            s.sent();
        }
        assert!(s.reanchor(later + Duration::from_millis(120)).is_some());
    }
    #[test]
    fn reanchor_lead_is_bounded_so_buffer_overflow_still_expires() {
        let start = Instant::now();
        let mut s = MediaSchedule::new(start, 44_100);
        // Walk the window forward so the count budget never trips.
        for _ in 0..4 {
            s.reanchor(s.deadline() + Duration::from_millis(400))
                .unwrap();
            while s.deadline() < s.reanchors.back().unwrap().0 + REANCHOR_WINDOW {
                s.sent();
            }
        }
        assert!(s.shift < MAX_SHIFT);
        assert!(
            s.reanchor(s.deadline() + Duration::from_millis(400))
                .is_none()
        );
        assert_eq!(s.reanchored, 4);
    }
    #[test]
    fn operator_lead_changes_move_the_anchor_and_stay_bounded() {
        let start = Instant::now();
        let mut s = MediaSchedule::new(start, 44_100);
        let deadline = s.deadline();
        assert_eq!(s.add_shift(40), 40);
        assert_eq!(s.deadline(), deadline);
        assert_eq!(s.playout_deadline(), deadline + Duration::from_millis(40));
        assert_eq!(s.anchor_shift_ns(), 40_000_000);
        // Negative deltas come back off the same ledger.
        assert_eq!(s.add_shift(-15), -15);
        assert_eq!(s.playout_lead, Duration::from_millis(25));
        // Never below zero.
        assert_eq!(s.add_shift(-1000), -25);
        assert_eq!(s.playout_lead, Duration::ZERO);
        // And never above the re-anchor ceiling.
        assert_eq!(s.add_shift(10_000), MAX_SHIFT.as_millis() as i64);
        assert_eq!(s.playout_lead, MAX_SHIFT);
    }
    #[test]
    fn adaptive_headroom_does_not_move_pacing_and_survives_recovery_relaxation() {
        for rate in [44_100, 48_000] {
            let start = Instant::now();
            let mut schedule = MediaSchedule::new(start, rate);
            let baseline = Duration::from_millis(120);
            for target in [140, 160, 200] {
                let before = schedule.deadline();
                let delta = (target - 120) * 1_000 - schedule.playout_lead.as_micros() as i64;
                assert_eq!(schedule.add_shift_us(delta), delta);
                assert_eq!(schedule.deadline(), before, "capture must keep its cadence");
                assert_eq!(
                    schedule.playout_deadline() + baseline - before,
                    Duration::from_millis(target as u64)
                );
                schedule.sent();
            }
            let frames = schedule.frames;
            schedule
                .reanchor(schedule.deadline() + Duration::from_millis(300))
                .unwrap();
            assert!(schedule.shift > Duration::ZERO);
            for second in 1..70 {
                schedule.relax(start + Duration::from_secs(second), Duration::ZERO);
            }
            assert_eq!(schedule.shift, Duration::ZERO);
            assert_eq!(schedule.playout_lead, Duration::from_millis(80));
            assert_eq!(schedule.anchor_shift_ns(), 80_000_000);
            assert_eq!(
                schedule.frames, frames,
                "neither operation skips RTP samples"
            );
        }
    }
    #[test]
    fn reanchor_does_not_count_a_no_op() {
        let start = Instant::now();
        let mut s = MediaSchedule::new(start, 44_100);
        for _ in 0..8 {
            s.sent();
        }
        // Sending is already ahead of the clock; re-anchoring has nothing to add.
        assert_eq!(s.reanchor(start), Some(Duration::ZERO));
        assert_eq!(s.reanchored, 0);
        assert_eq!(s.shift, Duration::ZERO);
        assert_eq!(s.frames, 8 * FRAMES as u64);
    }
    #[test]
    fn extra_lead_slews_back_to_zero_when_the_sender_is_on_time() {
        let start = Instant::now();
        let mut s = MediaSchedule::new(start, 44_100);
        let frame = Duration::from_nanos(FRAMES as u64 * 1_000_000_000 / 44_100);
        s.reanchor(start + Duration::from_millis(300)).unwrap();
        let raised = s.shift;
        assert!(raised > frame);
        // Late by a frame or more: do not relax, the sender has no slack.
        s.relax(start + Duration::from_secs(5), frame);
        assert_eq!(s.shift, raised);
        // Comfortably on time: one frame comes off, then at most once a second.
        s.relax(start + Duration::from_secs(10), Duration::ZERO);
        assert_eq!(s.shift, raised - frame);
        s.relax(start + Duration::from_secs(10), Duration::ZERO);
        assert_eq!(s.shift, raised - frame, "relaxation is rate limited");
        s.relax(start + Duration::from_secs(12), Duration::ZERO);
        assert!(s.shift < raised - frame);
        for second in 14..120 {
            s.relax(start + Duration::from_secs(second), Duration::ZERO);
        }
        assert_eq!(s.shift, Duration::ZERO);
    }
}
