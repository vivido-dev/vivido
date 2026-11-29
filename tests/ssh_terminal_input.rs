//! Real producer used by the helper-owned PTY SSH fixture.

#![cfg(target_os = "linux")]

use std::io::{self, Read, Write};
use std::num::NonZeroU64;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustix_openpty::rustix::{io as kernel, termios};
use vivid_protocol::auth::ChannelKey;
use vivid_protocol::identity::{PresenterInstanceId, SessionIdentity};
use vivid_protocol::messages::{self, LANE_ACCEPTED, LANE_OPEN, LaneClass, LaneOpen};
use vivid_protocol::revision::{ChannelGeneration, InputEpoch};
use vivid_protocol::terminal_input::{
    self, Accepted, Binding, Delivery, EndReason, KeyLocation, KeyPhase, Lane, Operation, Receiver,
    Sender,
};
use vivid_protocol::wire::{Connection, ConnectionKind, RecordHeader};
use vivid_sdk::{
    ProducerAuthentication, ProducerConfig, RequestMetadata, SLOT_RASTER, Session, SurfaceBuilder,
    Track, TrackBuilder, TrackChannel, TrackMode,
};

const PROFILE: &str = vivid_protocol::registry::TERMINAL_INPUT;
const RENEW_LIMIT: Duration = Duration::from_millis(500);

struct BulkLoad {
    session: Session,
    track: Track,
    channel: TrackChannel,
    stop: Arc<AtomicBool>,
    sender: JoinHandle<io::Result<()>>,
}

impl BulkLoad {
    fn start(mode: &str) -> Self {
        let control = std::env::var("VIVID_ENDPOINT_CONTROL").unwrap();
        let bulk = std::env::var("VIVID_ENDPOINT_BULK").ok();
        match mode {
            "shared" => assert!(bulk.is_none(), "shared mode should use the control endpoint"),
            "separate" => assert!(bulk.is_some_and(|endpoint| endpoint != control)),
            _ => panic!("invalid vvssh media test mode"),
        }

        const SIDE: u32 = 512;
        let mut session = Session::connect(ProducerConfig::default()).unwrap();
        let metadata = RequestMetadata::default();
        let width = u64::from(SIDE);
        let definition = SurfaceBuilder::new(&session, width, width).unwrap().build().unwrap();
        let surface = session.create_surface(definition, &metadata).unwrap();
        let configuration =
            TrackBuilder::new(&surface, SLOT_RASTER, TrackMode::Live, LaneClass::Bulk)
                .raster(SIDE, SIDE)
                .unwrap()
                .build(&session.info().resource_contract, session.allocate_id().unwrap())
                .unwrap();
        let track = session.create_track(configuration, &metadata).unwrap();
        let channel = session.open_track_channel(&track).unwrap();
        let mut pixels = vec![0; (SIDE * SIDE * 4) as usize];
        getrandom::fill(&mut pixels).unwrap();
        channel.send_raster(0, 1, &pixels, false).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let sender = std::thread::spawn({
            let stop = stop.clone();
            let channel = channel.clone();
            move || {
                for frame in 2.. {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    channel.send_raster(0, frame, &pixels, false)?;
                }
                Ok(())
            }
        });
        Self { session, track, channel, stop, sender }
    }

    fn finish(self, record_count_field: &str) -> serde_json::Value {
        // Sample while the producer still has outstanding work, before ending the load.
        let pressure = self.channel.take_send_pressure();
        let observed = self.session.query_track(&self.track).unwrap();
        self.stop.store(true, Ordering::Release);
        self.sender.join().unwrap().unwrap();
        self.channel.close().unwrap();
        self.session.close().unwrap();
        assert!(observed.cumulative_body_bytes >= 4 * 1024 * 1024, "insufficient bulk traffic");
        assert!(pressure.records >= 4, "bulk traffic did not persist through the input checks");
        assert!(
            pressure.transport + pressure.flow_limited >= Duration::from_millis(300),
            "bulk producer did not encounter backpressure: {pressure:?}",
        );
        serde_json::json!({
            "media_bytes": observed.cumulative_body_bytes,
            "media_records": observed.cumulative_media_records,
            (record_count_field): pressure.records,
            "bulk_flow_ms": pressure.flow_limited.as_millis(),
            "bulk_write_ms": pressure.transport.as_millis(),
        })
    }
}

#[test]
fn p05_bulk_pressure_during_nested_terminal_input() {
    let Some(root) = std::env::var_os("VIVIDO_P05_BULK_ROOT") else { return };
    let root = std::path::PathBuf::from(root);
    let mode = std::env::var("VIVIDO_P04_SSH_MEDIA_MODE").unwrap();
    let load = BulkLoad::start(&mode);
    let deadline = Instant::now() + Duration::from_secs(45);
    std::fs::write(root.join("bulk-ready"), b"ready").unwrap();
    while !root.join("bulk-stop").exists() {
        assert!(Instant::now() < deadline, "nested input fixture did not stop its bulk load");
        std::thread::sleep(Duration::from_millis(20));
    }
    let result = load.finish("records_during_fixture");
    let temporary = root.join("bulk-result.tmp");
    std::fs::write(&temporary, result.to_string()).unwrap();
    std::fs::rename(temporary, root.join("bulk-result")).unwrap();
}

