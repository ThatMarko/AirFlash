//! Read-only /info queries and the same profile negotiation used by playback.
use crate::{
    profile::{Codec, CompatFingerprint, Profile, Timing, TimingPlan, Transport},
    rtsp::{CONNECT_TIMEOUT, Cancellation, Connection, WireError},
    session::Peer,
    transport::Fault,
};
use anyhow::Result;
use serde::Serialize;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Serialize)]
pub struct ProfileChoice {
    pub codec: &'static str,
    pub transport: &'static str,
    pub timing: &'static str,
    pub sample_rate: u32,
    pub selected_codec: &'static str,
    pub selected_transport: &'static str,
    pub selected_timing: &'static str,
}
#[derive(Serialize)]
pub struct Capabilities {
    pub receiver_id: String,
    pub host: std::net::IpAddr,
    pub port: u16,
    pub known: bool,
    pub profiles: Vec<ProfileChoice>,
}
/// Enumerate the codec/transport/timing combinations this receiver accepts.
///
/// The fingerprint comes from the same `/info` parse playback uses, and the
/// timing answer comes from the same shared `select_timing` decision the session
/// runtime uses. Solo choices use the full model/firmware evidence; group queries
/// enumerate every member under the shared group timing plan.
pub fn choices(fingerprint: &CompatFingerprint, evidence: &Profile) -> Vec<ProfileChoice> {
    choices_planned(fingerprint, evidence, None)
}
fn choices_planned(
    fingerprint: &CompatFingerprint,
    evidence: &Profile,
    group: Option<TimingPlan>,
) -> Vec<ProfileChoice> {
    let mut result = Vec::new();
    for rate in [44100, 48000] {
        for (codec_name, codec) in [
            ("auto", Codec::Auto),
            ("pcm", Codec::Pcm),
            ("alac", Codec::Alac),
        ] {
            let plan = group.unwrap_or_else(|| TimingPlan::single(fingerprint, codec));
            for (transport_name, transport) in [
                ("auto", Transport::Auto),
                ("realtime", Transport::Realtime),
                ("buffered", Transport::Buffered),
            ] {
                for (timing_name, timing) in [
                    ("auto", Timing::Auto),
                    ("ptp", Timing::Ptp),
                    ("ntp", Timing::Ntp),
                    ("follow", Timing::Ptp),
                ] {
                    if timing_name == "follow" && !evidence.follow_receiver_clock {
                        continue;
                    }
                    let profile = Profile {
                        codec,
                        transport,
                        timing,
                        // Explicit sender PTP/NTP override automatic following,
                        // matching the profile sent by SessionController.
                        follow_receiver_clock: timing_name == "follow"
                            || timing_name == "auto" && evidence.follow_receiver_clock,
                        ..evidence.clone()
                    };
                    if let Ok(compat) = fingerprint.negotiate_planned(plan, &profile, rate, false) {
                        result.push(ProfileChoice {
                            codec: codec_name,
                            transport: transport_name,
                            timing: timing_name,
                            sample_rate: rate,
                            selected_codec: compat.codec_name(),
                            selected_transport: if compat.uses_buffered_stream() {
                                "buffered"
                            } else {
                                "realtime"
                            },
                            selected_timing: compat.timing_label(),
                        });
                    }
                }
            }
        }
    }
    result
}
pub const CAPABILITY_QUERY_TIMEOUT: Duration = Duration::from_secs(10);
pub const CAPABILITY_REQUEST_TIMEOUT: Duration = Duration::from_secs(4);

