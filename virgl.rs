// VirGL fixed-function backend. Only the driver emits device commands and shader text.
use super::Display;
// Bound individual submissions independently of the scanout resolution.
const COMMAND_BYTES: usize = 1 << 20;
// Keep texture metadata outside the DMA readback area.
pub(super) const TABLE: usize = 16384 * 8;
// Per texture: charged size exponent, base width/height, uploaded-level mask, padding.
fn slot(id: u32) -> usize {
    super::CAPACITY + id as usize * 8
}
fn sampler(min: u32, mag: u32, wrap: u32) -> u32 {
    let mip = match min {
        0x2700 | 0x2701 => 0,
        0x2702 | 0x2703 => 1,
        _ => 2,
    };
    0x5000 + (wrap & 3) + 4 * (mag & 1) + 8 * (min & 1) + 16 * mip
}
const TEXTURE_BUDGET: u32 = 256 << 20;
const VERTEX_BYTES: u32 = 16 << 20;
const VS: &str = "VERT
DCL IN[0..2]
DCL OUT[0], POSITION
DCL OUT[1], GENERIC[0]
DCL OUT[2], GENERIC[1]
MOV OUT[0], IN[0]
MOV OUT[0].y, -IN[0]
MOV OUT[1], IN[1]
MOV OUT[2], IN[2]
END
";
const COLOR: &str = "FRAG
DCL IN[0], GENERIC[0], PERSPECTIVE
DCL OUT[0], COLOR
MOV OUT[0], IN[0]
END
";