struct Renewals {
    last: Instant,
    count: u32,
    longest: Duration,
}

impl Renewals {
    fn receive(&mut self, lane: &mut Connection, session: &Session) -> terminal_input::Record {
        let record = receive(lane, session);
        if record.operation == Operation::Renew {
            let now = Instant::now();
            self.longest = self.longest.max(now - self.last);
            self.last = now;
            self.count += 1;
        }
        record
    }
}

fn open_lane(session: &Session, address: &str) -> Connection {
    let socket = UnixStream::connect(address.strip_prefix("unix:").unwrap()).unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut connection =
        Connection::from_streams(socket.try_clone().unwrap(), socket, ConnectionKind::Lane)
            .unwrap();
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).unwrap();
    let mut open = LaneOpen {
        session_id: session.info().session_id,
        lane_generation: 1,
        client_nonce: nonce,
        authentication_tag: [0; 16],
    };
    open.sign(&ChannelKey::new(*session.channel_key().expose()));
    let body = messages::encode_payload(1, open.payload()).unwrap();
    connection.write_record(LANE_OPEN, 0, 0, &body).unwrap();
    assert_eq!(connection.read_record().unwrap().record_type, LANE_ACCEPTED);
    connection
}

fn send(lane: &mut Connection, record: terminal_input::Record) {
    lane.write_record(
        record.record_type(),
        0,
        record.grant.binding.context_id,
        &record.encode().unwrap(),
    )
    .unwrap();
}

fn ping(lane: &mut Connection) {
    lane.write_record(messages::PING, 0, 0, &messages::empty(2)).unwrap();
    loop {
        let response = lane.read_record().unwrap();
        match response.record_type {
            messages::PONG => break,
            messages::TERMINAL_INPUT_RENEW => {},
            _ => panic!("unexpected terminal input during barrier"),
        }
    }
}

fn receive(lane: &mut Connection, session: &Session) -> terminal_input::Record {
    let wire = lane.read_record().unwrap();
    terminal_input::Record::decode(
        &RecordHeader {
            body_length: u32::try_from(wire.body.len()).unwrap(),
            record_type: wire.record_type,
            flags: wire.flags,
            object_id: wire.object_id,
            sequence: wire.sequence,
        },
        &wire.body,
        ConnectionKind::Lane,
        &session.info().accepted_profiles,
        Sender::Presenter,
    )
    .unwrap()
}

fn report(marker: &str) {
    println!("P04:{marker}");
    io::stdout().flush().unwrap();
}

fn wall_micros() -> u64 {
    u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_micros()).unwrap()
}

