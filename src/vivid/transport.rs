//! Accepted-side Vivid 1.5 framing for the private presenter endpoint.

use std::io::{self, IoSlice, Read, Write};
#[cfg(windows)]
use std::net::TcpStream as LocalStream;
#[cfg(unix)]
use std::os::unix::net::UnixStream as LocalStream;
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
#[cfg(windows)]
use windows_sys::Win32::Networking::WinSock::{POLLRDNORM, POLLWRNORM};

use vivid_protocol::wire::{
    ConnectionKind, HEADER_SIZE, PREFACE_SIZE, Preface, PrefaceClassification, RECORD_KNOWN_FLAGS,
    Record, RecordHeader,
};
use vivid_protocol::{CONTROL_MAX_RECORD_BODY, HARD_MAX_RECORD_BODY};

/// How long an accepted connection has to get from its preface to an authenticated session.
///
/// Every connection holds a slot and an OS thread from the moment it is accepted, so the phase
/// before the peer has proved anything is deadlined. Ten seconds is orders of magnitude above any
/// real `HELLO`, `CHANNEL_OPEN` or `LANE_OPEN` round trip — a producer that is merely slow cannot
/// reach it, and one that says nothing at all no longer holds its slot forever. The deadline is
/// lifted by [`Reader::finish_handshake`] once the peer is authenticated, so a live session is
/// never timed out for being idle.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Windows does not reliably wake blocking socket I/O on shutdown. Readiness polling bounds
/// cancellation while nonblocking reads and writes preserve partial-record progress.
#[cfg(windows)]
const WINDOWS_IO_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// How much of a record body is made room for at a time.
///
/// Small enough that a declared length nobody intends to send costs almost nothing, large enough
/// that a real 16 MiB key frame is a handful of amortized growths rather than a per-byte concern.
const BODY_READ_CHUNK: usize = 64 * 1024;

pub struct Reader {
    stream: Arc<LocalStream>,
    #[cfg(windows)]
    cancelled: Arc<AtomicBool>,
    negotiated_maximum: u32,
    maximum: u32,
    sequence: u64,
    first_record: bool,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    terminal_input_route: bool,
    handshake_deadline: Option<Instant>,
    record_idle_timeout: Option<Duration>,
}

