//! Modern VirtIO PCI discovery and eight-entry split queues on Q35.
use core::{
    arch::asm,
    ptr::{read_volatile, write_volatile},
};
pub(crate) fn config(id: u32, offset: u32) -> u32 {
    let value;
    unsafe {
        asm!("out dx,eax","mov dx,0xcfc","in eax,dx",inout("dx") 0xcf8u16=>_,inout("eax") (id|offset)=>value);
    }
    value
}

pub(crate) struct Registers(pub usize);
impl Registers {
    pub fn get<T: Copy>(&self, offset: usize) -> T {
        unsafe { read_volatile((self.0 + offset) as *const T) }
    }
    pub fn set<T>(&self, offset: usize, value: T) {
        unsafe { write_volatile((self.0 + offset) as *mut T, value) }
    }
}

// Walk the capability list only on the selected PCI function.
fn region(id: u32, kind: u32, size: u32) -> Option<(Registers, u32, u32)> {
    let mut p = config(id, 0x34) & 255;
    for _ in 0..48 {
        if !(64..=240).contains(&p) || p % 4 != 0 {
            break;
        }
        let cap = config(id, p);
        if cap & 255 == 9 && cap >> 24 == kind {
            let len = cap >> 16 & 255;
            let bar = config(id, p + 4) & 255;
            if bar > 5 || len < 16 || p + len > 256 {
                return None;
            }
            let base = config(id, 16 + 4 * bar);
            if base & 1 != 0 || (base & 6 == 4 && (bar == 5 || config(id, 20 + 4 * bar) != 0)) {
                return None;
            }
            let start = (base & !15).checked_add(config(id, p + 8))?;
            let span = config(id, p + 12);
            start.checked_add(span)?;
            if start < 0xc0000000 || start % 4 != 0 || span < size {
                return None;
            }
            let stride = if kind == 2 {
                if len < 20 {
                    return None;
                }
                config(id, p + 16)
            } else {
                0
            };
            return Some((Registers(start as usize), span, stride));
        }
        p = cap >> 8 & 255;
    }
    None
}

#[repr(align(4096))]
pub struct Page(pub [u8; 4096]);

pub struct Device {
    pub pci: u32,
    common: Registers,
    notify: Registers,
    span: u32,
    stride: u32,
    pub config: Registers,
}
impl Device {
    pub unsafe fn open(device: u32, features: u32, reject: u32) -> Option<Self> {
        let mut devices = (0..256)
            .map(|n| 0x80000000 | (n << 8))
            .filter(|&id| config(id, 0) == device);
        let id = devices.next()?;
        if devices.next().is_some() {
            return None;
        }
        let (c, _, _) = region(id, 1, 56)?;
        let (notify, span, stride) = region(id, 2, 2)?;
        let (dev, _, _) = region(id, 4, if device == 0x10421af4 { 8 } else { 6 })?;
        let command = config(id, 4) as u16 | 0x406;
        unsafe {
            asm!("out dx,eax","mov dx,0xcfc","mov ax,cx","out dx,ax",inout("dx") 0xcf8u16=>_,inout("eax") (id|4)=>_,in("cx") command);
        }
        c.set(20, 0u8);
        if !(0..10000).any(|_| c.get::<u8>(20) == 0) {
            return None;
        }
        c.set(20, 1u8);
        c.set(20, 3u8);
        // Require VERSION_1 and the driver-specific feature set.
        for (bank, required) in [(0u32, features), (1, 1)] {
            c.set(0, bank);
            let offered = c.get::<u32>(4);
            if offered & required != required || (bank == 0 && offered & reject != 0) {
                return None;
            }
            c.set(8, bank);
            c.set(12, required);
        }
        c.set(20, 11u8);
        if c.get::<u8>(20) != 11 {
            return None;
        }

        Some(Self {
            pci: id,
            common: c,
            notify,
            span,
            stride,
            config: dev,
        })
    }
    // Q35 firmware routes legacy PCI interrupts through the slave PIC.
    pub fn interrupt(&self) -> Option<(Registers, u8)> {
        let irq = config(self.pci, 0x3c) as u8;
        if !matches!(irq, 10 | 11) {
            return None;
        }
        let isr = region(self.pci, 3, 1)?.0;
        let command = config(self.pci, 4) as u16 & !0x400;
        unsafe {
            asm!("out dx,eax","mov dx,0xcfc","mov ax,cx","out dx,ax",inout("dx") 0xcf8u16=>_,inout("eax") (self.pci|4)=>_,in("cx") command);
        }
        Some((isr, irq))
    }

    pub unsafe fn queue(&self, id: u16, page: *mut Page) -> Option<(Registers, Registers)> {
        let c = &self.common;
        let (span, stride) = (self.span, self.stride);
        c.set(22, id);
        if c.get::<u16>(24) < 8 {
            return None;
        }
        c.set(24, 8u16);
        let offset = u32::from(c.get::<u16>(30)).checked_mul(stride)?;
        if offset > span - 2 || offset % 2 != 0 {
            return None;
        }
        unsafe {
            page.write_bytes(0, 1);
        }
        let dma = Registers(page as usize);
        dma.set(128, 1u16); // suppress interrupts
        for (field, addr) in [(32, 0), (40, 128), (48, 160)] {
            let bus = (dma.0 + addr) as u64;
            c.set(field, bus as u32);
            c.set(field + 4, (bus >> 32) as u32);
        }
        c.set(28, 1u16);

        Some((dma, Registers(self.notify.0 + offset as usize)))
    }
    pub fn start(&self) {
        self.common.set(20, 15u8);
    }
}
