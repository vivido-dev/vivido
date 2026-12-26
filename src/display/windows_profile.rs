//! QPC observations for the opt-in single-pane Windows terminal benchmark.

// Rust guideline compliant 2026-10-07
use std::cell::Cell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{SizeInfo, renderer::SceneRenderer};
use crate::terminal::event::EventListener;
use crate::terminal::grid::Dimensions;
use crate::terminal::index::{Column, Line, Point};
use crate::terminal::term::Term;
use crate::terminal::vvte::ansi::Color;

thread_local! {
    static CURRENT: Cell<Option<u16>> = const { Cell::new(None) };
}

fn ticks() -> i64 {
    let mut value = 0;
    // SAFETY: the out pointer refers to an exclusive, initialized counter.
    unsafe { windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut value) };
    value
}

/// Marker of the last successful submission on this single-pane render worker.
pub fn current() -> Option<u16> {
    CURRENT.get()
}

/// Record a benchmark stage in raw QPC ticks, without exporting terminal content.
pub fn record(stage: &str, marker: u16) {
    eprintln!("vv-win {stage} {marker} {}", ticks());
}

pub(super) fn sample<T: EventListener>(terminal: &Term<T>) -> Option<(u16, i64)> {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    static ROWS: AtomicUsize = AtomicUsize::new(0);
    if !*ENABLED
        .get_or_init(|| std::env::var("VIVID_PROFILE_ANIMATION_SOURCE").as_deref() == Ok("1"))
        || terminal.grid().columns() < 36
        || ROWS.load(Ordering::Relaxed) >= 1500
    {
        return None;
    }
    let mut marker = 0_u16;
    for i in 0..3 {
        let cell = &terminal.grid()[Point::new(Line(0), Column(i * 12))];
        let Color::Spec(rgb) = terminal.style(cell).bg else { return None };
        for (channel, value) in [rgb.r, rgb.g, rgb.b].into_iter().enumerate() {
            match value {
                40 => (),
                220 => marker |= 1 << (i * 3 + channel),
                _ => return None,
            }
        }
    }
    for shift in [1, 2, 4, 8] {
        marker ^= marker >> shift;
    }
    ROWS.fetch_add(1, Ordering::Relaxed);
    Some((marker, ticks()))
}

pub(super) fn submitted(marker: Option<(u16, i64)>, size: &SizeInfo, renderer: &SceneRenderer) {
    CURRENT.set(marker.map(|m| m.0));
    if let Some((id, snapshot)) = marker {
        let submit = ticks();
        renderer.profile_completion(id);
        eprintln!(
            "vv-win source {id} {snapshot} {submit} {} {} {} {} {} {}",
            size.width(),
            size.height(),
            size.cell_width(),
            size.cell_height(),
            size.columns(),
            size.screen_lines()
        );
    }
}

// Without a poll the callback can sit until the next animation marker. Keep
// polling off the submitting thread and coalesce overlapping wakeups.
pub(super) fn poll(device: &wgpu::Device) {
    use std::sync::mpsc;
    use std::time::Duration;
    thread_local! {
        static POLLER: mpsc::SyncSender<wgpu::Device> = {
            let (tx, rx) = mpsc::sync_channel::<wgpu::Device>(1);
            std::thread::spawn(move || {
                while let Ok(device) = rx.recv() {
                    let _ = device.poll(wgpu::PollType::Wait {
                        submission_index: None,
                        timeout: Some(Duration::from_secs(1)),
                    });
                }
            });
            tx
        };
    }
    POLLER.with(|tx| {
        let _ = tx.try_send(device.clone());
    });
}