impl Reader {
    pub fn new(mut stream: LocalStream) -> io::Result<(Self, Preface, [u8; PREFACE_SIZE])> {
        let handshake_deadline = Instant::now() + HANDSHAKE_TIMEOUT;
        #[cfg(unix)]
        stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        #[cfg(windows)]
        stream.set_read_timeout(Some(WINDOWS_IO_POLL_INTERVAL))?;
        #[cfg(windows)]
        let cancelled = Arc::new(AtomicBool::new(false));
        let mut bytes = [0_u8; PREFACE_SIZE];
        #[cfg(unix)]
        stream.read_exact(&mut bytes)?;
        #[cfg(windows)]
        read_exact_interruptibly(
            &stream,
            cancelled.as_ref(),
            Some(handshake_deadline),
            &mut bytes,
        )?;
        let preface = match Preface::classify(bytes)? {
            PrefaceClassification::Accepted(preface) => preface,
            PrefaceClassification::UnsupportedVersion(_) => {
                stream.write_all(&vivid_protocol::wire::unsupported_version_record())?;
                stream.flush()?;
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "unsupported Vivid protocol version",
                ));
            },
        };
        let maximum = preface.initiator_tx_body_limit.min(HARD_MAX_RECORD_BODY);
        #[cfg(windows)]
        stream.set_nonblocking(true)?;
        Ok((
            Self {
                stream: Arc::new(stream),
                #[cfg(windows)]
                cancelled,
                negotiated_maximum: maximum,
                maximum: if preface.kind == ConnectionKind::Control {
                    maximum.min(CONTROL_MAX_RECORD_BODY)
                } else {
                    maximum
                },
                sequence: 0,
                first_record: true,
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                terminal_input_route: false,
                handshake_deadline: Some(handshake_deadline),
                record_idle_timeout: None,
            },
            preface,
            bytes,
        ))
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn set_terminal_input_route(&mut self, enabled: bool) {
        self.terminal_input_route = enabled;
    }

    /// Lift the handshake deadline once this connection's peer has been authenticated.
    ///
    /// An established session may legitimately stay silent for hours, so the deadline covers only
    /// the records before `HELLO`/`CHANNEL_OPEN`/`LANE_OPEN` has been accepted. On Windows the
    /// readiness polling stays in place so [`ReadShutdown`] can stop a parked reader.
    pub fn finish_handshake(&mut self) -> io::Result<()> {
        self.handshake_deadline = None;
        #[cfg(unix)]
        self.stream.set_read_timeout(None)?;
        Ok(())
    }

    pub fn set_write_timeout(&self, timeout: Duration) -> io::Result<()> {
        self.stream.set_write_timeout(Some(timeout))
    }

    /// Bound inactivity on a dedicated transfer connection after authentication.
    ///
    /// The deadline is refreshed only after a complete record is received, so byte-dribbling does
    /// not keep a half-record alive. The write timeout applies to every clone of the same socket
    /// and prevents a credited sender from blocking forever when the receiver stops reading.
    pub fn set_record_idle_timeout(&mut self, timeout: Duration) -> io::Result<()> {
        if timeout.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "record idle timeout must be nonzero",
            ));
        }
        self.record_idle_timeout = Some(timeout);
        self.handshake_deadline = Instant::now().checked_add(timeout);
        #[cfg(unix)]
        self.stream.set_read_timeout(Some(timeout))?;
        self.stream.set_write_timeout(Some(timeout))?;
        Ok(())
    }

    /// The original absolute acceptance deadline, never extended by resume waiting.
    pub fn handshake_deadline(&self) -> io::Result<Instant> {
        self.handshake_deadline.ok_or_else(|| io::Error::other("handshake already completed"))
    }

    /// Shorten the handshake deadline so a test does not have to wait the production ten seconds.
    #[cfg(test)]
    pub fn set_handshake_deadline(&mut self, within: Duration) {
        self.handshake_deadline = Some(Instant::now() + within);
    }

    /// A handle that can unblock a reader parked in [`Self::read_record`].
    ///
    /// The session actor uses it after a clean `GOODBYE`: core §6.3 has the presenter reply `OK`
    /// and close the logical session, so the reader must stop rather than wait for a peer EOF that
    /// a producer is not obliged to send promptly.
    pub fn shutdown_handle(&self) -> io::Result<ReadShutdown> {
        Ok(ReadShutdown {
            stream: self.stream.clone(),
            #[cfg(windows)]
            cancelled: self.cancelled.clone(),
        })
    }

    pub fn read_record(&mut self, kind: ConnectionKind) -> io::Result<Record> {
        let mut body = Vec::new();
        let header = self.read_record_into(kind, &mut body)?;
        Ok(Record {
            record_type: header.record_type,
            flags: header.flags,
            object_id: header.object_id,
            sequence: header.sequence,
            body,
        })
    }

    /// Read one record, reusing `body` for its payload.
    ///
    /// A caller that parses and drops a record within one iteration — the media channel loop — can
    /// hand the same buffer back every time and stop allocating per record entirely. `body` is
    /// replaced, not appended to, and holds the record's payload when this returns.
    pub fn read_record_into(
        &mut self,
        kind: ConnectionKind,
        body: &mut Vec<u8>,
    ) -> io::Result<RecordHeader> {
        let mut bytes = [0_u8; HEADER_SIZE];
        #[cfg(unix)]
        read_exact_interruptibly(self.stream.as_ref(), self.handshake_deadline, &mut bytes)?;
        #[cfg(windows)]
        read_exact_interruptibly(
            self.stream.as_ref(),
            &self.cancelled,
            self.handshake_deadline,
            &mut bytes,
        )?;
        let header = RecordHeader::decode(bytes);
        if vivid_protocol::terminal_input::is_record(header.record_type) {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            let allowed = self.terminal_input_route
                && kind == ConnectionKind::Lane
                && header.flags == 0
                && header.body_length <= vivid_protocol::terminal_input::MAX_BODY;
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            let allowed = false;
            if !allowed {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid terminal input route or header",
                ));
            }
        }

        if header.flags & !RECORD_KNOWN_FLAGS != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Vivid record has nonzero reserved flags",
            ));
        }
        if header.body_length > self.maximum || header.body_length > HARD_MAX_RECORD_BODY {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Vivid record exceeds the accepted body limit",
            ));
        }
        let expected = self.sequence.checked_add(1).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "record sequence exhausted")
        })?;
        if header.sequence != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Vivid record sequence is not contiguous",
            ));
        }
        if self.first_record {
            kind.validate_first_record(&header)?;
            self.first_record = false;
        }
        self.sequence = header.sequence;
        self.read_body_into(header.body_length as usize, body)?;
        if let Some(timeout) = self.record_idle_timeout {
            self.handshake_deadline = Instant::now().checked_add(timeout);
        }
        Ok(header)
    }

    /// Read `length` bytes of body, growing `body` as they arrive rather than up front.
    ///
    /// The declared length is a peer's claim, not a delivery. Sizing the buffer to it before
    /// reading let anything that could reach the endpoint charge the presenter
    /// `HARD_MAX_RECORD_BODY` — 64 MiB — per connection for the price of an eight-byte header, on
    /// as many connections as it could open. Reading in bounded pieces means the memory a
    /// connection holds tracks the bytes it has actually sent, so the claim costs nothing until it
    /// is honoured. A peer that sends what it declared reaches the same buffer by the same total
    /// amount of copying, since the growth stays amortized.
    fn read_body_into(&mut self, length: usize, body: &mut Vec<u8>) -> io::Result<()> {
        body.clear();
        while body.len() < length {
            let filled = body.len();
            let next = length.min(filled.saturating_add(BODY_READ_CHUNK));
            body.resize(next, 0);
            #[cfg(unix)]
            read_exact_interruptibly(
                self.stream.as_ref(),
                self.handshake_deadline,
                &mut body[filled..],
            )?;
            #[cfg(windows)]
            read_exact_interruptibly(
                self.stream.as_ref(),
                &self.cancelled,
                self.handshake_deadline,
                &mut body[filled..],
            )?;
        }
        Ok(())
    }

    pub fn writer(&self, kind: ConnectionKind) -> io::Result<Writer> {
        self.stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        Ok(Writer {
            shutdown: self.shutdown_handle()?,
            inner: Mutex::new(WriterInner {
                failed: false,
                stream: self.stream.clone(),
                maximum: if kind == ConnectionKind::Control {
                    CONTROL_MAX_RECORD_BODY
                } else {
                    HARD_MAX_RECORD_BODY
                },
                sequence: 0,
            }),
        })
    }

    pub fn set_maximum(&mut self, maximum: u32) -> io::Result<()> {
        if maximum == 0 || maximum > HARD_MAX_RECORD_BODY {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid incoming record limit",
            ));
        }
        self.maximum = self.negotiated_maximum.min(maximum);
        Ok(())
    }
}

