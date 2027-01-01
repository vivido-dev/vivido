//! Test-only control of when one exported copy signals its consumer.

// Rust guideline compliant 2026-10-07
use std::sync::{Arc, mpsc};

use vivid_sdk::gpu_share::dmabuf::vk;
use wgpu::hal::api::Vulkan;

/// A producer queue that waits on a host event before running later work.
#[derive(Debug)]
pub(super) struct HeldQueue {
    pub(super) device: wgpu::Device,
    event: vk::Event,
}

impl HeldQueue {
    pub(super) fn new(device: &wgpu::Device) -> Self {
        // SAFETY: exporting requires a live Vulkan device, and the clone below keeps it alive.
        let event = unsafe {
            device
                .as_hal::<Vulkan>()
                .expect("Vulkan test device")
                .raw_device()
                .create_event(&vk::EventCreateInfo::default(), None)
                .expect("Vulkan test event")
        };
        Self { device: device.clone(), event }
    }

    pub(super) fn submit(&self, queue: &wgpu::Queue) {
        let mut encoder = self.device.create_command_encoder(&Default::default());
        // SAFETY: this separate raw encoder records only the event wait. Its device owns the
        // event, which is always signaled before it is destroyed.
        unsafe {
            let native = self.device.as_hal::<Vulkan>().expect("Vulkan test device");
            encoder.as_hal_mut::<Vulkan, _, _>(|cmd| {
                native.raw_device().cmd_wait_events(
                    cmd.expect("Vulkan test encoder").raw_handle(),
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

    pub(super) fn signal(&self) {
        // SAFETY: the event is live and can be signaled by the host at any time.
        unsafe {
            self.device
                .as_hal::<Vulkan>()
                .expect("Vulkan test device")
                .raw_device()
                .set_event(self.event)
                .expect("signal Vulkan test event")
        };
    }
}

impl Drop for HeldQueue {
    fn drop(&mut self) {
        // A lost device completes its work, so an error leaves no pending use of the event.
        let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
        // SAFETY: the queue has retired the only command that used this event.
        unsafe {
            self.device
                .as_hal::<Vulkan>()
                .expect("Vulkan test device")
                .raw_device()
                .destroy_event(self.event, None)
        };
    }
}

/// Keeps an exported copy's signal pending until this value drops.
#[derive(Debug)]
pub struct HeldExport(Arc<HeldQueue>);

impl Drop for HeldExport {
    fn drop(&mut self) {
        self.0.signal();
    }
}

/// Submits the gate between an export's copy and its signal.
pub(super) struct HoldAfterCopy {
    pub(super) gate: Arc<HeldQueue>,
    pub(super) copied: mpsc::SyncSender<HeldExport>,
}

impl HoldAfterCopy {
    pub(super) fn new(device: &wgpu::Device, copied: mpsc::SyncSender<HeldExport>) -> Self {
        Self { gate: Arc::new(HeldQueue::new(device)), copied }
    }

    pub(super) fn submit(self, queue: &wgpu::Queue) {
        self.gate.submit(queue);
        // A receiver that stopped waiting drops the handle, which releases the queue.
        let _ = self.copied.try_send(HeldExport(self.gate));
    }
}
