// Rust guideline compliant 2026-10-07

fn input_field(payload: &messages::PayloadMap, key: u64) -> u64 {
    payload.iter().find(|entry| entry.0 == key).unwrap().1.as_u64().unwrap()
}

struct StalledDesktop {
    session: vivid_sdk::Session,
    lane: RawLane,
    offer: vivid_protocol::file_drop::FileDropOffer,
    transfer_id: u64,
    channel: vivid_sdk::IncomingFileTransfer,
    handle: file_drop::DropHandle,
    received: Vec<u8>,
    expected: Vec<u8>,
}

impl StalledDesktop {
    fn start(window: &VividService, directory: &std::path::Path, index: u8) -> Self {
        use vivid_protocol::file_drop::FileDropDestination;
        use vivid_protocol::input::INPUT_CLASS_KEYBOARD;
        use vivid_sdk::{FileDropBindingGuard, IncomingFileTransferEvent};
        let size = SizeInfo::new(800., 600., 10., 25., 0., 0., false);
        let mut required_profiles = [
            registry::CORE_CONTROL,
            registry::LIVE_MEDIA,
            registry::DESKTOP_SURFACE,
            registry::DESKTOP_INPUT,
            registry::FILE_DROP,
        ]
        .map(str::to_owned);
        required_profiles.sort();
        let mut session = vivid_sdk::Session::connect(ProducerConfig {
            target_profile: registry::DESKTOP_SURFACE.into(),
            required_profiles: required_profiles.to_vec(),
            optional_profiles: Vec::new(),
            ..test_config(window)
        })
        .unwrap();
        let context = session.info().root_context_id;
        let mut definition = desktop_surface(context, 800);
        let mut parameters =
            DesktopSurfaceParameters::decode(&definition.profile_parameters).unwrap();
        parameters.input_capabilities = INPUT_CLASS_KEYBOARD;
        definition.profile_parameters = parameters.encode();
        let surface = session.create_surface(definition, &RequestMetadata::default()).unwrap();
        present_desktop_video(window, &mut session, &surface, context);
        let mut lane = RawLane::open(window, &session, 1).unwrap();
        lane.stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let bound = lane.bind(context, surface.id(), 1, 1).unwrap();
        assert_eq!(input_field(&bound, 6), grant::STATE_ENABLED);
        let mut binding = FileDropBindingGuard::new();
        let request = binding
            .enable(
                context,
                surface.id(),
                surface.generation(),
                FileDropDestination::DesktopFolder,
                8192,
                1,
                1,
                4096,
                5_000_000,
                20_000_000,
            )
            .unwrap();
        let response =
            session.set_file_drop_binding(&request, &RequestMetadata::default()).unwrap();
        binding.handle_bound(response).unwrap();
        let source = directory.join(format!("source-{index}"));
        let expected = vec![41 + index; 8192];
        std::fs::write(&source, &expected).unwrap();
        let (handle, ..) =
            window.automation_drop_file(&source, Some((400, 300, &size, 0)), false).unwrap();
        let (offer, transfer_id, mut channel) = open_offered_file(&session, 4096, 4096, 1);
        channel.set_read_deadline(Some(Duration::from_secs(3))).unwrap();
        let IncomingFileTransferEvent::Data { offset: 0, bytes } = channel.read_event().unwrap()
        else {
            panic!("expected one initial file record");
        };
        assert_eq!(bytes, expected[..4080]);
        Self { session, lane, offer, transfer_id, channel, handle, received: bytes, expected }
    }

    fn finish(self, window: &VividService, directory: &std::path::Path, index: u8) {
        use vivid_protocol::file_drop::{FileResult, FileResultCode};
        use vivid_sdk::IncomingFileTransferEvent;
        let Self { mut channel, handle, mut received, expected, transfer_id, .. } = self;
        assert_eq!(window.automation_drop_state(handle), file_drop::AutomationDropState::Pending);
        channel.grant(4 * 4096, 4).unwrap();
        let finish = loop {
            match channel.read_event().unwrap() {
                IncomingFileTransferEvent::Data { offset, bytes } => {
                    assert_eq!(offset, received.len() as u64);
                    received.extend(bytes);
                },
                IncomingFileTransferEvent::Finished(finish) => break finish,
                IncomingFileTransferEvent::Aborted(_) => panic!("transfer aborted"),
            }
        };
        assert_eq!(received, expected);
        assert_eq!(finish.final_length, 8192);
        assert_eq!(finish.sha256[..], Sha256::digest(&received)[..]);
        let name = format!("received-{index}");
        let mut staging = tempfile::NamedTempFile::new_in(directory).unwrap();
        std::io::Write::write_all(&mut staging, &received).unwrap();
        staging.persist_noclobber(directory.join(&name)).unwrap();
        channel
            .send_result(&FileResult {
                transfer_id,
                transfer_generation: finish.transfer_generation,
                result: FileResultCode::Committed,
                committed_length: finish.final_length,
                final_name: name,
                committed_path: None,
            })
            .unwrap();
        let file_drop::AutomationDropState::Finished(outcome) = settle(window, handle) else {
            panic!("the stalled file did not commit");
        };
        assert_eq!(outcome.result, FileResultCode::Committed);
        assert_eq!(outcome.committed_length, finish.final_length);
        assert_eq!(outcome.sha256, Some(finish.sha256));
        assert_eq!(outcome.remote_path, None);
    }
}