// Fixed TGSI fragments only. Build at most one shader per pair of unit modes.
const FRAGMENT: &str = "FRAG
DCL IN[0], GENERIC[0], PERSPECTIVE
DCL IN[1], GENERIC[1], PERSPECTIVE
DCL SAMP[0]
DCL SAMP[1]
DCL SVIEW[0], 2D, FLOAT
DCL SVIEW[1], 2D, FLOAT
DCL OUT[0], COLOR
DCL TEMP[0..3]
IMM[0] FLT32 {0.0, 0.5, 1.0, 0.0}
MOV TEMP[0], IN[0]
";
const COMBINE: [&str; 5] = [
    "",
    "MUL TEMP[0], TEMP[0], TEMP[1]\n",
    "MOV TEMP[0], TEMP[1]\n",
    "ADD_SAT TEMP[0].xyz, TEMP[0], TEMP[1]\nMUL TEMP[0].w, TEMP[0], TEMP[1]\n",
    "LRP TEMP[0].xyz, TEMP[1].wwww, TEMP[1], TEMP[0]\n",
];
// Sample the uncorrected color buffer once and look up each output channel.
const GAMMA: &str = "FRAG
DCL IN[1], GENERIC[1], PERSPECTIVE
DCL SAMP[0]
DCL SAMP[1]
DCL SVIEW[0], 2D, FLOAT
DCL SVIEW[1], 2D, FLOAT
DCL OUT[0], COLOR
DCL TEMP[0..1]
TEX TEMP[0], IN[1], SAMP[0], 2D
TEX TEMP[1], TEMP[0].xxxx, SAMP[1], 2D
MOV OUT[0].x, TEMP[1]
TEX TEMP[1], TEMP[0].yyyy, SAMP[1], 2D
MOV OUT[0].y, TEMP[1]
TEX TEMP[1], TEMP[0].zzzz, SAMP[1], 2D
MOV OUT[0].z, TEMP[1]
MOV OUT[0].w, TEMP[0]
END
";
fn factor(v: u32) -> u32 {
    match v {
        1 => 1,
        0x300 => 2,
        0x302 => 3,
        0x304 => 4,
        0x306 => 5,
        0x308 => 6,
        0x301 => 18,
        0x303 => 19,
        0x305 => 20,
        0x307 => 21,
        _ => 17,
    }
}
#[derive(Default)]
pub(super) struct Render {
    used: usize,
    pub(super) ready: bool,
    base: u32,
    primitive: u32,
    count: u32,
    vertices: u32,
    start: usize,
    saved: [[u32; 12]; 3],
    texture_bytes: u32,
    shaders: u64,
    pixel_code: u32,
    gamma: bool,
    snapshot: u32,
    reply: Option<(usize, usize)>,
    image: u32,
    width: u32,
    offset: u32,
    left: u32,
    level: u32,
}
type Result = core::result::Result<(), ()>;
impl Display {
    fn resource(
        &mut self,
        id: u32,
        target: u32,
        format: u32,
        bind: u32,
        w: u32,
        h: u32,
        levels: u32,
    ) -> Result {
        if self.command(
            0x204,
            &[id, target, format, bind, w, h, 1, 1, levels, 0, 0, 0],
        ) && self.command(0x202, &[id, 0])
        {
            Ok(())
        } else {
            Err(())
        }
    }
    pub fn accelerated(&self) -> bool {
        self.render.is_some() && !self.failed
    }
    pub fn read_pixels(&mut self, out: &mut [u8]) -> Option<i32> {
        let (offset, len) = self.render.as_mut()?.reply.take()?;
        if self.failed || len != out.len() {
            return Some(-1);
        }
        out.copy_from_slice(&self.frame[offset..offset + len]);
        Some(len as i32)
    }
    pub fn draw(&mut self, mode: [u16; 2], bytes: &[u8]) -> bool {
        let Some(mut r) = self.render.take() else {
            return false;
        };
        let ok = !self.failed && r.decode(self, mode, bytes).is_ok();
        self.failed = !ok;
        self.render = Some(r);
        ok
    }
}
impl Render {
    fn submit(&mut self, d: &mut Display) -> Result {
        if self.used != 0 && !d.command(0x207, &[self.used as u32, 0]) {
            return Err(());
        }
        self.used = 0;
        Ok(())
    }
    fn emit(&mut self, d: &mut Display, op: u32, body: &[u32]) -> Result {
        let n = body.len();
        if self.used + 4 + 4 * n > COMMAND_BYTES {
            self.submit(d)?
        }
        let header = op | ((n as u32) << 16);
        for value in core::iter::once(&header).chain(body) {
            d.frame[self.used..self.used + 4].copy_from_slice(&value.to_le_bytes());
            self.used += 4;
        }
        Ok(())
    }
    fn shader(&mut self, d: &mut Display, id: u32, stage: u32, parts: &[&str]) -> Result {
        let mut words = [0u32; 320];
        if parts.iter().map(|part| part.len()).sum::<usize>() >= (words.len() - 5) * 4 {
            return Err(());
        }
        let mut n = 0;
        for part in parts {
            for b in part.bytes() {
                words[5 + n / 4] |= (b as u32) << (8 * (n % 4));
                n += 1;
            }
        }
        words[..5].copy_from_slice(&[id, stage, n as u32 + 1, 256, 0]);
        self.emit(d, 0x401, &words[..5 + (n + 1).div_ceil(4)])
    }
    // Decode bounded QG1 arithmetic into driver-owned instructions.
    fn pixel_program(&mut self, d: &mut Display, code: u32) -> Result {
        const ID: u32 = 0x5300;
        if self.pixel_code != code {
            let mut bytes = code;
            let inputs = ["IN[0]", "IN[1]", "TEMP[0]", "TEMP[1]"];
            let mut parts = [""; 34];
            parts[0] = FRAGMENT;
            for i in 0..3 {
                let op = bytes & 15;
                let a = ((bytes >> 4) & 3) as usize;
                let b = ((bytes >> 6) & 3) as usize;
                if a >= 2 + i || b >= 2 + i {
                    return Err(());
                }
                bytes >>= 8;
                let cmd = match op {
                    2 | 5 => "MUL ",
                    3 | 4 => "ADD ",
                    6 => "MIN ",
                    7 | 13 => "MAX ",
                    8 => "MAX_SAT ",
                    9 => "POW ",
                    14 => "DP3 ",
                    15 => "DP4 ",
                    12 => "DIV ",
                    _ => return Err(()),
                };
                let dest = if bytes == 0 {
                    "OUT[0]"
                } else {
                    inputs.get(i + 2).ok_or(())?
                };
                let start = 1 + 11 * i;
                if op == 5 {
                    parts[start..start + 4].copy_from_slice(&[
                        "DP3 TEMP[2], ",
                        inputs[a],
                        ", ",
                        inputs[a],
                    ]);
                }
                let start = start + 4;
                parts[start..start + 7].copy_from_slice(&[
                    if op == 5 {
                        "\nRSQ TEMP[2], TEMP[2].xxxx\nMUL "
                    } else {
                        cmd
                    },
                    dest,
                    ", ",
                    inputs[a],
                    if op == 4 || op == 13 { ", -" } else { ", " },
                    if op == 5 {
                        "TEMP[2]"
                    } else if op == 13 {
                        inputs[a]
                    } else {
                        inputs[b]
                    },
                    if bytes == 0 { "\nEND\n" } else { "\n" },
                ]);
                if bytes == 0 {
                    break;
                }
            }
            if self.pixel_code != 0 {
                self.emit(d, 31, &[4, 1])?;
                self.emit(d, 0x403, &[ID])?;
            }
            self.shader(d, ID, 1, &parts)?;
            self.pixel_code = code;
        }
        self.emit(d, 31, &[ID, 1])
    }
    fn fragment(&mut self, d: &mut Display, [a, b]: [usize; 2]) -> Result {
        let key = (a + 5 * b) as u32;
        if key == 0 {
            return self.emit(d, 31, &[4, 1]);
        }
        let id = 0x5100 + key;
        if self.shaders & (1 << key) == 0 {
            self.shader(
                d,
                id,
                1,
                &[
                    FRAGMENT,
                    if a == 0 {
                        ""
                    } else {
                        "TEX TEMP[1], IN[1], SAMP[0], 2D\n"
                    },
                    COMBINE[a],
                    if b == 0 {
                        ""
                    } else {
                        "TEX TEMP[1], IN[1].zwxy, SAMP[1], 2D\n"
                    },
                    COMBINE[b],
                    "MOV OUT[0], TEMP[0]\nEND\n",
                ],
            )?;
            self.shaders |= 1 << key;
        }
        self.emit(d, 31, &[id, 1])
    }
    fn init(&mut self, d: &mut Display, mode: [u16; 2]) -> Result {
        let [w, h] = mode.map(u32::from);
        if !d.command(0x200, &[0; 18]) {
            return Err(());
        }
        d.resource(2, 2, 1, 2 | 8, w, h, 0)?;
        d.resource(3, 2, 20, 1, w, h, 0)?;
        d.resource(4, 0, 64, 16, VERTEX_BYTES, 1, 0)?;
        self.emit(d, 0x801, &[1, 2, 1, 0, 0])?;
        self.emit(d, 0x801, &[2, 3, 20, 0, 0])?;
        self.emit(d, 5, &[1, 2, 1])?;
        self.shader(d, 3, 0, &[VS])?;
        self.shader(d, 4, 1, &[COLOR])?;
        for i in 0..48 {
            let flags = if i & 1 == 0 { 2 } else { 0 }
                | if i & 2 == 0 { 16 } else { 0 }
                | ((i >> 2) & 1) << 13
                | ((i >> 3) & 1) << 9
                | (i >> 4) << 11;
            self.emit(
                d,
                0x701,
                &[0x5000 + i, flags, 0, 0, 12f32.to_bits(), 0, 0, 0, 0],
            )?;
        }
        self.emit(d, 31, &[3, 0])?;
        self.emit(d, 31, &[4, 1])?;
        self.emit(d, 0x501, &[5, 0, 0, 0, 31, 16, 0, 0, 31, 32, 0, 0, 31])?;
        self.emit(d, 0x502, &[5])?;
        self.emit(d, 6, &[48, 0, 4])?;
        self.emit(d, 0x101, &[6, 0, 0, 15 << 27, 0, 0, 0, 0, 0, 0, 0])?;
        self.emit(d, 0x102, &[6])?;
        self.emit(
            d,
            0x201,
            &[
                7,
                2 | 1 << 29,
                1f32.to_bits(),
                0,
                0,
                1f32.to_bits(),
                0,
                0,
                0,
            ],
        )?;
        self.emit(d, 0x202, &[7])?;
        self.emit(d, 0x301, &[8, 0, 0, 0, 0])?;
        self.emit(d, 0x302, &[8])?;
        let x = (w as f32 * 0.5).to_bits();
        let y = (h as f32 * 0.5).to_bits();
        let z = 0.5f32.to_bits();
        self.emit(d, 4, &[0, x, y, z, x, y, z])?;
        self.emit(d, 7, &[7, 0, 0, 0, 0, 0, 0x3ff00000, 0])?;
        self.submit(d)?;
        if !d.command(0x103, &[0, 0, w, h, 0, 2]) {
            return Err(());
        }
        d.mode = mode;
        d.frame[super::CAPACITY..].fill(0);
        self.ready = true;
        Ok(())
    }
    fn delete(&mut self, d: &mut Display, id: u32) -> Result {
        if id >= 16384 {
            return Err(());
        }
        let slot = slot(id);
        let charge = d.frame[slot];
        if charge != 0 {
            self.emit(d, 0x603, &[id + 32])?;
            self.submit(d)?;
            if !d.command(0x203, &[id + 32, 0]) || !d.command(0x102, &[id + 32, 0]) {
                return Err(());
            }
            self.texture_bytes -= 1 << charge;
            d.frame[slot] = 0;
        }
        Ok(())
    }
    fn texture(&mut self, d: &mut Display, s: &[u32]) -> Result {
        let (id, w, h, l) = (s[1], s[2], s[3], s[4]);
        if id >= 16384 || w == 0 || w > 4096 || h == 0 || h > 4096 || l > 12 {
            return Err(());
        }
        self.width = w;
        self.left = w * h;
        self.offset = 0;
        self.level = l;
        self.image = id + 32;
        let at = slot(id);
        if l == 0 {
            self.delete(d, id)?;
            let last = w.max(h).ilog2();
            let mut size = 0;
            for i in 0..=last {
                size += 4 * (w >> i).max(1) * (h >> i).max(1)
            }
            let size = size.max(4096).next_power_of_two();
            if size > TEXTURE_BUDGET - self.texture_bytes {
                return Err(());
            }
            d.resource(id + 32, 2, 1, 8, w, h, last)?;
            self.texture_bytes += size;
            d.frame[at] = size.ilog2() as u8;
            d.frame[at + 1..at + 3].copy_from_slice(&(w as u16).to_le_bytes());
            d.frame[at + 3..at + 5].copy_from_slice(&(h as u16).to_le_bytes());
            d.frame[at + 5..at + 7].fill(0);
        } else {
            let dim = |i: usize| u16::from_le_bytes([d.frame[at + i], d.frame[at + i + 1]]) as u32;
            let (bw, bh) = (dim(1), dim(3));
            if d.frame[at] == 0
                || l > bw.max(bh).ilog2()
                || w != (bw >> l).max(1)
                || h != (bh >> l).max(1)
            {
                return Err(());
            }
        }
        let mask = u16::from_le_bytes([d.frame[at + 5], d.frame[at + 6]]);
        let next = mask | (1 << l);
        d.frame[at + 5..at + 7].copy_from_slice(&next.to_le_bytes());
        // Only expose the contiguous chain, including when mips arrive out of order.
        if mask.trailing_ones() == next.trailing_ones() {
            return Ok(());
        }
        if l != 0 {
            self.emit(d, 0x603, &[id + 32])?
        }
        self.emit(
            d,
            0x601,
            &[
                id + 32,
                id + 32,
                1 | (2 << 24),
                0,
                (next.trailing_ones() - 1) << 8,
                0x688,
            ],
        )
    }
    fn upload(&mut self, d: &mut Display, mut pixels: &[u32]) -> Result {
        if pixels.len() > self.left as usize {
            return Err(());
        }
        self.left -= pixels.len() as u32;

        while !pixels.is_empty() {
            let x = self.offset % self.width;
            let w = (self.width - x).min(pixels.len() as u32);
            let h = if w == self.width {
                pixels.len() as u32 / w
            } else {
                1
            };
            let n = (w * h) as usize;
            self.inline(
                d,
                &[
                    self.image,
                    self.level,
                    2,
                    w * 4,
                    0,
                    x,
                    self.offset / self.width,
                    0,
                    w,
                    h,
                    1,
                ],
                &pixels[..n],
            )?;
            pixels = &pixels[n..];
            self.offset += n as u32;
        }
        Ok(())
    }
    fn inline(&mut self, d: &mut Display, head: &[u32; 11], data: &[u32]) -> Result {
        if self.used + 48 + data.len() * 4 > COMMAND_BYTES {
            self.submit(d)?
        }
        let p = self.used;
        self.emit(d, 9, head)?;
        d.frame[p..p + 4].copy_from_slice(&(9 | ((11 + data.len() as u32) << 16)).to_le_bytes());
        let end = self.used + data.len() * 4;
        d.frame[self.used..end].copy_from_slice(unsafe {
            core::slice::from_raw_parts(data.as_ptr().cast(), data.len() * 4)
        });
        self.used = end;
        Ok(())
    }
    fn state(&mut self, d: &mut Display, s: &[u32]) -> Result {
        self.emit(d, 0x203, &[7])?;
        let f = s[2];
        let flag = |n: u32| (f >> n) & 1u32;
        let cull: u32 = if f & 16 == 0 {
            0
        } else {
            match s[10] {
                0x404 => 1,
                0x405 => 2,
                _ => 3,
            }
        };
        let wire = (s[44] >> 1) & 1;
        let raster = wire << 10
            | wire << 12
            | 2u32
            | 1 << 15
            | 1 << 29
            | cull << 8
            | flag(5) << 14
            | flag(7) << 20;
        self.emit(
            d,
            0x201,
            &[7, raster, 1f32.to_bits(), 0, 0, s[43], s[17], s[16], 0],
        )?;
        self.emit(d, 0x202, &[7])?;
        let pack = |x: u32, y: u32| {
            (x as i32).clamp(0, 65535) as u32 | ((y as i32).clamp(0, 65535) as u32) << 16
        };
        self.emit(
            d,
            15,
            &[
                0,
                pack(
                    s[28],
                    (d.mode[1] as u32).wrapping_sub(s[29]).wrapping_sub(s[31]),
                ),
                pack(
                    s[28].wrapping_add(s[30]),
                    (d.mode[1] as u32).wrapping_sub(s[29]),
                ),
            ],
        )?;
        if s[0] == 4 {
            let mask = (s[1] >> 8 & 1) | (s[1] >> 9 & 2) | (s[1] >> 12 & 4);
            let [a, r, g, b] = s[11].to_be_bytes().map(|x| (x as f32 / 255.).to_bits());
            let depth = (f32::from_bits(s[12]) as f64).to_bits();
            return self.emit(
                d,
                7,
                &[mask, r, g, b, a, depth as u32, (depth >> 32) as u32, s[13]],
            );
        }
        self.emit(d, 0x103, &[6])?;
        self.emit(d, 0x303, &[8])?;
        let alpha = |v: u32| factor(((v >> 16) & 0xfff).checked_sub(1).unwrap_or(v & 0xffff));
        let eq = match s[8] >> 28 {
            1 => 3,
            2 => 4,
            4 => 1,
            5 => 2,
            _ => 0,
        };
        let blend = flag(2)
            | eq << 1
            | factor(s[8] & 0xffff) << 4
            | factor(s[9] & 0xffff) << 9
            | eq << 14
            | alpha(s[8]) << 17
            | alpha(s[9]) << 22;
        let mask = (s[3] >> 16 & 1) | (s[3] >> 7 & 2) | (s[3] << 2 & 4) | (s[3] >> 21 & 8);
        self.emit(
            d,
            0x101,
            &[6, 0, 0, blend | mask << 27, 0, 0, 0, 0, 0, 0, 0],
        )?;
        self.emit(d, 0x102, &[6])?;
        let depth = flag(0) | (s[4] & 1) << 1 | (s[5] & 7) << 2 | flag(3) << 8 | (s[6] & 7) << 9;
        let stencil_op = |op: u32| match op {
            0 => 1u32,
            0x1e01..=0x1e03 => op - 0x1e00 + 1,
            0x150a => 7,
            _ => 0,
        };
        let stencil = flag(1)
            | (s[18] & 7) << 1
            | stencil_op(s[22]) << 4
            | stencil_op(s[23]) << 7
            | stencil_op(s[42]) << 10
            | (s[20] & 255) << 13
            | (s[21] & 255) << 21;
        self.emit(d, 0x301, &[8, depth, stencil, 0, s[7]])?;
        if flag(1) != 0 {
            self.emit(d, 13, &[(s[19] & 255) * 257])?
        }
        self.emit(d, 0x302, &[8])?;
        let [x, y, w, h] = [s[24], s[25], s[26], s[27]].map(|v| v as i32 as f32);
        let (near, far) = (f32::from_bits(s[14]), f32::from_bits(s[15]));
        let y = d.mode[1] as f32 - y - h;
        self.emit(
            d,
            4,
            &[
                0.,
                w / 2.,
                h / 2.,
                (far - near) / 2.,
                x + w / 2.,
                y + h / 2.,
                (near + far) / 2.,
            ]
            .map(f32::to_bits),
        )?;
        let mut views = [1, 0, 0, 0];
        let mut states = views;
        let mut modes = [0; 2];
        for (i, u) in s[32..42].chunks_exact(5).enumerate() {
            let id = u[0] as usize;
            if id > 0 && id < 16384 && d.frame[slot(id as u32)] != 0 {
                modes[i] = match u[1] {
                    0x1e01 => 2,
                    0x104 => 3,
                    0x2101 => 4,
                    _ => 1,
                };
                views[2 + i] = id as u32 + 32;
                states[2 + i] = sampler(u[2], u[3], u[4]);
            }
        }
        self.emit(d, 10, &views)?;
        self.emit(d, 18, &states)?;
        // Programmable draws carry two perspective-correct vec4 operands.
        match s[44] >> 2 {
            code @ 0x1000001..=0x1ffffff => self.pixel_program(d, code & 0xffffff)?,
            0 | 5 => self.fragment(d, modes)?,
            1 => self.emit(d, 31, &[4, 1])?,
            9 => self.fragment(d, [1, 1])?,
            op @ (10 | 11) => {
                let id = 0x5200 + op;
                let bit = 1 << (24 + op);
                if self.shaders & bit == 0 {
                    let combine = if op == 10 {
                        "ADD OUT[0], TEMP[0], TEMP[1]"
                    } else {
                        "LRP OUT[0], TEMP[1].wwww, TEMP[1], TEMP[0]"
                    };
                    self.shader(d,id,1,&[FRAGMENT,"TEX TEMP[1], IN[1], SAMP[0], 2D\nMUL TEMP[0], TEMP[0], TEMP[1]\nTEX TEMP[1], IN[1].zwxy, SAMP[1], 2D\n",combine,"\nEND\n"])?;
                    self.shaders |= bit;
                }
                self.emit(d, 31, &[id, 1])?;
            }
            25 => {
                let id = 0x5219;
                if self.shaders & (1 << 49) == 0 {
                    self.shader(
                        d,
                        id,
                        1,
                        &["FRAG
DCL IN[0], GENERIC[0], PERSPECTIVE
DCL IN[1], GENERIC[1], PERSPECTIVE
DCL SAMP[0]
DCL SAMP[1]
DCL SVIEW[0], 2D, FLOAT
DCL SVIEW[1], 2D, FLOAT
DCL CONST[0]
DCL OUT[0], COLOR
DCL TEMP[0..1]
TEX TEMP[0], IN[1].zwxy, SAMP[1], 2D
MAD TEMP[0], TEMP[0], CONST[0], IN[0]
TEX TEMP[1], IN[1], SAMP[0], 2D
MUL OUT[0], TEMP[0], TEMP[1]
END\n"],
                    )?;
                    self.shaders |= 1 << 49;
                }
                self.emit(d, 12, &[1, 0, s[11], s[12], s[13], 0])?;
                self.emit(d, 31, &[id, 1])?;
            }
            op @ (8 | 16 | 17 | 19 | 23 | 24) => {
                let id = 0x5200 + op;
                let bit = 1 << (24 + op);
                if self.shaders & bit == 0 {
                    let body = match op {
                        8 => {
                            "TEX TEMP[1], IN[1], SAMP[0], 2D\nMUL TEMP[0].xyz, TEMP[0], TEMP[1]\nMOV OUT[0], TEMP[0]"
                        }
                        16 => {
                            "TEX TEMP[1], IN[1], SAMP[0], 2D\nLRP OUT[0], IN[0].wwww, IN[0], TEMP[1]"
                        }
                        24 => {
                            "CMP TEMP[0], IN[0].wwww, IN[0], IN[1]
MOV TEMP[0].w, IMM[0].zzzz
MOV OUT[0], TEMP[0]"
                        }
                        23 => {
                            "TXQ TEMP[0], IMM[0].xxxx, SAMP[0], 2D
I2F TEMP[0], TEMP[0]
MAD TEMP[1].xy, IN[1], TEMP[0], -IMM[0].yyyy
FRC TEMP[2].xy, TEMP[1]
FLR TEMP[1].xy, TEMP[1]
ADD TEMP[1].xy, TEMP[1], IMM[0].yyyy
ADD TEMP[1].zw, TEMP[1].xyxy, IMM[0].zzzz
DIV TEMP[1], TEMP[1], TEMP[0].xyxy
TEX TEMP[0], TEMP[1], SAMP[0], 2D
TEX TEMP[3], TEMP[1].zyxy, SAMP[0], 2D
MOV TEMP[0].y, TEMP[3].xxxx
TEX TEMP[3], TEMP[1].xwxy, SAMP[0], 2D
MOV TEMP[0].z, TEMP[3].xxxx
TEX TEMP[3], TEMP[1].zwxy, SAMP[0], 2D
MOV TEMP[0].w, TEMP[3].xxxx
SGE TEMP[0], TEMP[0], IN[1].zzzz
LRP TEMP[0].xy, TEMP[2].xxxx, TEMP[0].ywyw, TEMP[0].xzxz
LRP TEMP[0], TEMP[2].yyyy, TEMP[0].yyyy, TEMP[0].xxxx
MUL OUT[0], IN[0], TEMP[0]"
                        }
                        19 => {
                            "TEX TEMP[1], IN[1], SAMP[0], 2D\nSGE TEMP[1], TEMP[1].xxxx, IN[1].zzzz\nMUL OUT[0], IN[0], TEMP[1]"
                        }
                        _ => {
                            "TEX TEMP[1], IN[1].zwxy, SAMP[1], 2D\nADD_SAT TEMP[0], TEMP[1], -IN[0]\nTEX TEMP[1], IN[1], SAMP[0], 2D\nADD OUT[0], TEMP[0], TEMP[1]"
                        }
                    };
                    self.shader(d, id, 1, &[FRAGMENT, body, "\nEND\n"])?;
                    self.shaders |= bit;
                }
                self.emit(d, 31, &[id, 1])?;
            }
            op @ (2..=4 | 6 | 7 | 12..=15) => self.pixel_program(d, op | 0x40)?,
            _ => return Err(()),
        }
        self.primitive = s[1];
        self.count = 0;
        self.vertices = 0;
        if !matches!(s[1], 1 | 4..=7 | 9) {
            return Err(());
        }
        Ok(())
    }
    fn append(&mut self, d: &mut Display, v: &[u32; 12]) -> Result {
        if self.vertices % 4096 == 0 {
            if self.used + 4096 * 48 + 48 > COMMAND_BYTES {
                self.submit(d)?
            }
            self.start = self.used;
            self.emit(
                d,
                9,
                &[
                    4,
                    0,
                    2,
                    0,
                    0,
                    (self.base + self.vertices) * 48,
                    0,
                    0,
                    0,
                    1,
                    1,
                ],
            )?;
        }
        if self.base + self.vertices >= VERTEX_BYTES / 48 {
            return Err(());
        }
        let end = self.used + 48;
        d.frame[self.used..end]
            .copy_from_slice(unsafe { core::slice::from_raw_parts(v.as_ptr().cast(), 48) });
        self.used = end;
        self.vertices += 1;
        let n = (self.used - self.start - 48) as u32;
        d.frame[self.start..self.start + 4]
            .copy_from_slice(&(9 | ((11 + n / 4) << 16)).to_le_bytes());
        d.frame[self.start + 36..self.start + 40].copy_from_slice(&n.to_le_bytes());
        Ok(())
    }
    fn vertex(&mut self, d: &mut Display, v: &[u32; 12]) -> Result {
        let i = self.count;
        self.count += 1;
        match self.primitive {
            1 | 4 => self.append(d, v)?,
            5 | 6 | 9 => {
                if i >= 2 {
                    let [a, b, _] = self.saved;
                    self.append(d, &a)?;
                    self.append(d, &b)?;
                    self.append(d, v)?
                }
                self.saved[if self.primitive == 5 {
                    i as usize % 2
                } else {
                    usize::from(i != 0)
                }] = *v;
            }
            7 => {
                if i % 4 == 3 {
                    let [a, b, c] = self.saved;
                    for p in [&a, &b, &c, &a, &c, v] {
                        self.append(d, p)?
                    }
                } else {
                    self.saved[i as usize % 4] = *v
                }
            }
            _ => return Err(()),
        }
        Ok(())
    }
    fn table(&mut self, d: &mut Display, values: &[u32]) -> Result {
        if !self.gamma {
            let [w, h] = d.mode.map(u32::from);
            d.resource(5, 2, 1, 2 | 8, w, h, 0)?;
            d.resource(6, 2, 1, 8, 256, 1, 0)?;
            self.emit(d, 0x801, &[19, 5, 1, 0, 0])?;
            self.emit(d, 0x601, &[20, 2, 1 | (2 << 24), 0, 0, 0x688])?;
            self.emit(d, 0x601, &[21, 6, 1 | (2 << 24), 0, 0, 0x688])?;
            self.shader(d, 22, 1, &[GAMMA])?;
            self.emit(
                d,
                0x201,
                &[
                    23,
                    2 | 1 << 29,
                    1f32.to_bits(),
                    0,
                    0,
                    1f32.to_bits(),
                    0,
                    0,
                    0,
                ],
            )?;
            self.emit(d, 0x101, &[24, 0, 0, 15 << 27, 0, 0, 0, 0, 0, 0, 0])?;
            self.emit(d, 0x301, &[25, 0, 0, 0, 0])?;
            self.gamma = true;
        }
        let mut lut = [0; 256];
        for (dst, v) in lut.iter_mut().zip(values) {
            *dst = v.swap_bytes() >> 8
        }
        self.inline(d, &[6, 0, 2, 1024, 0, 0, 0, 0, 256, 1, 1], &lut)
    }
    fn correct(&mut self, d: &mut Display) -> Result {
        let [w, h] = d.mode.map(u32::from);
        let (x, y) = ((w as f32 / 2.).to_bits(), (h as f32 / 2.).to_bits());
        let one = 1f32.to_bits();
        self.emit(d, 5, &[1, 0, 19])?;
        self.emit(d, 4, &[0, x, y, one, x, y, 0])?;
        self.emit(d, 0x102, &[24])?;
        self.emit(d, 0x302, &[25])?;
        self.emit(d, 0x202, &[23])?;
        self.emit(d, 10, &[1, 0, 20, 21])?;
        let nearest = sampler(0x2600, 0, 0);
        self.emit(d, 18, &[1, 0, nearest, nearest])?;
        self.emit(d, 31, &[22, 1])?;
        self.vertices = 0;
        for (x, y) in [(-1f32, 1f32), (3., 1.), (-1., -3.)] {
            self.append(
                d,
                &[
                    x.to_bits(),
                    y.to_bits(),
                    0,
                    one,
                    one,
                    one,
                    one,
                    one,
                    ((x + 1.) / 2.).to_bits(),
                    ((1. - y) / 2.).to_bits(),
                    0,
                    0,
                ],
            )?;
        }
        self.emit(d, 8, &[0, 3, 4, 0, 1, 0, 0, 0, 0, 0, 2, 0])?;
        self.emit(d, 10, &[1, 0, 0, 0])?;
        self.emit(d, 5, &[1, 2, 1])?;
        self.submit(d)?;
        if !d.command(0x103, &[0, 0, w, h, 0, 5]) {
            return Err(());
        }
        Ok(())
    }
    fn capture(&mut self, d: &mut Display, bytes: &[u8]) -> Result {
        if self.primitive != 0 || self.left != 0 {
            return Err(());
        }
        let word = |i: usize| u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap());
        let (id, offset, len) = (word(4), word(8) as usize, word(12) as usize);
        let [w, h] = d.mode.map(u32::from);
        let size = w * h * 4;
        if !matches!(id, 2 | 3) || len == 0 || len > 4096 || offset + len > size as usize {
            return Err(());
        }
        if self.snapshot != id {
            self.submit(d)?;
            self.base = 0;
            // No pending command can share the scratch buffer with the transfer.
            d.frame[..size as usize].fill(0);
            if !d.command(0x106, &[id, 1, d.bus as u32, (d.bus >> 32) as u32, size, 0])
                || !d.command(0x206, &[0, 0, 0, w, h, 1, 0, 0, id, 0, 0, 0])
                || !d.command(0x107, &[id, 0])
            {
                return Err(());
            }
            self.snapshot = id;
        }
        self.reply = Some((offset, len));
        Ok(())
    }
    fn decode(&mut self, d: &mut Display, mode: [u16; 2], bytes: &[u8]) -> Result {
        if !self.ready {
            if d.mode != [0, 0]
                || !(320..=1920).contains(&mode[0])
                || !(200..=1080).contains(&mode[1])
            {
                return Err(());
            }
            self.init(d, mode)?
        }
        if mode != d.mode || bytes.len() > 4096 || bytes.len() % 4 != 0 {
            return Err(());
        }
        self.reply = None;
        if bytes.len() == 16 && bytes[..4] == 9u32.to_le_bytes() {
            return self.capture(d, bytes);
        }
        self.snapshot = 0;
        if bytes == [0; 4] {
            if self.primitive != 0 || self.left != 0 {
                return Err(());
            }
            self.submit(d)?;
            self.base = 0;
            if self.gamma {
                self.correct(d)?
            }
            return d
                .command(
                    0x104,
                    &[
                        0,
                        0,
                        mode[0] as u32,
                        mode[1] as u32,
                        if self.gamma { 5 } else { 2 },
                        0,
                    ],
                )
                .then_some(())
                .ok_or(());
        }
        let mut words = [0u32; 1024];
        for (w, b) in words.iter_mut().zip(bytes.chunks_exact(4)) {
            *w = u32::from_le_bytes(b.try_into().unwrap())
        }
        let mut s = &words[..bytes.len() / 4];
        while !s.is_empty() {
            let op = s[0];
            if (self.primitive != 0) != matches!(op, 2 | 3) || (self.left != 0) != (op == 6) {
                return Err(());
            }
            let n = match op {
                1 | 4 => 45,
                2 => 13,
                3 => 1,
                5 => 5,
                6 if s.len() > 1 => 2 + s[1] as usize,
                7 => 2,
                8 => 257,
                _ => return Err(()),
            };
            if n > s.len() {
                return Err(());
            }
            match op {
                1 | 4 => self.state(d, s)?,
                2 => self.vertex(d, s[1..13].try_into().unwrap())?,
                3 => {
                    let prim = if self.primitive == 1 { 1 } else { 4 };
                    if self.vertices > 0 {
                        self.emit(
                            d,
                            8,
                            &[
                                self.base,
                                self.vertices,
                                prim,
                                0,
                                1,
                                0,
                                0,
                                0,
                                0,
                                self.base,
                                self.base + self.vertices - 1,
                                0,
                            ],
                        )?
                    }
                    self.base += self.vertices;
                    self.primitive = 0;
                }
                5 => self.texture(d, s)?,
                6 => self.upload(d, &s[2..n])?,
                7 => self.delete(d, s[1])?,
                8 => self.table(d, &s[1..257])?,
                _ => {}
            }
            s = &s[n..];
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::virtio::{Page, Registers};
    use std::vec;

    #[test]
    fn draws_have_disjoint_uploads_and_reject_incomplete_batches() {
        let mut page = Page([0; 4096]);
        let mode = [800, 600];
        let mut display = Display {
            ring: Registers(&raw mut page as usize),
            bell: Registers(&raw mut page as usize),
            index: 0,
            serial: 0,
            bus: 0,
            mode,
            failed: false,
            render: None,
            frame: vec![0; super::super::CAPACITY + TABLE].leak(),
        };
        let mut r = Render {
            ready: true,
            ..Render::default()
        };
        for expected in [0u32, 144] {
            let mut state = [0; 180];
            state[0] = 1;
            state[4] = 4;
            r.decode(&mut display, mode, &state).unwrap();
            let mut vertex = [0; 52];
            vertex[0] = 2;
            for _ in 0..3 {
                r.decode(&mut display, mode, &vertex).unwrap()
            }
            assert_eq!(
                &display.frame[r.start + 24..r.start + 28],
                &expected.to_le_bytes()
            );
            assert!(r.decode(&mut display, mode, &[0; 4]).is_err());
            r.decode(&mut display, mode, &3u32.to_le_bytes()).unwrap();
        }
        for invalid in [1u32, 2, 3, 4, 5, 6, 7, 8, 99] {
            assert!(
                r.decode(&mut display, mode, &invalid.to_le_bytes())
                    .is_err()
            );
        }
        r.texture_bytes = TEXTURE_BUDGET;
        assert!(r.texture(&mut display, &[5, 1, 64, 64, 0]).is_err());
        assert_eq!(display.index, 0);
    }
}
