//! Export the finished Vello target, accounting for GPU work even after a pane closes.

use std::cell::OnceCell;
use std::io;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use vivid_sdk::gpu_share::dmabuf::{self, FrameKey, Pending, vk};
use wgpu::hal::api::Vulkan;

use super::{SceneRenderer, ScreenshotError};

/// One submitter per logical device. Every queued job already holds two bounded
/// allocation permits. A blocked driver cannot hold the native terminal worker.
pub(super) struct Submitter {
    jobs: mpsc::Sender<Box<dyn FnOnce() + Send>>,
    #[cfg(test)]
    worker: std::sync::Weak<()>,
}

impl Submitter {
    fn new(queue: wgpu::Queue) -> io::Result<Self> {
        let (jobs, receive) = mpsc::channel::<Box<dyn FnOnce() + Send>>();
        #[cfg(test)]
        let running = Arc::new(());
        #[cfg(test)]
        let worker = Arc::downgrade(&running);
        std::thread::Builder::new().name("vivido-dmabuf-submit".into()).spawn(move || {
            for submit in receive {
                submit();
            }
            // WGPU waits for prior device work on its final queue drop. Keep that
            // drop off the PTY even when every unsubmitted export was cancelled.
            drop(queue);
            #[cfg(test)]
            drop(running);
        })?;
        Ok(Self {
            jobs,
            #[cfg(test)]
            worker,
        })
    }
}

// The resource stays in the renderer while it is live. When the renderer drops
// it during an export, the last export pin destroys it before returning its quota.
type ExportPin<T> = Arc<parking_lot::Mutex<Option<Box<T>>>>;

pub(super) struct DeviceResource<T: Send + 'static> {
    value: Option<T>,
    pins: OnceCell<ExportPin<T>>,
}

impl<T: Send + 'static> DeviceResource<T> {
    pub(super) fn new(value: T) -> Self {
        Self { value: Some(value), pins: OnceCell::new() }
    }

    fn retain_for_export(&self) -> ExportPin<T> {
        self.pins.get_or_init(|| Arc::new(parking_lot::Mutex::new(None))).clone()
    }
}

impl<T: Send + 'static> std::ops::Deref for DeviceResource<T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        self.value.as_ref().expect("live resource")
    }
}
impl<T: Send + 'static> std::ops::DerefMut for DeviceResource<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.value.as_mut().expect("live resource")
    }
}
impl<T: Send + 'static> Drop for DeviceResource<T> {
    fn drop(&mut self) {
        if let Some(active) = self.pins.get()
            && Arc::strong_count(active) > 1
        {
            *active.lock() = self.value.take().map(Box::new);
        }
    }
}

