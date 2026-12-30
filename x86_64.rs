// Single-core x86-64 bring-up. The host supplies the initial page map.
#![no_std]
pub mod block;
pub mod console;
pub mod net;
pub mod media;
pub mod gpu;
pub mod sound;

/// Drain available COM1 bytes without blocking the scheduler.
/// # Safety
/// Caller owns the UART.
pub unsafe fn serial_read(out: &mut [u8]) -> usize {
    unsafe fn input(port: u16) -> u8 {
        let byte;
        unsafe { asm!("in al, dx", in("dx") port, out("al") byte) }
        byte
    }
    let mut n = 0;
    while n < out.len() && unsafe { input(0x3fd) } & 1 != 0 {
        out[n] = unsafe { input(0x3f8) };
        n += 1;
    }
    n
}
/// # Safety
/// The caller owns COM1.
pub unsafe fn serial_ready() -> bool {
    let status: u8;
    unsafe { asm!("in al, dx", in("dx") 0x3fdu16, out("al") status) }
    status & 1 != 0
}

/// Sleep only after checking all armed sources with interrupts masked.
/// # Safety
/// Single CPU, installed gates, exclusive PIC and COM1 access.
pub unsafe fn idle(nic: Option<&net::Net>, serial: bool) {
    unsafe {
        let mut mask = 0xfe;
        if let Some(irq) = nic.and_then(net::Net::arm) {
            out(0xa1, !(1 << (irq - 8)));
            mask &= !4;
        }
        if serial {
            out(0x3fc, 0x0b);
            out(0x3f9, 1);
            mask &= !16;
        }
        out(0x21, mask);
        if !nic.is_some_and(net::Net::ready) && !(serial && serial_ready()) {
            asm!("sti", "hlt", "cli");
        }
        out(0x21, 0xfe);
        out(0xa1, 0xff);
        if serial {
            out(0x3f9, 0);
        }
        if let Some(net) = nic {
            net.disarm();
        }
    }
}

mod virtio;
use core::arch::{asm, global_asm};

global_asm!(
    r#"
.section .text.boot,"ax"
.code32
.global enter_long_mode
enter_long_mode:
    mov cr3, eax
    mov eax, cr4
    or eax, 0x620
    mov cr4, eax
    mov ecx, 0xc0000080
    rdmsr
    or eax, 0x901
    wrmsr
    lgdt [gdt_pointer]
    mov eax, cr0
    and eax, -5
    or eax, 0x80010002
    mov cr0, eax
    .byte 0xea
    .long long_mode
    .word 8
.code64
long_mode:
    mov ax, 16
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov edi, ebx
    call kernel
    ud2

.balign 8
gdt:
    .quad 0, 0x00af9a000000ffff, 0x00cf92000000ffff
    .quad 0x00cff2000000ffff, 0x00affa000000ffff
task_descriptor:
    .quad 0,0
gdt_pointer:
    .short 55
    .long gdt
"#
);

unsafe fn msr(index: u32, value: u64) {
    unsafe {
        asm!("wrmsr", in("ecx") index, in("eax") value as u32, in("edx") (value >> 32) as u32)
    }
}

// Single-CPU privilege stack. In long mode RSP0 starts four bytes into the TSS.
global_asm!(
    r#"
.section .data,"aw"
.balign 16
    .zero 12
task_state:
    .long 0
.global privilege_stack
privilege_stack:
    .quad 0
    .zero 90
    .short 104
"#
);

unsafe extern "C" {
    static task_state: u8;
    static mut task_descriptor: u64;
}

#[repr(C, packed)]
struct Idtr {
    limit: u16,
    base: usize,
}

static mut GATES: [u128; 48] = [0; 48];

/// Install once at boot with interrupts off. The host must set privilege_stack
/// before entering ring 3. All handlers must reside in supervisor mappings.
pub unsafe fn install_gates(
    syscall: usize,
    fault: usize,
    with_error: usize,
    timer: usize,
    device: usize,
) {
    unsafe {
        let base = &raw const task_state as u64;
        assert!(base < 0x1000000);
        (&raw mut task_descriptor).write(0x890000000067 | (base << 16));
        asm!("ltr ax", in("ax") 40u16);
        for vector in 0..48 {
            let has_error = matches!(vector, 8 | 10..=14 | 17 | 21 | 29 | 30);
            let handler = if vector == 32 {
                timer
            } else if vector > 32 {
                device
            } else if has_error {
                with_error
            } else {
                fault
            } as u128;
            GATES[vector] = 0x8e0000080000 | (handler & 0xffff) | ((handler & !0xffff) << 32);
        }
        let table = Idtr {
            limit: 767,
            base: &raw const GATES as usize,
        };
        asm!("lidt [{}]", in(reg) &table);
        msr(0xc0000081, 8 << 32);
        msr(0xc0000082, syscall as u64);
        msr(0xc0000084, u32::MAX as u64);
    }
}

/// Requires ownership of the selected I/O port.
pub unsafe fn out(port: u16, byte: u8) {
    unsafe { asm!("out dx, al", in("dx") port, in("al") byte) }
}

/// Configure the legacy Q35 interrupt controllers for a 100 Hz PIT tick.
/// The host owns the PIC and must have installed vector 32 with interrupts off.
pub unsafe fn start_ticks() {
    unsafe {
        for (port, value) in [
            (0x20, 0x11),
            (0xa0, 0x11), // initialize both PICs
            (0x21, 32),
            (0xa1, 40), // IRQ vector bases
            (0x21, 4),
            (0xa1, 2), // cascade on IRQ2
            (0x21, 1),
            (0xa1, 1), // 8086 mode
            (0x21, 0xfe),
            (0xa1, 0xff), // only IRQ0 enabled
            (0x43, 0x34),
            (0x40, 0x9c),
            (0x40, 0x2e), // divisor 11932
        ] {
            out(port, value);
        }
    }
}

/// Switch to an aligned physical page root. Both maps must cover the executing
/// kernel and its stack at the same addresses. Return the previous root.
pub unsafe fn switch_root(root: usize) -> usize {
    let previous;
    unsafe {
        asm!("mov {old}, cr3", "mov cr3, {new}", old=out(reg) previous, new=in(reg) root, options(nostack));
    }
    previous
}
