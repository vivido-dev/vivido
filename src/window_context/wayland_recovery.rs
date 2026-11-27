//! Two native Vivido Wayland windows retain independent Vivid roots across logical Vulkan loss.

use super::WindowContext;
use crate::cli::WindowOptions;
use crate::config::UiConfig;
use crate::config::ui_config::Program;
use crate::event::{EventSink, LoopHandle};
use crate::scheduler::Scheduler;
use std::rc::Rc;
use std::time::{Duration, Instant};
use vivid_sdk::{ProducerAuthentication, ProducerConfig, RequestMetadata, Session, Surface};
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::platform::wayland::EventLoopBuilderExtWayland;
use winit::raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
use winit::window::WindowId;

struct Pane {
    window: WindowContext,
    session: Session,
    surface: Surface,
}

impl Pane {
    fn open(loop_handle: &ActiveEventLoop, sink: EventSink, title: &str) -> Self {
        let mut options = WindowOptions::default();
        options.terminal_options.set_command(&Program::Just("/bin/cat".into()));
        let window = WindowContext::initial(
            LoopHandle::Winit(loop_handle),
            sink,
            Rc::new(UiConfig::default()),
            options,
        )
        .unwrap();
        assert!(matches!(
            window.display.window.winit_window().unwrap().window_handle().unwrap().as_raw(),
            RawWindowHandle::Wayland(_)
        ));
        let service = &window.vivid_service;
        let mut session = Session::connect(ProducerConfig {
            endpoint_control: Some(service.control_endpoint().into()),
            authentication: ProducerAuthentication::root_hex(service.root_secret()).unwrap(),
            ..ProducerConfig::default()
        })
        .unwrap();
        let mut definition =
            vivid_sdk::SurfaceBuilder::new(&session, 4, 2).unwrap().build().unwrap();
        definition.surface_id = 9;
        definition.semantic_profile = vivid_protocol::registry::TERMINAL_CONTENT.into();
        definition.coordinate_model =
            vivid_protocol::surface::CoordinateModel::TerminalContentCells;
        definition.descriptor.title = title.into();
        let surface = session.create_surface(definition, &RequestMetadata::default()).unwrap();
        Self { window, session, surface }
    }

    fn frame(&mut self, scheduler: &mut Scheduler) {
        let end = Instant::now() + Duration::from_secs(15);
        while !self.window.draw(scheduler) {
            assert!(Instant::now() < end, "Wayland renderer failed to present");
            std::thread::sleep(Duration::from_millis(10));
        }
        let ticket = self.window.display.begin_screenshot().unwrap();
        loop {
            if let Some(pixels) = self.window.display.poll_screenshot(&ticket).unwrap() {
                assert!(!pixels.bytes.is_empty());
                break;
            }
            assert!(Instant::now() < end, "Wayland GPU readback failed to complete");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[test]
#[ignore = "requires native Wayland compositor and Vulkan adapter"]
fn wayland_windows_rebuild_and_keep_same_id_producers_after_logical_device_loss() {
    struct Driver(EventSink);
    impl ApplicationHandler for Driver {
        fn resumed(&mut self, event_loop: &ActiveEventLoop) {
            let mut scheduler = Scheduler::new(self.0.clone());
            let mut first = Pane::open(event_loop, self.0.clone(), "first");
            let mut peer = Pane::open(event_loop, self.0.clone(), "peer");
            first.frame(&mut scheduler);
            peer.frame(&mut scheduler);
            let old = first.window.display.begin_screenshot().unwrap();
            let old_peer = peer.window.display.begin_screenshot().unwrap();
            let start = Instant::now();
            assert!(first.window.display.destroy_gpu_device_for_test());
            assert!(first.window.display.poll_screenshot(&old).is_err());
            assert!(peer.window.display.poll_screenshot(&old_peer).is_err());
            assert_eq!(peer.session.query_surface(&peer.surface).unwrap().descriptor.title, "peer");
            // WindowContext::draw owns ordinary render error detection and replacement.
            // Both windows shared this logical device before it was destroyed.
            first.frame(&mut scheduler);
            peer.frame(&mut scheduler);
            assert!(first.window.display.poll_screenshot(&old).is_err());
            assert!(peer.window.display.poll_screenshot(&old_peer).is_err());
            assert_eq!(
                first.session.query_surface(&first.surface).unwrap().descriptor.title,
                "first"
            );
            first.session.close().unwrap();
            assert_eq!(peer.session.query_surface(&peer.surface).unwrap().descriptor.title, "peer");
            peer.session.close().unwrap();
            eprintln!(
                "Wayland logical device loss to two verified readbacks: {:?}",
                start.elapsed()
            );
            event_loop.exit();
        }
        fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, _: WindowEvent) {}

        fn exiting(&mut self, _: &ActiveEventLoop) {
            // Match Processor::on_exiting: release shared WGPU state while Wayland TLS is live.
            crate::display::renderer::shutdown_window_render_context();
        }
    }
    let event_loop = EventLoop::builder().with_wayland().with_any_thread(true).build().unwrap();
    let (sink, _events) = EventSink::headless();
    event_loop.run_app(&mut Driver(sink)).unwrap();
}
