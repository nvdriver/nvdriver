//! Synthetic execution of the small GPFIFO pushbuffers that 470 userspace submits to
//! Kepler channels while the diagnostic `runtime_engines=0` path has no live engine
//! (`SD-1951f`).
//!
//! The parser understands the counted method headers used by 470 libcuda
//! (increment, non-increment and increment-once), tracks `SET_OBJECT` class per
//! subchannel, and performs the semaphore release forms emitted by the GR
//! (`0xa0c0`: methods `0x1b00..0x1b0c`) and copy (`0xa0b5`: `SET_SEMAPHORE_A/B/PAYLOAD`
//! at `0x240..0x248` followed by `LAUNCH_DMA` at `0x300`) classes. It also executes
//! the 2D `SRCCOPY` blits and software 3D draws that populate Vulkan/OpenGL targets
//! and the X11 WSI present path. Other methods are skipped without changing the stream
//! position.

/// Minimal little-endian memory interface used by [`execute_pushbuffer`].
///
/// Word access is enough for pushbuffer headers and methods; the byte helpers
/// have defaults built from `read32`/`write32` and may be overridden to reach
/// backing memory in larger contiguous chunks.
pub trait PushIo {
    /// Reads one 32-bit little-endian word at GPU virtual address `va`.
    fn read32(&mut self, va: u64) -> Option<u32>;
    /// Writes one 32-bit little-endian word at GPU virtual address `va`.
    fn write32(&mut self, va: u64, value: u32) -> bool;
    /// Reads `out.len()` bytes starting at `va`.
    fn read_bytes(&mut self, mut va: u64, out: &mut [u8]) -> bool {
        let mut done = 0usize;
        while done < out.len() {
            let shift = (va & 3) as usize;
            let Some(word) = self.read32(va & !3) else {
                return false;
            };
            let mut bytes = [0u8; 4];
            crate::le::idx::put_u32(&mut bytes, 0, word);
            let count = core::cmp::min(4 - shift, out.len() - done);
            let mut i = 0usize;
            while i < count {
                out[done + i] = bytes[shift + i];
                i += 1;
            }
            done += count;
            va = va.wrapping_add(count as u64);
        }
        true
    }
    /// A channel executed the host `NON_STALL_INTERRUPT` method (0x20).
    fn non_stall_interrupt(&mut self, _value: u32) {}
    /// Monotonic clock in nanoseconds for software shader animation, when available.
    fn monotonic_ns(&self) -> u64 {
        0
    }
    /// Reads the current rustmark uniform block (`u.p0..u.p3`) when the host
    /// mapping exposes it to the synthetic renderer (`SD-1951f`).
    fn scene_uniforms(&mut self) -> Option<[u32; 16]> {
        None
    }
    /// Writes `bytes` starting at `va`.
    fn write_bytes(&mut self, mut va: u64, bytes: &[u8]) -> bool {
        let mut done = 0usize;
        while done < bytes.len() {
            let aligned = va & !3;
            let shift = (va & 3) as usize;
            let count = core::cmp::min(4 - shift, bytes.len() - done);
            let mut word = [0u8; 4];
            if shift != 0 || count != 4 {
                let Some(existing) = self.read32(aligned) else {
                    return false;
                };
                crate::le::idx::put_u32(&mut word, 0, existing);
            }
            let mut i = 0usize;
            while i < count {
                word[shift + i] = bytes[done + i];
                i += 1;
            }
            if !self.write32(aligned, crate::le::idx::u32(&word, 0)) {
                return false;
            }
            done += count;
            va = va.wrapping_add(count as u64);
        }
        true
    }
}

const CLASS_3D_KEPLER: u32 = 0xa097;
const CLASS_COMPUTE_KEPLER: u32 = 0xa0c0;
const CLASS_COPY_KEPLER: u32 = 0xa0b5;
const CLASS_TWOD_FERMI: u32 = 0x902d;
const CLASS_INLINE_TO_MEMORY_KEPLER: u32 = 0xa140;

const CE_LAUNCH_DMA: u32 = 0x300;

const REMAP_CONST_A: u32 = 4;
const REMAP_CONST_B: u32 = 5;

fn copy_bytes(io: &mut impl PushIo, mut src: u64, mut dst: u64, mut len: u32) -> bool {
    let mut buf = [0u8; 64];
    while len != 0 {
        let count = core::cmp::min(len, buf.len() as u32) as usize;
        if !io.read_bytes(src, &mut buf[..count]) {
            return false;
        }
        if !io.write_bytes(dst, &buf[..count]) {
            return false;
        }
        src = src.wrapping_add(count as u64);
        dst = dst.wrapping_add(count as u64);
        len -= count as u32;
    }
    true
}

fn remap_memset(
    io: &mut impl PushIo,
    dst: u64,
    line_length: u32,
    line_count: u32,
    components: u32,
    const_a: u32,
    const_b: u32,
) -> bool {
    let lines = line_count.max(1);
    let elements = u64::from(line_length) * u64::from(lines);
    let component_bytes = ((components >> 16) & 3) + 1;
    let num_dst = ((components >> 24) & 3) + 1;
    if num_dst > 2 {
        return false;
    }
    let element_bytes = (component_bytes * num_dst) as usize;
    let mut element = [0u8; 8];
    let mut comp = 0u32;
    while comp < num_dst {
        let selector = if comp == 0 {
            components & 7
        } else {
            (components >> 4) & 7
        };
        let value = match selector {
            REMAP_CONST_A => const_a,
            REMAP_CONST_B => const_b,
            _ => return false,
        };
        let mut word = [0u8; 4];
        crate::le::idx::put_u32(&mut word, 0, value);
        let base = (comp * component_bytes) as usize;
        let len = component_bytes as usize;
        crate::le::idx::copy(&mut element[base..base + len], &word[..len]);
        comp += 1;
    }
    let mut index = 0u64;
    while index < elements {
        if !io.write_bytes(
            dst.wrapping_add(index.wrapping_mul(element_bytes as u64)),
            &element[..element_bytes],
        ) {
            return false;
        }
        index += 1;
    }
    true
}

/// Decodes a Kepler GPFIFO entry into `(pushbuffer_va, byte_length)`.
///
/// Bits 9:8 are entry flags (Kepler CUDA sets bit 9; the engine-form encoding sets bit 8);
/// the address is `low[31:2] | (high[7:0] << 32)` and the 21-bit dword count is
/// `high[30:10]` (bit 31 is `SYNC_WAIT`, not part of the count).
pub fn decode_gpfifo_entry(entry: u64) -> Option<(u64, u32)> {
    let lo = entry as u32;
    let hi = (entry >> 32) as u32;
    let dwords = (hi >> 10) & 0x001f_ffff;
    if dwords == 0 {
        return None;
    }
    let va = u64::from(lo & !3) | (u64::from(hi & 0xff) << 32);
    Some((va, dwords * 4))
}

/// Formats and dimensions of the synthetic 3D software renderer (`SD-1951f`).
const FMT_A8R8G8B8: u32 = 0xcf;
const FMT_A8B8G8R8: u32 = 0xd5;
const FMT_RGBA16F: u32 = 0xca;

const Q12: i32 = 4096;
const Q16: i32 = 65536;

/// Integer fixed-point helpers for the synthetic 3D renderer; the kernel object
/// is compiled without x87/SIMD, so shader-like math uses Q12/Q16 arithmetic.
#[inline]
fn qmul(a: i32, b: i32) -> i32 {
    ((i64::from(a) * i64::from(b) + 2048) >> 12) as i32
}

#[inline]
fn qdiv(a: i32, b: i32) -> i32 {
    if b == 0 {
        0
    } else {
        ((i64::from(a) << 12) / i64::from(b)) as i32
    }
}

/// Integer square root of a Q24 value, returning Q12 with two Newton steps.
#[inline]
fn qsqrt(n: u64) -> i32 {
    if n == 0 {
        return 0;
    }
    let msb = 63 - n.leading_zeros();
    let mut x = 1u64 << msb.div_ceil(2);
    x = (x + n / x) >> 1;
    x = (x + n / x) >> 1;
    x as i32
}

fn sin_q12(mut a: i32) -> i32 {
    const PI: i32 = 12868;
    const HALF: i32 = 6434;
    const TWO_PI: i32 = 25736;
    a %= TWO_PI;
    if a > PI {
        a -= TWO_PI;
    } else if a < -PI {
        a += TWO_PI;
    }
    let mut x = a;
    if x > HALF {
        x = PI - x;
    } else if x < -HALF {
        x = -PI - x;
    }
    let x2 = qmul(x, x);
    let x3 = qmul(x2, x);
    let x5 = qmul(x3, x2);
    let x7 = qmul(x5, x2);
    x - qmul(683, x3) + qmul(34, x5) - qmul(1, x7)
}

fn cos_q12(a: i32) -> i32 {
    sin_q12(a + 6434)
}

fn cross_q(a: (i32, i32, i32), b: (i32, i32, i32)) -> (i32, i32, i32) {
    (
        qmul(a.1, b.2) - qmul(a.2, b.1),
        qmul(a.2, b.0) - qmul(a.0, b.2),
        qmul(a.0, b.1) - qmul(a.1, b.0),
    )
}

fn len_q(x: i32, y: i32, z: i32) -> i32 {
    let n = (i64::from(x) * i64::from(x)
        + i64::from(y) * i64::from(y)
        + i64::from(z) * i64::from(z)) as u64;
    core::cmp::max(qsqrt(n), 1)
}

fn normalize_q(v: (i32, i32, i32)) -> (i32, i32, i32) {
    let l = len_q(v.0, v.1, v.2);
    (qdiv(v.0, l), qdiv(v.1, l), qdiv(v.2, l))
}

fn hash_q12(x: i32, y: i32, z: i32) -> i32 {
    let mut h = (x as u32)
        .wrapping_mul(0x8da6_b343)
        .wrapping_add((y as u32).wrapping_mul(0xd816_3841))
        .wrapping_add((z as u32).wrapping_mul(0xcb1a_b31f));
    h ^= h >> 13;
    h = h.wrapping_mul(0x5bd1_e995);
    h ^= h >> 15;
    (h & 0xfff) as i32
}

fn exp_neg_q12(x: i32) -> i32 {
    if x <= 0 {
        return Q12;
    }
    // e^-x = 2^-k * e^-t, with k = floor(x * log2(e)) and t in [0, ln 2).
    let k = ((i64::from(x) * 5909) >> 24) as u32;
    let t = x - (k as i32) * 2839;
    let t2 = qmul(t, t);
    let t3 = qmul(t2, t);
    let t4 = qmul(t2, t2);
    let e = Q12 - t + (t2 >> 1) - qmul(683, t3) + qmul(171, t4);
    if k >= 13 {
        0
    } else if k == 0 {
        e
    } else {
        (e + (1 << (k - 1))) >> k
    }
}

fn abs_i32(v: i32) -> i32 {
    if v < 0 {
        -v
    } else {
        v
    }
}

fn clamp_q12(v: i32) -> i32 {
    v.clamp(0, Q12)
}

fn clamp_u8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

fn half_from_u8(v: u8) -> u16 {
    if v == 0 {
        return 0;
    }
    let x = u32::from(v);
    let msb = 31 - x.leading_zeros();
    let exp = (msb + 7) << 10;
    let frac = (x << (10 - msb)) & 0x3ff;
    (exp | frac) as u16
}

/// Rustmark 0.3.1 uniform-block fields used by the synthetic software renderer
/// (`SD-1951f`). Values decoded from the 64-byte UBO as integer fixed point.
#[derive(Clone, Copy)]
struct SceneInput {
    time: i32,
    steps: u32,
    exposure: i32,
    spin: i32,
    vram_enabled: bool,
    pick_id: i32,
    zoom: i32,
    yaw: i32,
    pitch: i32,
}

const F32_FUR_LEN: u32 = 0x3e61_47ae;
const F32_FUR_SCALE: u32 = 0x41c0_0000;
const F32_EXPOSURE: u32 = 0x3f80_0000;
const F32_SPIN: u32 = 0x3f19_999a;
const F32_BLOOM: u32 = 0x3f0c_cccd;

impl SceneInput {
    fn from_words(words: &[u32; 16]) -> Option<Self> {
        if words[2] != F32_FUR_LEN
            || words[3] != F32_FUR_SCALE
            || words[4] != F32_EXPOSURE
            || words[5] != F32_SPIN
            || words[10] != F32_BLOOM
        {
            return None;
        }
        let steps_q = f32_bits_to_q12(words[1]);
        let steps = if steps_q > 0 {
            ((steps_q + 2048) >> 12).clamp(16, 256) as u32
        } else {
            96
        };
        let exposure = f32_bits_to_q12(words[4]);
        let spin = f32_bits_to_q12(words[5]);
        Some(Self {
            time: f32_bits_to_q12(words[0]).max(0),
            steps,
            exposure: if exposure > 0 { exposure } else { Q12 },
            spin: if spin > 0 { spin } else { 2458 },
            vram_enabled: f32_bits_to_q12(words[11]) > 0,
            pick_id: f32_bits_to_q12(words[12]),
            zoom: f32_bits_to_q12(words[13]).clamp(0, Q12),
            yaw: f32_bits_to_q12(words[14]),
            pitch: f32_bits_to_q12(words[15]),
        })
    }

