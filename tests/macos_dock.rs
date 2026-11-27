//! Exercise the actual AppKit delegate and dock item with a standalone winit processor.

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
    use objc2::runtime::NSObjectProtocol;
    use objc2::sel;
    use objc2_app_kit::{NSApplication, NSApplicationDelegate};
    use objc2_foundation::MainThreadMarker;
    use vivido::cli::Options;
    use vivido::event::{Event, EventType, Processor};
    use winit::application::ApplicationHandler;
    use winit::event::{StartCause, WindowEvent};
    use winit::event_loop::{ActiveEventLoop, EventLoop};
    use winit::platform::macos::WindowExtMacOS;
    use winit::window::WindowId;

    if std::env::args().any(|arg| arg == "--list") {
        println!("macos_dock: test");
        return;
    }
    if !std::env::args().any(|arg| arg == "--ignored") {
        println!("macos_dock: ignored (requires a macOS desktop)");
        return;
    }

    struct Trial {
        processor: Processor,
        windows_created: u64,
    }

    impl ApplicationHandler<Event> for Trial {
        fn resumed(&mut self, _: &ActiveEventLoop) {}

        fn exiting(&mut self, active: &ActiveEventLoop) {
            self.processor.exiting(active);
        }

        fn new_events(&mut self, active: &ActiveEventLoop, cause: StartCause) {
            if cause != StartCause::Init {
                return;
            }
            let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
            let original = app.delegate().unwrap();
            let had_dock = original.respondsToSelector(sel!(applicationDockMenu:));
            assert!(!had_dock, "recheck the dock integration against the new winit delegate");
            self.processor.new_events(active, cause);
            let delegate = app.delegate().unwrap();
            assert!(std::ptr::eq(&*delegate, &*original));
            assert!(delegate.respondsToSelector(sel!(applicationDidFinishLaunching:)));
            assert!(delegate.respondsToSelector(sel!(applicationDockMenu:)));
            let menu = delegate.applicationDockMenu(&app).unwrap();
            assert_eq!(menu.numberOfItems(), 1);
            assert_eq!(menu.itemAtIndex(0).unwrap().title().to_string(), "New OS Window");
            menu.performActionForItemAtIndex(0);
        }

        fn user_event(&mut self, active: &ActiveEventLoop, event: Event) {
            let created = matches!(event.payload(), EventType::CreateWindow(_));
            self.processor.user_event(active, event);
            if !created {
                return;
            }
            self.windows_created += 1;
            let id = self.processor.platform_window_id(self.windows_created).unwrap();
            let window = &self.processor.window(id).unwrap().display.window;
            let vivido::display::window::RenderSource::Surface(native) = window.render_source()
            else {
                panic!("expected native OS window")
            };
            assert_eq!(native.num_tabs(), 1);
            if self.windows_created == 2 {
                active.exit();
                return;
            }
            let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
            let delegate = app.delegate().unwrap();
            assert!(delegate.applicationShouldHandleReopen_hasVisibleWindows(&app, true));
            window.set_visible(false);
            assert!(!delegate.applicationShouldHandleReopen_hasVisibleWindows(&app, false));
        }

        fn window_event(&mut self, active: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
            self.processor.window_event(active, id, event);
        }
    }

    let event_loop = EventLoop::<Event>::with_user_event().build().unwrap();
    let options = <Options as clap::Parser>::parse_from(["vivido", "--daemon"]);
    let config = toml::from_str("[terminal]\nshell='/bin/cat'").unwrap();
    let mut trial =
        Trial { processor: Processor::new(config, options, &event_loop), windows_created: 0 };
    event_loop.run_app(&mut trial).unwrap();
    assert_eq!(trial.windows_created, 2);
}
