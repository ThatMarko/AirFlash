//! Bounded RTSP/HTTP parser and encrypted transport (no media or UI work here).
use crate::crypto::Cipher;
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeMap, VecDeque},
    io::{Read, Write},
    net::{Shutdown, SocketAddr, TcpStream},
    sync::{
        Arc, Mutex, MutexGuard, TryLockError,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Default)]
struct CancelState {
    stopped: AtomicBool,
    parent: Option<Arc<CancelState>>,
}
#[derive(Clone, Default)]
pub struct Cancellation {
    state: Arc<CancelState>,
}
impl Cancellation {
    pub fn is_cancelled(&self) -> bool {
        fn cancelled(state: &CancelState) -> bool {
            state.stopped.load(Ordering::Acquire) || state.parent.as_deref().is_some_and(cancelled)
        }
        cancelled(&self.state)
    }
    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            return Err(WireError::Cancelled.into());
        }
        Ok(())
    }
    /// A child observes both its own flag and this token, while cancelling the
    /// child never cancels the parent.
    pub fn child(&self) -> Self {
        Self {
            state: Arc::new(CancelState {
                stopped: AtomicBool::new(false),
                parent: Some(self.state.clone()),
            }),
        }
    }
    pub fn cancel(&self) {
        self.state.stopped.store(true, Ordering::Release);
    }
}
#[derive(Debug, Clone, Copy)]
pub enum WireError {
    Cancelled,
    PeerClosed,
    ReadTimeout,
    WriteTimeout,
    Authentication,
    Poisoned,
}
impl std::fmt::Display for WireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Cancelled => "session cancelled",
            Self::PeerClosed => "peer closed connection",
            Self::ReadTimeout => "control read timeout",
            Self::WriteTimeout => "control write timeout",
            Self::Authentication => "authentication tag mismatch",
            Self::Poisoned => "control write state is unusable",
        })
    }
}
impl std::error::Error for WireError {}

#[derive(Debug)]
pub struct Message {
    pub first: String,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}
impl Message {
    pub fn status(&self) -> Result<u16> {
        self.first
            .split_whitespace()
            .nth(1)
            .context("missing status")?
            .parse()
            .context("invalid status")
    }
    /// The method when this message is a request rather than a response. A
    /// receiver can send its own `TEARDOWN` on the same control connection that
    /// carries our SET_PARAMETER/feedback exchanges; that request must not be
    /// mistaken for the answer to the request we are waiting on.
    pub fn method(&self) -> Option<&str> {
        let mut parts = self.first.split_whitespace();
        let method = parts.next()?;
        parts.next()?;
        matches!(parts.next()?, "RTSP/1.0" | "HTTP/1.0" | "HTTP/1.1").then_some(method)
    }
    pub fn plist(&self) -> Result<plist::Value> {
        plist::Value::from_reader(std::io::Cursor::new(&self.body)).context("invalid binary plist")
    }
}
pub(crate) fn is_teardown_request(method: &str) -> bool {
    method == "TEARDOWN"
}
const MAX_HEADER: usize = 16 * 1024;
const MAX_BODY: usize = 1024 * 1024;
const IO_POLL: Duration = Duration::from_millis(2);
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
pub(crate) const WORKER_JOIN_BUDGET: Duration = Duration::from_millis(200);

pub(crate) fn lock_with_cancel<'a, T>(
    mutex: &'a Mutex<T>,
    stop: &Cancellation,
) -> Result<MutexGuard<'a, T>> {
    loop {
        stop.check()?;
        match mutex.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::WouldBlock) => thread::sleep(IO_POLL),
            Err(TryLockError::Poisoned(error)) => {
                anyhow::bail!("control lock poisoned: {error}")
            }
        }
    }
}
pub(crate) fn join_bounded<T>(
    worker: JoinHandle<T>,
    budget: Duration,
) -> Option<thread::Result<T>> {
    let deadline = Instant::now() + budget;
    while !worker.is_finished() {
        let now = Instant::now();
        if now >= deadline {
            drop(worker);
            return None;
        }
        thread::sleep(IO_POLL.min(deadline.saturating_duration_since(now)));
    }
    Some(worker.join())
}

