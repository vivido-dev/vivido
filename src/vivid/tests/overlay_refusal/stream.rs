//! Authenticated peer receipts, pixels and input across checked source refusals.

// Rust guideline compliant 2026-10-07
use super::*;

/// Physical edge of the stream tests' overlay, at scale 4 over the 1024² logical layout.
///
/// Every peer import renders the whole overlay, and the tests need eight imports inside the
/// hostile probe's 10-second diagnosis bound. One 4096² checked tile keeps imports fast enough
/// on slow adapters, while the hostile stack still overflows down to sub-tiles and exhausts the
/// 64-attempt limit. The single-refusal tests keep the multi-tile 8192² overlay.
const VIEWPORT: f32 = 4096.;

#[test]
#[ignore = "requires native GPU and sockets; eight authenticated peer images during private diagnosis"]
fn authenticated_peer_stream_advances_during_private_hostile_work_diagnosis() {
    authenticated_stream(false);
}

#[test]
#[ignore = "requires native GPU and sockets; sustained peer stream across repeated source refusals"]
fn authenticated_peer_stream_survives_repeated_refusals_without_reconnecting() {
    authenticated_stream(true);
}

fn authenticated_stream(sustained: bool) {
    let _gpu = crate::display::renderer::gpu_test_lock();
    let service =
        VividService::start_with_wake(test_geometry(), std::sync::Arc::new(|_| {})).unwrap();
    service.update_overlay_viewport(VIEWPORT.into(), VIEWPORT.into(), 4.);
    let peer = OverlaySession::connect(test_config(&service)).unwrap();
    let neighbor = peer
        .create_window(OverlayWindowOptions::new(
            Rect::new(960., 0., 64., 64.).unwrap(),
            WindowMode::Floating,
        ))
        .unwrap();
    let owner = OverlaySession::connect(test_config(&service)).unwrap();
    let window = owner
        .create_window(OverlayWindowOptions::new(
            Rect::new(0., 0., 960., 1024.).unwrap(),
            WindowMode::Floating,
        ))
        .unwrap();
    neighbor.request_focus().unwrap();
    service.overlay_focus(true);
    let initial = window.submit(canvas(1, 0xff0000ff)).unwrap();
    let peer_initial = neighbor.submit(canvas(1, 0x0000ffff)).unwrap();
    accepted(&window, initial.revision());
    accepted(&neighbor, peer_initial.revision());
    let drawings = lock(&service.shared.overlays).drawing(&service.scene);
    assert_eq!(drawings.len(), 2);
    let first = drawings.iter().find(|d| d.bounds.origin.x.get() == 0.).unwrap();
    let other = drawings.iter().find(|d| d.bounds.origin.x.get() == 960.).unwrap();
    assert_ne!(first.window.context().session(), other.window.context().session());
    assert_eq!(first.submission, other.submission);
    let peer_track = other.window.track(other.submission.track_id).unwrap();
    let peer_status = service.scene.track_status(peer_track).unwrap();
    let runtimes = live_sessions(&service);
    assert_eq!(runtimes.len(), 2);
    let mut renderer =
        SceneRenderer::new(RenderSource::Offscreen, PhysicalSize::new(64, 64), true).unwrap();
    renderer.set_vivid_scene(service.scene());
    let size = SizeInfo::new(VIEWPORT, VIEWPORT, 1., 1., 0., 0., false);
    let (image, mut generation) = completed_overlay_image(&mut renderer, &size, None);
    present(&mut renderer, &image);
    let image = pixels(&renderer);
    assert_eq!(at(&image, 1), [255, 0, 0, 255]);
    assert_eq!(at(&image, 61), [0, 0, 255, 255]);
    for receipt in [&initial, &peer_initial] {
        assert_eq!(
            receipt.wait(Duration::from_secs(3)).unwrap(),
            Some(PresentationOutcome::Presented)
        );
    }
    let bad = window.submit(canvas(2048, 0xff000080)).unwrap();
    accepted(&window, bad.revision());
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        let media = renderer
            .prepare_media(&size, 0, &Default::default())
            .expect("initial peer remains visible");
        assert_eq!(media.image_generation, generation);
        present(&mut renderer, &media.overlay.unwrap());
        if renderer.overlay_diagnosing_for_test() {
            break;
        }
        assert!(Instant::now() < until, "actual authenticated work never entered diagnosis");
        thread::sleep(Duration::from_millis(1));
    }

    let mut receipts = Vec::new();
    let mut during = Vec::new();
    for revision in 2..=9 {
        let color = ((revision as u32 * 16) << 24) | (192 << 16) | (80 << 8) | 255;
        let receipt = neighbor.submit(canvas(1, color)).unwrap();
        assert_eq!(receipt.revision(), revision);
        accepted(&neighbor, revision);
        let until = Instant::now() + Duration::from_secs(3);
        let image = loop {
            assert_eq!(
                receipt.wait(Duration::ZERO).unwrap(),
                None,
                "only exact primary sampling may admit this original receipt"
            );
            let media = renderer
                .prepare_media(&size, 0, &Default::default())
                .expect("peer stream cannot disappear");
            let image = media.overlay.expect("checked peer stream remains visible");
            assert!(renderer.overlay_allocations_for_test() <= 2);
            if media.image_generation != generation {
                generation = media.image_generation;
                break image;
            }
            present(&mut renderer, &image);
            assert!(Instant::now() < until, "authenticated peer did not advance");
            thread::sleep(Duration::from_millis(1));
        };
        assert!(
            renderer.overlay_diagnosing_for_test(),
            "every peer must arrive during actual private diagnosis"
        );
        assert_eq!(bad.wait(Duration::ZERO).unwrap(), None);
        present(&mut renderer, &image);
        let image = pixels(&renderer);
        assert_eq!(at(&image, 1), [255, 0, 0, 255], "only committed source content may remain");
        assert_eq!(at(&image, 61), [revision as u8 * 16, 192, 80, 255]);
        assert_eq!(
            receipt.wait(Duration::from_secs(3)).unwrap(),
            Some(PresentationOutcome::Presented)
        );
        let status = neighbor.reconcile().unwrap();
        assert_eq!(status.accepted_revision, revision);
        assert_eq!(status.presented_revision, revision);
        let value = format!("authenticated stream Ω {revision}");
        assert!(service.overlay_keyboard(Event::Text(value.clone()), false));
        text(&peer, &neighbor, revision, &value);
        during.push(revision);
        receipts.push(receipt);
    }
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        let media = renderer
            .prepare_media(&size, 0, &Default::default())
            .expect("final authenticated peer remains visible");
        let image = media.overlay.expect("surviving peer image is never absent");
        present(&mut renderer, &image);
        generation = media.image_generation;
        if bad.wait(Duration::ZERO).unwrap() == Some(PresentationOutcome::Superseded) {
            break;
        }
        assert!(Instant::now() < until, "authenticated source refusal did not complete");
        thread::sleep(Duration::from_millis(1));
    }
    assert!(window.reconcile().is_err());
    let image = pixels(&renderer);
    assert_eq!(at(&image, 1), [255; 4]);
    assert_eq!(at(&image, 61), [144, 192, 80, 255]);
    let (admitted, spent) = renderer.overlay_diagnostic_stream_for_test();
    assert_eq!(admitted, 8);
    assert!(spent <= 127);
    assert_eq!(during, (2..=9).collect::<Vec<_>>());
    let status = service.scene.track_status(peer_track).unwrap();
    assert_eq!(status.state.channel_generation, peer_status.state.channel_generation);
    assert_eq!(status.state.media_epoch, peer_status.state.media_epoch);
    for runtime in &runtimes {
        assert!(
            live_sessions(&service).iter().any(|current| std::sync::Arc::ptr_eq(runtime, current))
        );
    }
    // A cached sample followed by ordered input detects orphaned/duplicate
    // outcomes on the original authenticated lane, without reconnecting it.
    let media = renderer.prepare_media(&size, 0, &Default::default()).unwrap();
    assert_eq!(media.image_generation, generation);
    present(&mut renderer, &media.overlay.unwrap());
    assert!(service.overlay_keyboard(Event::Text("cached stream Ω".into()), false));
    text(&peer, &neighbor, 9, "cached stream Ω");
    for receipt in &receipts {
        assert_eq!(receipt.wait(Duration::ZERO).unwrap(), Some(PresentationOutcome::Presented));
    }
    let replacement = owner
        .create_window(OverlayWindowOptions::new(
            Rect::new(512., 0., 64., 64.).unwrap(),
            WindowMode::Floating,
        ))
        .unwrap();
    let fresh = replacement.submit(canvas(1, 0x00ffffff)).unwrap();
    accepted(&replacement, fresh.revision());
    let (image, replacement_generation) =
        completed_overlay_image(&mut renderer, &size, Some(generation));
    assert_eq!(fresh.wait(Duration::ZERO).unwrap(), None);
    present(&mut renderer, &image);
    let image = pixels(&renderer);
    assert_eq!(at(&image, 33), [0, 255, 255, 255]);
    assert_eq!(at(&image, 61), [144, 192, 80, 255]);
    assert_eq!(fresh.wait(Duration::from_secs(3)).unwrap(), Some(PresentationOutcome::Presented));
    replacement.close().unwrap();
    if sustained {
        let (peer_only, _) =
            completed_overlay_image(&mut renderer, &size, Some(replacement_generation));
        present(&mut renderer, &peer_only);
        let sampled = pixels(&renderer);
        assert_eq!(at(&sampled, 33), [255; 4]);
        assert_eq!(at(&sampled, 61), [144, 192, 80, 255]);
        repeated_refusals(&service, &mut renderer, &size, &owner, &peer, &neighbor);
        let current = service.scene.track_status(peer_track).unwrap();
        assert_eq!(current.state.channel_generation, peer_status.state.channel_generation);
        assert_eq!(current.state.media_epoch, peer_status.state.media_epoch);
        for runtime in &runtimes {
            assert!(
                live_sessions(&service).iter().any(|live| std::sync::Arc::ptr_eq(runtime, live))
            );
        }
    }
    neighbor.close().unwrap();
    owner.close().unwrap();
    peer.close().unwrap();
    assert!(wait_until(Duration::from_secs(3), || live_sessions(&service).is_empty()));
    renderer.set_vivid_scene(service.scene());
    let until = Instant::now() + Duration::from_secs(3);
    while renderer.overlay_allocations_for_test() != 0 {
        let _ = pixels(&renderer);
        assert!(Instant::now() < until, "authenticated stream exports did not retire");
        thread::sleep(Duration::from_millis(1));
    }
    eprintln!(
        "Authenticated shared-device stream: during={during:?}, worker_admitted={admitted}, shared_attempts={spent}, eight original receipts and exact-scene Unicode, bad Superseded, cached duplicate barrier, original runtimes/peer channel/epoch retained, fresh cyan and zero sessions/exports"
    );
}