pub fn query(peer: &Peer, cancellation: Cancellation) -> Result<Capabilities> {
    Ok(query_group(std::slice::from_ref(peer), cancellation)?.remove(0))
}
pub fn query_group(peers: &[Peer], cancellation: Cancellation) -> Result<Vec<Capabilities>> {
    query_group_until(
        peers,
        cancellation,
        Instant::now() + CAPABILITY_QUERY_TIMEOUT,
    )
}
fn query_group_until(
    peers: &[Peer],
    cancellation: Cancellation,
    deadline: Instant,
) -> Result<Vec<Capabilities>> {
    let mut fingerprints = Vec::new();
    for peer in peers {
        if cancellation.is_cancelled() {
            return Err(capability_cancelled().into());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(capability_timeout(peer.host).into());
        }
        let mut connection = Connection::connect_timeout(
            std::net::SocketAddr::new(peer.host, peer.port),
            remaining.min(CONNECT_TIMEOUT),
            cancellation.clone(),
        )
        .map_err(|error| map_capability_error(peer.host, error))?;
        if cancellation.is_cancelled() {
            return Err(capability_cancelled().into());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(capability_timeout(peer.host).into());
        }
        connection.set_timeout(remaining.min(CAPABILITY_REQUEST_TIMEOUT))?;
        let info = connection
            .request_cancellable("GET", "/info", &[], &[], Some(&cancellation))
            .map_err(|error| map_capability_error(peer.host, error))?
            .plist()
            .map_err(|error| map_capability_error(peer.host, error))?;
        if cancellation.is_cancelled() {
            return Err(capability_cancelled().into());
        }
        if Instant::now() >= deadline {
            return Err(capability_timeout(peer.host).into());
        }
        fingerprints.push(CompatFingerprint::from_info(
            &info,
            &peer.profile,
            &peer.codecs,
        ));
    }
    if cancellation.is_cancelled() {
        return Err(capability_cancelled().into());
    }
    let evidence: Vec<_> = fingerprints
        .iter()
        .map(CompatFingerprint::timing_evidence)
        .collect();
    let plan = TimingPlan::select(&evidence, Codec::Auto).map_err(|error| {
        Fault::new(
            "",
            "setup",
            crate::profile::MixedTimingGroup::CODE,
            false,
            error,
        )
    })?;
    Ok(peers
        .iter()
        .zip(&fingerprints)
        .map(|(peer, fingerprint)| Capabilities {
            receiver_id: peer.receiver_id.clone(),
            host: peer.host,
            port: peer.port,
            known: fingerprint.advertises_audio(),
            profiles: choices_planned(fingerprint, &peer.profile, Some(plan)),
        })
        .collect())
}

fn capability_cancelled() -> Fault {
    Fault::new(
        "",
        "setup",
        "cancelled",
        false,
        "receiver capability query cancelled",
    )
}

fn capability_timeout(host: impl ToString) -> Fault {
    Fault::new(
        host,
        "setup",
        "read_timeout",
        true,
        "receiver capability query timed out",
    )
}

