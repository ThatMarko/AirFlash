//! Bounded, nonblocking type-103 TCP framing. Partial writes retain exact bytes.
use std::{
    collections::VecDeque,
    io::Write,
    net::{SocketAddr, TcpStream},
    time::{Duration, Instant},
};
const MAX_PENDING: usize = 256;
#[derive(Debug)]
pub enum Error {
    QueueFull,
    FrameTooLarge,
    DeadlineMissed,
    PeerClosed,
    Io(std::io::Error),
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::QueueFull => f.write_str("buffered media queue full"),
            Self::FrameTooLarge => {
                f.write_str("buffered frame exceeds the 16-bit length prefix")
            }
            Self::DeadlineMissed => {
                f.write_str("buffered frame missed its presentation deadline")
            }
            Self::PeerClosed => f.write_str("buffered peer closed connection"),
            Self::Io(error) => write!(f, "buffered transport error: {error}"),
        }
    }
}
impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}
impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}
struct Pending {
    bytes: Vec<u8>,
    offset: usize,
    deadline: Instant,
}
pub struct Sender {
    socket: TcpStream,
    pending: VecDeque<Pending>,
}
impl Sender {
    pub fn connect(address: SocketAddr) -> anyhow::Result<Self> {
        let socket = TcpStream::connect_timeout(&address, Duration::from_secs(3))?;
        Self::from_stream(socket)
    }
    pub fn from_stream(socket: TcpStream) -> anyhow::Result<Self> {
        socket.set_nodelay(true)?;
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            pending: VecDeque::new(),
        })
    }
    pub fn queued(&self) -> usize {
        self.pending.len()
    }
    pub fn enqueue(
        &mut self,
        packet: Vec<u8>,
        deadline: Instant,
    ) -> std::result::Result<(), Error> {
        if self.pending.len() >= MAX_PENDING {
            return Err(Error::QueueFull);
        }
        let length = packet
            .len()
            .checked_add(2)
            .and_then(|length| u16::try_from(length).ok())
            .ok_or(Error::FrameTooLarge)?;
        let mut bytes = length.to_be_bytes().to_vec();
        bytes.extend(packet);
        self.pending.push_back(Pending {
            bytes,
            offset: 0,
            deadline,
        });
        Ok(())
    }
    pub fn service(&mut self, now: Instant) -> std::result::Result<(), Error> {
        service_pending(&mut self.pending, &mut self.socket, now)
    }
}
fn service_pending(
    pending: &mut VecDeque<Pending>,
    socket: &mut impl Write,
    now: Instant,
) -> std::result::Result<(), Error> {
    let until = Instant::now() + Duration::from_millis(1);
    let mut budget = 65536;
    while let Some(frame) = pending.front_mut() {
        if now >= frame.deadline {
            return Err(Error::DeadlineMissed);
        }
        if budget == 0 || Instant::now() >= until {
            break;
        }
        let tail = &frame.bytes[frame.offset..];
        match socket.write(&tail[..tail.len().min(budget)]) {
            Ok(0) => return Err(Error::PeerClosed),
            Ok(n) => {
                frame.offset += n;
                budget -= n;
                if frame.offset == frame.bytes.len() {
                    pending.pop_front();
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) =>
            {
                break;
            }
            Err(e) => return Err(Error::Io(e)),
        }
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Read, net::TcpListener};
    #[test]
    fn short_writes_and_repeated_backpressure_preserve_every_byte() {
        struct Throttled {
            bytes: Vec<u8>,
            blocked: bool,
        }
        impl Write for Throttled {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                if self.blocked {
                    self.blocked = false;
                    return Err(std::io::ErrorKind::WouldBlock.into());
                }
                self.blocked = true;
                let n = b.len().min(3);
                self.bytes.extend_from_slice(&b[..n]);
                Ok(n)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let now = Instant::now();
        let bytes = (0..200u8).collect::<Vec<_>>();
        let mut pending = VecDeque::from([Pending {
            bytes: bytes.clone(),
            offset: 0,
            deadline: now + Duration::from_secs(1),
        }]);
        let mut writer = Throttled {
            bytes: Vec::new(),
            blocked: false,
        };
        while !pending.is_empty() {
            service_pending(&mut pending, &mut writer, now).unwrap();
        }
        assert_eq!(writer.bytes, bytes);
    }
    #[test]
    fn frames_remain_ordered_and_length_counts_itself() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut sender = Sender::connect(listener.local_addr().unwrap()).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        for value in [7, 8] {
            sender
                .enqueue(vec![value; 100], Instant::now() + Duration::from_secs(1))
                .unwrap();
        }
        while sender.queued() > 0 {
            sender.service(Instant::now()).unwrap();
        }
        let mut data = [0; 204];
        peer.read_exact(&mut data).unwrap();
        assert_eq!(&data[..2], &102u16.to_be_bytes());
        assert_eq!(&data[2..102], &[7; 100]);
        assert_eq!(&data[102..104], &102u16.to_be_bytes());
        assert_eq!(&data[104..], &[8; 100]);
    }
    #[test]
    fn backpressure_is_bounded_and_expired_live_frames_are_not_written() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut sender = Sender::connect(listener.local_addr().unwrap()).unwrap();
        let (_peer, _) = listener.accept().unwrap();
        for _ in 0..MAX_PENDING {
            sender
                .enqueue(vec![1; 1400], Instant::now() + Duration::from_secs(10))
                .unwrap();
        }
        assert!(matches!(
            sender.enqueue(vec![1], Instant::now()),
            Err(Error::QueueFull)
        ));
        assert!(matches!(
            sender.service(Instant::now() + Duration::from_secs(11)),
            Err(Error::DeadlineMissed)
        ));
        assert_eq!(sender.queued(), MAX_PENDING);
    }

    #[test]
    fn typed_errors_distinguish_queue_full_deadline_peer_close_and_io() {
        struct Closed;
        impl Write for Closed {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Ok(0)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        struct Failing;
        impl Write for Failing {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "denied",
                ))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let now = Instant::now();
        let frame = || {
            VecDeque::from([Pending {
                bytes: vec![1, 2, 3],
                offset: 0,
                deadline: now + Duration::from_secs(1),
            }])
        };
        let mut pending = frame();
        assert!(matches!(
            service_pending(&mut pending, &mut Closed, now),
            Err(Error::PeerClosed)
        ));
        let mut pending = frame();
        assert!(matches!(
            service_pending(&mut pending, &mut Failing, now),
            Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::PermissionDenied
        ));
        let mut pending = VecDeque::from([Pending {
            bytes: vec![1, 2, 3],
            offset: 0,
            deadline: now,
        }]);
        assert!(matches!(
            service_pending(&mut pending, &mut Closed, now),
            Err(Error::DeadlineMissed)
        ));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut sender = Sender::connect(listener.local_addr().unwrap()).unwrap();
        assert!(matches!(
            sender.enqueue(vec![0; u16::MAX as usize], now + Duration::from_secs(1)),
            Err(Error::FrameTooLarge)
        ));
        for _ in 0..MAX_PENDING {
            sender
                .enqueue(vec![1; 1400], now + Duration::from_secs(10))
                .unwrap();
        }
        assert!(matches!(
            sender.enqueue(vec![1], now + Duration::from_secs(10)),
            Err(Error::QueueFull)
        ));
    }
}
