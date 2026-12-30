//! VirtIO serial port one, output only. Keep one descriptor in flight.
pub use crate::virtio::Page;
use crate::virtio::{Device, Registers};
use core::sync::atomic::{Ordering, fence};

// Fixed QEMU layout. MULTIPORT exposes port one's transmit queue at index 5.
pub const MAX_WRITE: usize = 4096 - 256;
const TX: u16 = 5;
pub struct Console {
    dma: Registers,
    notify: Registers,
    index: u16,
}
impl Console {
    /// # Safety
    /// Caller owns PCI discovery and a permanently reserved identity-mapped page.
    pub unsafe fn open(page: *mut Page) -> Option<Self> {
        let device = unsafe { Device::open(0x10431af4, 2, 0)? };
        let (dma, notify) = unsafe { device.queue(TX, page)? };
        dma.set(0, (dma.0 + 256) as u64);
        device.start();
        Some(Self {
            dma,
            notify,
            index: 0,
        })
    }

    /// Submit one complete frame. The caller retains it if the port is busy.
    pub fn try_write(&mut self, bytes: &[u8]) -> bool {
        if bytes.is_empty() {
            return true;
        }
        if bytes.len() > MAX_WRITE || self.dma.get::<u16>(162) != self.index {
            return false;
        }
        fence(Ordering::Acquire);
        unsafe {
            core::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                (self.dma.0 + 256) as *mut u8,
                bytes.len(),
            )
        };
        self.dma.set(8, bytes.len() as u32);
        // The zeroed available ring always points at descriptor zero.
        self.index = self.index.wrapping_add(1);
        fence(Ordering::Release);
        self.dma.set(130, self.index);
        fence(Ordering::SeqCst);
        self.notify.set(0, TX);
        true
    }
}

#[test]
fn busy_port_preserves_frame_until_completion() {
    let mut page = Page([0; 4096]);
    let mut bell = 0u16;
    let mut port = Console {
        dma: Registers(page.0.as_mut_ptr() as usize),
        notify: Registers((&raw mut bell) as usize),
        index: u16::MAX,
    };
    port.dma.set(162, u16::MAX);
    assert!(!port.try_write(&[0; MAX_WRITE + 1]));
    assert!(port.try_write(b"first"));
    assert_eq!(bell, TX);
    assert!(!port.try_write(b"next"));
    assert_eq!(&page.0[256..261], b"first");
    assert_eq!(port.dma.get::<u16>(130), 0);
    port.dma.set(162, 0u16);
    assert!(port.try_write(b"next"));
    assert_eq!(port.dma.get::<u32>(8), 4);
    assert_eq!(&page.0[256..260], b"next");
}