/// Unblocks a parked reader after the connection's egress has drained.
#[derive(Clone)]
pub struct ReadShutdown {
    stream: Arc<LocalStream>,
    #[cfg(windows)]
    cancelled: Arc<AtomicBool>,
}

impl ReadShutdown {
    pub fn stop(&self) {
        #[cfg(windows)]
        self.cancelled.store(true, Ordering::Release);
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

#[cfg(windows)]
fn read_exact_interruptibly(
    stream: &LocalStream,
    cancelled: &AtomicBool,
    deadline: Option<Instant>,
    mut bytes: &mut [u8],
) -> io::Result<()> {
    while !bytes.is_empty() {
        if cancelled.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "reader stopped"));
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(handshake_expired());
        }
        let mut stream = stream;
        match stream.read(bytes) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(read) => bytes = &mut bytes[read..],
            Err(error)
                if matches!(error.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) =>
            {
                wait_socket_ready(stream, POLLRDNORM, deadline)?;
            },
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(windows)]
fn wait_socket_ready(
    stream: &LocalStream,
    events: i16,
    deadline: Option<Instant>,
) -> io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{WSAGetLastError, WSAPOLLFD, WSAPoll};

    let timeout = deadline.map_or(WINDOWS_IO_POLL_INTERVAL, |deadline| {
        deadline.saturating_duration_since(Instant::now()).min(WINDOWS_IO_POLL_INTERVAL)
    });
    let mut descriptor = WSAPOLLFD { fd: stream.as_raw_socket() as _, events, revents: 0 };
    // SAFETY: the borrowed socket remains live and descriptor is one writable polling entry.
    if unsafe { WSAPoll(&mut descriptor, 1, timeout.as_millis() as i32) } < 0 {
        // SAFETY: WSAGetLastError has no preconditions and is read on the calling thread.
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    Ok(())
}

