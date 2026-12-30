//! Modern VirtIO Ethernet. Eight posted RX frames and two asynchronous TX slots.
pub use crate::virtio::Page;
use crate::virtio::{Device, Registers};
use core::sync::atomic::{Ordering, fence};
const HEADER: usize = 12;
struct Queue {
    dma: Registers,
    bell: Registers,
    done: u16,
}
impl Queue {
    fn submit(&self, number: u16, index: u16) {
        fence(Ordering::Release);
        self.dma.set(130, index);
        fence(Ordering::SeqCst);
        // The device can suppress kicks while it is draining this queue.
        if self.dma.get::<u16>(160) & 1 == 0 {
            self.bell.set(0, number);
        }
    }
    fn take(&mut self) -> Option<(u32, u32)> {
        if self.dma.get::<u16>(162) == self.done {
            return None;
        }
        fence(Ordering::Acquire);
        let at = 164 + 8 * usize::from(self.done % 8);
        self.done = self.done.wrapping_add(1);
        Some((self.dma.get(at), self.dma.get(at + 4)))
    }
}
pub struct Net {
    interrupt: Option<(Registers, u8)>,
    rx: Queue,
    tx: Queue,
    busy: [bool; 2],
    pool: Registers,
    pub mac: [u8; 6],
}
impl Net {
    /// # Safety
    /// Exclusive PCI access and six permanently reserved, identity-mapped pages.
    pub unsafe fn open(pages: *mut [Page; 6]) -> Option<Self> {
        let device = unsafe { Device::open(0x10411af4, 32, 0)? };
        let mac = core::array::from_fn(|i| device.config.get(i));
        let page = pages.cast::<Page>();
        let queue = |id| {
            let (dma, bell) = unsafe { device.queue(id, page.add(id as usize))? };
            Some(Queue { dma, bell, done: 0 })
        };
        let rx = queue(0)?;
        let tx = queue(1)?;
        let pool = Registers(unsafe { page.add(2) } as usize);
        for i in 0..8 {
            rx.dma.set(i * 16, (pool.0 + i * 2048) as u64);
            rx.dma.set(i * 16 + 8, 2048u32);
            rx.dma.set(i * 16 + 12, 2u16);
            rx.dma.set(132 + i * 2, i as u16);
        }
        // Both buffers fit in the unused part of the TX ring page.
        for slot in 0..2 {
            tx.dma.set(slot * 16, (tx.dma.0 + 256 + slot * 1536) as u64);
        }
        device.start();
        rx.submit(0, 8);
        let interrupt = device.interrupt();
        Some(Self {
            rx,
            tx,
            busy: [false; 2],
            pool,
            mac,
            interrupt,
        })
    }
    pub fn ready(&self) -> bool {
        self.rx.dma.get::<u16>(162) != self.rx.done || self.tx.dma.get::<u16>(162) != self.tx.done
    }

    pub(crate) fn arm(&self) -> Option<u8> {
        let (isr, irq) = self.interrupt.as_ref()?;
        isr.get::<u8>(0);
        self.rx.dma.set(128, 0u16);
        self.tx.dma.set(128, 0u16);
        fence(Ordering::SeqCst);
        Some(*irq)
    }

    pub(crate) fn disarm(&self) {
        if let Some((isr, _)) = &self.interrupt {
            self.rx.dma.set(128, 1u16);
            self.tx.dma.set(128, 1u16);
            isr.get::<u8>(0);
        }
    }

    pub fn receive(&mut self, out: &mut [u8]) -> usize {
        self.reclaim();
        let Some((id, len)) = self.rx.take() else {
            return 0;
        };
        if id >= 8 {
            return 0;
        }
        let size = (len as usize).saturating_sub(HEADER);
        let valid = (14..=1514).contains(&size) && size <= out.len();
        if valid {
            // The used ring hands us exclusive access to this coherent RAM slot.
            let src = (self.pool.0 + id as usize * 2048 + HEADER) as *const u8;
            unsafe { core::ptr::copy_nonoverlapping(src, out.as_mut_ptr(), size) };
        }
        let available = self.rx.done.wrapping_add(8);
        self.rx.dma.set(
            132 + 2 * usize::from(available.wrapping_sub(1) % 8),
            id as u16,
        );
        self.rx.submit(0, available);
        if valid { size } else { 0 }
    }
    fn reclaim(&mut self) {
        for _ in 0..2 {
            let Some((id, _)) = self.tx.take() else { break };
            if let Some(slot) = self.busy.get_mut(id as usize) {
                *slot = false;
            }
        }
    }