// Poll without holding WGPU resource locks while a driver processes prior work.
// A callback only notifies the submitter; the polling GUI/PTY thread never has
// to call the driver to export a fence or destroy a displaced source texture.
fn wait_for_queue(
    queue: &wgpu::Queue,
    device: &wgpu::Device,
    cancelled: impl Fn() -> bool,
) -> bool {
    if cancelled() {
        return false;
    }
    let (notify, ready) = mpsc::sync_channel(1);
    queue.on_submitted_work_done(move || {
        let _ = notify.send(());
    });
    loop {
        if cancelled() {
            return false;
        }
        let status = device.poll(wgpu::PollType::Poll);
        if matches!(status, Ok(wgpu::PollStatus::QueueEmpty)) || ready.try_recv().is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn wait_for_submission(device: &wgpu::Device, marker: wgpu::SubmissionIndex) -> bool {
    loop {
        match device.poll(wgpu::PollType::Wait {
            submission_index: Some(marker.clone()),
            timeout: Some(Duration::ZERO),
        }) {
            Ok(_) => return true,
            Err(wgpu::PollError::WrongSubmissionIndex(_, _)) => return false,
            Err(wgpu::PollError::Timeout) => std::thread::sleep(Duration::from_millis(2)),
        }
    }
}

impl SceneRenderer {
    /// Enqueues a complete terminal-frame export. A full pool yields `None`.
    ///
    /// # Errors
    /// Returns an error for an absent frame, an unsupported device or a failed export.
    pub fn begin_linux_shared_frame(
        &self,
        pool: &dmabuf::Pool,
    ) -> Result<Option<(FrameKey, Pending)>, ScreenshotError> {
        if !self.has_rendered_frame {
            return Err(ScreenshotError::NoPresentedFrame);
        }
        self.gpu_health.check().map_err(|error| ScreenshotError::Device(error.to_string()))?;
        match self.export_dmabuf(
            pool,
            #[cfg(test)]
            None,
        ) {
            Ok(frame) => Ok(Some(frame)),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(ScreenshotError::Readback(error.to_string())),
        }
    }

    fn export_dmabuf(
        &self,
        pool: &dmabuf::Pool,
        #[cfg(test)] hold_after_copy: Option<tests::HoldAfterCopy>,
    ) -> io::Result<(FrameKey, Pending)> {
        let unavailable =
            || io::Error::new(io::ErrorKind::Unsupported, "Vulkan device unavailable");
        // SAFETY: all native handles come from this renderer. The cloned WGPU device keeps
        // the instance and logical device alive through destruction of the external image.
        let native = unsafe { self.device.as_hal::<Vulkan>() }.ok_or_else(unavailable)?;
        // SAFETY: the Vulkan HAL supplies the live instance, physical device and enabled extensions.
        let device = unsafe {
            dmabuf::Device::borrow(
                native.shared_instance().raw_instance(),
                native.raw_physical_device(),
                native.raw_device(),
                native.enabled_device_extensions(),
            )
        }?;
        let width = self.render_target.texture.width();
        let height = self.render_target.texture.height();
        let source_charge = pool.reserve_texture()?;
        let (image, ticket) = pool.allocate(&device, width, height, vk::Format::R8G8B8A8_UNORM)?;
        // SAFETY: this WGPU device owns the logical device used by the allocated image.
        let image = unsafe { image.retain_device(self.device.clone()) };
        let family = native.queue_family_index();

        drop(native);
        // SAFETY: the HAL queue is only used to record the copy and stage a signal.
        let queue = unsafe { self.queue.as_hal::<Vulkan>() }.ok_or_else(unavailable)?;
        let mut transition = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("vivido.dmabuf.source"),
        });
        transition.transition_resources(
            std::iter::empty(),
            std::iter::once(wgpu::TextureTransition {
                texture: &self.render_target.texture,
                selector: None,
                state: wgpu::TextureUses::COPY_SRC,
            }),
        );
        // WGPU raw encoders cannot also contain tracked WGPU commands. Submit the
        // source transition and this native copy in order in one batch.
        let mut copy = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("vivido.dmabuf.export"),
        });
        let layers = vk::ImageSubresourceLayers::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .layer_count(1);
        let region = vk::ImageCopy::default()
            .src_subresource(layers)
            .dst_subresource(layers)
            .extent(vk::Extent3D { width, height, depth: 1 });
        // SAFETY: the tracked source is in TRANSFER_SRC_OPTIMAL. The freshly allocated
        // destination has identical format and size; its barriers bracket the only write.
        unsafe {
            copy.as_hal_mut::<Vulkan, _, _>(|command| {
                let cmd = command.ok_or_else(unavailable)?.raw_handle();
                // Keep WGPU's destruction guard for the full raw recording interval.
                let source =
                    self.render_target.texture.as_hal::<Vulkan>().ok_or_else(unavailable)?;
                image.begin_access(cmd, family);
                queue.raw_device().cmd_copy_image(
                    cmd,
                    source.raw_handle(),
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    image.raw(),
                    vk::ImageLayout::GENERAL,
                    &[region],
                );
                image.end_access(cmd, family);
                Ok::<_, io::Error>(())
            })
        }?;
        let submitter = self
            .gpu_health
            .submitter
            .get_or_init(|| Submitter::new(self.queue.clone()))
            .as_ref()
            .map_err(|error| io::Error::other(error.to_string()))?;
        let deadline = ticket.deadline();
        let signal = image.signal_semaphore();
        let key = image.key().clone();
        let generation = key.clone();
        let commands = [transition.finish(), copy.finish()];
        let mut source = self.queued_source.borrow_mut();
        let queued = source.upgrade().unwrap_or_default();
        *source = Arc::downgrade(&queued);
        drop(source);
        // Fields drop in order: retire any displaced resources before the source slot.
        let retained = (
            self.renderer.borrow().retain_for_export(),
            self.media.retain_for_export(),
            self.render_target.retain_for_export(),
            source_charge,
        );
        let queue = self.queue.clone();
        let device = self.device.clone();
        let health = self.gpu_health.clone();
        let schedule = |complete: Box<dyn FnOnce() + Send>| {
            let _ = submitter.jobs.send(Box::new(move || {
                // Submitting to a busy software driver can hold WGPU's resource locks
                // until older work finishes. Poll without these locks before submitting,
                // so closing a pane cannot block on an unrelated pending GPU command.
                let cancelled =
                    || generation.is_revoked() || health.failed() || Instant::now() >= deadline;
                // SAFETY: only WGPU submits to this queue. The native queue wrapper
                // stages a signal after our copy and never directly submits commands.
                let native = wait_for_queue(&queue, &device, cancelled)
                    .then(|| unsafe { queue.as_hal::<Vulkan>() })
                    .flatten();
                let Some(native) = native.filter(|_| !cancelled()) else {
                    // The recorded copy has never run. Return its image permit before
                    // dropping displaced source caches, whose driver cleanup can wait
                    // on earlier rendering even though this export was cancelled.
                    drop(commands);
                    drop(complete);
                    drop(generation);
                    return;
                };
                queue.submit(commands);
                // Later render passes can now reuse this target in queue order.
                drop(queued);
                #[cfg(test)]
                if let Some(hold) = hold_after_copy {
                    hold.submit(&queue);
                }
                // Any concurrent submit consuming this signal is ordered after our release.
                native.add_signal_semaphore(signal, None);
                let marker = queue.submit([]);
                let signaled = !native.remove_signal_semaphore(signal);
                if wait_for_submission(&device, marker) {
                    if signaled && !health.failed() {
                        complete();
                    }
                } else {
                    // Even a rejected marker can follow an accepted copy or a concurrent
                    // submit which consumed the signal. Retire all earlier work on failure.
                    wait_for_queue(&queue, &device, || false);
                }
                drop(retained);
            }));
        };
        // SAFETY: schedule retains the image through the copy, external release and signal,
        // and cancels failed jobs before submission or after queue completion.
        let pending = unsafe { ticket.publish_after_completion(image, schedule) };
        Ok((key, pending))
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::display::window::RenderSource;
    use vello::{Scene, peniko::Color};
    use winit::dpi::PhysicalSize;

    #[test]
    fn only_exported_resources_wait_for_their_last_pin() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountDrops(Arc<AtomicUsize>);
        impl Drop for CountDrops {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let count = Arc::new(AtomicUsize::new(0));
        let source = DeviceResource::new(CountDrops(count.clone()));
        let first = source.retain_for_export();
        let second = source.retain_for_export();
        drop(source);
        for _ in 0..32 {
            drop(DeviceResource::new(CountDrops(count.clone())));
        }
        assert_eq!(count.load(Ordering::SeqCst), 32);
        drop(first);
        assert_eq!(count.load(Ordering::SeqCst), 32);
        drop(second);
        assert_eq!(count.load(Ordering::SeqCst), 33);
    }

    // The watchdog signals this Vulkan event, including during assertion unwinding.
    struct HeldQueue {
        device: wgpu::Device,
        event: vk::Event,
    }

    pub(super) struct HoldAfterCopy {
        gate: Arc<HeldQueue>,
        copied: mpsc::SyncSender<()>,
    }

    impl HoldAfterCopy {
        pub(super) fn submit(self, queue: &wgpu::Queue) {
            // The production copy has already been submitted. Hold its release marker.
            self.copied.send(()).unwrap();
            self.gate.submit(queue);
        }
    }

    impl HeldQueue {
        fn new(device: &wgpu::Device) -> Self {
            // SAFETY: the shareable device was checked by the warm-up export. The clone owns it.
            let event = unsafe {
                device
                    .as_hal::<Vulkan>()
                    .unwrap()
                    .raw_device()
                    .create_event(&vk::EventCreateInfo::default(), None)
                    .unwrap()
            };
            Self { device: device.clone(), event }
        }

        fn submit(&self, queue: &wgpu::Queue) {
            let mut encoder = self.device.create_command_encoder(&Default::default());
            // SAFETY: this separate raw encoder records only the event wait. Its device
            // owns the event, and the watchdog signals it before the event is destroyed.
            unsafe {
                let native = self.device.as_hal::<Vulkan>().unwrap();
                encoder.as_hal_mut::<Vulkan, _, _>(|cmd| {
                    native.raw_device().cmd_wait_events(
                        cmd.unwrap().raw_handle(),
                        &[self.event],
                        vk::PipelineStageFlags::HOST,
                        vk::PipelineStageFlags::ALL_COMMANDS,
                        &[],
                        &[],
                        &[],
                    );
                });
            }
            queue.submit([encoder.finish()]);
        }

        fn signal(&self) {
            // SAFETY: only the watchdog sets the live host-signallable Vulkan event.
            unsafe {
                self.device.as_hal::<Vulkan>().unwrap().raw_device().set_event(self.event).unwrap()
            };
        }
    }

    impl Drop for HeldQueue {
        fn drop(&mut self) {
            self.device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
            // SAFETY: the watchdog has joined and the queue has retired its sole event use.
            unsafe {
                self.device.as_hal::<Vulkan>().unwrap().raw_device().destroy_event(self.event, None)
            };
        }
    }

    #[test]
    fn linux_dmabuf_export_retires_after_terminal_closes() {
        qualify_revocation(true, true);
    }

    #[test]
    fn linux_dmabuf_export_cancels_before_submission() {
        qualify_revocation(false, false);
    }

    #[test]
    fn linux_dmabuf_export_reclaims_unsubmitted_image_on_close() {
        qualify_revocation(false, true);
    }

    fn qualify_revocation(after_copy: bool, close_before_revoke: bool) {
        let _guard = super::super::gpu_test_lock();
        let required = std::env::var_os("VIVIDO_REQUIRE_DMABUF").is_some();
        if super::super::offscreen_device().is_err() {
            assert!(!required, "no offscreen GPU adapter");
            eprintln!("Skipping DMA-BUF export: no offscreen GPU adapter");
            return;
        }
        let budget = dmabuf::Budget::new(3).unwrap();
        let pool = dmabuf::Pool::new(2, budget.clone()).unwrap();
        let peer = dmabuf::Pool::new(1, budget.clone()).unwrap();
        let mut renderer =
            SceneRenderer::new(RenderSource::Offscreen, PhysicalSize::new(4, 2), false).unwrap();
        assert!(matches!(
            renderer.begin_linux_shared_frame(&pool),
            Err(ScreenshotError::NoPresentedFrame)
        ));
        assert!(renderer.render(&Scene::new(), Color::from_rgb8(11, 22, 33)).unwrap());
        let (key, pending) = match renderer.export_dmabuf(&pool, None) {
            Ok(frame) => frame,
            Err(error) if !required && error.kind() == io::ErrorKind::Unsupported => {
                eprintln!("Skipping DMA-BUF export: {error}");
                return;
            },
            Err(error) => panic!("completed terminal frame export failed: {error}"),
        };
        drop((key, pending));
        let worker = renderer.gpu_health.submitter.get().unwrap().as_ref().unwrap().worker.clone();
        let deadline = Instant::now() + Duration::from_secs(5);
        while budget.allocated() != 0 {
            assert!(Instant::now() < deadline, "warm-up export did not retire");
            std::thread::sleep(Duration::from_millis(2));
        }
        let gate = Arc::new(HeldQueue::new(&renderer.device));
        let held = peer.reserve_texture().unwrap();
        std::thread::scope(|scope| {
            let (release, receiver) = std::sync::mpsc::channel();
            let gate = &gate;
            let watchdog = scope.spawn(move || {
                let requested = receiver.recv_timeout(Duration::from_secs(10)).is_ok();
                gate.signal();
                requested
            });

            let (key, mut pending) = if after_copy {
                let (copied, observed) = mpsc::sync_channel(1);
                let hold = HoldAfterCopy { gate: gate.clone(), copied };
                let frame = renderer.export_dmabuf(&pool, Some(hold)).unwrap();
                observed.recv_timeout(Duration::from_secs(3)).expect("producer submitted the copy");
                frame
            } else {
                gate.submit(&renderer.queue);
                renderer.begin_linux_shared_frame(&pool).unwrap().unwrap()
            };
            let format = vk::Format::R8G8B8A8_UNORM;
            assert!(pending.matches_image(&pool, &key, 4, 2, format));
            assert!(!pending.matches_image(&peer, &key, 4, 2, format));
            {
                // SAFETY: borrow the exact instance and device used to submit the event and export.
                let native = unsafe { gate.device.as_hal::<Vulkan>() }.unwrap();
                // SAFETY: the Vulkan HAL supplies the matching handles and extension set.
                let sharing = unsafe {
                    dmabuf::Device::borrow(
                        native.shared_instance().raw_instance(),
                        native.raw_physical_device(),
                        native.raw_device(),
                        native.enabled_device_extensions(),
                    )
                }
                .unwrap();

                assert!(pool.try_import(&sharing, &key, &mut pending).unwrap().is_none());
            }

            assert!(renderer.begin_linux_shared_frame(&pool).unwrap().is_none());

            let mut live_renderer = Some(renderer);
            if close_before_revoke {
                drop(live_renderer.take());
            }
            pool.revoke();
            assert!(!pending.matches_image(&pool, &key, 4, 2, format));
            assert!(key.is_revoked() && !held.is_revoked());

            drop((pending, key));

            if after_copy {
                assert_eq!(budget.allocated(), 3, "submitted export lost its charges");
            } else {
                // A live renderer still owns its source caches. If it has already
                // closed, the driver may retain those caches (and their one charge)
                // until earlier rendering completes. Neither case needs the DMA-BUF.
                let allowed = if close_before_revoke { 2 } else { 1 };
                let deadline = Instant::now() + Duration::from_secs(2);
                while budget.allocated() > allowed {
                    assert!(Instant::now() < deadline, "unsubmitted export kept its charges");
                    std::thread::sleep(Duration::from_millis(2));
                }
                let replacement = dmabuf::Pool::new(1, budget.clone()).unwrap();
                let next = replacement.reserve_texture().expect("revocation returned capacity");
                assert!(!next.is_revoked() && !held.is_revoked());
                drop(next);
            }
            release.send(()).unwrap();
            assert!(watchdog.join().unwrap(), "terminal export blocked on the producer GPU");
            drop(live_renderer);
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while budget.allocated() > 1 || worker.strong_count() != 0 {
            assert!(
                Instant::now() < deadline,
                "producer export or its queue worker survived teardown"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        drop(held);
        assert_eq!(budget.allocated(), 0);
    }
}