pub struct Connection {
    socket: TcpStream,
    pending: Vec<u8>,
    encrypted_pending: Vec<u8>,
    poisoned: bool,
    tx: Option<Cipher>,
    rx: Option<Cipher>,
    cseq: u32,
    cancel: Cancellation,
    timeout: Duration,
    unsolicited: VecDeque<Message>,
    pending_teardown: bool,
    receiver_ended: Arc<AtomicBool>,
    close_requested: bool,
}
impl Connection {
    pub fn connect(addr: SocketAddr, cancel: Cancellation) -> Result<Self> {
        Self::connect_timeout(addr, CONNECT_TIMEOUT, cancel)
    }
    /// Connect with a caller-owned timeout while remaining interruptible. The
    /// OS connect attempt runs on a named helper thread bounded by `timeout`,
    /// so cancellation returns without waiting out the connect deadline.
    pub fn connect_timeout(
        addr: SocketAddr,
        timeout: Duration,
        cancel: Cancellation,
    ) -> Result<Self> {
        let socket = connect_socket(addr, timeout, &cancel)?;
        Self::from_stream(socket, cancel)
    }
    pub fn from_stream(socket: TcpStream, cancel: Cancellation) -> Result<Self> {
        cancel.check()?;
        socket.set_nodelay(true)?;
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            pending: Vec::new(),
            encrypted_pending: Vec::new(),
            poisoned: false,
            tx: None,
            rx: None,
            cseq: 0,
            cancel,
            timeout: Duration::from_secs(4),
            unsolicited: VecDeque::new(),
            pending_teardown: false,
            receiver_ended: Arc::default(),
            close_requested: false,
        })
    }
    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.socket.local_addr()?)
    }
    pub fn set_timeout(&mut self, timeout: Duration) -> Result<()> {
        self.timeout = timeout;
        Ok(())
    }
    pub fn encrypt(&mut self, tx: [u8; 32], rx: [u8; 32]) {
        self.tx = Some(Cipher::new(tx));
        self.rx = Some(Cipher::new(rx));
    }
    /// Declare this control connection unusable. A takeover ends the receiver
    /// side of the encrypted RTSP session, and it cannot be re-keyed in place
    /// (Q16), so a reclaim must open a fresh connection. Any later write fails
    /// with [`WireError::Poisoned`] instead of reusing stale nonce state.
    pub fn poison(&mut self) {
        self.poisoned = true;
    }
    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }
    fn check_stop(&self, stop: Option<&Cancellation>) -> Result<()> {
        self.cancel.check()?;
        if let Some(stop) = stop {
            stop.check()?;
        }
        Ok(())
    }
    pub fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.write_cancellable(bytes, None)
    }
    pub(crate) fn write_cancellable(
        &mut self,
        bytes: &[u8],
        stop: Option<&Cancellation>,
    ) -> Result<()> {
        let deadline = Instant::now() + self.timeout;
        self.write_cancellable_until(bytes, stop, deadline)
    }
    fn write_cancellable_until(
        &mut self,
        bytes: &[u8],
        stop: Option<&Cancellation>,
        deadline: Instant,
    ) -> Result<()> {
        self.check_stop(stop)?;
        if self.poisoned {
            return Err(WireError::Poisoned.into());
        }
        let records = self.tx.as_mut().map(|tx| tx.records(bytes));
        let encoded = match records {
            Some(Ok(encoded)) => encoded,
            Some(Err(error)) => {
                // Part of the record stream may already have consumed nonces.
                self.poisoned = true;
                return Err(error);
            }
            None => bytes.to_vec(),
        };
        let encrypted = self.tx.is_some();
        let mut offset = 0;
        let result = loop {
            if offset >= encoded.len() {
                break Ok(());
            }
            if let Err(error) = self.check_stop(stop) {
                break Err(error);
            }
            if Instant::now() >= deadline {
                break Err(WireError::WriteTimeout.into());
            }
            match self.socket.write(&encoded[offset..]) {
                Ok(0) => break Err(WireError::PeerClosed.into()),
                Ok(n) => offset += n,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ) =>
                {
                    thread::sleep(IO_POLL);
                }
                Err(e) => break Err(e.into()),
            }
        };
        // A partial encrypted write cannot be retried as a fresh record/nonce.
        // A cancellation before any plaintext byte is sent leaves framing intact.
        if let Err(error) = result {
            let cancelled = error
                .downcast_ref::<WireError>()
                .is_some_and(|wire| matches!(wire, WireError::Cancelled));
            if !cancelled || encrypted || offset != 0 {
                self.poisoned = true;
            }
            return Err(error);
        }
        Ok(())
    }
    fn receive_available(&mut self) -> Result<bool> {
        let mut block = [0; 8192];
        let n = match self.socket.read(&mut block) {
            Ok(0) => return Err(WireError::PeerClosed.into()),
            Ok(n) => n,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) =>
            {
                return Ok(false);
            }
            Err(e) => return Err(e.into()),
        };
        if let Some(rx) = &mut self.rx {
            self.encrypted_pending.extend_from_slice(&block[..n]);
            while self.encrypted_pending.len() >= 2 {
                let length = [self.encrypted_pending[0], self.encrypted_pending[1]];
                let length_value = u16::from_le_bytes(length) as usize;
                ensure!(
                    length_value > 0 && length_value <= 1024,
                    "invalid HAP record length {length_value}"
                );
                let end = 2 + length_value + 16;
                if self.encrypted_pending.len() < end {
                    break;
                }
                let plaintext = rx
                    .decrypt(&self.encrypted_pending[2..end], &length)
                    .map_err(|_| WireError::Authentication)?;
                self.pending.extend(plaintext);
                self.encrypted_pending.drain(..end);
            }
        } else {
            self.pending.extend_from_slice(&block[..n]);
        }
        ensure!(
            self.pending.len() <= MAX_BODY + MAX_HEADER,
            "response too large"
        );
        Ok(true)
    }
    fn try_message(&mut self) -> Result<Option<Message>> {
        let Some(pos) = self.pending.windows(4).position(|x| x == b"\r\n\r\n") else {
            ensure!(self.pending.len() < MAX_HEADER, "headers too large");
            return Ok(None);
        };
        let end = pos + 4;
        ensure!(end <= MAX_HEADER, "headers too large");
        let header = std::str::from_utf8(&self.pending[..end])?;
        let mut lines = header.split("\r\n");
        let first = lines.next().context("missing first line")?.to_string();
        let mut headers = BTreeMap::new();
        for line in lines.filter(|s| !s.is_empty()) {
            let (key, value) = line.split_once(':').context("invalid header")?;
            let key = key.trim().to_lowercase();
            ensure!(!headers.contains_key(&key), "duplicate header {key}");
            headers.insert(key, value.trim().to_string());
        }
        if headers
            .get("connection")
            .is_some_and(|value| value.eq_ignore_ascii_case("close"))
        {
            self.close_requested = true;
        }
        ensure!(
            !headers.contains_key("transfer-encoding"),
            "chunked RTSP unsupported"
        );
        let length: usize = headers
            .get("content-length")
            .map(|s| s.parse())
            .transpose()?
            .unwrap_or(0);
        ensure!(length <= MAX_BODY, "body too large");
        if self.pending.len() < end + length {
            return Ok(None);
        }
        let body = self.pending[end..end + length].to_vec();
        self.pending.drain(..end + length);
        let message = Message {
            first,
            headers,
            body,
        };
        if message.method().is_some_and(is_teardown_request) {
            self.receiver_ended.store(true, Ordering::Release);
        }
        Ok(Some(message))
    }
    /// None means idle/incomplete, never EOF. All partial encrypted/plain bytes
    /// stay owned by this connection across polls, including the two-byte prefix.
    pub fn read_for(
        &mut self,
        wait: Duration,
        stop: Option<&Cancellation>,
    ) -> Result<Option<Message>> {
        let deadline = Instant::now() + wait;
        loop {
            self.cancel.check()?;
            if let Some(stop) = stop {
                stop.check()?;
            }
            if let Some(message) = self.try_message()? {
                return Ok(Some(message));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            if !self.receive_available()? {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }
    pub fn read(&mut self) -> Result<Message> {
        self.read_for(self.timeout, None)?
            .ok_or_else(|| WireError::ReadTimeout.into())
    }
    /// Receiver-initiated requests that arrived while waiting for a response.
    pub(crate) fn has_unsolicited(&self) -> bool {
        !self.unsolicited.is_empty()
    }
    /// A parsed TEARDOWN ends this association even when the feedback worker
    /// has already drained the queued request or cleared its health signal.
    pub(crate) fn receiver_ended(&self) -> Arc<AtomicBool> {
        self.receiver_ended.clone()
    }
    /// Remove the requests held aside during response matching.
    pub fn take_unsolicited(&mut self) -> Vec<Message> {
        self.pending_teardown = false;
        self.unsolicited.drain(..).collect()
    }
    /// Transfer a queued TEARDOWN to session health before clearing the pending
    /// flag. The caller holds the connection lock, so a new request cannot
    /// arrive between the transfer and the clear.
    pub(crate) fn drain_unsolicited(&mut self, on_teardown: impl FnOnce()) -> bool {
        let teardown = self.pending_teardown;
        if teardown {
            on_teardown();
        }
        drop(self.take_unsolicited());
        teardown
    }
    /// The peer asked for `Connection: close` on some message. Read-and-clear so
    /// one header is reported once.
    pub fn take_close_requested(&mut self) -> bool {
        std::mem::take(&mut self.close_requested)
    }
    pub fn begin_request(
        &mut self,
        method: &str,
        path: &str,
        headers: &[(&str, String)],
        body: &[u8],
    ) -> Result<()> {
        self.begin_request_cancellable(method, path, headers, body, None)
    }
    fn encode_request(
        &mut self,
        method: &str,
        path: &str,
        headers: &[(&str, String)],
        body: &[u8],
        stop: Option<&Cancellation>,
    ) -> Result<Vec<u8>> {
        self.check_stop(stop)?;
        self.cseq = self.cseq.checked_add(1).context("CSeq exhausted")?;
        let protocol = if path.starts_with("/pair-") {
            "HTTP/1.1"
        } else {
            "RTSP/1.0"
        };
        let mut req = format!(
            "{method} {path} {protocol}\r\nCSeq: {}\r\nUser-Agent: AirPlay/550.10\r\nContent-Length: {}\r\n",
            self.cseq,
            body.len()
        );
        for (key, value) in headers {
            ensure!(!value.contains(['\r', '\n']), "invalid header value");
            req.push_str(&format!("{key}: {value}\r\n"));
        }
        req.push_str("\r\n");
        let mut bytes = req.into_bytes();
        bytes.extend(body);
        Ok(bytes)
    }
    pub(crate) fn begin_request_cancellable(
        &mut self,
        method: &str,
        path: &str,
        headers: &[(&str, String)],
        body: &[u8],
        stop: Option<&Cancellation>,
    ) -> Result<()> {
        let bytes = self.encode_request(method, path, headers, body, stop)?;
        self.write_cancellable(&bytes, stop)
    }
    fn begin_request_cancellable_until(
        &mut self,
        method: &str,
        path: &str,
        headers: &[(&str, String)],
        body: &[u8],
        stop: Option<&Cancellation>,
        deadline: Instant,
    ) -> Result<()> {
        let bytes = self.encode_request(method, path, headers, body, stop)?;
        self.write_cancellable_until(&bytes, stop, deadline)
    }
    pub fn stale_response(&self, response: &Message) -> bool {
        response
            .headers
            .get("cseq")
            .and_then(|s| s.parse::<u32>().ok())
            .is_some_and(|seq| seq < self.cseq)
    }
    pub fn validate_cseq(&self, response: &Message) -> Result<()> {
        if let Some(seq) = response.headers.get("cseq") {
            ensure!(seq.parse::<u32>()? == self.cseq, "mismatched CSeq");
        }
        Ok(())
    }
    pub fn request(
        &mut self,
        method: &str,
        path: &str,
        headers: &[(&str, String)],
        body: &[u8],
    ) -> Result<Message> {
        self.request_cancellable(method, path, headers, body, None)
    }
    /// Optional worker cancellation leaves the session connection available.
    pub fn request_cancellable(
        &mut self,
        method: &str,
        path: &str,
        headers: &[(&str, String)],
        body: &[u8],
        cancellation: Option<&Cancellation>,
    ) -> Result<Message> {
        let deadline = Instant::now() + self.timeout;
        self.request_cancellable_until(method, path, headers, body, cancellation, deadline)
    }
    fn request_cancellable_until(
        &mut self,
        method: &str,
        path: &str,
        headers: &[(&str, String)],
        body: &[u8],
        cancellation: Option<&Cancellation>,
        deadline: Instant,
    ) -> Result<Message> {
        self.begin_request_cancellable_until(method, path, headers, body, cancellation, deadline)?;
        let response = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let response = self
                .read_for(remaining, cancellation)?
                .ok_or(WireError::ReadTimeout)
                .with_context(|| format!("{method} {path}"))?;
            if let Some(method) = response.method() {
                if is_teardown_request(method) {
                    self.pending_teardown = true;
                }
                ensure!(self.unsolicited.len() < 4, "unsolicited request flood");
                self.unsolicited.push_back(response);
                continue;
            }
            if !self.stale_response(&response) {
                break response;
            }
        };
        self.validate_cseq(&response)?;
        ensure!(
            response.status()? == 200,
            "{method} {path}: {}",
            response.first
        );
        Ok(response)
    }
    /// Cancellation stops media immediately, but leaves a short teardown budget.
    pub fn finish_session(&mut self, uri: &str) -> Result<()> {
        if self.poisoned {
            return Err(WireError::Poisoned.into());
        }
        if self.receiver_ended.load(Ordering::Acquire) {
            return Ok(());
        }
        let cancellation = std::mem::take(&mut self.cancel);
        let timeout = std::mem::replace(&mut self.timeout, Duration::from_millis(300));
        let result = self.request("TEARDOWN", uri, &[], &[]).map(|_| ());
        self.cancel = cancellation;
        self.timeout = timeout;
        result
    }
    pub fn plist_request(
        &mut self,
        method: &str,
        path: &str,
        body: &plist::Value,
    ) -> Result<Message> {
        let mut bytes = Vec::new();
        body.to_writer_binary(&mut bytes)?;
        self.request(
            method,
            path,
            &[("Content-Type", "application/x-apple-binary-plist".into())],
            &bytes,
        )
    }
}
impl Drop for Connection {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}

/// Share cancellation and connect deadlines with the type-103 media socket.
pub(crate) fn connect_socket(
    addr: SocketAddr,
    timeout: Duration,
    cancel: &Cancellation,
) -> Result<TcpStream> {
    cancel.check()?;
    let (sender, receiver) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("airplay-connect".into())
        .spawn(move || {
            let _ = sender.send(TcpStream::connect_timeout(&addr, timeout));
        })
        .context("connect helper")?;
    let result = await_connect(&receiver, cancel)?;
    cancel.check()?;
    result.with_context(|| format!("connect {addr}"))
}

fn await_connect<T>(
    receiver: &mpsc::Receiver<std::io::Result<T>>,
    cancel: &Cancellation,
) -> Result<std::io::Result<T>> {
    loop {
        cancel.check()?;
        match receiver.recv_timeout(IO_POLL) {
            Ok(result) => return Ok(result),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                anyhow::bail!("connect worker stopped before reporting")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_cancellation_is_composed_without_cancelling_its_parent() {
        let parent = Cancellation::default();
        let child = parent.child();
        child.cancel();
        assert!(child.is_cancelled());
        assert!(!parent.is_cancelled());
        parent.cancel();
        let grandchild = child.child();
        assert!(grandchild.is_cancelled());
    }

    #[test]
    fn connect_wait_honours_cancellation_and_preserves_completion_errors() {
        let (sender, receiver) = mpsc::sync_channel::<std::io::Result<()>>(1);
        let parent = Cancellation::default();
        let child = parent.child();
        let helper = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            let _ = sender.send(Err(std::io::Error::from(std::io::ErrorKind::TimedOut)));
        });
        let started = Instant::now();
        parent.cancel();
        let error = await_connect(&receiver, &child).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<WireError>(),
            Some(WireError::Cancelled)
        ));
        assert!(started.elapsed() < Duration::from_millis(100));
        helper.join().unwrap();

        let (sender, receiver) = mpsc::sync_channel::<std::io::Result<()>>(1);
        sender
            .send(Err(std::io::Error::from(std::io::ErrorKind::TimedOut)))
            .unwrap();
        let error = await_connect(&receiver, &Cancellation::default())
            .unwrap()
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    }

    #[test]
    fn connection_lock_wait_can_be_cancelled() {
        let mutex = Arc::new(Mutex::new(()));
        let guard = mutex.lock().unwrap();
        let parent = Cancellation::default();
        let child = parent.child();
        let (ready, entered) = mpsc::sync_channel(1);
        let worker_mutex = mutex.clone();
        let worker = thread::spawn(move || {
            ready.send(()).unwrap();
            lock_with_cancel(worker_mutex.as_ref(), &child).map(|_| ())
        });
        entered.recv_timeout(Duration::from_secs(1)).unwrap();
        parent.cancel();
        let error = worker.join().unwrap().unwrap_err();
        assert!(matches!(
            error.downcast_ref::<WireError>(),
            Some(WireError::Cancelled)
        ));
        drop(guard);
        let guard = lock_with_cancel(mutex.as_ref(), &Cancellation::default()).unwrap();
        drop(guard);
    }

    #[test]
    fn connect_timeout_connects_locally_and_honours_pre_cancellation() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let connection =
            Connection::connect_timeout(addr, Duration::from_secs(1), Cancellation::default())
                .unwrap();
        let _peer = listener.accept().unwrap();
        drop(connection);
        let canceled = Cancellation::default();
        canceled.cancel();
        let error = match Connection::connect_timeout(addr, Duration::from_secs(1), canceled) {
            Ok(_) => panic!("cancelled connect must not succeed"),
            Err(error) => error,
        };
        assert!(matches!(
            error.downcast_ref::<WireError>(),
            Some(WireError::Cancelled)
        ));
    }

    #[test]
    fn join_bounded_detaches_only_after_its_budget() {
        let (sender, receiver) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            let _ = receiver.recv();
        });
        assert!(join_bounded(worker, Duration::from_millis(10)).is_none());
        sender.send(()).unwrap();
        let worker = thread::spawn(|| 7);
        assert_eq!(
            join_bounded(worker, Duration::from_millis(100))
                .unwrap()
                .unwrap(),
            7
        );
    }

    fn draining_server() -> (SocketAddr, JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut buffer = [0u8; 4096];
            loop {
                match socket.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        });
        (addr, server)
    }

    #[test]
    fn zero_request_timeout_reports_structured_write_timeout() {
        let (addr, server) = draining_server();
        let mut connection = Connection::connect(addr, Cancellation::default()).unwrap();
        connection.set_timeout(Duration::ZERO).unwrap();
        let error = connection.request("GET", "/info", &[], &[]).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<WireError>(),
            Some(WireError::WriteTimeout)
        ));
        drop(connection);
        server.join().unwrap();
    }

    #[test]
    fn explicit_request_deadline_bounds_write_and_read_together() {
        let (addr, server) = draining_server();
        let mut connection = Connection::connect(addr, Cancellation::default()).unwrap();
        let started = Instant::now();
        let error = connection
            .request_cancellable_until(
                "GET",
                "/info",
                &[],
                &[],
                None,
                Instant::now() + Duration::from_millis(50),
            )
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<WireError>(),
            Some(WireError::ReadTimeout)
        ));
        assert!(started.elapsed() < Duration::from_secs(1));
        drop(connection);
        server.join().unwrap();
    }
}