    /// A successful submission owns its DMA copy until the device returns its ID.
    pub fn send(&mut self, frame: &[u8]) -> bool {
        self.reclaim();
        let Some(slot) = self.busy.iter().position(|b| !b) else {
            return false;
        };
        if !(14..=1514).contains(&frame.len()) {
            return false;
        }
        let dma = &self.tx.dma;
        // The slot remains ours until submit publishes the descriptor.
        let dst = (dma.0 + 256 + slot * 1536 + HEADER) as *mut u8;
        unsafe { core::ptr::copy_nonoverlapping(frame.as_ptr(), dst, frame.len()) };
        dma.set(slot * 16 + 8, (frame.len() + HEADER) as u32);
        let head = dma.get::<u16>(130);
        dma.set(132 + 2 * usize::from(head % 8), slot as u16);
        self.busy[slot] = true;
        self.tx.submit(1, head.wrapping_add(1));
        true
    }
}

#[test]
fn consume_last_slot_once_across_counter_wrap() {
    let mut page = Page([0; 4096]);
    let base = page.0.as_mut_ptr() as usize;
    let mut queue = Queue {
        dma: Registers(base),
        bell: Registers(base + 256),
        done: u16::MAX,
    };
    // Device has advanced the used index to zero after completing slot seven.
    queue.dma.set(164 + 7 * 8, 3u32);
    queue.dma.set(168 + 7 * 8, 64u32);
    assert_eq!(queue.take(), Some((3, 64)));
    assert_eq!(queue.take(), None);
    queue.dma.set(164, 4u32);
    queue.dma.set(168, 90u32);
    queue.dma.set(162, 1u16);
    assert_eq!(queue.take(), Some((4, 90)));
    assert_eq!(queue.take(), None);
}

#[test]
fn queue_ownership_and_frame_bounds() {
    let mut pages = [const { Page([0; 4096]) }; 2];
    let queue = |p: &mut Page| {
        let base = p.0.as_mut_ptr() as usize;
        Queue {
            dma: Registers(base),
            bell: Registers(base + 4000),
            done: 0,
        }
    };
    let mut pool = [0u8; 8 * 2048];
    let offset = 7 * 2048 + HEADER;
    pool[offset..offset + 1514].fill(42);
    let mut nic = Net {
        rx: queue(&mut pages[0]),
        tx: queue(&mut pages[1]),
        pool: Registers(pool.as_mut_ptr() as usize),
        mac: [0; 6],
        interrupt: None,
        busy: [false; 2],
    };
    let mut frame = [0; 1515];
    for (index, len) in [1514u32, 1515].into_iter().enumerate() {
        nic.rx.dma.set(164 + 8 * index, 7u32);
        nic.rx.dma.set(168 + 8 * index, HEADER as u32 + len);
        nic.rx.dma.set(162, index as u16 + 1);
        let n = nic.receive(&mut frame);
        assert_eq!(n, if index == 0 { 1514 } else { 0 });
        assert_eq!(frame[..1514], [42; 1514]);
        assert_eq!(frame[1514], 0);
    }
    nic.tx.dma.set(130, u16::MAX);
    assert!(!nic.send(&[0; 1515]));
    nic.tx.dma.set(160, 1u16); // device is already polling
    assert!(nic.send(&[1; 1514]));
    assert_eq!(nic.tx.dma.get::<u16>(130), 0);
    assert_eq!(nic.tx.bell.get::<u16>(0), 0);
    nic.tx.dma.set(160, 0u16);
    assert!(nic.send(&[2; 1514]));
    assert_eq!(nic.tx.bell.get::<u16>(0), 1);
    assert!(!nic.send(&[3; 1514]));
    assert_eq!(nic.tx.dma.get::<u16>(130), 1);
    nic.tx.dma.set(164, 1u32);
    nic.tx.dma.set(162, 1u16);
    assert!(nic.ready());
    assert!(nic.send(&[3; 1514]));
    assert!(!nic.ready());
    assert_eq!(nic.tx.dma.get::<u8>(256 + HEADER + 1513), 1);
    assert_eq!(nic.tx.dma.get::<u8>(256 + 1536 + HEADER), 3);
    assert!(!nic.send(&[4; 14]));
}