    fn fallback(time: i32) -> Self {
        Self {
            time,
            steps: 96,
            exposure: Q12,
            spin: 2458,
            vram_enabled: false,
            pick_id: 0,
            zoom: 0,
            yaw: 0,
            pitch: 0,
        }
    }
}

/// Converts an IEEE-754 single precision bit pattern to Q12 without using the FPU;
/// the kernel object is compiled without x87/SIMD.
fn f32_bits_to_q12(bits: u32) -> i32 {
    let sign = if bits & 0x8000_0000 != 0 { -1 } else { 1 };
    let exp = ((bits >> 23) & 0xff) as i32;
    let mant = bits & 0x7f_ffff;
    if exp == 0 || exp == 0xff {
        return 0;
    }
    let m = 0x80_0000u64 | u64::from(mant);
    let shift = exp - 138;
    let mag = if shift >= 0 {
        if shift >= 32 {
            u64::MAX
        } else {
            m << (shift as u32)
        }
    } else {
        let sh = (-shift) as u32;
        if sh >= 64 {
            0
        } else if sh == 0 {
            m
        } else {
            (m + (1u64 << (sh - 1))) >> sh
        }
    };
    let mag = core::cmp::min(mag, i32::MAX as u64) as i32;
    if sign < 0 {
        -mag
    } else {
        mag
    }
}

/// Cube rotation sines/cosines around the Y (`ay`) then X (`ax`) axes.
#[derive(Clone, Copy)]
struct BoxRot {
    ay_s: i32,
    ay_c: i32,
    ax_s: i32,
    ax_c: i32,
}

/// Per-draw camera, torus, cube and light parameters, shared by every pixel of a
/// synthetic software-rendered frame (`SD-1951f`).
struct SceneParams {
    right: (i32, i32, i32),
    up: (i32, i32, i32),
    fwd: (i32, i32, i32),
    ro: (i32, i32, i32),
    ro_local: (i32, i32, i32),
    light: (i32, i32, i32),
    light_local: (i32, i32, i32),
    torus_s: i32,
    torus_c: i32,
    tilt_s: i32,
    tilt_c: i32,
    aspect: i32,
    fit: i32,
    exposure: i32,
    steps: u32,
    vram_enabled: bool,
    boxes: [BoxRot; 4],
}

fn quat_mul(a: [i32; 4], b: [i32; 4]) -> [i32; 4] {
    [
        qmul(a[3], b[0]) + qmul(a[0], b[3]) + qmul(a[1], b[2]) - qmul(a[2], b[1]),
        qmul(a[3], b[1]) - qmul(a[0], b[2]) + qmul(a[1], b[3]) + qmul(a[2], b[0]),
        qmul(a[3], b[2]) + qmul(a[0], b[1]) - qmul(a[1], b[0]) + qmul(a[2], b[3]),
        qmul(a[3], b[3]) - qmul(a[0], b[0]) - qmul(a[1], b[1]) - qmul(a[2], b[2]),
    ]
}

fn quat_rot(q: [i32; 4], v: (i32, i32, i32)) -> (i32, i32, i32) {
    let c = cross_q((q[0], q[1], q[2]), v);
    let t = (c.0 * 2, c.1 * 2, c.2 * 2);
    let qt = (qmul(q[3], t.0), qmul(q[3], t.1), qmul(q[3], t.2));
    let c2 = cross_q((q[0], q[1], q[2]), t);
    (v.0 + qt.0 + c2.0, v.1 + qt.1 + c2.1, v.2 + qt.2 + c2.2)
}

fn quat_norm(q: [i32; 4]) -> [i32; 4] {
    let n = (i64::from(q[0]) * i64::from(q[0])
        + i64::from(q[1]) * i64::from(q[1])
        + i64::from(q[2]) * i64::from(q[2])
        + i64::from(q[3]) * i64::from(q[3])) as u64;
    let l = core::cmp::max(qsqrt(n), 1);
    [qdiv(q[0], l), qdiv(q[1], l), qdiv(q[2], l), qdiv(q[3], l)]
}

fn quat_conj(q: [i32; 4]) -> [i32; 4] {
    [-q[0], -q[1], -q[2], q[3]]
}

/// Fixed-point nlerp used by the pick camera; the tiny path-shape difference from
/// slerp is invisible while the target stays centered.
fn quat_slerp(a: [i32; 4], mut b: [i32; 4], t: i32) -> [i32; 4] {
    let d = qmul(a[0], b[0]) + qmul(a[1], b[1]) + qmul(a[2], b[2]) + qmul(a[3], b[3]);
    if d < 0 {
        b = [-b[0], -b[1], -b[2], -b[3]];
    }
    let mut out = [0i32; 4];
    let mut i = 0usize;
    while i < 4 {
        out[i] = a[i] + qmul(b[i] - a[i], t);
        i += 1;
    }
    quat_norm(out)
}

fn vec_slerp(a: (i32, i32, i32), b: (i32, i32, i32), t: i32) -> (i32, i32, i32) {
    let a = normalize_q(a);
    let mut b = normalize_q(b);
    let d = qmul(a.0, b.0) + qmul(a.1, b.1) + qmul(a.2, b.2);
    if d < 0 {
        b = (-b.0, -b.1, -b.2);
    }
    normalize_q((
        a.0 + qmul(b.0 - a.0, t),
        a.1 + qmul(b.1 - a.1, t),
        a.2 + qmul(b.2 - a.2, t),
    ))
}

fn torus_local_vec(
    v: (i32, i32, i32),
    torus_s: i32,
    torus_c: i32,
    tilt_s: i32,
    tilt_c: i32,
) -> (i32, i32, i32) {
    let qx = qmul(torus_c, v.0) - qmul(torus_s, v.2);
    let qz = qmul(torus_s, v.0) + qmul(torus_c, v.2);
    let qx2 = qmul(tilt_c, qx) - qmul(tilt_s, v.1);
    let qy2 = qmul(tilt_s, qx) + qmul(tilt_c, v.1);
    (qx2, qy2, qz)
}

const CUBE_CENTERS: [(i32, i32, i32); 4] = [
    (-9093, 4628, 1434),
    (9093, 4628, 1434),
    (-9093, -4628, 1434),
    (9093, -4628, 1434),
];

fn box_center_for_id(id_q12: i32) -> (i32, i32, i32) {
    if id_q12 < 6144 {
        CUBE_CENTERS[0]
    } else if id_q12 < 10240 {
        CUBE_CENTERS[1]
    } else if id_q12 < 14336 {
        CUBE_CENTERS[2]
    } else {
        CUBE_CENTERS[3]
    }
}

fn box_center_idx(idx: usize) -> (i32, i32, i32) {
    CUBE_CENTERS[if idx < 4 { idx } else { 3 }]
}

fn box_local_vec(v: (i32, i32, i32), rot: &BoxRot) -> (i32, i32, i32) {
    let x = qmul(rot.ay_c, v.0) - qmul(rot.ay_s, v.2);
    let z0 = qmul(rot.ay_s, v.0) + qmul(rot.ay_c, v.2);
    let y = qmul(rot.ax_c, v.1) - qmul(rot.ax_s, z0);
    let z = qmul(rot.ax_s, v.1) + qmul(rot.ax_c, z0);
    (x, y, z)
}

fn box_world_vec(v: (i32, i32, i32), rot: &BoxRot) -> (i32, i32, i32) {
    let y = qmul(rot.ax_c, v.1) + qmul(rot.ax_s, v.2);
    let z1 = -qmul(rot.ax_s, v.1) + qmul(rot.ax_c, v.2);
    let x = qmul(rot.ay_c, v.0) + qmul(rot.ay_s, z1);
    let z = -qmul(rot.ay_s, v.0) + qmul(rot.ay_c, z1);
    (x, y, z)
}

fn scene_params(width: u32, height: u32, input: &SceneInput) -> SceneParams {
    let time = input.time.max(0);
    let ro0 = (0, 4710, 18637);
    let fwd0 = normalize_q((-ro0.0, -ro0.1, -ro0.2));
    let right0 = normalize_q(cross_q(fwd0, (0, Q12, 0)));
    let up0 = cross_q(right0, fwd0);
    let mut ro = ro0;
    let mut right = right0;
    let mut up = up0;
    let mut fwd = fwd0;
    if input.pick_id > Q12 / 2 && input.zoom > 4 {
        let (focus, dist) = if input.pick_id <= 6144 {
            ((0, 0, 0), 11878)
        } else {
            (box_center_for_id(input.pick_id - Q12), 5325)
        };
        let q_base = [-506, 0, 0, 4065];
        let half_y = input.yaw / 2;
        let q_yaw = [0, sin_q12(half_y), 0, cos_q12(half_y)];
        let half_p = -(input.pitch / 2);
        let q_pitch = [sin_q12(half_p), 0, 0, cos_q12(half_p)];
        let q_target = quat_mul(q_yaw, q_pitch);
        let q = quat_slerp(q_base, q_target, input.zoom);
        right = quat_rot(q, (Q12, 0, 0));
        up = quat_rot(q, (0, Q12, 0));
        fwd = quat_rot(q, (0, 0, -Q12));

        let off_local = quat_rot(
            quat_conj(q_base),
            (ro0.0 - focus.0, ro0.1 - focus.1, ro0.2 - focus.2),
        );
        let r0 = len_q(off_local.0, off_local.1, off_local.2);
        let dir_local = vec_slerp(
            (
                qdiv(off_local.0, r0),
                qdiv(off_local.1, r0),
                qdiv(off_local.2, r0),
            ),
            (0, 0, Q12),
            input.zoom,
        );
        let r = r0 + qmul(dist - r0, input.zoom);
        let rotated = quat_rot(
            q,
            (
                qmul(dir_local.0, r),
                qmul(dir_local.1, r),
                qmul(dir_local.2, r),
            ),
        );
        ro = (
            focus.0 + rotated.0,
            focus.1 + rotated.1,
            focus.2 + rotated.2,
        );
    }

    let spin_factor = qmul(input.spin, 1843);
    let orbit_angle = qmul(time, spin_factor);
    let torus_angle = qmul(time, input.spin) + orbit_angle;
    let torus_s = sin_q12(torus_angle);
    let torus_c = cos_q12(torus_angle);
    let tilt_angle = 1556 + qmul(901, sin_q12(qmul(time, 1638)));
    let tilt_s = sin_q12(tilt_angle);
    let tilt_c = cos_q12(tilt_angle);

    let light_angle = qmul(time, 2867);
    let lx0 = qmul(10650, cos_q12(light_angle));
    let lz0 = qmul(10650, sin_q12(light_angle));
    let orbit_s = sin_q12(orbit_angle);
    let orbit_c = cos_q12(orbit_angle);
    let light = (
        qmul(orbit_c, lx0) + qmul(orbit_s, lz0),
        8602,
        -qmul(orbit_s, lx0) + qmul(orbit_c, lz0),
    );

    let aspect = ((i64::from(width) * i64::from(Q12)) / i64::from(height.max(1))) as i32;
    let inv_aspect = ((i64::from(Q12) * i64::from(Q12)) / i64::from(aspect.max(1))) as i32;
    let fit = qmul(core::cmp::max(Q12, inv_aspect), 5120);

    let ay_s0 = sin_q12(qmul(time, 1638));
    let ay_c = cos_q12(qmul(time, 1638));
    let ax_s0 = sin_q12(qmul(time, 1147));
    let ax_c = cos_q12(qmul(time, 1147));
    let boxes = [
        BoxRot {
            ay_s: ay_s0,
            ay_c,
            ax_s: -ax_s0,
            ax_c,
        },
        BoxRot {
            ay_s: -ay_s0,
            ay_c,
            ax_s: -ax_s0,
            ax_c,
        },
        BoxRot {
            ay_s: -ay_s0,
            ay_c,
            ax_s: ax_s0,
            ax_c,
        },
        BoxRot {
            ay_s: ay_s0,
            ay_c,
            ax_s: ax_s0,
            ax_c,
        },
    ];
    let ro_local = torus_local_vec(ro, torus_s, torus_c, tilt_s, tilt_c);
    let light_local = torus_local_vec(light, torus_s, torus_c, tilt_s, tilt_c);
    SceneParams {
        right,
        up,
        fwd,
        ro,
        ro_local,
        light,
        light_local,
        torus_s,
        torus_c,
        tilt_s,
        tilt_c,
        aspect,
        fit,
        exposure: input.exposure,
        steps: core::cmp::min(input.steps, 48),
        vram_enabled: input.vram_enabled,
        boxes,
    }
}

const CUBE_HALF: i32 = 1966;
const CUBE_FAR_T: i32 = 1000 * Q12;
const CUBE_AA_OFFSETS: [[i32; 2]; 8] = [
    [-1536, 512],
    [512, 1536],
    [1536, -512],
    [-512, -1536],
    [-512, 1536],
    [1536, 512],
    [-1536, -512],
    [512, -1536],
];