fn clipped_peer(revision: u64) -> (Canvas, [u8; 4]) {
    use vivid_sdk::overlay::Command;

    // Distinguish every frame across all 24 rounds, including revisions above 255.
    let [high, low] = u16::try_from(revision).unwrap().to_be_bytes();
    let expected = [low, 160 + high, 80, 255];
    let mut scene = canvas(1, u32::from_be_bytes(expected));
    scene.push(Command::Save).unwrap();
    scene
        .push(Command::Clip(Path::rectangle(Rect::new(32., 0., 32., 64.).unwrap()).unwrap()))
        .unwrap();
    scene
        .fill(
            Path::ellipse(Rect::new(16., -32., 96., 128.).unwrap()).unwrap(),
            Brush::Solid(Color(0x2080e0ff)),
        )
        .unwrap();
    scene.push(Command::Restore).unwrap();
    (scene, expected)
}

// Use the same peer window, input lane, primary renderer and shared device throughout.
// Each revision changes the base color and carries a clipped cubic ellipse under test.
fn repeated_refusals(
    service: &VividService,
    renderer: &mut SceneRenderer,
    size: &SizeInfo,
    owner: &OverlaySession,
    peer: &OverlaySession,
    neighbor: &OverlayWindow,
) {
    let started = Instant::now();
    let mut previous = [144, 192, 80, 255];
    let mut revision = 9_u64;
    let mut peak_exports = 0;
    let mut maximum_control = Duration::ZERO;
    let mut maximum_interval = Duration::ZERO;
    let mut last = started;
    // Bound both the duration and the number of submissions on a slow or stalled device.
    for cycle in 1..=24 {
        let source = owner
            .create_window(OverlayWindowOptions::new(
                Rect::new(0., 0., 960., 1024.).unwrap(),
                WindowMode::Floating,
            ))
            .unwrap();
        neighbor.request_focus().unwrap();
        let initial = source.submit(canvas(1, 0xff0000ff)).unwrap();
        accepted(&source, initial.revision());
        let deadline = Instant::now() + Duration::from_secs(10);
        while initial.wait(Duration::ZERO).unwrap().is_none() {
            let (image, _) = completed_overlay_image(renderer, size, None);
            present(renderer, &image);
            assert!(Instant::now() < deadline, "initial source receipt stalled");
        }
        assert_eq!(initial.wait(Duration::ZERO).unwrap(), Some(PresentationOutcome::Presented));
        let sampled = pixels(renderer);
        assert_eq!(at(&sampled, 1), [255, 0, 0, 255]);
        assert_eq!(at(&sampled, 61), previous);
        let candidate = source.submit(canvas(2048, 0x00ff0080)).unwrap();
        accepted(&source, candidate.revision());
        let current = renderer.prepare_media(size, 0, &Default::default()).unwrap();
        present(renderer, &current.overlay.unwrap());
        let first = revision + 1;
        let mut overlapping = 0;
        let deadline = Instant::now() + Duration::from_secs(25);
        loop {
            revision += 1;
            assert!(revision < first + 128 && Instant::now() < deadline, "refusal did not settle");
            let (scene, expected) = clipped_peer(revision);
            let receipt = neighbor.submit(scene).unwrap();
            assert_eq!(receipt.revision(), revision);
            accepted(neighbor, revision);
            let frame_deadline = Instant::now() + Duration::from_secs(15);
            loop {
                assert_eq!(receipt.wait(Duration::ZERO).unwrap(), None);
                let media = renderer.prepare_media(size, 0, &Default::default()).unwrap();
                let image = media.overlay.expect("healthy peer still has a checked image");
                let diagnosing = renderer.overlay_diagnosing_for_test();
                peak_exports = peak_exports.max(renderer.overlay_allocations_for_test());
                assert!(peak_exports <= 2);
                present(renderer, &image);
                let readback = pixels(renderer);
                let observed = at(&readback, 61);
                assert!(
                    matches!(at(&readback, 1), [255, 0, 0, 255] | [255, 255, 255, 255]),
                    "uncommitted source reached primary output"
                );
                if observed == expected {
                    assert_eq!(at(&readback, 63), [32, 128, 224, 255]);
                    overlapping += usize::from(diagnosing);
                    break;
                }
                assert_eq!(observed, previous, "primary sampled an unrelated revision");
                assert!(
                    Instant::now() < frame_deadline,
                    "current receipt did not reach primary sampling"
                );
                thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(
                receipt.wait(Duration::from_secs(3)).unwrap(),
                Some(PresentationOutcome::Presented)
            );
            let control = Instant::now();
            let status = neighbor.reconcile().unwrap();
            maximum_control = maximum_control.max(control.elapsed());
            assert_eq!((status.accepted_revision, status.presented_revision), (revision, revision));
            let value = format!("continuous Ω {revision}");
            assert!(service.overlay_keyboard(Event::Text(value.clone()), false));
            text(peer, neighbor, revision, &value);
            maximum_interval = maximum_interval.max(last.elapsed());
            last = Instant::now();
            previous = expected;
            match candidate.wait(Duration::ZERO).unwrap() {
                None => (),
                Some(PresentationOutcome::Superseded) => break,
                outcome => panic!("unexpected source outcome {outcome:?}"),
            }
        }
        assert!(source.reconcile().is_err());
        assert!(overlapping > 0, "no peer frame sampled during private diagnosis in cycle {cycle}");
        let (_, spent) = renderer.overlay_diagnostic_stream_for_test();
        assert!(spent <= 127);
        eprintln!(
            "Continuous checked stream: cycle={cycle} revisions={first}..={revision} overlapping={overlapping} shared_attempts={spent}"
        );
    }
    eprintln!(
        "Continuous checked stream: frames={} peak_exports={peak_exports} elapsed_ms={} maximum_control_us={} maximum_interval_ms={}",
        revision - 9,
        started.elapsed().as_millis(),
        maximum_control.as_micros(),
        maximum_interval.as_millis()
    );
}
