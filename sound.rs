//! VirtIO sound, playback stream zero. One outstanding 10 ms stereo period.
use crate::virtio::{Device, Page, Registers};
use core::sync::atomic::{Ordering, fence};
struct Queue {
    d: Registers,
    notify: Registers,
    index: u16,
}
impl Queue {
    fn done(&self) -> bool {
        let done = self.d.get::<u16>(162) == self.index;
        fence(Ordering::Acquire);
        done
    }
    fn send(&mut self, id: u16, len: u32) {
        let d = &self.d;
        d.set(240, 0u32);
        for (i, addr, size, flags) in [(0, 256, len, 1u16), (16, 240, 8, 2)] {
            d.set(i, (d.0 + addr) as u64);
            d.set(i + 8, size);
            d.set(i + 12, flags);
            d.set(i + 14, 1u16);
        }
        self.index = self.index.wrapping_add(1);
        fence(Ordering::Release);
        d.set(130, self.index);
        fence(Ordering::SeqCst);
        self.notify.set(0, id);
    }
}
static mut PAGES: [Page; 4] = [const { Page([0; 4096]) }; 4];
static mut TX: Option<Queue> = None;
unsafe fn open() -> Option<Queue> {
    let device = unsafe { Device::open(0x10591af4, 0, 0)? };
    let queue = |i: u16| unsafe {
        let (d, notify) = device.queue(i, (&raw mut PAGES).cast::<Page>().add(i as usize))?;
        Some(Queue {
            d,
            notify,
            index: 0,
        })
    };
    let mut control = queue(0)?;
    queue(1)?;
    let tx = queue(2)?;
    queue(3)?;
    device.start();
    control.d.set(264, 7680u32);
    control.d.set(268, 1920u32);
    control.d.set(276, [2u8, 5, 7, 0]); // two channels, S16, 48 kHz
    for (op, len) in [(0x101u32, 24), (0x102, 8), (0x104, 8)] {
        control.d.set(256, op);
        control.send(0, len);
        if !(0..1000000).any(|_| control.done()) || control.d.get::<u32>(240) != 0x8000 {
            return None;
        }
    }
    Some(tx)
}
/// # Safety
/// Exclusive, serialized PCI access with identity mapped DMA pages.
pub unsafe fn play(bytes: &[u8]) -> i32 {
    let Ok(period) = <&[u8; 1920]>::try_from(bytes) else {
        return -1;
    };
    let slot = unsafe { &mut *(&raw mut TX) };
    if slot.is_none() {
        *slot = unsafe { open() }
    }
    let Some(tx) = slot else { return -1 };
    if !tx.done() {
        return -10;
    }
    if tx.index != 0 && tx.d.get::<u32>(240) != 0x8000 {
        return -1;
    }
    tx.d.set(260, *period);
    tx.send(2, 1924);
    1920
}
