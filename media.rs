//! Q35 standard VGA and translated PS/2 input. Single foreground client.
use crate::{out, virtio::config};
use core::arch::asm;

static mut MODE: [u16; 2] = [0, 0];
static mut BASE: usize = 0;
/// # Safety
/// Exclusive VGA access, identity mapped PCI aperture, serialized calls.
pub unsafe fn video(mode: [u16; 2], offset: usize, data: &[u8]) -> bool {
    let [w, h] = mode;
    if !(320..=1920).contains(&w) || w % 8 != 0 || !(200..=1080).contains(&h) {
        return false;
    }
    let size = w as usize * h as usize * 4;
    if offset > size || data.len() > size - offset {
        return false;
    }
    unsafe {
        if BASE == 0 {
            let Some(id) = (0..256)
                .map(|n| 0x80000000 | (n << 8))
                .find(|&id| config(id, 0) == 0x11111234)
            else {
                return false;
            };
            let base = config(id, 16) & !15;
            if !(0xc0000000..=0xff000000).contains(&base) {
                return false;
            }
            BASE = base as usize;
        }
        if MODE != mode {
            for (index, value) in [(4u16, 0u16), (1, w), (2, h), (3, 32), (4, 0x41)] {
                asm!("out dx,ax",in("dx")0x1ceu16,in("ax")index);
                asm!("out dx,ax",in("dx")0x1cfu16,in("ax")value);
            }
            MODE = mode;
        }
        core::ptr::copy_nonoverlapping(data.as_ptr(), (BASE + offset) as *mut u8, data.len());
    }
    true
}

fn byte(port: u16) -> u8 {
    let b;
    unsafe { asm!("in al,dx",in("dx")port,out("al")b) }
    b
}
#[derive(Default)]
pub struct Input {
    ready: bool,
    mouse: [u8; 3],
    used: usize,
    extended: bool,
}
impl Input {
    /// # Safety
    /// Caller owns the keyboard controller.
    pub unsafe fn poll(&mut self, data: &mut [u8]) -> i32 {
        if data.len() < 8 {
            return -1;
        }
        if !self.ready {
            for (port, b) in [(0x64, 0xa8), (0x64, 0xd4), (0x60, 0xf4)] {
                if !(0..10000).any(|_| byte(0x64) & 2 == 0) {
                    return -1;
                }
                unsafe { out(port, b) }
            }
            self.ready = true;
        }
        for _ in 0..32 {
            let status = byte(0x64);
            if status & 1 == 0 {
                return 0;
            }
            let b = byte(0x60);
            if status & 32 == 0 {
                if b == 0xe0 {
                    self.extended = true;
                    continue;
                }
                let key = (b & 127) | if self.extended { 128 } else { 0 };
                self.extended = false;
                data[..8].copy_from_slice(&[1, key, (b < 128) as u8, 0, 0, 0, 0, 0]);
                return 8;
            }
            if self.used == 0 && (b == 0xfa || b & 8 == 0) {
                continue;
            }
            self.mouse[self.used] = b;
            self.used += 1;
            if self.used == 3 {
                self.used = 0;
                let [flags, x, y] = self.mouse;
                let dx = x as i16 - ((flags as i16 & 16) << 4);
                let dy = ((flags as i16 & 32) << 3) - y as i16;
                data[..4].copy_from_slice(&[2, 0, 0, flags & 7]);
                data[4..6].copy_from_slice(&dx.to_le_bytes());
                data[6..8].copy_from_slice(&dy.to_le_bytes());
                return 8;
            }
        }
        0
    }
}

/// # Safety
/// Trusted Q35 machine with a dedicated 16 MiB ivshmem-plain BAR on bus zero.
pub unsafe fn graphics_mailbox() -> Option<*mut u8> {
    let id = (0..256)
        .map(|n| 0x80000000 | (n << 8))
        .find(|&id| config(id, 0) == 0x11101af4)?;
    let base = config(id, 24) & !15;
    (config(id, 28) == 0 && base >= 0xc0000000 && base % 0x1000000 == 0).then_some(base as *mut u8)
}
