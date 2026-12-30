# The Depth

Depth is an experimental hardware support library for operating systems written
in Rust. It targets single-core x86-64 guests on QEMU’s Q35 machine and builds
with stable Rust and `no_std`.

Depth grew out of [quartz](https://github.com/quartz-system/quartz). While
building the OS, we kept running into work that another kernel author would
have to repeat, from finding a disk on the PCI bus to setting up a queue for
the first read. We moved that code here to see how much two very different
operating systems could share.

## Where the kernel takes over

Consider a disk read. Depth finds the VirtIO device, sets up the queue,
submits a request and checks for completion. Your kernel decides who can
read the disk, where the memory comes from and what runs while the disk is busy.

That’s what we mean by a **passive driver**. The caller drives the operation.
A kernel can poll during early boot and later put the same driver behind a
storage service.

## What’s here

| Area | Current implementation |
| --- | --- |
| [CPU and boot](x86_64.rs) | Long mode entry, interrupt setup, COM1 and idle handling |
| [VirtIO transport](virtio.rs) | Modern PCI device discovery and split queues |
| [Storage](block.rs) | Read, write and flush, one outstanding request |
| [Networking](net.rs) | Ethernet receive buffers and asynchronous transmission |
| [Display and input](media.rs) | Standard VGA and translated PS/2 input |
| [Graphics](gpu.rs) | VirtIO GPU scanout and [VirGL commands](virgl.rs) |
| [Sound](sound.rs) | VirtIO stereo playback |
| [Console](console.rs) | VirtIO serial output |

## Build and test

From the repository root, with stable Rust installed through rustup, build the
freestanding library directly with `rustc`. There are no Cargo dependencies.

```sh
rustup target add x86_64-unknown-none
rustc --edition 2024 --target x86_64-unknown-none \
    --crate-name depth --crate-type rlib x86_64.rs -o libdepth.rlib
```

Run the unit tests on an x86-64 Linux host without booting a guest.

```sh
rustc --edition 2024 --test x86_64.rs -o depth-tests
./depth-tests
```

The tests exercise driver logic in memory. For a working guest integration,
see the [Quartz build tool](https://github.com/quartz-system/quartz/blob/main/tools/proof.rs).
The library alone does not produce a bootable image.

## Trying it in another kernel

Start with [the block driver](block.rs). Once your kernel has opened a device
and checked that it has at least one sector, a read takes two steps.

```rust
use depth::block::{Block, Op};

fn start_read(disk: &mut Block) -> bool {
    disk.submit(Op::Read, 0, &[0; 512])
}

fn check_read(disk: &mut Block, sector: &mut [u8; 512]) -> Option<bool> {
    disk.poll(sector)
}
```

If submission succeeds, call `check_read` from your event loop. While the
request is outstanding, `None` means you can do other work and check again.
On `Some(true)`, the buffer contains sector zero. Treat `Some(false)` as a
device error.

**Check the memory assumptions before calling any driver.** For example,
`Block::open` assumes exclusive PCI access, a trusted Q35 bus zero, a
supervisor identity mapping of the upper GiB of the 32-bit address space,
and a dedicated identity-mapped DMA page that stays reserved permanently.
A temporary stack buffer won’t do.

Quartz is the reference consumer. The boot assembly still calls a symbol
named `kernel`, and the drivers assume coherent DMA. Expect integration work
if your kernel uses different boot conventions, address mappings or interrupt
handling. General PC hardware support and a stable API are still open work.

If you’re trying Depth in another OS, [open an issue](https://github.com/parallel-minds0/depth/issues)
with your target, the driver you tried and the first Quartz assumption you
had to change. That’s especially useful for deciding what to separate next.