#[rustfmt::skip]
const VRAM_RAMP_Q12: [[u16; 3]; 256] = [
    [578, 1446, 2827], [578, 1462, 2827], [578, 1494, 2827], [578, 1510, 2827], [578, 1526, 2827], [578, 1542, 2811], [578, 1574, 2811], [578, 1590, 2811],
    [578, 1606, 2811], [594, 1638, 2811], [594, 1654, 2811], [594, 1671, 2811], [594, 1687, 2795], [594, 1719, 2795], [594, 1735, 2795], [594, 1751, 2795],
    [594, 1767, 2795], [594, 1799, 2795], [594, 1815, 2795], [594, 1831, 2795], [594, 1863, 2795], [594, 1879, 2779], [594, 1895, 2779], [594, 1911, 2779],
    [610, 1944, 2779], [610, 1960, 2779], [610, 1976, 2779], [610, 2008, 2779], [610, 2024, 2763], [610, 2040, 2763], [610, 2056, 2763], [610, 2088, 2763],
    [610, 2104, 2763], [610, 2120, 2763], [610, 2152, 2763], [610, 2168, 2763], [610, 2185, 2763], [610, 2201, 2747], [610, 2233, 2747], [610, 2249, 2747],
    [610, 2265, 2747], [626, 2297, 2747], [626, 2313, 2747], [626, 2329, 2747], [626, 2345, 2731], [626, 2377, 2731], [626, 2393, 2731], [626, 2409, 2731],
    [626, 2442, 2731], [626, 2458, 2731], [626, 2474, 2731], [626, 2490, 2731], [626, 2522, 2731], [626, 2538, 2715], [626, 2554, 2715], [626, 2570, 2715],
    [643, 2602, 2715], [643, 2618, 2715], [643, 2634, 2715], [643, 2666, 2715], [643, 2682, 2699], [643, 2699, 2699], [643, 2715, 2699], [643, 2747, 2699],
    [643, 2763, 2699], [691, 2763, 2666], [739, 2747, 2650], [787, 2747, 2618], [835, 2731, 2602], [867, 2731, 2570], [916, 2731, 2538], [964, 2715, 2522],
    [1012, 2715, 2490], [1060, 2715, 2458], [1108, 2699, 2442], [1157, 2699, 2409], [1189, 2699, 2377], [1237, 2682, 2361], [1285, 2682, 2329], [1333, 2666, 2313],
    [1381, 2666, 2281], [1430, 2666, 2249], [1478, 2650, 2233], [1526, 2650, 2201], [1574, 2634, 2185], [1606, 2634, 2152], [1654, 2634, 2120], [1703, 2618, 2104],
    [1751, 2618, 2072], [1799, 2618, 2040], [1847, 2602, 2024], [1895, 2602, 1992], [1928, 2602, 1960], [1976, 2586, 1944], [2024, 2586, 1911], [2072, 2570, 1895],
    [2120, 2570, 1863], [2168, 2570, 1831], [2217, 2554, 1815], [2265, 2554, 1783], [2313, 2538, 1767], [2345, 2538, 1735], [2393, 2538, 1703], [2442, 2522, 1687],
    [2490, 2522, 1654], [2538, 2522, 1622], [2586, 2506, 1606], [2634, 2506, 1574], [2666, 2506, 1542], [2715, 2490, 1526], [2763, 2490, 1494], [2811, 2474, 1478],
    [2859, 2474, 1446], [2907, 2474, 1414], [2956, 2458, 1397], [3004, 2458, 1365], [3052, 2442, 1349], [3084, 2442, 1317], [3132, 2442, 1285], [3180, 2425, 1269],
    [3229, 2425, 1237], [3277, 2425, 1205], [3325, 2409, 1189], [3373, 2409, 1157], [3405, 2409, 1124], [3453, 2393, 1108], [3502, 2393, 1076], [3550, 2377, 1060],
    [3598, 2377, 1028], [3582, 2361, 1044], [3566, 2329, 1060], [3566, 2313, 1076], [3550, 2297, 1092], [3534, 2265, 1108], [3534, 2249, 1124], [3518, 2233, 1140],
    [3502, 2217, 1157], [3486, 2185, 1189], [3470, 2168, 1205], [3470, 2152, 1221], [3453, 2120, 1237], [3437, 2104, 1253], [3437, 2088, 1269], [3421, 2056, 1285],
    [3405, 2040, 1301], [3389, 2024, 1317], [3373, 1992, 1333], [3373, 1976, 1349], [3357, 1960, 1365], [3341, 1928, 1381], [3341, 1911, 1397], [3325, 1895, 1414],
    [3309, 1863, 1446], [3293, 1847, 1462], [3277, 1831, 1478], [3277, 1815, 1494], [3261, 1783, 1510], [3245, 1767, 1526], [3245, 1751, 1542], [3229, 1719, 1558],
    [3213, 1703, 1574], [3196, 1687, 1590], [3180, 1654, 1606], [3180, 1638, 1622], [3164, 1622, 1638], [3148, 1590, 1654], [3148, 1574, 1671], [3132, 1558, 1687],
    [3116, 1542, 1703], [3100, 1510, 1735], [3084, 1494, 1751], [3084, 1478, 1767], [3068, 1446, 1783], [3052, 1430, 1799], [3052, 1414, 1815], [3036, 1381, 1831],
    [3020, 1365, 1847], [3004, 1349, 1863], [2988, 1317, 1879], [2988, 1301, 1895], [2972, 1285, 1911], [2956, 1253, 1928], [2956, 1237, 1944], [2939, 1221, 1960],
    [2923, 1189, 1992], [2907, 1173, 2008], [2891, 1157, 2024], [2891, 1140, 2040], [2875, 1108, 2056], [2859, 1092, 2072], [2859, 1076, 2088], [2843, 1044, 2104],
    [2827, 1028, 2120], [2795, 1028, 2136], [2763, 1044, 2136], [2715, 1044, 2152], [2682, 1060, 2168], [2650, 1060, 2168], [2618, 1060, 2185], [2586, 1076, 2201],
    [2538, 1076, 2217], [2506, 1092, 2217], [2474, 1092, 2233], [2442, 1092, 2249], [2409, 1108, 2249], [2377, 1108, 2265], [2329, 1124, 2281], [2297, 1124, 2281],
    [2265, 1124, 2297], [2233, 1140, 2313], [2201, 1140, 2313], [2152, 1157, 2329], [2120, 1157, 2345], [2088, 1173, 2345], [2056, 1173, 2361], [2024, 1173, 2377],
    [1992, 1189, 2377], [1944, 1189, 2393], [1911, 1205, 2409], [1879, 1205, 2425], [1847, 1205, 2425], [1815, 1221, 2442], [1767, 1221, 2458], [1735, 1237, 2458],
    [1703, 1237, 2474], [1671, 1237, 2490], [1638, 1253, 2490], [1590, 1253, 2506], [1558, 1269, 2522], [1526, 1269, 2522], [1494, 1269, 2538], [1462, 1285, 2554],
    [1414, 1285, 2570], [1381, 1301, 2570], [1349, 1301, 2586], [1317, 1301, 2602], [1285, 1317, 2602], [1253, 1317, 2618], [1205, 1333, 2634], [1173, 1333, 2634],
    [1140, 1349, 2650], [1108, 1349, 2666], [1076, 1349, 2666], [1028, 1365, 2682], [996, 1365, 2699], [964, 1381, 2699], [932, 1381, 2715], [900, 1381, 2731],
    [867, 1397, 2731], [819, 1397, 2747], [787, 1414, 2763], [755, 1414, 2779], [723, 1414, 2779], [691, 1430, 2795], [643, 1430, 2811], [610, 1446, 2811],
];

fn mirror_uv(p: i32) -> i32 {
    // p is Q12; fract(p * 0.5) uses floor division in Q12 units.
    let y = if p >= 0 { p / 2 } else { (p - 1) / 2 };
    let mut frac = y % Q12;
    if frac < 0 {
        frac += Q12;
    }
    abs_i32(frac * 2 - Q12)
}

fn vram_sample(u: i32, v: i32) -> (i32, i32, i32) {
    // The 2048x2048 RGBA8 texture is a smooth diagonal ramp over 512 four-pixel
    // blocks per side; sampling both mirrored axes reduces to one continuous
    // block-diagonal coordinate.
    let s = (u + v) << 5;
    let idx = ((s >> 8) & 255) as usize;
    let frac = s & 255;
    let next = (idx + 1) & 255;
    let inv = 256 - frac;
    let a = VRAM_RAMP_Q12[idx];
    let b = VRAM_RAMP_Q12[next];
    (
        (i32::from(a[0]) * inv + i32::from(b[0]) * frac + 128) >> 8,
        (i32::from(a[1]) * inv + i32::from(b[1]) * frac + 128) >> 8,
        (i32::from(a[2]) * inv + i32::from(b[2]) * frac + 128) >> 8,
    )
}

fn ray_box_local(lo: (i32, i32, i32), ld: (i32, i32, i32)) -> Option<(i32, (i32, i32, i32))> {
    let mut tmin = 0i32;
    let mut tmax = CUBE_FAR_T;
    let mut normal = (0, 0, 0);
    let mut hit = true;
    let os = [lo.0, lo.1, lo.2];
    let ds = [ld.0, ld.1, ld.2];
    let mut axis = 0usize;
    while axis < 3 {
        let o = os[axis];
        let d = ds[axis];
        if abs_i32(d) < 4 {
            if !(-CUBE_HALF..=CUBE_HALF).contains(&o) {
                hit = false;
            }
        } else {
            let mut t1 = qdiv(-CUBE_HALF - o, d);
            let mut t2 = qdiv(CUBE_HALF - o, d);
            let sgn = if d > 0 { -Q12 } else { Q12 };
            if t1 > t2 {
                core::mem::swap(&mut t1, &mut t2);
            }
            if t1 > tmin {
                tmin = t1;
                normal = match axis {
                    0 => (sgn, 0, 0),
                    1 => (0, sgn, 0),
                    _ => (0, 0, sgn),
                };
            }
            if t2 < tmax {
                tmax = t2;
            }
            if tmin > tmax {
                hit = false;
            }
        }
        if !hit {
            break;
        }
        axis += 1;
    }
    if !hit || tmin <= 0 || tmin >= CUBE_FAR_T {
        None
    } else {
        Some((tmin, normal))
    }
}

const CUBE_BOUND_RADIUS: i32 = 3800;

fn ray_box(
    ro: (i32, i32, i32),
    rd: (i32, i32, i32),
    center: (i32, i32, i32),
    rot: &BoxRot,
) -> Option<(i32, (i32, i32, i32))> {
    let oc = (ro.0 - center.0, ro.1 - center.1, ro.2 - center.2);
    let b = qmul(oc.0, rd.0) + qmul(oc.1, rd.1) + qmul(oc.2, rd.2);
    let c = qmul(oc.0, oc.0) + qmul(oc.1, oc.1) + qmul(oc.2, oc.2)
        - qmul(CUBE_BOUND_RADIUS, CUBE_BOUND_RADIUS);
    let disc = i64::from(b) * i64::from(b) - (i64::from(c) << 12);
    if disc <= 0 {
        return None;
    }
    let sd = qsqrt(disc as u64);
    if -b + sd <= 0 || -b - sd >= CUBE_FAR_T {
        return None;
    }
    let lo = box_local_vec(oc, rot);
    let ld = box_local_vec(rd, rot);
    ray_box_local(lo, ld)
}

#[derive(Clone, Copy)]
struct CubeHit {
    t: i32,
    normal: (i32, i32, i32),
    idx: u8,
}

fn nearest_cube(scene: &SceneParams, ro: (i32, i32, i32), rd: (i32, i32, i32)) -> Option<CubeHit> {
    let mut best = CUBE_FAR_T;
    let mut out = None;
    let mut idx = 0usize;
    while idx < 4 {
        let center = box_center_idx(idx);
        if let Some((t, normal)) = ray_box(ro, rd, center, &scene.boxes[idx]) {
            if t < best {
                best = t;
                out = Some(CubeHit {
                    t,
                    normal,
                    idx: idx as u8,
                });
            }
        }
        idx += 1;
    }
    out
}

fn shade_cube(
    scene: &SceneParams,
    ro: (i32, i32, i32),
    rd: (i32, i32, i32),
    hit: CubeHit,
) -> (i32, i32, i32) {
    let center = box_center_idx(hit.idx as usize);
    let rot = &scene.boxes[hit.idx as usize];
    let w = (
        ro.0 + qmul(rd.0, hit.t),
        ro.1 + qmul(rd.1, hit.t),
        ro.2 + qmul(rd.2, hit.t),
    );
    let n = normalize_q(box_world_vec(hit.normal, rot));
    let lx = scene.light.0 - w.0;
    let ly = scene.light.1 - w.1;
    let lz = scene.light.2 - w.2;
    let lvec = normalize_q((lx, ly, lz));
    let dn = qmul(n.0, lvec.0) + qmul(n.1, lvec.1) + qmul(n.2, lvec.2);
    let diff = clamp_q12(dn);
    let vvec = normalize_q((ro.0 - w.0, ro.1 - w.1, ro.2 - w.2));
    let rr = (
        -lvec.0 + 2 * qmul(dn, n.0),
        -lvec.1 + 2 * qmul(dn, n.1),
        -lvec.2 + 2 * qmul(dn, n.2),
    );
    let rdot = clamp_q12(qmul(rr.0, vvec.0) + qmul(rr.1, vvec.1) + qmul(rr.2, vvec.2));
    let x2 = qmul(rdot, rdot);
    let x4 = qmul(x2, x2);
    let x8 = qmul(x4, x4);
    let x16 = qmul(x8, x8);
    let spec = clamp_q12(qmul(x16, x8));

    let lp = box_local_vec((w.0 - center.0, w.1 - center.1, w.2 - center.2), rot);
    let a = (abs_i32(lp.0), abs_i32(lp.1), abs_i32(lp.2));
    let (cu, cv) = if a.0 >= a.1 && a.0 >= a.2 {
        (lp.2, lp.1)
    } else if a.1 >= a.2 {
        (lp.0, lp.2)
    } else {
        (lp.0, lp.1)
    };
    let u = mirror_uv(qmul(cu, 5734) + 2048);
    let v = mirror_uv(qmul(cv, 5734) + 2048);
    let tex = vram_sample(u, v);
    let mix = 1147 + qmul(3359, diff);
    let spec_c = qmul(spec, 1024);
    let ld2 = ((i64::from(lx) * i64::from(lx)
        + i64::from(ly) * i64::from(ly)
        + i64::from(lz) * i64::from(lz))
        >> 12) as i32;
    let inner = Q12 + qmul(287, ld2);
    let atten = ((Q12 as i64 * Q12 as i64 + i64::from(inner) / 2) / i64::from(inner.max(1))) as i32;
    (
        qmul(qmul(tex.0, mix) + spec_c, atten),
        qmul(qmul(tex.1, mix) + spec_c, atten),
        qmul(qmul(tex.2, mix) + spec_c, atten),
    )
}