#[test]
fn unbalanced_input_resets_only_its_owner_at_zero_file_credit() {
    let windows = [socket_service!(desktop_service()), socket_service!(desktop_service())];
    let storage = tempfile::tempdir().unwrap();
    let mut a = StalledDesktop::start(&windows[0], storage.path(), 0);
    let mut b = StalledDesktop::start(&windows[1], storage.path(), 1);
    assert_eq!(a.offer.binding, b.offer.binding);
    assert_eq!(a.transfer_id, b.transfer_id);
    let key = |usage, pressed| InputEvent::Key { binding: zero_tuple(), usage, pressed };
    let read = |lane: &mut RawLane| {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            assert!(Instant::now() < deadline, "only renewals arrived on the lane");
            let record = lane.read().unwrap();
            if record.record_type != messages::INPUT_LEASE_RENEW {
                break record;
            }
        }
    };
    for (window, lane) in windows.iter().zip([&mut a.lane, &mut b.lane]) {
        assert!(window.send_input(key(4, true)));
        assert_eq!(read(lane).record_type, messages::KEY_INPUT);
    }

    // A release for a different key invalidates only A's transition history.
    assert!(windows[0].send_input(key(5, false)));
    let reset = read(&mut a.lane);
    assert_eq!(reset.record_type, messages::INPUT_RESET);
    assert_eq!(reset.object_id, a.offer.binding.surface_id);
    let reset = messages::decode_control(&reset.body).unwrap();
    assert_eq!(reset.request_id, 0);
    let context = a.session.info().root_context_id;
    let surface = a.offer.binding.surface_id;
    assert_eq!(
        (0..=5).map(|k| input_field(&reset.payload, k)).collect::<Vec<_>>(),
        [1, 2, context, surface, 1, grant_reason::INJECTOR_FAILURE]
    );
    assert!(!windows[0].send_input(key(4, false)));
    let retry = a.lane.bind(context, surface, 1, 1).unwrap();
    assert_eq!(input_field(&retry, 6), grant::STATE_DISABLED);
    assert!(windows[1].send_input(key(4, false)));
    let peer = read(&mut b.lane);
    assert_eq!(peer.record_type, messages::KEY_INPUT);
    let peer = messages::decode_control(&peer.body).unwrap();
    assert_eq!(input_field(&peer.payload, 1), 1);
    assert!(peer.payload.contains(&(6, Value::Bool(false))));
    assert!(a.session.query_session().is_ok() && b.session.query_session().is_ok());

    let renewed = a.lane.bind(context, surface, 2, 1).unwrap();
    assert_eq!(input_field(&renewed, 6), grant::STATE_ENABLED);
    for pressed in [true, false] {
        assert!(windows[0].send_input(key(4, pressed)));
        assert_eq!(read(&mut a.lane).record_type, messages::KEY_INPUT);
    }
    // An exact retry preserves the down state, so a duplicate down is also a reset.
    assert!(windows[0].send_input(key(4, true)));
    assert_eq!(read(&mut a.lane).record_type, messages::KEY_INPUT);
    assert_eq!(a.lane.bind(context, surface, 2, 1).unwrap(), renewed);
    assert!(windows[0].send_input(key(4, true)));
    assert_eq!(read(&mut a.lane).record_type, messages::INPUT_RESET);
    windows[1].set_desktop_input_focus(false);
    assert_eq!(read(&mut b.lane).record_type, messages::INPUT_REVOKED);
    let denied = b.lane.bind(context, surface, 2, 1).unwrap();
    assert_eq!(input_field(&denied, 6), grant::STATE_DENIED);
    assert_eq!(input_field(&denied, 7), grant_reason::FOCUS_LOSS);
    windows[1].set_desktop_input_focus(true);
    assert!(!windows[1].send_input(key(4, true)));
    assert_eq!(b.lane.bind(context, surface, 2, 1).unwrap(), denied);
    let focused = b.lane.bind(context, surface, 3, 1).unwrap();
    assert_eq!(input_field(&focused, 6), grant::STATE_ENABLED);
    a.finish(&windows[0], storage.path(), 0);
    b.finish(&windows[1], storage.path(), 1);
}

#[test]
fn desktop_button_history_is_independent_of_keys_and_pointer_motion() {
    let mut input = DesktopInput::new();
    let binding = zero_tuple();
    let button =
        |button, pressed| InputEvent::PointerButton { binding, button, pressed, x: 0, y: 0 };
    assert!(input.observe(InputEvent::Key { binding, usage: 4, pressed: true }));
    assert!(!input.observe(button(4, false)));
    assert!(input.observe(button(4, true)));
    assert!(input.observe(InputEvent::PointerMotion { binding, x: 0, y: 0 }));
    assert!(input.observe(button(4, false)));
    assert!(input.observe(InputEvent::Key { binding, usage: 4, pressed: false }));
    assert!(input.observe(button(0, true)));
    assert!(!input.observe(button(0, true)));
    input.clear_held();
    assert!(!input.observe(button(0, false)));
}