#[test]
fn ssh_terminal_input_claimant() {
    if std::env::var_os("VIVIDO_P04_SSH_CLAIMANT").is_none() {
        return;
    }
    let mut tty = io::stdin();
    let mut attrs = termios::tcgetattr(&tty).unwrap();
    attrs.make_raw();
    termios::tcsetattr(&tty, termios::OptionalActions::Now, &attrs).unwrap();
    let probe = b'x';
    // SAFETY: the diagnostic uses only its own live test PTY and supplies the ioctl one byte.
    let injected = unsafe { libc::ioctl(tty.as_raw_fd(), libc::TIOCSTI, &raw const probe) };
    assert_eq!(injected, -1);
    assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EPERM));
    let address = std::env::var("VIVIDO_TERMINAL_INPUT_ENDPOINT").unwrap();
    let root = std::env::var("VIVIDO_TERMINAL_INPUT_ROOT_SECRET").unwrap();
    let config = ProducerConfig {
        endpoint_control: Some(address.clone()),
        endpoint_interactive: Some(address.clone()),
        authentication: ProducerAuthentication::root_hex(&root).unwrap(),
        optional_profiles: vec![PROFILE.into()],
        ..ProducerConfig::default()
    };
    let session = Session::connect(config).unwrap();
    assert!(session.supports(PROFILE));
    let mut lane = open_lane(&session, &address);
    let sample = std::env::var("VIVIDO_P04_SSH_MEDIA_SAMPLE").unwrap_or_default();
    let media = match sample.as_str() {
        "saturated" => Some(BulkLoad::start(&std::env::var("VIVIDO_P04_SSH_MEDIA_MODE").unwrap())),
        "idle" | "" => None,
        _ => panic!("invalid vvssh media test sample"),
    };
    let binding = Binding {
        context_id: session.info().root_context_id,
        target_generation: session.info().target_generation,
        epoch: InputEpoch::ONE,
    };
    let owner = SessionIdentity::new(
        PresenterInstanceId(session.info().session_tag),
        session.info().session_id,
    )
    .unwrap()
    .context(binding.context_id)
    .unwrap();
    let scope =
        Lane::new(owner, ChannelGeneration::ONE, binding.target_generation, NonZeroU64::MIN)
            .unwrap();
    let mut receiver = Receiver::new(scope);
    let started = Instant::now();
    let now = || {
        vivid_protocol::time::Monotonic::from_micros(
            u64::try_from(started.elapsed().as_micros()).unwrap(),
        )
    };

    report("DRAIN");
    let deadline = started + Duration::from_secs(5);
    while kernel::ioctl_fionread(&tty).unwrap() < 2 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(3));
    }
    send(&mut lane, receiver.bind(binding).unwrap());
    ping(&mut lane);
    let mut prefix = [0; 2];
    tty.read_exact(&mut prefix).unwrap();
    assert_eq!(&prefix, b"ab");
    let active = receive(&mut lane, &session);
    assert_eq!(active.operation, Operation::Active);
    receiver.receive(scope, active, now()).unwrap();
    if let Some(media) = &media {
        media.channel.take_send_pressure();
    }
    report("ACTIVE");

    let active_at = Instant::now();
    let mut renewals = Renewals { last: active_at, count: 0, longest: Duration::ZERO };
    if !sample.is_empty() {
        while renewals.count < 10 {
            let record = renewals.receive(&mut lane, &session);
            assert_eq!(record.operation, Operation::Renew);
            assert_eq!(receiver.receive(scope, record, now()).unwrap(), Accepted::Progress);
        }
        report("MEASURING");
    }
    let mut count = 0;
    while count < 8 {
        match receiver.receive(scope, renewals.receive(&mut lane, &session), now()).unwrap() {
            Accepted::Progress => {},
            Accepted::Deliver { item, receipt } => {
                match (count, item) {
                    (0 | 1 | 2 | 7, Delivery::Key(key)) => {
                        assert_eq!(key.logical, "F12");
                        let phases =
                            [KeyPhase::Press, KeyPhase::Repeat, KeyPhase::Release, KeyPhase::Press];
                        assert_eq!(key.phase, phases[count.min(3)]);
                    },
                    (3 | 4, Delivery::Key(key)) => {
                        assert_eq!(key.usage, 0x14);
                        assert_eq!(key.logical, "Q");
                        assert_eq!(key.location, KeyLocation::Standard);
                        assert_eq!(key.modifiers, 0b11);
                        assert_eq!(key.phase, [KeyPhase::Press, KeyPhase::Release][count - 3]);
                    },
                    (5, Delivery::Text { text, .. }) => assert_eq!(text, "é"),
                    (6, Delivery::Paste(text)) => {
                        assert_eq!(text, format!("{}\né", "x".repeat(1023)))
                    },
                    _ => panic!("unexpected application delivery"),
                }
                send(&mut lane, receipt);
                count += 1;
            },
            _ => panic!("ended before delivery"),
        }
    }
    let typed_received_us = wall_micros();
    let mut legacy = [0];
    tty.read_exact(&mut legacy).unwrap();
    assert_eq!(legacy, [b'r']);
    assert_eq!(kernel::ioctl_fionread(&tty).unwrap(), 0);
    report("DELIVERED");
    let revoke_received_us = loop {
        match receiver.receive(scope, renewals.receive(&mut lane, &session), now()).unwrap() {
            Accepted::Progress => {},
            Accepted::Ended { held, confirmation: Some(reply) } => {
                assert_eq!(held.usages(), &[0x45]);
                assert_eq!(reply.operation, Operation::End(EndReason::Ownership));
                let received = wall_micros();
                send(&mut lane, reply);
                break received;
            },
            _ => panic!("unexpected input during revocation"),
        }
    };
    ping(&mut lane);
    report("REVOKED");
    tty.read_exact(&mut legacy).unwrap();
    assert_eq!(legacy, [b'z']);
    assert_eq!(kernel::ioctl_fionread(&tty).unwrap(), 0);
    report("FALLBACK");
    if !sample.is_empty() {
        let active_ms = active_at.elapsed().as_secs_f64() * 1000.0;
        let media = media.map(|load| load.finish("records_during_grant"));
        assert!(renewals.longest <= RENEW_LIMIT, "renewal interval {:?}", renewals.longest);
        report(&format!(
            "METRICS {}",
            serde_json::json!({
                "renewals": renewals.count,
                "active_ms": active_ms,
                "max_renew_ms": renewals.longest.as_secs_f64() * 1000.0,
                "typed_received_us": typed_received_us,
                "revoke_received_us": revoke_received_us,
                "bulk": media,
            }),
        ));
    }
}