#[cfg(unix)]
fn read_exact_interruptibly(
    stream: &LocalStream,
    deadline: Option<Instant>,
    mut bytes: &mut [u8],
) -> io::Result<()> {
    let mut stream = stream;
    let Some(deadline) = deadline else {
        return stream.read_exact(bytes);
    };
    // Before the handshake completes the socket carries a receive timeout, and it is refreshed to
    // what is left of the deadline so a peer that dribbles one byte at a time cannot extend it.
    while !bytes.is_empty() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(handshake_expired());
        }
        // A peer that has already closed makes this fail on macOS; the timeout installed before
        // the preface read still bounds the wait, so the read below decides the outcome.
        let _ = stream.set_read_timeout(Some(remaining));
        match stream.read(bytes) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(read) => bytes = &mut bytes[read..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {},
            Err(error)
                if matches!(error.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) =>
            {
                return Err(handshake_expired());
            },
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn handshake_expired() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "Vivid connection did not complete its handshake before the deadline",
    )
}

pub struct Writer {
    shutdown: ReadShutdown,
    inner: Mutex<WriterInner>,
}

struct WriterInner {
    failed: bool,
    stream: Arc<LocalStream>,
    maximum: u32,
    sequence: u64,
}

impl Writer {
    pub fn shutdown_handle(&self) -> ReadShutdown {
        self.shutdown.clone()
    }

    pub fn set_maximum(&self, maximum: u32) -> io::Result<()> {
        if maximum == 0 || maximum > HARD_MAX_RECORD_BODY {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid outgoing record limit",
            ));
        }
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).maximum = maximum;
        Ok(())
    }

    pub fn write_record(&self, record_type: u16, object_id: u64, body: &[u8]) -> io::Result<()> {
        self.write_record_parts(record_type, object_id, &[body])
    }

    pub fn write_record_sequenced(
        &self,
        record_type: u16,
        object_id: u64,
        body: &[u8],
    ) -> io::Result<u64> {
        self.write_parts_sequenced(record_type, object_id, &[body])
    }

    pub fn write_record_parts(
        &self,
        record_type: u16,
        object_id: u64,
        parts: &[&[u8]],
    ) -> io::Result<()> {
        self.write_parts_sequenced(record_type, object_id, parts).map(|_| ())
    }

    fn write_parts_sequenced(
        &self,
        record_type: u16,
        object_id: u64,
        parts: &[&[u8]],
    ) -> io::Result<u64> {
        let body_length = parts.iter().try_fold(0_usize, |total, part| {
            total.checked_add(part.len()).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "record body length overflows")
            })
        })?;
        let body_length = u32::try_from(body_length)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "record body exceeds u32"))?;
        let mut inner = self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.failed {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "Vivid writer failed"));
        }
        if body_length > inner.maximum || body_length > HARD_MAX_RECORD_BODY {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "outgoing Vivid record exceeds the accepted body limit",
            ));
        }
        let sequence = inner.sequence.checked_add(1).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "outgoing sequence exhausted")
        })?;
        let header = RecordHeader { body_length, record_type, flags: 0, object_id, sequence };
        let mut stream = inner.stream.as_ref();
        if let Err(error) = write_parts(&mut stream, &header.encode(), parts, &self.shutdown)
            .and_then(|()| stream.flush())
        {
            inner.failed = true;
            self.shutdown.stop();
            return Err(error);
        }
        inner.sequence = sequence;
        Ok(inner.sequence)
    }
}