fn map_capability_error(host: std::net::IpAddr, error: anyhow::Error) -> anyhow::Error {
    if let Some(wire) = error.downcast_ref::<WireError>() {
        match wire {
            WireError::Cancelled => return capability_cancelled().into(),
            WireError::ReadTimeout | WireError::WriteTimeout => {
                return capability_timeout(host).into();
            }
            _ => {}
        }
    }
    if error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|io| io.kind() == std::io::ErrorKind::TimedOut)
    {
        return capability_timeout(host).into();
    }
    error
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::Formats;

    fn info_peer(model: &str, version: Option<&str>) -> (Peer, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let mut info = plist::Dictionary::new();
        info.insert("model".into(), plist::Value::String(model.into()));
        info.insert(
            "features".into(),
            plist::Value::Integer(crate::profile::AIRPLAY2_BIT.into()),
        );
        if let Some(version) = version {
            info.insert("sourceVersion".into(), plist::Value::String(version.into()));
        }
        let mut formats = plist::Dictionary::new();
        formats.insert(
            "audioStream".into(),
            plist::Value::Integer(
                (crate::rtp::audio_format(true, 44100) | crate::rtp::audio_format(false, 44100))
                    .into(),
            ),
        );
        info.insert("supportedFormats".into(), plist::Value::Dictionary(formats));
        let mut body = Vec::new();
        plist::Value::Dictionary(info)
            .to_writer_binary(&mut body)
            .unwrap();
        let worker = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(3)))
                .unwrap();
            let mut request = [0; 4096];
            assert!(socket.read(&mut request).unwrap() > 0);
            write!(
                socket,
                "RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .unwrap();
            socket.write_all(&body).unwrap();
        });
        (
            Peer {
                group_id: None,
                receiver_id: model.into(),
                host: address.ip(),
                port: address.port(),
                codecs: vec![],
                profile: Profile {
                    codec: Codec::Auto,
                    timing: Timing::Auto,
                    transport: Transport::Auto,
                    ..Default::default()
                },
                volume: None,
            },
            worker,
        )
    }
    fn capability_peer(address: std::net::SocketAddr) -> Peer {
        Peer {
            group_id: None,
            receiver_id: "synthetic".into(),
            host: address.ip(),
            port: address.port(),
            codecs: vec![],
            profile: Profile::default(),
            volume: None,
        }
    }

    #[test]
    fn deadline_bounds_a_silent_receiver_and_maps_to_read_timeout() {
        use std::io::Read;
        use std::sync::mpsc;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let probe_listener = listener.try_clone().unwrap();
        let (accepted_tx, accepted_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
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
        let started = Instant::now();
        let error = match query_group_until(
            &[capability_peer(address)],
            Cancellation::default(),
            Instant::now() + Duration::from_millis(100),
        ) {
            Ok(_) => panic!("a silent receiver must time out"),
            Err(error) => error,
        };
        let fault = error.downcast_ref::<Fault>().unwrap();
        assert_eq!(fault.channel, "setup");
        assert_eq!(fault.code, "read_timeout");
        assert!(fault.retryable);
        assert_eq!(fault.message, "receiver capability query timed out");
        assert!(started.elapsed() < Duration::from_secs(2));
        accepted_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("the query reached the receiver");
        probe_listener.set_nonblocking(true).unwrap();
        assert!(
            probe_listener.accept().is_err(),
            "a timed out query must not open another connection"
        );
        release_tx.send(()).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn cancelled_capability_query_fails_before_connecting() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let cancel = Cancellation::default();
        cancel.cancel();
        let error = match query_group_until(
            &[capability_peer(address)],
            cancel,
            Instant::now() + Duration::from_secs(5),
        ) {
            Ok(_) => panic!("a cancelled query must fail"),
            Err(error) => error,
        };
        let fault = error.downcast_ref::<Fault>().unwrap();
        assert_eq!(fault.channel, "setup");
        assert_eq!(fault.code, "cancelled");
        assert!(!fault.retryable);
        assert_eq!(fault.message, "receiver capability query cancelled");
        listener.set_nonblocking(true).unwrap();
        assert!(
            listener.accept().is_err(),
            "a cancelled query must not connect"
        );
    }

    #[test]
    fn cancellation_after_accept_aborts_the_wait_and_closes_the_connection() {
        use std::io::Read;
        use std::sync::mpsc;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (accepted_tx, accepted_rx) = mpsc::sync_channel(1);
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut buffer = [0u8; 4096];
            assert!(socket.read(&mut buffer).unwrap() > 0);
            accepted_tx.send(()).unwrap();
            loop {
                match socket.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(error) => panic!("client did not close cancelled connection: {error}"),
                }
            }
        });
        let cancel = Cancellation::default();
        let worker_cancel = cancel.clone();
        let peer = capability_peer(address);
        let query = std::thread::spawn(move || {
            query_group_until(
                &[peer],
                worker_cancel,
                Instant::now() + Duration::from_secs(5),
            )
        });
        accepted_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("the query reached the receiver");
        cancel.cancel();
        let error = match query.join() {
            Ok(Err(error)) => error,
            Ok(Ok(_)) => panic!("a cancelled query must fail"),
            Err(_) => panic!("capability query worker panicked"),
        };
        let fault = error.downcast_ref::<Fault>().unwrap();
        assert_eq!(fault.code, "cancelled");
        assert!(!fault.retryable);
        server.join().unwrap();
    }

    #[test]
    fn queries_keep_full_model_firmware_and_group_evidence() {
        let (tv, server) = info_peer("AppleTV6,2", Some("366.0"));
        let solo = query(&tv, Cancellation::default()).unwrap();
        server.join().unwrap();
        assert!(
            solo.profiles
                .iter()
                .any(|p| p.codec == "auto" && p.timing == "auto" && p.selected_timing == "ntp")
        );
        assert!(!solo.profiles.iter().any(|p| p.timing == "ptp"));
        let (pod, pod_server) = info_peer("AudioAccessory5,1", Some("366.0"));
        let (tv, tv_server) = info_peer("AppleTV6,2", Some("366.0"));
        let group = query_group(&[pod, tv], Cancellation::default()).unwrap();
        for member in group {
            assert!(
                member
                    .profiles
                    .iter()
                    .any(|p| p.codec == "auto" && p.timing == "auto" && p.selected_timing == "ptp")
            );
            assert!(member.profiles.iter().any(|p| p.timing == "ptp"));
        }
        pod_server.join().unwrap();
        tv_server.join().unwrap();
        let (known, a) = info_peer("AudioAccessory5,1", Some("366.0"));
        let (unknown, b) = info_peer("AudioAccessory6,1", None);
        assert_eq!(
            query_group(&[known, unknown], Cancellation::default())
                .unwrap()
                .len(),
            2
        );
        a.join().unwrap();
        b.join().unwrap();
    }

    /// Capability prediction works from the parsed formats plus the peer's own
    /// evidence, exactly like `query` does.
    fn fingerprint(formats: Formats, evidence: &Profile) -> CompatFingerprint {
        CompatFingerprint::from_formats(formats, evidence, &[])
    }

    #[test]
    fn capability_query_only_reads_info_and_closes_without_pairing_or_setup() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            let mut buffer = [0; 4096];
            let received = socket.read(&mut buffer).unwrap();
            assert!(
                std::str::from_utf8(&buffer[..received])
                    .unwrap()
                    .starts_with("GET /info RTSP/1.0")
            );
            let mut dictionary = plist::Dictionary::new();
            let mut formats = plist::Dictionary::new();
            formats.insert(
                "audioStream".into(),
                plist::Value::Integer(crate::rtp::audio_format(false, 44100).into()),
            );
            dictionary.insert("supportedFormats".into(), plist::Value::Dictionary(formats));
            let mut body = Vec::new();
            plist::Value::Dictionary(dictionary)
                .to_writer_binary(&mut body)
                .unwrap();
            write!(
                socket,
                "RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .unwrap();
            socket.write_all(&body).unwrap();
            assert_eq!(socket.read(&mut buffer).unwrap(), 0);
        });
        let peer = Peer {
            group_id: None,
            receiver_id: "a".into(),
            host: address.ip(),
            port: address.port(),
            codecs: vec![],
            profile: Profile::default(),
            volume: None,
        };
        let capabilities = query(&peer, Cancellation::default()).unwrap();
        assert!(capabilities.known);
        assert_eq!(capabilities.receiver_id, "a");
        server.join().unwrap();
    }
    #[test]
    fn advertised_combinations_and_predictions_match_playback() {
        let formats = Formats {
            realtime: Some(crate::rtp::audio_format(false, 44100)),
            buffered: Some(crate::rtp::audio_format(true, 48000)),
            features: Some(1 << 41),
        };
        let evidence = Profile {
            follow_receiver_clock: true,
            ..Profile::default()
        };
        let items = choices(&fingerprint(formats, &evidence), &evidence);
        assert!(items.iter().any(|p| p.sample_rate == 48000
            && p.codec == "auto"
            && p.transport == "auto"
            && p.selected_transport == "buffered"
            && p.selected_timing == "follow"));
        assert!(
            !items
                .iter()
                .any(|p| p.transport == "buffered" && (p.codec == "pcm" || p.timing == "ntp"))
        );
        assert!(
            !items
                .iter()
                .any(|p| p.sample_rate == 48000 && p.transport == "realtime")
        );
        assert!(
            !items
                .iter()
                .any(|p| p.sample_rate == 44100 && p.codec == "alac")
        );
    }
    #[test]
    fn follow_requires_receiver_evidence_and_ptp_requires_advertised_support() {
        let formats = Formats {
            realtime: Some(crate::rtp::audio_format(false, 44100)),
            features: Some(0),
            ..Formats::default()
        };
        let items = choices(
            &fingerprint(formats, &Profile::default()),
            &Profile::default(),
        );
        assert!(
            items
                .iter()
                .any(|p| p.timing == "auto" && p.selected_timing == "ntp")
        );
        assert!(
            !items
                .iter()
                .any(|p| p.timing == "ptp" || p.timing == "follow")
        );
    }

    #[test]
    fn follow_evidence_does_not_enable_sender_ptp_or_hide_explicit_ntp() {
        let formats = Formats {
            realtime: Some(crate::rtp::audio_format(false, 44100)),
            features: Some(0),
            ..Formats::default()
        };
        let evidence = Profile {
            follow_receiver_clock: true,
            ..Profile::default()
        };
        let items = choices(&fingerprint(formats, &evidence), &evidence);
        assert!(
            items
                .iter()
                .any(|p| p.timing == "auto" && p.selected_timing == "follow")
        );
        assert!(
            items
                .iter()
                .any(|p| p.timing == "follow" && p.selected_timing == "follow")
        );
        assert!(
            !items.iter().any(|p| p.timing == "ptp"),
            "explicit sender PTP must still require advertised support"
        );
        assert!(
            items
                .iter()
                .any(|p| p.timing == "ntp" && p.selected_timing == "ntp"),
            "explicit NTP disables following, just as it does during playback"
        );
    }

    /// The converse of the test below: playback, which the desktop always starts
    /// with a top-level `timing: "ptp"`, accepts nothing the prediction did not
    /// offer. An explicit PTP on AirPlay 1 evidence used to slip through.
    #[test]
    fn playback_accepts_exactly_the_offered_profiles() {
        for features in [None, Some(0), Some(1 << 41)] {
            for evidence_features in [None, Some(0), Some(1 << 41)] {
                for follow_receiver_clock in [false, true] {
                    let formats = Formats {
                        realtime: Some(crate::rtp::audio_format(false, 44100)),
                        buffered: Some(crate::rtp::audio_format(true, 48000)),
                        features,
                    };
                    let evidence = Profile {
                        features: evidence_features,
                        follow_receiver_clock,
                        ..Profile::default()
                    };
                    let items = choices(&fingerprint(formats, &evidence), &evidence);
                    for rate in [44100, 48000] {
                        for (codec_name, codec) in [
                            ("auto", Codec::Auto),
                            ("pcm", Codec::Pcm),
                            ("alac", Codec::Alac),
                        ] {
                            for (transport_name, transport) in [
                                ("auto", Transport::Auto),
                                ("realtime", Transport::Realtime),
                                ("buffered", Transport::Buffered),
                            ] {
                                for (timing_name, timing) in [
                                    ("auto", Timing::Auto),
                                    ("ptp", Timing::Ptp),
                                    ("ntp", Timing::Ntp),
                                    ("follow", Timing::Ptp),
                                ] {
                                    if timing_name == "follow" && !follow_receiver_clock {
                                        continue;
                                    }
                                    let profile = Profile {
                                        codec,
                                        transport,
                                        timing,
                                        follow_receiver_clock: timing_name == "follow"
                                            || timing_name == "auto" && follow_receiver_clock,
                                        ..evidence.clone()
                                    };
                                    // What `Member::connect` passes for this peer.
                                    let inherited = profile.inherits_ptp("ptp");
                                    let accepted = fingerprint(formats, &evidence)
                                        .negotiate(&profile, rate, inherited)
                                        .is_ok();
                                    let offered = items.iter().any(|item| {
                                        item.codec == codec_name
                                            && item.transport == transport_name
                                            && item.timing == timing_name
                                            && item.sample_rate == rate
                                    });
                                    assert_eq!(
                                        accepted, offered,
                                        "{codec_name}/{transport_name}/{timing_name}@{rate}; features={features:?}, evidence={evidence:?}"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    #[test]
    fn clock_capability_predictions_match_playback_roles_and_feature_sources() {
        for features in [None, Some(0), Some(1 << 41)] {
            for evidence_features in [None, Some(0), Some(1 << 41)] {
                for follow_receiver_clock in [false, true] {
                    let formats = Formats {
                        realtime: Some(crate::rtp::audio_format(false, 44100)),
                        buffered: Some(crate::rtp::audio_format(true, 48000)),
                        features,
                    };
                    let evidence = Profile {
                        features: evidence_features,
                        follow_receiver_clock,
                        ..Profile::default()
                    };
                    let items = choices(&fingerprint(formats, &evidence), &evidence);
                    assert!(!items.is_empty());
                    for item in items {
                        // Reconstruct the wire profile used by SessionController:
                        // explicit sender PTP/NTP turn off automatic following.
                        let profile = Profile {
                            codec: match item.codec {
                                "auto" => Codec::Auto,
                                "pcm" => Codec::Pcm,
                                "alac" => Codec::Alac,
                                _ => unreachable!(),
                            },
                            transport: match item.transport {
                                "auto" => Transport::Auto,
                                "realtime" => Transport::Realtime,
                                "buffered" => Transport::Buffered,
                                _ => unreachable!(),
                            },
                            timing: match item.timing {
                                "auto" => Timing::Auto,
                                "ptp" | "follow" => Timing::Ptp,
                                "ntp" => Timing::Ntp,
                                _ => unreachable!(),
                            },
                            follow_receiver_clock: item.timing == "follow"
                                || item.timing == "auto" && follow_receiver_clock,
                            ..evidence.clone()
                        };
                        let selected = fingerprint(formats, &evidence)
                            .negotiate(&profile, item.sample_rate, true)
                            .unwrap_or_else(|error| {
                                panic!(
                                    "offered {item:?} failed playback: {error}; features={features:?}, evidence={evidence:?}"
                                )
                            });
                        assert_eq!(item.selected_codec, selected.codec_name());
                        assert_eq!(
                            item.selected_transport,
                            if selected.uses_buffered_stream() {
                                "buffered"
                            } else {
                                "realtime"
                            }
                        );
                        assert_eq!(item.selected_timing, selected.timing_label());
                    }
                }
            }
        }
    }

    #[test]
    fn capability_error_mapping_classifies_write_timeout_as_structured_timeout() {
        let host: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        let mapped = map_capability_error(host, WireError::WriteTimeout.into());
        let fault = mapped.downcast_ref::<Fault>().unwrap();
        assert_eq!(fault.host, "127.0.0.1");
        assert_eq!(fault.channel, "setup");
        assert_eq!(fault.code, "read_timeout");
        assert!(fault.retryable);
        assert_eq!(fault.message, "receiver capability query timed out");
    }

    #[test]
    fn zero_and_tiny_query_deadlines_return_structured_timeouts() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        for window in [Duration::ZERO, Duration::from_millis(1)] {
            let started = Instant::now();
            let error = match query_group_until(
                &[capability_peer(address)],
                Cancellation::default(),
                Instant::now() + window,
            ) {
                Ok(_) => panic!("deadline {window:?} must time out"),
                Err(error) => error,
            };
            let fault = error.downcast_ref::<Fault>().unwrap();
            assert_eq!(fault.host, address.ip().to_string());
            assert_eq!(fault.channel, "setup");
            assert_eq!(fault.code, "read_timeout");
            assert!(fault.retryable);
            assert_eq!(fault.message, "receiver capability query timed out");
            assert!(started.elapsed() < Duration::from_secs(2));
        }
        drop(listener);
    }
}
