//! Real command-process fixtures. Hello never opens receivers or starts capture.
use plist::{Dictionary, Value as PlistValue};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
const EVENT_TIMEOUT: Duration = Duration::from_secs(3);

struct Engine(Child);
impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn hello(id: &str, padding: &str) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(&json!({
        "version":1,
        "id":id,
        "session_id":"synthetic-ipc",
        "command":"hello",
        "params":{"padding":padding},
    }))
    .unwrap();
    bytes.push(b'\n');
    bytes
}

fn spawn_engine() -> (Engine, ChildStdin, Receiver<Value>, JoinHandle<()>) {
    let mut engine = Engine(
        Command::new(env!("CARGO_BIN_EXE_airflash-engine"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let input = engine.0.stdin.take().unwrap();
    let stdout = engine.0.stdout.take().unwrap();
    let (sender, events) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let event: Value = serde_json::from_str(&line.unwrap()).unwrap();
            if sender.send(event).is_err() {
                break;
            }
        }
    });
    (engine, input, events, reader)
}

fn next_event(events: &Receiver<Value>) -> Value {
    events
        .recv_timeout(EVENT_TIMEOUT)
        .expect("engine event before timeout")
}

fn event_with_id(events: &Receiver<Value>, id: &str) -> Value {
    let deadline = Instant::now() + EVENT_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let event = events
            .recv_timeout(remaining)
            .unwrap_or_else(|_| panic!("timed out waiting for event id {id}"));
        if event["id"] == id {
            return event;
        }
    }
}

fn request_bytes(id: &str, session: &str, command: &str, params: Value) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(&json!({
        "version": 1,
        "id": id,
        "session_id": session,
        "command": command,
        "params": params,
    }))
    .unwrap();
    bytes.push(b'\n');
    bytes
}

fn serve_info_device_id(device_id: &str) -> (SocketAddr, JoinHandle<()>) {
    let mut dictionary = Dictionary::new();
    dictionary.insert("deviceID".into(), PlistValue::String(device_id.into()));
    let mut body = Vec::new();
    PlistValue::Dictionary(dictionary)
        .to_writer_binary(&mut body)
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let worker = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut buffer = [0u8; 4096];
        let n = socket.read(&mut buffer).unwrap();
        assert!(n > 0);
        let request = std::str::from_utf8(&buffer[..n]).unwrap();
        assert!(request.starts_with("GET /info"), "{request}");
        write!(
            socket,
            "RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .unwrap();
        socket.write_all(&body).unwrap();
        socket.flush().unwrap();
        let closed = socket.read(&mut buffer);
        assert!(
            matches!(closed, Ok(0)),
            "expected connection close after rejection: {closed:?}"
        );
    });
    (address, worker)
}

fn cseq_of(request: &str) -> &str {
    request
        .lines()
        .find_map(|line| line.strip_prefix("CSeq: "))
        .expect("request CSeq")
}

