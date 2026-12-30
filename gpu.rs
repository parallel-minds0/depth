//! VirtIO GPU. One control queue and scanout on coherent x86.
pub use crate::virtio::Page;
use crate::virtio::{Device, Registers};
use core::sync::atomic::{Ordering, fence};

#[path = "virgl.rs"]
mod virgl;
pub const CAPACITY: usize = 1920 * 1080 * 4;

pub struct Display {
    ring: Registers,
    bell: Registers,
    index: u16,
    serial: u64,
    frame: &'static mut [u8],
    bus: u64,
    mode: [u16; 2],
    failed: bool,
    render: Option<virgl::Render>,
}

impl Display {
    /// # Safety
    /// Exclusive PCI ownership and one permanent identity-mapped DMA page.
    /// The allocator must supply reserved contiguous RAM and its bus address.
    pub unsafe fn open(
        page: *mut Page,
        allocate: impl FnOnce(usize) -> Option<(&'static mut [u8], u64)>,
    ) -> Option<Self> {
        let (dev, render) = unsafe {
            match Device::open(0x10501af4, 1, 0) {
                Some(dev) => (dev, Some(virgl::Render::default())),
                None => (Device::open(0x10501af4, 0, 0)?, None),
            }
        };
        if dev.config.get::<u32>(8) == 0 {
            return None;
        }
        let (frame, bus) = allocate(CAPACITY + if render.is_some() { virgl::TABLE } else { 0 })?;
        let (ring, bell) = unsafe { dev.queue(0, page)? };
        // Head zero links to the response, optionally via a command buffer.
        ring.set(0, (ring.0 + 256) as u64);
        ring.set(12, 1u16);
        ring.set(14, 1u16);
        ring.set(16, (ring.0 + 512) as u64);
        ring.set(24, 24u32);
        ring.set(28, 2u16);
        dev.start();
        Some(Self {
            ring,
            bell,
            index: 0,
            serial: 0,
            frame,
            bus,
            mode: [0, 0],
            failed: false,
            render,
        })
    }

    fn command(&mut self, op: u32, body: &[u32]) -> bool {
        let d = &self.ring;
        if self.failed {
            return false;
        }
        d.set(256, op);
        // Wait for submitted draws before recycling their vertex storage.
        if op == 0x207 {
            self.serial += 1
        }
        d.set(260, u32::from(op == 0x207));
        d.set(264, self.serial);
        d.set(
            272,
            if matches!(op, 0x200 | 0x201 | 0x202 | 0x203 | 0x206 | 0x207) {
                1u32
            } else {
                0
            },
        );
        // A submit uses the existing frame buffer as a second readable descriptor.
        if op == 0x207 {
            d.set(14, 2u16);
            d.set(32, self.bus);
            d.set(40, body[0]);
            d.set(44, 1u16);
            d.set(46, 1u16);
        } else {
            d.set(14, 1u16)
        }
        for (i, word) in body.iter().enumerate() {
            d.set(280 + i * 4, *word);
        }
        d.set(512, 0u32);
        d.set(8, 24 + body.len() as u32 * 4);
        let used = 164 + 8 * (self.index as usize % 8);
        self.index = self.index.wrapping_add(1);
        fence(Ordering::Release);
        d.set(130, self.index);
        fence(Ordering::SeqCst);
        self.bell.set(0, 0u16);
        // A full scanout can take several milliseconds while the vCPU runs
        // at hardware speed. Pause between polls, and retire a stalled queue.
        if !(0..40_000_000).any(|_| {
            core::hint::spin_loop();
            d.get::<u16>(162) == self.index
        }) {
            return false;
        }
        fence(Ordering::Acquire);
        d.get::<u32>(used) == 0 && d.get::<u32>(used + 4) == 24 && d.get::<u32>(512) == 0x1100
    }

    fn present(&mut self, mode: [u16; 2], len: u32) -> bool {
        let [w, h] = mode.map(u32::from);
        if mode != self.mode {
            if self.mode != [0, 0] && !self.command(0x102, &[1, 0]) {
                return false;
            }
            // B8G8R8X8_UNORM matches Quartz's little-endian XRGB pixels.
            if !self.command(0x101, &[1, 2, w, h])
                || !self.command(
                    0x106,
                    &[1, 1, self.bus as u32, (self.bus >> 32) as u32, len, 0],
                )
                || !self.command(0x103, &[0, 0, w, h, 0, 1])
            {
                return false;
            }
            self.mode = mode;
        }
        self.command(0x105, &[0, 0, w, h, 0, 0, 1, 0]) && self.command(0x104, &[0, 0, w, h, 1, 0])
    }

    pub fn write(&mut self, mode: [u16; 2], offset: usize, data: &[u8]) -> bool {
        let [w, h] = mode;
        if self.failed
            || self.render.as_ref().is_some_and(|r| r.ready)
            || !(320..=1920).contains(&w)
            || w % 8 != 0
            || !(200..=1080).contains(&h)
        {
            return false;
        }
        let len = w as usize * h as usize * 4;
        if offset > len || data.len() > len - offset {
            return false;
        }
        let end = offset + data.len();
        self.frame[offset..end].copy_from_slice(data);
        if end == len {
            self.failed = !self.present(mode, len as u32)
        }
        !self.failed
    }
}