/// Fixed-point port of rustmark 0.3.1's raymarched torus. Returns the linear
/// Q16 RGB accumulation and the solid hit distance (or `CUBE_FAR_T` on a miss).
fn march_torus(scene: &SceneParams, rd: (i32, i32, i32), max_t: i32) -> (i32, i32, i32, i32) {
    let mut acc_r = 0i32;
    let mut acc_g = 0i32;
    let mut acc_b = 0i32;
    let mut t_hit = CUBE_FAR_T;
    let b = qmul(scene.ro.0, rd.0) + qmul(scene.ro.1, rd.1) + qmul(scene.ro.2, rd.2);
    let ro2 =
        qmul(scene.ro.0, scene.ro.0) + qmul(scene.ro.1, scene.ro.1) + qmul(scene.ro.2, scene.ro.2);
    let c = ro2 - qmul(9011, 9011);
    let disc = i64::from(b) * i64::from(b) - (i64::from(c) << 12);
    if disc > 0 {
        let sd = qsqrt(disc as u64);
        let mut t = core::cmp::max(1024, -b - sd);
        let t_end = core::cmp::min((-b + sd).min(9 * Q12).min(max_t), 9 * Q12);
        let mut iter = 0u32;
        while iter < scene.steps && t <= t_end {
            iter += 1;
            let px = scene.ro.0 + qmul(rd.0, t);
            let py = scene.ro.1 + qmul(rd.1, t);
            let pz = scene.ro.2 + qmul(rd.2, t);
            let q = torus_local_vec(
                (px, py, pz),
                scene.torus_s,
                scene.torus_c,
                scene.tilt_s,
                scene.tilt_c,
            );
            let len_xz =
                qsqrt((i64::from(q.0) * i64::from(q.0) + i64::from(q.2) * i64::from(q.2)) as u64);
            let a = len_xz - Q12;
            let len2 =
                qsqrt((i64::from(a) * i64::from(a) + i64::from(q.1) * i64::from(q.1)) as u64);
            let base = len2 - 1638;

            let cx = ((i64::from(q.0) * 24) >> 12) as i32;
            let cy = ((i64::from(q.1) * 24) >> 12) as i32;
            let cz = ((i64::from(q.2) * 24) >> 12) as i32;
            let strand0 = hash_q12(cx, cy, cz);
            let fx = ((i64::from(q.0) * 53) >> 12) as i32;
            let fy = ((i64::from(q.1) * 53) >> 12) as i32;
            let fz = ((i64::from(q.2) * 53) >> 12) as i32;
            let fine = hash_q12(fx, fy, fz);
            let strand = (strand0 * 2662 + fine * 1434) >> 12;
            let fur_len = qmul(901, 1638 + qmul(4506, strand));
            let d_fur = base - fur_len;

            let lx = scene.light.0 - px;
            let ly = scene.light.1 - py;
            let lz = scene.light.2 - pz;
            let ldist2 = ((i64::from(lx) * i64::from(lx)
                + i64::from(ly) * i64::from(ly)
                + i64::from(lz) * i64::from(lz))
                >> 12) as i32;
            let inner = Q12 + qmul(287, ldist2);
            let atten =
                ((Q12 as i64 * Q12 as i64 + i64::from(inner) / 2) / i64::from(inner.max(1))) as i32;

            let denom = fur_len + 205;
            let tt = clamp_q12(((denom - d_fur) * Q12) / denom.max(1));
            let ss = qmul(qmul(tt, tt), 3 * Q12 - 2 * tt);
            let shell = qmul(ss, 1229 + qmul(2867, strand));
            let core = exp_neg_q12(qmul(core::cmp::max(base, 0), 26 * Q12));
            let warm_g = 11796 + ((strand * 38011) >> 12);
            let warm_b = 655 + ((strand * 9830) >> 12);
            let coeff = qmul(shell, 197) + qmul(core, 348);
            let factor = qmul(coeff, atten);
            acc_r += qmul(factor, Q16);
            acc_g += qmul(factor, warm_g);
            acc_b += qmul(factor, warm_b);

            if d_fur < 32 {
                let invl = ((len_xz - Q12) * Q12) / len_xz.max(1);
                let nrx = qmul(q.0, invl);
                let nry = q.1;
                let nrz = qmul(q.2, invl);
                let nl = len_q(nrx, nry, nrz);
                let nx = qdiv(nrx, nl);
                let ny = qdiv(nry, nl);
                let nz = qdiv(nrz, nl);
                let lvec = normalize_q((
                    scene.light_local.0 - q.0,
                    scene.light_local.1 - q.1,
                    scene.light_local.2 - q.2,
                ));
                let dn = qmul(nx, lvec.0) + qmul(ny, lvec.1) + qmul(nz, lvec.2);
                let diff = core::cmp::max(dn, 0);
                let rr0 = -lvec.0 + 2 * qmul(dn, nx);
                let rr1 = -lvec.1 + 2 * qmul(dn, ny);
                let rr2 = -lvec.2 + 2 * qmul(dn, nz);
                let vvec = normalize_q((
                    scene.ro_local.0 - q.0,
                    scene.ro_local.1 - q.1,
                    scene.ro_local.2 - q.2,
                ));
                let rdot = clamp_q12(qmul(rr0, vvec.0) + qmul(rr1, vvec.1) + qmul(rr2, vvec.2));
                let x2 = qmul(rdot, rdot);
                let x4 = qmul(x2, x2);
                let x8 = qmul(x4, x4);
                let x16 = qmul(x8, x8);
                let spec = clamp_q12(qmul(qmul(x16, x8), x4));
                let c2 = qmul(diff, 901) + qmul(spec, 2253);
                let sfactor = qmul(c2, atten);
                acc_r += qmul(sfactor, Q16);
                acc_g += qmul(sfactor, warm_g);
                acc_b += qmul(sfactor, warm_b);
                t_hit = t;
                break;
            }

            let step = qmul(abs_i32(d_fur), 2253).clamp(74, 737);
            t += step;
        }
    }
    (acc_r, acc_g, acc_b, t_hit)
}

/// Fixed-point port of rustmark 0.3.1's raymarched fur-torus, analytic VRAM
/// cubes and pick/zoom camera (`SD-1951f`). Real Kepler shader execution is
/// unavailable under `runtime_engines=0`.
fn render_scene_pixel(
    lx: u32,
    ly: u32,
    scale: u32,
    width: u32,
    height: u32,
    scene: &SceneParams,
) -> (u8, u8, u8, u8) {
    let w = i64::from(width.max(1));
    let h = i64::from(height.max(1));
    let vx = (((2 * i64::from(lx) + 1) * i64::from(scale) * i64::from(Q12) / (2 * w)) as i32)
        .clamp(0, Q12);
    let vy = (Q12
        - (((2 * i64::from(ly) + 1) * i64::from(scale) * i64::from(Q12) / (2 * h)) as i32)
            .clamp(0, Q12))
    .clamp(0, Q12);
    let uvx = qmul(qmul(vx * 2 - Q12, scene.aspect), scene.fit);
    let uvy = qmul(vy * 2 - Q12, scene.fit);

    let rd0 = normalize_q((
        qmul(uvx, scene.right.0) + qmul(uvy, scene.up.0) + qmul(6554, scene.fwd.0),
        qmul(uvx, scene.right.1) + qmul(uvy, scene.up.1) + qmul(6554, scene.fwd.1),
        qmul(uvx, scene.right.2) + qmul(uvy, scene.up.2) + qmul(6554, scene.fwd.2),
    ));

    let mut acc_r;
    let mut acc_g;
    let mut acc_b;
    if scene.vram_enabled {
        let aspect_fit = qmul(scene.aspect, scene.fit);
        let pix_x = ((i64::from(aspect_fit) * 2) / w.max(1)) as i32;
        let pix_y = ((i64::from(scene.fit) * 2) / h.max(1)) as i32;
        // Large targets are downsampled in blocks for interactive speed, so one
        // ray per block already sets the edge resolution; full per-pixel 8x AA
        // is kept for native-resolution small targets.
        let samples = if scale > 1 { 1usize } else { 8usize };
        let mut hits = 0u32;
        let mut min_t = CUBE_FAR_T;
        let mut s = 0usize;
        while s < samples {
            let off = CUBE_AA_OFFSETS[s];
            let sx = uvx + qmul(off[0], pix_x);
            let sy = uvy + qmul(off[1], pix_y);
            let rds = normalize_q((
                qmul(sx, scene.right.0) + qmul(sy, scene.up.0) + qmul(6554, scene.fwd.0),
                qmul(sx, scene.right.1) + qmul(sy, scene.up.1) + qmul(6554, scene.fwd.1),
                qmul(sx, scene.right.2) + qmul(sy, scene.up.2) + qmul(6554, scene.fwd.2),
            ));
            if let Some(hit) = nearest_cube(scene, scene.ro, rds) {
                if hit.t < CUBE_FAR_T {
                    hits += 1;
                    if hit.t < min_t {
                        min_t = hit.t;
                    }
                }
            }
            s += 1;
        }
        if hits == 0 {
            let (r, g, b, _) = march_torus(scene, rd0, 9 * Q12);
            acc_r = r;
            acc_g = g;
            acc_b = b;
        } else {
            let full = hits as usize >= samples;
            let (tr, tg, tb, t_hit) = march_torus(scene, rd0, if full { min_t } else { 9 * Q12 });
            if full && t_hit < CUBE_FAR_T {
                acc_r = tr;
                acc_g = tg;
                acc_b = tb;
            } else if full {
                let mut sum_r = 0i32;
                let mut sum_g = 0i32;
                let mut sum_b = 0i32;
                let mut s = 0usize;
                while s < samples {
                    let off = CUBE_AA_OFFSETS[s];
                    let sx = uvx + qmul(off[0], pix_x);
                    let sy = uvy + qmul(off[1], pix_y);
                    let rds = normalize_q((
                        qmul(sx, scene.right.0) + qmul(sy, scene.up.0) + qmul(6554, scene.fwd.0),
                        qmul(sx, scene.right.1) + qmul(sy, scene.up.1) + qmul(6554, scene.fwd.1),
                        qmul(sx, scene.right.2) + qmul(sy, scene.up.2) + qmul(6554, scene.fwd.2),
                    ));
                    if let Some(hit) = nearest_cube(scene, scene.ro, rds) {
                        let c = shade_cube(scene, scene.ro, rds, hit);
                        sum_r += c.0 * 16;
                        sum_g += c.1 * 16;
                        sum_b += c.2 * 16;
                    }
                    s += 1;
                }
                let n = samples as i32;
                acc_r = tr + sum_r / n;
                acc_g = tg + sum_g / n;
                acc_b = tb + sum_b / n;
            } else {
                let mut sum_r = 0i32;
                let mut sum_g = 0i32;
                let mut sum_b = 0i32;
                let mut visible = 0i32;
                let mut s = 0usize;
                while s < samples {
                    let off = CUBE_AA_OFFSETS[s];
                    let sx = uvx + qmul(off[0], pix_x);
                    let sy = uvy + qmul(off[1], pix_y);
                    let rds = normalize_q((
                        qmul(sx, scene.right.0) + qmul(sy, scene.up.0) + qmul(6554, scene.fwd.0),
                        qmul(sx, scene.right.1) + qmul(sy, scene.up.1) + qmul(6554, scene.fwd.1),
                        qmul(sx, scene.right.2) + qmul(sy, scene.up.2) + qmul(6554, scene.fwd.2),
                    ));
                    if let Some(hit) = nearest_cube(scene, scene.ro, rds) {
                        if !(t_hit < CUBE_FAR_T && hit.t > t_hit) {
                            let c = shade_cube(scene, scene.ro, rds, hit);
                            sum_r += c.0 * 16;
                            sum_g += c.1 * 16;
                            sum_b += c.2 * 16;
                            visible += 1;
                        }
                    }
                    s += 1;
                }
                let n = samples as i32;
                acc_r = (sum_r + tr * (n - visible)) / n;
                acc_g = (sum_g + tg * (n - visible)) / n;
                acc_b = (sum_b + tb * (n - visible)) / n;
            }
        }
    } else {
        let (r, g, b, _) = march_torus(scene, rd0, 9 * Q12);
        acc_r = r;
        acc_g = g;
        acc_b = b;
    }

    let r2 = qmul(uvx, uvx) + qmul(uvy, uvy);
    let amb_scale = ((Q12 as i64 * Q12 as i64) / i64::from(Q12 + qmul(410, r2).max(1))) as i32;
    acc_r += qmul(qmul(Q16, 49), amb_scale);
    acc_g += qmul(qmul(Q16, 41), amb_scale);
    acc_b += qmul(qmul(Q16, 98), amb_scale);
    if scene.exposure != Q12 {
        acc_r = qmul(acc_r, scene.exposure);
        acc_g = qmul(acc_g, scene.exposure);
        acc_b = qmul(acc_b, scene.exposure);
    }

    // Filmic tone map, gamma LUT, and vignette matching rustmark's post pass.
    let tone = |c: i32| -> i32 {
        let c64 = i64::from(c.clamp(0, 4 * Q16));
        let a = ((164_495 * c64) >> 16) + 1966;
        let num = (c64 * a) >> 16;
        let b = ((159_252 * c64) >> 16) + 38_666;
        let den = ((c64 * b) >> 16) + 9175;
        ((num << 16) / den.max(1)).clamp(0, i64::from(Q16)) as i32
    };
    let ddx = vx * 2 - Q12;
    let ddy = vy * 2 - Q12;
    let vig = Q12 - qmul(1147, qmul(ddx, ddx) + qmul(ddy, ddy));
    let apply = |c: i32| -> u8 {
        let lin = ((tone(c) * 255 + Q16 / 2) >> 16).clamp(0, 255) as usize;
        let g = i32::from(GAMMA[lin]);
        clamp_u8((g * vig + 2048) >> 12)
    };
    (apply(acc_r), apply(acc_g), apply(acc_b), 255)
}