fn info_response(device_id: &str) -> Vec<u8> {
    let mut dictionary = Dictionary::new();
    dictionary.insert("deviceID".into(), PlistValue::String(device_id.into()));
    let mut body = Vec::new();
    PlistValue::Dictionary(dictionary)
        .to_writer_binary(&mut body)
        .unwrap();
    let mut response = format!(
        "RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    response.extend(body);
    response
}

fn assert_terminal_ipc(event: &Value) {
    assert_eq!(event["version"], 1);
    assert_eq!(event["event"], "error");
    assert_eq!(event["id"], "");
    assert_eq!(event["session_id"], "");
    assert_eq!(event["code"], "command_error");
    assert_eq!(event["channel"], "ipc");
    assert_eq!(event["host"], Value::Null);
    assert_eq!(event["retryable"], false);
    assert!(!event["message"].as_str().unwrap().is_empty());
}

#[test]
fn oversized_and_malformed_hello_reject_with_original_ipc_contract_then_recover() {
    let mut engine = Engine(
        Command::new(env!("CARGO_BIN_EXE_airflash-engine"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut input = engine.0.stdin.take().unwrap();
    let boundary = hello("at-limit", &"a".repeat(65536 - hello("at-limit", "").len()));
    assert_eq!(boundary.len(), 65536); // LF is part of the native byte budget.
    input.write_all(&boundary).unwrap();

    let oversized = hello(
        "too-large",
        &"a".repeat(65537 - hello("too-large", "").len()),
    );
    assert_eq!(oversized.len(), 65537);
    input.write_all(&oversized).unwrap();

    let unicode = hello("utf8-too-large", &"é".repeat(33000));
    assert!(unicode.len() > 65536);
    assert!(std::str::from_utf8(&unicode).unwrap().chars().count() < 65536);
    input.write_all(&unicode).unwrap();

    input.write_all(b"{\n").unwrap();
    writeln!(
        input,
        "{}",
        json!({
            "version":1,"id":"invalid-envelope","session_id":"synthetic-ipc",
            "command":"hello","unexpected":true,
        })
    )
    .unwrap();
    input.write_all(&hello("after-errors", "")).unwrap();
    drop(input);

    let events: Vec<Value> = BufReader::new(engine.0.stdout.take().unwrap())
        .lines()
        .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
        .collect();
    assert!(engine.0.wait().unwrap().success());
    assert_eq!(events.len(), 6);
    for (event, id) in [(&events[0], "at-limit"), (&events[5], "after-errors")] {
        assert_eq!(event["version"], 1);
        assert_eq!(event["event"], "hello");
        assert_eq!(event["id"], id);
        assert_eq!(event["session_id"], "synthetic-ipc");
    }
    for event in &events[1..5] {
        assert_terminal_ipc(event);
    }
    for event in &events[1..3] {
        assert_eq!(event["message"], "IPC command exceeds 64KiB");
    }
    assert!(
        events[4]["message"]
            .as_str()
            .unwrap()
            .contains("unknown field")
    );
}

#[test]
fn pair_rejects_empty_or_oversized_device_id_before_pin_prompt() {
    for device_id in [
        String::new(),
        "a".repeat(airflash_engine::auth::MAX_IDENTITY_BYTES + 1),
    ] {
        let (address, server) = serve_info_device_id(&device_id);
        let (mut engine, mut input, events, reader) = spawn_engine();
        input
            .write_all(&request_bytes(
                "pair-invalid",
                "pair-session",
                "pair",
                json!({
                    "peer": {
                        "host": "127.0.0.1",
                        "port": address.port(),
                        "receiver_id": "synthetic",
                    }
                }),
            ))
            .unwrap();
        input.flush().unwrap();
        let event = next_event(&events);
        assert_eq!(event["event"], "error", "{event}");
        assert_eq!(event["id"], "pair-invalid");
        assert_eq!(event["session_id"], "pair-session");
        assert_eq!(event["code"], "authentication_failed");
        assert_eq!(event["retryable"], false);
        assert!(
            event["message"].as_str().unwrap().contains("identity"),
            "{event}"
        );
        server.join().unwrap();
        drop(input);
        assert!(engine.0.wait().unwrap().success());
        reader.join().unwrap();
    }
}

#[test]
fn pair_accepts_a_maximum_length_device_id_before_the_pin_flow() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let response = info_response(&"a".repeat(airflash_engine::auth::MAX_IDENTITY_BYTES));
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut buffer = [0u8; 4096];
        let n = socket.read(&mut buffer).unwrap();
        assert!(n > 0);
        let request = std::str::from_utf8(&buffer[..n]).unwrap();
        assert!(request.starts_with("GET /info"), "{request}");
        socket.write_all(&response).unwrap();
        socket.flush().unwrap();
        let n = socket.read(&mut buffer).unwrap();
        assert!(
            n > 0,
            "validation must not reject a maximum-length identity"
        );
        let request = std::str::from_utf8(&buffer[..n]).unwrap();
        assert!(request.starts_with("POST /pair-pin-start"), "{request}");
        write!(
            socket,
            "RTSP/1.0 200 OK\r\nCSeq: {}\r\nContent-Length: 0\r\n\r\n",
            cseq_of(request)
        )
        .unwrap();
        socket.flush().unwrap();
        let n = socket.read(&mut buffer).unwrap();
        assert!(n > 0, "pairing must proceed to the SRP exchange");
        let request = std::str::from_utf8(&buffer[..n]).unwrap();
        assert!(request.starts_with("POST /pair-setup"), "{request}");
    });
    let (mut engine, mut input, events, reader) = spawn_engine();
    input
        .write_all(&request_bytes(
            "pair-valid",
            "pair-session",
            "pair",
            json!({
                "peer": {
                    "host": "127.0.0.1",
                    "port": address.port(),
                    "receiver_id": "synthetic",
                }
            }),
        ))
        .unwrap();
    input.flush().unwrap();
    let event = next_event(&events);
    server.join().unwrap();
    assert_eq!(event["event"], "error", "{event}");
    assert_eq!(event["id"], "pair-valid");
    assert_eq!(event["code"], "engine_error", "{event}");
    drop(input);
    assert!(engine.0.wait().unwrap().success());
    reader.join().unwrap();
}

#[test]
fn capability_query_runs_off_the_ipc_loop_and_stop_cancels_it() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (accepted_tx, accepted_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut buffer = [0u8; 4096];
        assert!(socket.read(&mut buffer).unwrap() > 0);
        accepted_tx.send(()).unwrap();
        let _ = release_rx.recv();
        drop(socket);
    });
    let (mut engine, mut input, events, reader) = spawn_engine();
    input
        .write_all(&request_bytes(
            "cap-1",
            "cap-session",
            "get_receiver_capabilities",
            json!({"peers": [{
                "host": "127.0.0.1",
                "port": address.port(),
                "receiver_id": "synthetic",
            }]}),
        ))
        .unwrap();
    input.flush().unwrap();
    accepted_rx
        .recv_timeout(EVENT_TIMEOUT)
        .expect("capability query reached the receiver");
    input
        .write_all(&request_bytes(
            "hello-during",
            "cap-session",
            "hello",
            json!({}),
        ))
        .unwrap();
    input.flush().unwrap();
    let hello = next_event(&events);
    assert_eq!(hello["id"], "hello-during", "{hello}");
    assert_eq!(hello["event"], "hello", "{hello}");
    input
        .write_all(&request_bytes("stop-1", "cap-session", "stop", json!({})))
        .unwrap();
    input.flush().unwrap();
    let capability = event_with_id(&events, "cap-1");
    assert_eq!(capability["event"], "error", "{capability}");
    assert_eq!(capability["session_id"], "cap-session");
    assert_eq!(capability["code"], "cancelled", "{capability}");
    assert_eq!(capability["retryable"], false);
    let stopped = event_with_id(&events, "stop-1");
    assert_eq!(stopped["event"], "stopped");
    input
        .write_all(&request_bytes(
            "after-stop",
            "cap-session",
            "hello",
            json!({}),
        ))
        .unwrap();
    input.flush().unwrap();
    let hello = next_event(&events);
    assert_eq!(hello["id"], "after-stop", "{hello}");
    assert_eq!(hello["event"], "hello", "{hello}");
    release_tx.send(()).unwrap();
    drop(input);
    assert!(engine.0.wait().unwrap().success());
    reader.join().unwrap();
    server.join().unwrap();
}
