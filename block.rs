//! Modern PCI VirtIO block, x86-64 coherent DMA, one outstanding request.
pub use crate::virtio::Page;
use crate::virtio::{Device, Registers};
use core::sync::atomic::{Ordering, fence};
pub struct Block {
    dma: Registers,
    notify: Registers,
    index: u16,
    sectors: u64,
    pending: Option<Op>,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Op {
    Read,
    Write,
    Flush,
}

impl Block {
    /// # Safety
    /// Exclusive PCI access, trusted Q35 bus zero, supervisor identity mapping
    /// of the upper GiB and an exclusive identity-mapped DMA page forever.
    pub unsafe fn open(page: *mut Page) -> Option<Self> {
        let device = unsafe { Device::open(0x10421af4, 512, 32)? };
        let (dma, notify) = unsafe { device.queue(0, page)? };
        device.start();
        let dev = &device.config;
        let sectors = u64::from(dev.get::<u32>(0)) | (u64::from(dev.get::<u32>(4)) << 32);
        Some(Self {
            dma,
            notify,
            sectors,
            index: 0,
            pending: None,
        })
    }

    pub fn sectors(&self) -> u64 {
        self.sectors
    }

    // Descriptors, available and used rings live at 0, 128 and 160.
    // Header, status byte and bounce buffer start at 256, 272 and 512.
    pub fn submit(&mut self, op: Op, sector: u64, data: &[u8; 512]) -> bool {
        if self.pending.is_some() || sector >= self.sectors || (op == Op::Flush && sector != 0) {
            return false;
        }
        let d = &self.dma;
        let kind = match op {
            Op::Read => 0u64,
            Op::Write => 1,
            Op::Flush => 4,
        };
        d.set(256, kind);
        d.set(264, sector);
        d.set(272, 255u8);
        if op == Op::Write {
            d.set(512, *data);
        }
        for (i, addr, len, flags, next) in [
            (0, 256, 16u32, 1u16, if op == Op::Flush { 2u16 } else { 1 }),
            (16, 512, 512, if op == Op::Read { 3 } else { 1 }, 2),
            (32, 272, 1, 2, 0),
        ] {
            d.set(i, (d.0 + addr) as u64);
            d.set(i + 8, len);
            d.set(i + 12, flags);
            d.set(i + 14, next);
        }
        // Every available entry is already zero, the head of our only chain.
        self.pending = Some(op);
        self.index = self.index.wrapping_add(1);
        fence(Ordering::Release);
        d.set(130, self.index);
        fence(Ordering::SeqCst);
        self.notify.set(0, 0u16);
        true
    }

    pub fn poll(&mut self, data: &mut [u8; 512]) -> Option<bool> {
        let op = self.pending?;
        let d = &self.dma;
        let done = d.get::<u16>(162);
        let last = self.index.wrapping_sub(1);
        if done == last {
            return None;
        }
        fence(Ordering::Acquire);
        let at = 164 + 8 * usize::from(last % 8);
        let len = if op == Op::Read { 513 } else { 1 };
        if done != self.index
            || d.get::<u32>(at) != 0
            || d.get::<u32>(at + 4) != len
            || d.get::<u8>(272) != 0
        {
            return Some(false);
        }
        self.pending = None;
        if op == Op::Read {
            *data = d.get(512);
        }
        Some(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_request_survives_index_wrap() {
        let mut page = Page([0; 4096]);
        let mut doorbell = 1u16;
        let mut disk = Block {
            dma: Registers(&raw mut page as usize),
            notify: Registers(&raw mut doorbell as usize),
            sectors: 35,
            index: u16::MAX,
            pending: None,
        };
        let mut bytes = [0; 512];
        disk.dma.set(162, u16::MAX);
        assert!(!disk.submit(Op::Read, 35, &bytes));
        assert!(!disk.submit(Op::Flush, 1, &bytes));
        assert!(disk.submit(Op::Read, 34, &bytes));
        assert_eq!(doorbell, 0);
        assert!(!disk.submit(Op::Write, 0, &bytes));
        assert_eq!(disk.poll(&mut bytes), None);
        disk.dma.set(512, [42u8; 512]);
        disk.dma.set(272, 0u8);
        disk.dma.set(168 + 7 * 8, 513u32);
        disk.dma.set(162, 0u16);
        assert_eq!(disk.poll(&mut bytes), Some(true));
        assert_eq!(bytes, [42; 512]);
        assert_eq!(disk.poll(&mut bytes), None);
        assert!(disk.submit(Op::Flush, 0, &bytes));
        disk.dma.set(162, 2u16);
        assert_eq!(disk.poll(&mut bytes), Some(false));
        assert!(!disk.submit(Op::Write, 1, &bytes));
    }
}