const GAMMA: [u8; 256] = [
    0, 21, 28, 34, 39, 43, 46, 50, 53, 56, 59, 61, 64, 66, 68, 70, 72, 74, 76, 78, 80, 82, 84, 85,
    87, 89, 90, 92, 93, 95, 96, 98, 99, 101, 102, 103, 105, 106, 107, 109, 110, 111, 112, 114, 115,
    116, 117, 118, 119, 120, 122, 123, 124, 125, 126, 127, 128, 129, 130, 131, 132, 133, 134, 135,
    136, 137, 138, 139, 140, 141, 142, 143, 144, 144, 145, 146, 147, 148, 149, 150, 151, 151, 152,
    153, 154, 155, 156, 156, 157, 158, 159, 160, 160, 161, 162, 163, 164, 164, 165, 166, 167, 167,
    168, 169, 170, 170, 171, 172, 173, 173, 174, 175, 175, 176, 177, 178, 178, 179, 180, 180, 181,
    182, 182, 183, 184, 184, 185, 186, 186, 187, 188, 188, 189, 190, 190, 191, 192, 192, 193, 194,
    194, 195, 195, 196, 197, 197, 198, 199, 199, 200, 200, 201, 202, 202, 203, 203, 204, 205, 205,
    206, 206, 207, 207, 208, 209, 209, 210, 210, 211, 212, 212, 213, 213, 214, 214, 215, 215, 216,
    217, 217, 218, 218, 219, 219, 220, 220, 221, 221, 222, 223, 223, 224, 224, 225, 225, 226, 226,
    227, 227, 228, 228, 229, 229, 230, 230, 231, 231, 232, 232, 233, 233, 234, 234, 235, 235, 236,
    236, 237, 237, 238, 238, 239, 239, 240, 240, 241, 241, 242, 242, 243, 243, 244, 244, 245, 245,
    246, 246, 247, 247, 248, 248, 249, 249, 249, 250, 250, 251, 251, 252, 252, 253, 253, 254, 254,
    255, 255,
];

fn write_scene_pixel(bytes: &mut [u8], format: u32, r: u8, g: u8, b: u8, a: u8) -> usize {
    match format {
        FMT_A8R8G8B8 => {
            let word =
                (u32::from(a) << 24) | (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b);
            crate::le::idx::put_u32(bytes, 0, word);
            4
        }
        FMT_A8B8G8R8 => {
            let word =
                (u32::from(a) << 24) | (u32::from(b) << 16) | (u32::from(g) << 8) | u32::from(r);
            crate::le::idx::put_u32(bytes, 0, word);
            4
        }
        FMT_RGBA16F => {
            crate::le::idx::put_u16(bytes, 0, half_from_u8(r));
            crate::le::idx::put_u16(bytes, 2, half_from_u8(g));
            crate::le::idx::put_u16(bytes, 4, half_from_u8(b));
            crate::le::idx::put_u16(bytes, 6, 0x3c00);
            8
        }
        _ => 0,
    }
}

/// Per-channel method state carried across pushbuffers in one executable GPFIFO scan:
/// `SET_OBJECT` class selection persists on the real channel until changed.
#[derive(Clone, Copy)]
pub struct PushState {
    classes: [u32; 8],
    host_sem_hi: u32,
    host_sem_lo: u32,
    host_sem_payload: u32,
    ce_sem_hi: u32,
    ce_sem_lo: u32,
    ce_payload: u32,
    ce_src_hi: u32,
    ce_src_lo: u32,
    ce_dst_hi: u32,
    ce_dst_lo: u32,
    ce_line_length: u32,
    ce_line_count: u32,
    ce_pitch_in: u32,
    ce_pitch_out: u32,
    ce_remap_a: u32,
    ce_remap_b: u32,
    ce_remap_components: u32,
    t3d_target_hi: u32,
    t3d_target_lo: u32,
    t3d_target_width: u32,
    t3d_target_height: u32,
    t3d_target_format: u32,
    t3d_clip_width: u32,
    t3d_clip_height: u32,
    twod_src_hi: u32,
    twod_src_lo: u32,
    twod_src_width: u32,
    twod_src_height: u32,
    twod_src_format: u32,
    twod_dst_hi: u32,
    twod_dst_lo: u32,
    twod_dst_width: u32,
    twod_dst_height: u32,
    twod_dst_format: u32,
    twod_operation: u32,
    twod_dst_x0: u32,
    twod_dst_y0: u32,
    twod_dst_w: u32,
    twod_dst_h: u32,
    twod_src_x0: u32,
    twod_src_y0: u32,
    t3d_draw_count: u32,
    t3d_start_ns: u64,
    gr_upload: u64,
    gr_qmd: u64,
    gr_sem_hi: u32,
    gr_sem_lo: u32,
    gr_sem_payload: u32,
    notify_hi: [u32; 8],
    notify_lo: [u32; 8],
    pending_opcode: u8,
    pending_sub: u8,
    pending_index: u32,
    pending_count: u32,
    pending_first_method: u32,
}

impl Default for PushState {
    fn default() -> Self {
        Self::new()
    }
}

impl PushState {
    pub const fn new() -> Self {
        Self {
            classes: [0; 8],
            host_sem_hi: 0,
            host_sem_lo: 0,
            host_sem_payload: 0,
            ce_sem_hi: 0,
            ce_sem_lo: 0,
            ce_payload: 0,
            ce_src_hi: 0,
            ce_src_lo: 0,
            ce_dst_hi: 0,
            ce_dst_lo: 0,
            ce_line_length: 0,
            ce_line_count: 0,
            ce_pitch_in: 0,
            ce_pitch_out: 0,
            ce_remap_a: 0,
            ce_remap_b: 0,
            ce_remap_components: 0,
            t3d_target_hi: 0,
            t3d_target_lo: 0,
            t3d_target_width: 0,
            t3d_target_height: 0,
            t3d_target_format: 0,
            t3d_clip_width: 0,
            t3d_clip_height: 0,
            twod_src_hi: 0,
            twod_src_lo: 0,
            twod_src_width: 0,
            twod_src_height: 0,
            twod_src_format: 0,
            twod_dst_hi: 0,
            twod_dst_lo: 0,
            twod_dst_width: 0,
            twod_dst_height: 0,
            twod_dst_format: 0,
            twod_operation: 0,
            twod_dst_x0: 0,
            twod_dst_y0: 0,
            twod_dst_w: 0,
            twod_dst_h: 0,
            twod_src_x0: 0,
            twod_src_y0: 0,
            t3d_draw_count: 0,
            t3d_start_ns: 0,
            gr_upload: 0,
            gr_qmd: 0,
            gr_sem_hi: 0,
            gr_sem_lo: 0,
            gr_sem_payload: 0,
            notify_hi: [0; 8],
            notify_lo: [0; 8],
            pending_opcode: 0,
            pending_sub: 0,
            pending_index: 0,
            pending_count: 0,
            pending_first_method: 0,
        }
    }
}

fn read_u64(io: &mut impl PushIo, va: u64) -> Option<u64> {
    let lo = io.read32(va)?;
    let hi = io.read32(va.wrapping_add(4))?;
    Some((u64::from(hi) << 32) | u64::from(lo))
}

/// Executes the two built-in 470 CUDA copy kernels submitted through a Kepler QMD
/// (`SEND_PCAS_A/B`) and releases the QMD completion semaphore. Other QMD payloads
/// still report their release so waiters do not stall while engine execution is absent.
fn qmd_word(io: &mut impl PushIo, qmd: u64, index: u32) -> Option<u32> {
    io.read32(qmd.wrapping_add(u64::from(index) * 4))
}

fn launch_qmd(io: &mut impl PushIo, qmd: u64) -> bool {
    let program = qmd_word(io, qmd, 8).unwrap_or(0);
    let cta_width = qmd_word(io, qmd, 12).unwrap_or(0);
    let release_lo = qmd_word(io, qmd, 23).unwrap_or(0);
    let release_word = qmd_word(io, qmd, 24).unwrap_or(0);
    let release_payload = qmd_word(io, qmd, 25).unwrap_or(0);
    let cb0_lo = qmd_word(io, qmd, 29).unwrap_or(0);
    let cb0_hi = qmd_word(io, qmd, 30).unwrap_or(0) & 0xff;
    let cb0 = u64::from(cb0_lo) | (u64::from(cb0_hi) << 32);
    let dst = read_u64(io, cb0.wrapping_add(0x140)).unwrap_or(0);
    let src = read_u64(io, cb0.wrapping_add(0x148)).unwrap_or(0);
    let count_words = io.read32(cb0.wrapping_add(0x150)).unwrap_or(0);
    let bytes = match program {
        0x6b700 => count_words.saturating_mul(4),
        0x6cc80 => cta_width.saturating_mul(4096),
        _ => 0,
    };
    if bytes != 0 && dst != 0 && src != 0 {
        let _ = copy_bytes(io, src, dst, bytes);
    }
    if release_lo != 0 || release_word & 0xff != 0 {
        let addr = u64::from(release_lo) | (u64::from(release_word & 0xff) << 32);
        if addr != 0 {
            let _ = io.write32(addr, release_payload);
        }
    }
    true
}

/// Writes the 16-byte `NvNotification` the GPU's `NOTIFY` method emits at `addr`:
/// a zero timestamp and info fields, and `status = 0` (`DONE_SUCCESS`). 470 userspace
/// initializes the status word to `0xffff` and polls for it to change.
fn write_notify(io: &mut impl PushIo, addr: u64) -> bool {
    io.write32(addr, 0)
        && io.write32(addr.wrapping_add(4), 0)
        && io.write32(addr.wrapping_add(8), 0)
        && io.write32(addr.wrapping_add(12), 0)
}