fn write_parts(
    stream: &mut &LocalStream,
    header: &[u8],
    parts: &[&[u8]],
    _shutdown: &ReadShutdown,
) -> io::Result<()> {
    #[cfg(windows)]
    let deadline = stream.write_timeout()?.and_then(|timeout| Instant::now().checked_add(timeout));
    let mut buffers = Vec::with_capacity(parts.len() + 1);
    buffers.push(IoSlice::new(header));
    buffers.extend(parts.iter().map(|part| IoSlice::new(part)));
    let mut index = 0;
    let mut offset = 0;
    while index < buffers.len() {
        #[cfg(windows)]
        {
            if _shutdown.cancelled.load(Ordering::Acquire) {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "writer stopped"));
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Vivid record write timed out",
                ));
            }
        }
        let current = &buffers[index..];
        let mut adjusted = Vec::with_capacity(current.len());
        adjusted.push(IoSlice::new(&current[0][offset..]));
        adjusted.extend(current[1..].iter().map(|slice| IoSlice::new(slice)));
        let written = match stream.write_vectored(&adjusted) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            #[cfg(windows)]
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                wait_socket_ready(stream, POLLWRNORM, deadline)?;
                continue;
            },
            result => result?,
        };
        if written == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "failed to write Vivid record"));
        }
        let mut remaining = written;
        while index < buffers.len() {
            let available = buffers[index].len() - offset;
            if remaining < available {
                offset += remaining;
                break;
            }
            remaining -= available;
            index += 1;
            offset = 0;
            if remaining == 0 {
                break;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use vivid_protocol::wire::encode_preface;

    #[cfg(unix)]
    fn stream_pair() -> (LocalStream, LocalStream) {
        LocalStream::pair().unwrap()
    }

    #[cfg(windows)]
    fn stream_pair() -> (LocalStream, LocalStream) {
        use std::net::{Ipv4Addr, TcpListener};

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let client = LocalStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        (client, server)
    }

    #[test]
    fn validates_kind_specific_first_record() {
        let (mut client, server) = stream_pair();
        client.write_all(&encode_preface(ConnectionKind::Track, 1024)).unwrap();
        client
            .write_all(
                &RecordHeader {
                    body_length: 0,
                    record_type: vivid_protocol::messages::HELLO,
                    flags: 0,
                    object_id: 0,
                    sequence: 1,
                }
                .encode(),
            )
            .unwrap();
        let (mut reader, preface, _) = Reader::new(server).unwrap();
        assert!(reader.read_record(preface.kind).is_err());
    }

    /// A peer that sends a preface and then goes silent must not park the reader forever.
    #[test]
    fn a_silent_peer_is_dropped_when_the_handshake_deadline_expires() {
        let (mut client, server) = stream_pair();
        client.write_all(&encode_preface(ConnectionKind::Control, 1024)).unwrap();
        let (mut reader, preface, _) = Reader::new(server).unwrap();
        reader.set_handshake_deadline(Duration::from_millis(50));

        let started = Instant::now();
        let Err(error) = reader.read_record(preface.kind) else {
            panic!("a silent peer must not be served past the handshake deadline");
        };
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < HANDSHAKE_TIMEOUT, "the deadline, not the socket, ended it");
        drop(client);
    }

    /// The deadline covers the handshake only: an established session may idle indefinitely.
    #[test]
    fn finishing_the_handshake_lifts_the_deadline() {
        let (mut client, server) = stream_pair();
        client.write_all(&encode_preface(ConnectionKind::Control, 1024)).unwrap();
        let (mut reader, preface, _) = Reader::new(server).unwrap();
        reader.set_handshake_deadline(Duration::from_millis(50));
        reader.finish_handshake().unwrap();

        // Nothing arrives for longer than the deadline would have allowed; the record that then
        // does arrive is still served.
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            write_hello(&mut client);
            client
        });
        let record = reader.read_record(preface.kind).expect("an idle session stays open");
        assert_eq!(record.record_type, vivid_protocol::messages::HELLO);
        drop(writer.join().unwrap());
    }

    /// A body length is a claim until the bytes arrive, and must not be charged for before then.
    ///
    /// Sizing the buffer to the declared length let anything that could reach the endpoint charge
    /// the presenter 64 MiB per connection for the price of an eight-byte header.
    #[test]
    fn a_declared_body_is_not_allocated_until_it_arrives() {
        let (mut client, server) = stream_pair();
        client.write_all(&encode_preface(ConnectionKind::Track, HARD_MAX_RECORD_BODY)).unwrap();
        let (mut reader, preface, _) = Reader::new(server).unwrap();
        reader.finish_handshake().unwrap();

        // The largest body the protocol allows, of which a token amount is actually sent.
        client
            .write_all(
                &RecordHeader {
                    body_length: HARD_MAX_RECORD_BODY,
                    record_type: vivid_protocol::messages::CHANNEL_OPEN,
                    flags: 0,
                    object_id: 0,
                    sequence: 1,
                }
                .encode(),
            )
            .unwrap();
        client.write_all(&[0_u8; 1024]).unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();

        let mut body = Vec::new();
        let Err(error) = reader.read_record_into(preface.kind, &mut body) else {
            panic!("a body that was never sent must not be served");
        };
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        assert!(
            body.capacity() <= 2 * BODY_READ_CHUNK,
            "held {} bytes for a body of which 1 KiB arrived",
            body.capacity()
        );
    }

    /// The media path parses and drops each record within one iteration, so it reads into one
    /// buffer for the life of the connection rather than allocating per record.
    #[test]
    fn a_reused_body_buffer_stops_reallocating_after_the_first_record() {
        let length = 4 * BODY_READ_CHUNK;
        let (mut client, server) = stream_pair();
        client.write_all(&encode_preface(ConnectionKind::Track, HARD_MAX_RECORD_BODY)).unwrap();
        // The pair's socket buffer is smaller than the records, so the writer cannot be this
        // thread.
        let writer = std::thread::spawn(move || {
            for sequence in 1..=2 {
                client
                    .write_all(
                        &RecordHeader {
                            body_length: length as u32,
                            record_type: vivid_protocol::messages::CHANNEL_OPEN,
                            flags: 0,
                            object_id: 0,
                            sequence,
                        }
                        .encode(),
                    )
                    .unwrap();
                client.write_all(&vec![sequence as u8; length]).unwrap();
            }
            client.flush().unwrap();
            client
        });
        let (mut reader, preface, _) = Reader::new(server).unwrap();
        reader.finish_handshake().unwrap();

        let mut body = Vec::new();
        reader.read_record_into(preface.kind, &mut body).unwrap();
        assert_eq!(body.len(), length);
        let (address, capacity) = (body.as_ptr(), body.capacity());

        reader.read_record_into(preface.kind, &mut body).unwrap();
        assert_eq!(body.len(), length);
        assert_eq!(body[0], 2, "the second record replaces the first, it does not append");
        assert_eq!(body.as_ptr(), address, "the second record reused the same allocation");
        assert_eq!(body.capacity(), capacity);
        drop(writer.join().unwrap());
    }

    fn write_hello(stream: &mut LocalStream) {
        stream
            .write_all(
                &RecordHeader {
                    body_length: 0,
                    record_type: vivid_protocol::messages::HELLO,
                    flags: 0,
                    object_id: 0,
                    sequence: 1,
                }
                .encode(),
            )
            .unwrap();
        stream.flush().unwrap();
    }

    #[test]
    fn emits_one_typed_error_for_a_well_formed_version_mismatch() {
        let (mut client, server) = stream_pair();
        let mut preface = encode_preface(ConnectionKind::Control, 1024);
        preface[5] = preface[5].wrapping_add(1);
        client.write_all(&preface).unwrap();
        assert!(Reader::new(server).is_err());
        let mut bytes = Vec::new();
        client.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, vivid_protocol::wire::unsupported_version_record());
    }
    include!("transport_regressions.rs");
}