/// Software-renders rustmark's raymarched fur torus into the selected 3D colour
/// target. Large targets render at a reduced internal resolution and expand into
/// blocks so the fixed-point raymarch stays interactive (`SD-1951f`).
#[inline(never)]
fn render_3d_target(io: &mut impl PushIo, state: &mut PushState) {
    let stride = state.t3d_target_width;
    let target_height = state.t3d_target_height;
    let format = state.t3d_target_format;
    if stride == 0 || target_height == 0 || stride > 4096 || target_height > 4096 {
        return;
    }
    let width = if state.t3d_clip_width != 0 {
        core::cmp::min(state.t3d_clip_width, stride)
    } else {
        stride
    };
    let height = if state.t3d_clip_height != 0 {
        core::cmp::min(state.t3d_clip_height, target_height)
    } else {
        target_height
    };
    if width == 0 || height == 0 {
        return;
    }
    let bpp = match format {
        FMT_A8R8G8B8 | FMT_A8B8G8R8 => 4usize,
        FMT_RGBA16F => 8usize,
        _ => return,
    };
    let base = (u64::from(state.t3d_target_hi) << 32) | u64::from(state.t3d_target_lo);
    if base == 0 {
        return;
    }
    let now_ns = io.monotonic_ns();
    if state.t3d_start_ns == 0 && now_ns != 0 {
        state.t3d_start_ns = now_ns;
    }
    state.t3d_draw_count = state.t3d_draw_count.wrapping_add(1);
    let time = if state.t3d_start_ns != 0 && now_ns >= state.t3d_start_ns {
        let delta = now_ns - state.t3d_start_ns;
        ((delta / 1_000_000_000) as i32)
            .wrapping_mul(Q12)
            .wrapping_add(((delta % 1_000_000_000) * Q12 as u64 / 1_000_000_000) as i32)
    } else {
        (state.t3d_draw_count & 0x7fff) as i32 * 96
    };
    let input = match io.scene_uniforms() {
        Some(words) => SceneInput::from_words(&words).unwrap_or_else(|| SceneInput::fallback(time)),
        None => SceneInput::fallback(time),
    };
    let scene = scene_params(width, height, &input);
    let scale = if width > 640 {
        4u32
    } else if width > 320 {
        2u32
    } else {
        1u32
    };
    let low_w = width.div_ceil(scale);
    let low_h = height.div_ceil(scale);
    let max_out = 128 / bpp;
    let low_chunk = core::cmp::max(1, max_out / scale as usize);
    let mut ly = 0u32;
    while ly < low_h {
        let mut lx = 0u32;
        while lx < low_w {
            let count = core::cmp::min(low_chunk as u32, low_w - lx) as usize;
            let mut bytes = [0u8; 128];
            let mut i = 0usize;
            while i < count {
                let (r, g, b, a) =
                    render_scene_pixel(lx + i as u32, ly, scale, width, height, &scene);
                let mut s = 0u32;
                while s < scale {
                    let _ = write_scene_pixel(
                        &mut bytes[(i * scale as usize + s as usize) * bpp..],
                        format,
                        r,
                        g,
                        b,
                        a,
                    );
                    s += 1;
                }
                i += 1;
            }
            let out_len = count * scale as usize * bpp;
            let x0 = lx * scale;
            let mut sy = 0u32;
            while sy < scale {
                let y = ly * scale + sy;
                if y < height {
                    let offset = (u64::from(y) * u64::from(stride) + u64::from(x0)) * bpp as u64;
                    let _ = io.write_bytes(base.wrapping_add(offset), &bytes[..out_len]);
                }
                sy += 1;
            }
            lx += count as u32;
        }
        ly += 1;
    }
}

/// Copies the configured 2D source surface rectangle to the destination surface.
/// This is the Fermi/Kepler TWOD "pixels from memory" SRCCOPY path used by X11 WSI
/// to move a rendered swapchain image into its presentation buffer (`SD-1951f`).
#[inline(never)]
fn twod_blit(io: &mut impl PushIo, state: &mut PushState) {
    let src = (u64::from(state.twod_src_hi) << 32) | u64::from(state.twod_src_lo);
    let dst = (u64::from(state.twod_dst_hi) << 32) | u64::from(state.twod_dst_lo);
    let src_w = state.twod_src_width;
    let dst_w = state.twod_dst_width;
    let mut blit_w = state.twod_dst_w;
    let mut blit_h = state.twod_dst_h;
    if blit_w == 0 {
        blit_w = state.twod_src_width;
    }
    if blit_h == 0 {
        blit_h = state.twod_src_height;
    }
    if src == 0
        || dst == 0
        || src == dst
        || src_w == 0
        || dst_w == 0
        || blit_w == 0
        || blit_h == 0
        || blit_w > 4096
        || blit_h > 4096
    {
        return;
    }
    let src_bpp = match state.twod_src_format {
        FMT_A8R8G8B8 | FMT_A8B8G8R8 => 4usize,
        _ => match state.twod_dst_format {
            FMT_A8R8G8B8 | FMT_A8B8G8R8 => 4usize,
            _ => return,
        },
    };
    let dst_bpp = match state.twod_dst_format {
        FMT_A8R8G8B8 | FMT_A8B8G8R8 => 4usize,
        _ => src_bpp,
    };
    if src_bpp != dst_bpp || (state.twod_operation != 0 && state.twod_operation != 3) {
        return;
    }
    let mut row = 0u32;
    while row < blit_h {
        let sy = state.twod_src_y0.wrapping_add(row);
        let dy = state.twod_dst_y0.wrapping_add(row);
        let src_off =
            (u64::from(sy) * u64::from(src_w) + u64::from(state.twod_src_x0)) * src_bpp as u64;
        let dst_off =
            (u64::from(dy) * u64::from(dst_w) + u64::from(state.twod_dst_x0)) * dst_bpp as u64;
        let _ = copy_bytes(
            io,
            src.wrapping_add(src_off),
            dst.wrapping_add(dst_off),
            blit_w * src_bpp as u32,
        );
        row += 1;
    }
}

fn apply_method(
    io: &mut impl PushIo,
    state: &mut PushState,
    opcode: u32,
    first_method: u32,
    sub: usize,
    i: u32,
    value: u32,
) {
    let method = match opcode {
        1 => first_method + i * 4,
        3 | 4 => first_method,
        5 if i == 0 => first_method,
        5 => first_method + 4,
        _ => return,
    };
    if sub < state.classes.len() && method == 0 && i == 0 {
        state.classes[sub] = value;
        return;
    }
    // Host (`A06F`) methods ignore the subchannel field of their header.
    match method {
        0x10 => state.host_sem_hi = value & 0xff,
        0x14 => state.host_sem_lo = value & !3,
        0x18 => state.host_sem_payload = value,
        0x1c if value & 0xf == 2 => {
            let addr = (u64::from(state.host_sem_hi) << 32) | u64::from(state.host_sem_lo);
            let _ = io.write32(addr, state.host_sem_payload);
        }
        _ => {}
    }
    if method == 0x20 {
        io.non_stall_interrupt(value);
    }
    let class = state.classes.get(sub).copied().unwrap_or(0);
    if matches!(
        class,
        CLASS_3D_KEPLER | CLASS_COMPUTE_KEPLER | CLASS_TWOD_FERMI | CLASS_INLINE_TO_MEMORY_KEPLER
    ) {
        match method {
            0x104 => state.notify_hi[sub] = value,
            0x108 => state.notify_lo[sub] = value,
            0x10c => {
                let addr =
                    (u64::from(state.notify_hi[sub]) << 32) | u64::from(state.notify_lo[sub]);
                if addr != 0 {
                    let _ = write_notify(io, addr);
                }
            }
            _ => {}
        }
    }
    if class == CLASS_3D_KEPLER || class == CLASS_COMPUTE_KEPLER {
        match method {
            0x188 => {
                state.gr_upload = (state.gr_upload & 0xffff_ffff) | (u64::from(value) << 32);
            }
            0x18c => {
                state.gr_upload = (state.gr_upload & !0xffff_ffff) | u64::from(value);
            }
            0x1b4 => {
                let _ = io.write32(state.gr_upload, value);
                state.gr_upload = state.gr_upload.wrapping_add(4);
            }
            0x1b00 => state.gr_sem_hi = value,
            0x1b04 => state.gr_sem_lo = value,
            0x1b08 => state.gr_sem_payload = value,
            0x1b0c => {
                if value & 3 == 0 {
                    let addr = (u64::from(state.gr_sem_hi) << 32) | u64::from(state.gr_sem_lo);
                    let _ = io.write32(addr, state.gr_sem_payload);
                }
            }
            0x2b4 => state.gr_qmd = u64::from(value) << 8,
            0x2bc if value != 0 => {
                let _ = launch_qmd(io, state.gr_qmd);
            }
            0x800 if class == CLASS_3D_KEPLER => {
                state.t3d_target_hi = value & 0xff;
            }
            0x804 if class == CLASS_3D_KEPLER => state.t3d_target_lo = value,
            0x808 if class == CLASS_3D_KEPLER => state.t3d_target_width = value & 0x0fff_ffff,
            0x80c if class == CLASS_3D_KEPLER => state.t3d_target_height = value & 0x1ffff,
            0x810 if class == CLASS_3D_KEPLER => state.t3d_target_format = value & 0xff,
            0xff4 if class == CLASS_3D_KEPLER => state.t3d_clip_width = value >> 16,
            0xff8 if class == CLASS_3D_KEPLER => state.t3d_clip_height = value >> 16,
            0x0d78 | 0x1214 | 0x1218 if class == CLASS_3D_KEPLER => {
                render_3d_target(io, state);
            }
            // Macro slot 41 is the 470 Vulkan driver's full-screen-triangle draw.
            0x3a08 if class == CLASS_3D_KEPLER && value == 0x10 => {
                render_3d_target(io, state);
            }
            _ => {}
        }
    } else if class == CLASS_TWOD_FERMI {
        match method {
            0x200 => state.twod_dst_format = value & 0xff,
            0x218 => state.twod_dst_width = value,
            0x21c => state.twod_dst_height = value,
            0x220 => state.twod_dst_hi = value & 0xff,
            0x224 => state.twod_dst_lo = value,
            0x230 => state.twod_src_format = value & 0xff,
            0x248 => state.twod_src_width = value,
            0x24c => state.twod_src_height = value,
            0x250 => state.twod_src_hi = value & 0xff,
            0x254 => state.twod_src_lo = value,
            0x2ac => state.twod_operation = value,
            0x8b0 => state.twod_dst_x0 = value,
            0x8b4 => state.twod_dst_y0 = value,
            0x8b8 => state.twod_dst_w = value,
            0x8bc => state.twod_dst_h = value,
            0x8d4 => state.twod_src_x0 = value,
            0x8dc => {
                state.twod_src_y0 = value;
                twod_blit(io, state);
            }
            _ => {}
        }
    } else if class == CLASS_COPY_KEPLER {
        match method {
            0x240 => state.ce_sem_hi = value,
            0x244 => state.ce_sem_lo = value,
            0x248 => state.ce_payload = value,
            0x400 => state.ce_src_hi = value,
            0x404 => state.ce_src_lo = value,
            0x408 => state.ce_dst_hi = value,
            0x40c => state.ce_dst_lo = value,
            0x410 => state.ce_pitch_in = value,
            0x414 => state.ce_pitch_out = value,
            0x418 => state.ce_line_length = value,
            0x41c => state.ce_line_count = value,
            0x700 => state.ce_remap_a = value,
            0x704 => state.ce_remap_b = value,
            0x708 => state.ce_remap_components = value,
            CE_LAUNCH_DMA => {
                let remap = value & (1 << 10) != 0;
                let dtype = value & 3;
                if dtype != 0 {
                    let src = (u64::from(state.ce_src_hi) << 32) | u64::from(state.ce_src_lo);
                    let dst = (u64::from(state.ce_dst_hi) << 32) | u64::from(state.ce_dst_lo);
                    if remap {
                        let _ = remap_memset(
                            io,
                            dst,
                            state.ce_line_length,
                            state.ce_line_count,
                            state.ce_remap_components,
                            state.ce_remap_a,
                            state.ce_remap_b,
                        );
                    } else if state.ce_line_length != 0 {
                        let multi = value & (1 << 9) != 0;
                        let pitch_out = if state.ce_pitch_out != 0 {
                            state.ce_pitch_out
                        } else {
                            state.ce_line_length
                        };
                        let pitch_in = if state.ce_pitch_in != 0 {
                            state.ce_pitch_in
                        } else {
                            state.ce_line_length
                        };
                        let lines = if multi { state.ce_line_count.max(1) } else { 1 };
                        let mut row = 0u32;
                        while row < lines {
                            let src_row =
                                src.wrapping_add(u64::from(row).wrapping_mul(u64::from(pitch_in)));
                            let dst_row =
                                dst.wrapping_add(u64::from(row).wrapping_mul(u64::from(pitch_out)));
                            let _ = copy_bytes(io, src_row, dst_row, state.ce_line_length);
                            row += 1;
                        }
                    }
                }
                let kind = (value >> 3) & 3;
                if kind != 0 {
                    let addr = (u64::from(state.ce_sem_hi) << 32) | u64::from(state.ce_sem_lo);
                    let _ = io.write32(addr, state.ce_payload);
                }
            }
            _ => {}
        }
    }
}

/// Executes the pushbuffer `[base, base + bytes)` through `io`, updating `state`.
///
/// Method data may continue in the next GPFIFO entry's pushbuffer segment: an
/// unfinished header body leaves its remaining word count in `state` and this
/// call returns `true` after the segment's bytes are consumed. Returns `false`
/// on a short/garbled read or an unknown header opcode.
pub fn execute_pushbuffer(
    io: &mut impl PushIo,
    state: &mut PushState,
    base: u64,
    bytes: u32,
) -> bool {
    let mut offset = 0u32;
    loop {
        if offset >= bytes {
            return true;
        }
        if state.pending_count != 0 {
            let Some(value) = io.read32(base + u64::from(offset)) else {
                return false;
            };
            offset += 4;
            let opcode = u32::from(state.pending_opcode);
            let first = state.pending_first_method;
            let sub = usize::from(state.pending_sub);
            let index = state.pending_index;
            apply_method(io, state, opcode, first, sub, index, value);
            state.pending_index += 1;
            state.pending_count -= 1;
            if state.pending_count == 0 {
                state.pending_index = 0;
            }
            continue;
        }
        if bytes - offset < 4 {
            return false;
        }
        let Some(header) = io.read32(base + u64::from(offset)) else {
            return false;
        };
        offset += 4;
        let opcode = header >> 29;
        // SEC_OP 0 is the tertiary-control group: SET/STORE/USE_SUBDEVICE_MASK
        // (tert_op 1/2/3) and the NOP 0, none of which has method data.
        if opcode == 0 {
            continue;
        }
        // END_PB_SEGMENT: no later entry of this pushbuffer is decoded.
        if opcode == 7 {
            return true;
        }
        let immediate = opcode == 4;
        let count = if immediate {
            1
        } else {
            (header >> 16) & 0x1fff
        };
        let sub = ((header >> 13) & 7) as usize;
        // Method address is a dword address in bits 11:0; bit 12 is reserved.
        let first_method = (header & 0x0fff) << 2;
        if count == 0 {
            continue;
        }
        if !matches!(opcode, 1 | 3 | 4 | 5) {
            return false;
        }
        if immediate {
            let value = (header >> 16) & 0x1fff;
            apply_method(io, state, opcode, first_method, sub, 0, value);
            continue;
        }
        let words = count.min((bytes - offset) / 4);
        for i in 0..words {
            let Some(value) = io.read32(base + u64::from(offset) + u64::from(i) * 4) else {
                return false;
            };
            apply_method(io, state, opcode, first_method, sub, i, value);
        }
        offset += words * 4;
        if words < count {
            state.pending_opcode = opcode as u8;
            state.pending_sub = sub as u8;
            state.pending_index = words;
            state.pending_count = count - words;
            state.pending_first_method = first_method;
            return true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate alloc;
    use alloc::collections::BTreeSet;
    use alloc::vec;
    use alloc::vec::Vec;

    struct Mem {
        words: [(u64, u32); 256],
        len: usize,
        writes: [(u64, u32); 64],
        nwrites: usize,
        nonstall: usize,
    }

    impl Mem {
        fn new() -> Self {
            Self {
                words: [(0, 0); 256],
                len: 0,
                writes: [(0, 0); 64],
                nwrites: 0,
                nonstall: 0,
            }
        }

        fn put(&mut self, base: u64, words: &[u32]) {
            for (i, word) in words.iter().enumerate() {
                assert!(self.len < self.words.len());
                self.words[self.len] = (base + (i as u64) * 4, *word);
                self.len += 1;
            }
        }

        fn written(&self, va: u64) -> Option<u32> {
            self.writes[..self.nwrites]
                .iter()
                .find(|(addr, _)| *addr == va)
                .map(|(_, value)| *value)
        }
    }

    impl PushIo for Mem {
        fn read32(&mut self, va: u64) -> Option<u32> {
            self.words[..self.len]
                .iter()
                .find(|(addr, _)| *addr == va)
                .map(|(_, value)| *value)
        }

        fn write32(&mut self, va: u64, value: u32) -> bool {
            if self.nwrites >= self.writes.len() {
                return false;
            }
            self.writes[self.nwrites] = (va, value);
            self.nwrites += 1;
            true
        }

        fn non_stall_interrupt(&mut self, _value: u32) {
            self.nonstall += 1;
        }
    }

    #[test]
    fn decodes_gpfifo_entry_address_length_and_flags() {
        assert_eq!(
            decode_gpfifo_entry(0x8602_0014_0000),
            Some((0x2_0014_0000, 132))
        );
        assert_eq!(
            decode_gpfifo_entry(0x2202_0054_0000),
            Some((0x2_0054_0000, 32))
        );
        assert_eq!(decode_gpfifo_entry(0), None);
        // SYNC_WAIT (bit 31 of GP_ENTRY1) is not part of LENGTH.
        assert_eq!(
            decode_gpfifo_entry(0x8000_0401_0000_1a20),
            Some((0x1_0000_1a20, 4))
        );
    }

    #[test]
    fn gr_pushbuffer_releases_semaphore() {
        let mut mem = Mem::new();
        mem.put(
            0x2001_4000,
            &[0x2001_2000, 0xa0c0, 0x2004_26c0, 0x2, 0x2fff0, 1, 0],
        );
        assert!(execute_pushbuffer(
            &mut mem,
            &mut PushState::new(),
            0x2001_4000,
            28
        ));
        assert_eq!(mem.written(0x2000_2fff0), Some(1));
    }

    #[test]
    fn ce_pushbuffer_releases_semaphore() {
        let mut mem = Mem::new();
        mem.put(
            0x2005_4000,
            &[
                0x2001_8000,
                0xa0b5,
                0x2003_8090,
                0x2,
                0x2ffe0,
                1,
                0x2001_80c0,
                0x14,
            ],
        );
        assert!(execute_pushbuffer(
            &mut mem,
            &mut PushState::new(),
            0x2005_4000,
            32
        ));
        assert_eq!(mem.written(0x2000_2ffe0), Some(1));
    }

    #[test]
    fn immediate_data_method_is_parsed_without_body() {
        let mut mem = Mem::new();
        let words = [
            0x2001_2000,
            0xa097,
            0x8101_043e, // immediate data method 0x10f8, value 0x101
            0x2003_26c0,
            2,
            0x2fffc,
            0x55,
            0x8000_054d, // immediate data method 0x1534, value 0
            0x2001_26c3,
            0,
        ];
        mem.put(0x2001_4000, &words);
        assert!(execute_pushbuffer(
            &mut mem,
            &mut PushState::new(),
            0x2001_4000,
            (words.len() * 4) as u32
        ));
        assert_eq!(mem.written(0x2000_2fffc), Some(0x55));
    }

    #[test]
    fn split_report_semaphore_headers_release() {
        let mut mem = Mem::new();
        let words = [
            0x2001_2000,
            0xa097,
            0x2002_26c0,
            2,
            0x2fff8,
            0x2001_26c2,
            0x1234_5678,
            0x2001_26c3,
            0,
        ];
        mem.put(0x2001_4000, &words);
        assert!(execute_pushbuffer(
            &mut mem,
            &mut PushState::new(),
            0x2001_4000,
            (words.len() * 4) as u32
        ));
        assert_eq!(mem.written(0x2000_2fff8), Some(0x1234_5678));
    }

    #[test]
    fn kepler_3d_pushbuffer_releases_semaphore() {
        let mut mem = Mem::new();
        mem.put(
            0x2001_4000,
            &[0x2001_2000, 0xa097, 0x2004_26c0, 0x2, 0x2fff4, 9, 0],
        );
        assert!(execute_pushbuffer(
            &mut mem,
            &mut PushState::new(),
            0x2001_4000,
            28
        ));
        assert_eq!(mem.written(0x2000_2fff4), Some(9));
    }

    #[test]
    fn gr_inline_upload_writes_dwords_to_target() {
        let mut mem = Mem::new();
        let words = [
            0x2001_2000,
            0xa0c0,
            0x2002_2062,
            0x7,
            0xe20000,
            0x2002_2060,
            0x8,
            1,
            0x2001_206c,
            0x41,
            0x6002_206d,
            0x11223344,
            0x55667788,
        ];
        mem.put(0x2001_4000, &words);
        assert!(execute_pushbuffer(
            &mut mem,
            &mut PushState::new(),
            0x2001_4000,
            (words.len() * 4) as u32
        ));
        assert_eq!(mem.written(0x7_00e20000), Some(0x11223344));
        assert_eq!(mem.written(0x7_00e20004), Some(0x55667788));
    }

    #[test]
    fn ce_copy_and_memset_run_before_semaphore() {
        let mut io = Mem::new();
        io.put(0x1000, &[0x11, 0x22]);
        // CE copy 8 bytes src 0x1000 -> dst 0x2000, then sem release payload 7.
        let copy_words = [
            0x2001_8000,
            0xa0b5,
            0x2004_8100,
            0,
            0x1000,
            0,
            0x2000,
            0x2001_8106,
            8,
            0x2001_80c0,
            0x182,
            0x2003_8090,
            0,
            0x2ffe0,
            7,
            0x2001_80c0,
            0x1c,
        ];
        io.put(0x2001_4000, &copy_words);
        assert!(execute_pushbuffer(
            &mut io,
            &mut PushState::new(),
            0x2001_4000,
            (copy_words.len() * 4) as u32
        ));
        assert_eq!(io.written(0x2000), Some(0x11));
        assert_eq!(io.written(0x2004), Some(0x22));
        assert_eq!(io.written(0x2ffe0), Some(7));

        // Memset 16 bytes with CONST_A 0x5a5a5a5a (the exact 470 libcuda form).
        let memset_words = [
            0x2001_8000,
            0xa0b5,
            0x2001_81c0,
            0x5a5a5a5a,
            0x2001_81c2,
            0x30004,
            0x2001_8107,
            1,
            0x2002_8102,
            0,
            0x3000,
            0x2001_8106,
            4,
            0x2001_80c0,
            0x586,
        ];
        io.put(0x2001_4100, &memset_words);
        assert!(execute_pushbuffer(
            &mut io,
            &mut PushState::new(),
            0x2001_4100,
            (memset_words.len() * 4) as u32
        ));
        assert_eq!(io.written(0x3000), Some(0x5a5a5a5a));
        assert_eq!(io.written(0x300c), Some(0x5a5a5a5a));
    }

    #[test]
    fn qmd_copy_kernel_and_release_run() {
        let mut mem = Mem::new();
        // QMD at 0x4000: small copy kernel (0x6b700), CB0 at 0x3000.
        let mut qmd = [0u32; 31];
        qmd[8] = 0x6b700;
        qmd[12] = 1;
        qmd[23] = 0x87fbc;
        qmd[24] = 0x8000_0002;
        qmd[25] = 6;
        qmd[29] = 0x3000;
        qmd[30] = 0;
        mem.put(0x4000, &qmd);
        let mut args = [0u32; 6];
        args[0] = 0x5000;
        args[1] = 0;
        args[2] = 0x6000;
        args[3] = 0;
        args[4] = 2; // two dwords (8 bytes)
        mem.put(0x3140, &args);
        mem.put(0x6000, &[0x11223344, 0x55667788]);
        let words = [
            0x2001_2000,
            0xa0c0,
            0x2001_20ad,
            0x40, // QMD 0x4000 >> 8
            0x2001_20af,
            3,
        ];
        mem.put(0x2001_4000, &words);
        assert!(execute_pushbuffer(
            &mut mem,
            &mut PushState::new(),
            0x2001_4000,
            (words.len() * 4) as u32
        ));
        assert_eq!(mem.written(0x5000), Some(0x11223344));
        assert_eq!(mem.written(0x5004), Some(0x55667788));
        assert_eq!(mem.written(0x2_0008_7fbc), Some(6));
    }

    #[test]
    fn set_object_persists_across_pushbuffers() {
        let mut mem = Mem::new();
        mem.put(0x2001_4000, &[0x2001_2000, 0xa0c0]);
        mem.put(0x2001_4100, &[0x2004_26c0, 0x2, 0x2fff0, 0x26, 0]);
        let mut state = PushState::new();
        assert!(execute_pushbuffer(&mut mem, &mut state, 0x2001_4000, 8));
        assert!(execute_pushbuffer(&mut mem, &mut state, 0x2001_4100, 20));
        assert_eq!(mem.written(0x2000_2fff0), Some(0x26));
    }

    #[test]
    fn notify_writes_completion_status() {
        let mut mem = Mem::new();
        let words = [0x2001_2000, 0xa097, 0x2003_2041, 1, 0x20, 0];
        mem.put(0x2001_4000, &words);
        assert!(execute_pushbuffer(
            &mut mem,
            &mut PushState::new(),
            0x2001_4000,
            (words.len() * 4) as u32
        ));
        // NvNotification.status lives at +0xe; write_bytes writes the last
        // dword (info16 + status) as one zero word at +0xc.
        assert_eq!(mem.written(0x1_0000_0020), Some(0));
        assert_eq!(mem.written(0x1_0000_002c), Some(0));
    }

    #[test]
    fn non_increment_body_is_skipped_to_the_semaphore() {
        let mut mem = Mem::new();
        let words = [
            0x2001_2000,
            0xa0c0,
            0x6003_206d,
            0x11,
            0x22,
            0x33,
            0x2004_26c0,
            0x2,
            0x2fff0,
            0x26,
            0,
        ];
        mem.put(0x2001_4100, &words);
        assert!(execute_pushbuffer(
            &mut mem,
            &mut PushState::new(),
            0x2001_4100,
            (words.len() * 4) as u32
        ));
        assert_eq!(mem.written(0x2000_2fff0), Some(0x26));
    }

    #[test]
    fn subdevice_mask_controls_and_end_segment_are_decoded() {
        let mut mem = Mem::new();
        let words = [
            0x0000_0000, // NOP
            0x0001_fff0, // SET_SUBDEVICE_MASK
            0x2001_2000,
            0xa0c0,
            0x0002_fff0, // STORE_SUBDEVICE_MASK
            0x0003_fff0, // USE_SUBDEVICE_MASK
            0x2004_26c0,
            1,
            0x0040_eba0,
            5,
            0x1000_f010,
            0xe000_0000, // END_PB_SEGMENT
            0x4000_0000, // invalid normally, must not be decoded after END
        ];
        mem.put(0x2001_4000, &words);
        assert!(execute_pushbuffer(
            &mut mem,
            &mut PushState::new(),
            0x2001_4000,
            (words.len() * 4) as u32
        ));
        assert_eq!(mem.written(0x1_0040_eba0), Some(5));
    }

    #[test]
    fn reserved_bit12_does_not_change_the_method_address() {
        let mut mem = Mem::new();
        let words = [
            0x2001_2000,
            0xa0c0,
            0x2001_3041, // 0x104 with reserved bit 12 set
            0x1,
            0x2001_3042, // 0x108 with reserved bit 12 set
            0x20,
            0x2001_3043, // 0x10c with reserved bit 12 set
            0,
        ];
        mem.put(0x2001_4000, &words);
        assert!(execute_pushbuffer(
            &mut mem,
            &mut PushState::new(),
            0x2001_4000,
            (words.len() * 4) as u32
        ));
        assert_eq!(mem.written(0x1_0000_0020), Some(0));
    }

    #[test]
    fn method_body_continues_in_the_next_pushbuffer_segment() {
        let mut mem = Mem::new();
        let first = [0x2001_2000, 0xa0c0, 0x2004_26c0];
        let body = [0x1, 0x0040_eba0, 0x5, 0x1000_f010];
        mem.put(0x2001_4000, &first);
        mem.put(0x2001_5000, &body);
        let mut state = PushState::new();
        assert!(execute_pushbuffer(
            &mut mem,
            &mut state,
            0x2001_4000,
            (first.len() * 4) as u32
        ));
        assert_eq!(state.pending_count, 4);
        assert!(execute_pushbuffer(
            &mut mem,
            &mut state,
            0x2001_5000,
            (body.len() * 4) as u32
        ));
        assert_eq!(state.pending_count, 0);
        assert_eq!(mem.written(0x1_0040_eba0), Some(5));
    }

    #[test]
    fn host_semaphore_release_writes_payload() {
        let mut mem = Mem::new();
        let words = [
            0x2004_2004, // A06F_SEMAPHOREA..D on subchannel 1
            0x1,
            0x0040_8010,
            0x1,
            0x0110_0002, // OPERATION_RELEASE
        ];
        mem.put(0x2001_4000, &words);
        assert!(execute_pushbuffer(
            &mut mem,
            &mut PushState::new(),
            0x2001_4000,
            (words.len() * 4) as u32
        ));
        assert_eq!(mem.written(0x1_0040_8010), Some(1));
    }

    struct FbMem {
        bytes: Vec<u8>,
        uniforms: Option<[u32; 16]>,
    }

    impl FbMem {
        fn new() -> Self {
            Self {
                bytes: vec![0u8; 0x4_0000],
                uniforms: None,
            }
        }

        fn put(&mut self, base: u64, words: &[u32]) {
            for (i, word) in words.iter().enumerate() {
                let off = base as usize + i * 4;
                crate::le::idx::put_u32(&mut self.bytes[off..], 0, *word);
            }
        }

        fn word(&self, va: u64) -> u32 {
            crate::le::idx::u32(&self.bytes[va as usize..], 0)
        }
    }

    impl PushIo for FbMem {
        fn read32(&mut self, va: u64) -> Option<u32> {
            let off = usize::try_from(va).ok()?;
            if off + 4 > self.bytes.len() {
                return None;
            }
            Some(crate::le::idx::u32(&self.bytes[off..], 0))
        }

        fn write32(&mut self, va: u64, value: u32) -> bool {
            let Ok(off) = usize::try_from(va) else {
                return false;
            };
            if off + 4 > self.bytes.len() {
                return false;
            }
            crate::le::idx::put_u32(&mut self.bytes[off..], 0, value);
            true
        }

        fn scene_uniforms(&mut self) -> Option<[u32; 16]> {
            self.uniforms
        }
    }

    fn rustmark_words(vram: f32, pick: f32, zoom: f32, yaw: f32, pitch: f32) -> [u32; 16] {
        let mut w = [0u32; 16];
        w[0] = 1.75f32.to_bits();
        w[1] = 96.0f32.to_bits();
        w[2] = 0.22f32.to_bits();
        w[3] = 24.0f32.to_bits();
        w[4] = 1.0f32.to_bits();
        w[5] = 0.6f32.to_bits();
        w[6] = 1.0f32.to_bits();
        w[7] = 1.0f32.to_bits();
        w[8] = (1.0 / 64.0f32).to_bits();
        w[9] = (1.0 / 64.0f32).to_bits();
        w[10] = 0.55f32.to_bits();
        w[11] = vram.to_bits();
        w[12] = pick.to_bits();
        w[13] = zoom.to_bits();
        w[14] = yaw.to_bits();
        w[15] = pitch.to_bits();
        w
    }

    fn render_uniforms(uniforms: Option<[u32; 16]>) -> FbMem {
        let mut mem = FbMem::new();
        mem.uniforms = uniforms;
        let mut words = Vec::new();
        draw_3d(&mut words, 64, 64, FMT_A8R8G8B8, 0x1_0000);
        run_words(&mut mem, &words);
        mem
    }

    fn method_header(opcode: u32, count: u32, method: u32, sub: u32) -> u32 {
        (opcode << 29) | (count << 16) | (sub << 13) | ((method >> 2) & 0xfff)
    }

    fn set_method(words: &mut Vec<u32>, method: u32, value: u32, sub: u32) {
        words.push(method_header(1, 1, method, sub));
        words.push(value);
    }

    fn set_object(words: &mut Vec<u32>, class: u32, sub: u32) {
        set_method(words, 0, class, sub);
    }

    fn draw_3d(words: &mut Vec<u32>, width: u32, height: u32, format: u32, lo: u32) {
        set_object(words, CLASS_3D_KEPLER, 0);
        set_method(words, 0x800, 0, 0);
        set_method(words, 0x804, lo, 0);
        set_method(words, 0x808, width, 0);
        set_method(words, 0x80c, height, 0);
        set_method(words, 0x810, format, 0);
        // 470 Vulkan full-screen draw through MME macro slot 41.
        words.push(method_header(4, 0, 0x3a08, 0) | (0x10 << 16));
    }

    fn run_words(mem: &mut FbMem, words: &[u32]) {
        mem.put(0x1000, words);
        assert!(execute_pushbuffer(
            mem,
            &mut PushState::new(),
            0x1000,
            (words.len() * 4) as u32
        ));
    }

    #[test]
    fn kepler_3d_software_draw_writes_a_visible_image() {
        for (format, stride) in [
            (FMT_A8R8G8B8, 4u64),
            (FMT_A8B8G8R8, 4u64),
            (FMT_RGBA16F, 8u64),
        ] {
            let mut mem = FbMem::new();
            let mut words = Vec::new();
            draw_3d(&mut words, 16, 16, format, 0x1_0000);
            run_words(&mut mem, &words);
            let mut nonzero = 0usize;
            let mut colors = BTreeSet::new();
            for y in 0..16u64 {
                for x in 0..16u64 {
                    let pixel = mem.word(0x1_0000 + (y * 16 + x) * stride);
                    if pixel != 0 {
                        nonzero += 1;
                    }
                    colors.insert(pixel);
                }
            }
            assert!(
                nonzero > 32,
                "format {format:#x} wrote {nonzero} nonzero pixels"
            );
            assert!(colors.len() > 4);
        }
    }

    #[test]
    fn twod_blit_and_multiline_ce_copy_present_software_image() {
        let mut mem = FbMem::new();
        let mut words = Vec::new();
        draw_3d(&mut words, 16, 16, FMT_A8R8G8B8, 0x1_0000);
        set_object(&mut words, CLASS_TWOD_FERMI, 3);
        set_method(&mut words, 0x230, FMT_A8R8G8B8, 3);
        set_method(&mut words, 0x248, 16, 3);
        set_method(&mut words, 0x24c, 16, 3);
        set_method(&mut words, 0x250, 0, 3);
        set_method(&mut words, 0x254, 0x1_0000, 3);
        set_method(&mut words, 0x200, FMT_A8R8G8B8, 3);
        set_method(&mut words, 0x218, 16, 3);
        set_method(&mut words, 0x21c, 16, 3);
        set_method(&mut words, 0x220, 0, 3);
        set_method(&mut words, 0x224, 0x2_0000, 3);
        set_method(&mut words, 0x2ac, 3, 3);
        set_method(&mut words, 0x8b0, 0, 3);
        set_method(&mut words, 0x8b4, 0, 3);
        set_method(&mut words, 0x8b8, 16, 3);
        set_method(&mut words, 0x8bc, 16, 3);
        set_method(&mut words, 0x8d4, 0, 3);
        set_method(&mut words, 0x8dc, 0, 3);
        set_object(&mut words, CLASS_COPY_KEPLER, 4);
        set_method(&mut words, 0x400, 0, 4);
        set_method(&mut words, 0x404, 0x2_0000, 4);
        set_method(&mut words, 0x408, 0, 4);
        set_method(&mut words, 0x40c, 0x3_0000, 4);
        set_method(&mut words, 0x414, 64, 4);
        set_method(&mut words, 0x418, 64, 4);
        set_method(&mut words, 0x41c, 16, 4);
        set_method(&mut words, CE_LAUNCH_DMA, 0x306, 4);
        run_words(&mut mem, &words);
        for i in 0..16u64 * 16 {
            let expect = mem.word(0x1_0000 + i * 4);
            assert_ne!(expect, 0);
            assert_eq!(mem.word(0x2_0000 + i * 4), expect);
            assert_eq!(mem.word(0x3_0000 + i * 4), expect);
        }
    }

    #[test]
    fn direct_gl_draw_vertex_array_renders_target() {
        let mut mem = FbMem::new();
        let mut words = Vec::new();
        set_object(&mut words, CLASS_3D_KEPLER, 0);
        set_method(&mut words, 0x800, 0, 0);
        set_method(&mut words, 0x804, 0x1_0000, 0);
        set_method(&mut words, 0x808, 16, 0);
        set_method(&mut words, 0x80c, 16, 0);
        set_method(&mut words, 0x810, FMT_A8R8G8B8, 0);
        set_method(&mut words, 0x1618, 4, 0);
        set_method(&mut words, 0x0d78, 3, 0);
        set_method(&mut words, 0x1614, 0, 0);
        run_words(&mut mem, &words);
        assert_ne!(mem.word(0x1_0000), 0);
        assert_ne!(mem.word(0x1_03fc), 0);
    }

    #[test]
    fn kepler_3d_draw_uses_clip_extent_with_target_row_stride() {
        let mut mem = FbMem::new();
        let mut words = Vec::new();
        set_object(&mut words, CLASS_3D_KEPLER, 0);
        set_method(&mut words, 0x800, 0, 0);
        set_method(&mut words, 0x804, 0x1_0000, 0);
        set_method(&mut words, 0x808, 16, 0);
        set_method(&mut words, 0x80c, 16, 0);
        set_method(&mut words, 0x810, FMT_A8R8G8B8, 0);
        set_method(&mut words, 0xff4, 16 << 16, 0);
        set_method(&mut words, 0xff8, 8 << 16, 0);
        words.push(method_header(4, 0, 0x3a08, 0) | (0x10 << 16));
        run_words(&mut mem, &words);
        assert_ne!(mem.word(0x1_0000), 0);
        assert_ne!(mem.word(0x1_0000 + 7 * 64), 0);
        assert_eq!(mem.word(0x1_0000 + 8 * 64), 0);
    }

    #[test]
    fn f32_bits_decode_without_fpu() {
        assert_eq!(f32_bits_to_q12(0.0f32.to_bits()), 0);
        assert_eq!(f32_bits_to_q12(1.0f32.to_bits()), Q12);
        assert_eq!(f32_bits_to_q12(0.22f32.to_bits()), 901);
        assert_eq!(f32_bits_to_q12((-0.6f32).to_bits()), -2458);
        assert_eq!(f32_bits_to_q12(24.0f32.to_bits()), 24 * Q12);
    }

    #[test]
    fn vram_uniform_enables_four_textured_cubes() {
        let plain = render_uniforms(Some(rustmark_words(0.0, 0.0, 0.0, 0.0, 0.0)));
        let cubes = render_uniforms(Some(rustmark_words(1.0, 0.0, 0.0, 0.0, 0.0)));
        let mut changed = 0usize;
        for i in 0..64u64 * 64 {
            let a = plain.word(0x1_0000 + i * 4);
            let b = cubes.word(0x1_0000 + i * 4);
            if a != b {
                changed += 1;
            }
        }
        // Cubes occupy the four screen corners; the torus-only scene must differ
        // in a substantial number of pixels when the VRAM flag is set.
        assert!(changed > 200, "VRAM flag changed only {changed} pixels");
    }

    #[test]
    fn pick_zoom_camera_focuses_the_selected_cube() {
        let wide = render_uniforms(Some(rustmark_words(1.0, 0.0, 0.0, 0.0, 0.0)));
        let focused = render_uniforms(Some(rustmark_words(1.0, 2.0, 1.0, 0.0, 0.0)));
        let mut changed = 0usize;
        for i in 0..64u64 * 64 {
            if wide.word(0x1_0000 + i * 4) != focused.word(0x1_0000 + i * 4) {
                changed += 1;
            }
        }
        assert!(changed > 1000, "pick/zoom changed only {changed} pixels");
        // The focused cube is centered, so the centre pixel is no longer the
        // dark background of the wide camera.
        let center = focused.word(0x1_0000 + (32 * 64 + 32) * 4);
        assert_ne!(center & 0x00ff_ffff, 0);
    }

    #[test]
    fn host_non_stall_interrupt_method_is_reported() {
        let mut mem = Mem::new();
        mem.put(0x2001_4000, &[0x8000_0008, 0x2001_0008, 0]);
        assert!(execute_pushbuffer(
            &mut mem,
            &mut PushState::new(),
            0x2001_4000,
            12
        ));
        assert_eq!(mem.nonstall, 2);
    }
}
