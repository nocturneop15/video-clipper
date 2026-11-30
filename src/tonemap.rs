//! HDR (PQ / HLG, BT.2020) -> SDR (BT.709) tone mapping on the CPU.
//! Input: RGB48 (16-bit per channel, non-linear HDR signal, BT.2020 primaries).
//! Output: 8-bit BT.709 RGB (3 or 4 bytes per pixel).

use ffmpeg_next::color::TransferCharacteristic;
use std::sync::OnceLock;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Hdr {
    Pq,
    Hlg,
}

pub fn hdr_kind(trc: TransferCharacteristic) -> Option<Hdr> {
    match trc {
        TransferCharacteristic::SMPTE2084 => Some(Hdr::Pq),
        TransferCharacteristic::ARIB_STD_B67 => Some(Hdr::Hlg),
        _ => None,
    }
}

/// SDR reference white (ITU-R BT.2408) and assumed HDR peak.
const REF_WHITE_NITS: f32 = 203.0;
const PEAK_NITS: f32 = 1000.0;

struct Luts {
    pq: Vec<f32>,      // 16-bit code -> linear light relative to reference white
    hlg: Vec<f32>,     // 16-bit code -> linear light relative to reference white
    gamma: Vec<u8>,    // linear 0..1 (4096 steps) -> 8-bit BT.709/BT.1886 signal
    gamma_f: Vec<f32>, // linear 0..1 (4096 steps) -> BT.709 signal 0..1
    /// tone curve + gamma in one table, indexed by sqrt(linear / CURVE_MAX)
    curve: Vec<f32>,
}

const CURVE_N: usize = 8192;
const CURVE_MAX: f32 = 10000.0 / REF_WHITE_NITS;

/// linear light (relative to reference white) -> tone-mapped BT.709 signal 0..1
#[inline(always)]
fn curve(l: &Luts, x: f32) -> f32 {
    let i = (x.max(0.0) * (1.0 / CURVE_MAX)).sqrt() * (CURVE_N - 1) as f32;
    unsafe { *l.curve.get_unchecked((i as usize).min(CURVE_N - 1)) }
}

fn luts() -> &'static Luts {
    static L: OnceLock<Luts> = OnceLock::new();
    L.get_or_init(|| {
        let (m1, m2) = (2610.0 / 16384.0, 2523.0 / 4096.0 * 128.0);
        let (c1, c2, c3) = (3424.0 / 4096.0, 2413.0 / 4096.0 * 32.0, 2392.0 / 4096.0 * 32.0);
        let pq = (0..65536u32)
            .map(|v| {
                let e = v as f64 / 65535.0;
                let p = e.powf(1.0 / m2);
                let y = ((p - c1).max(0.0) / (c2 - c3 * p)).powf(1.0 / m1);
                (y * 10000.0 / REF_WHITE_NITS as f64) as f32
            })
            .collect();
        let (a, b, c) = (0.178_832_77_f64, 0.284_668_92_f64, 0.559_910_73_f64);
        let hlg = (0..65536u32)
            .map(|v| {
                let e = v as f64 / 65535.0;
                let s = if e <= 0.5 { e * e / 3.0 } else { (((e - c) / a).exp() + b) / 12.0 };
                // simple per-channel OOTF (system gamma 1.2) for a 1000-nit display
                (s.max(0.0).powf(1.2) * PEAK_NITS as f64 / REF_WHITE_NITS as f64) as f32
            })
            .collect();
        let gamma_f: Vec<f32> = (0..4096u32).map(|i| (i as f32 / 4095.0).powf(1.0 / 2.4)).collect();
        let gamma = gamma_f.iter().map(|g| (g * 255.0 + 0.5) as u8).collect();
        let peak = PEAK_NITS / REF_WHITE_NITS;
        let curve = (0..CURVE_N)
            .map(|i| {
                let s = i as f32 / (CURVE_N - 1) as f32;
                let x = s * s * CURVE_MAX;
                mobius(x, peak).clamp(0.0, 1.0).powf(1.0 / 2.4)
            })
            .collect();
        Luts { pq, hlg, gamma, gamma_f, curve }
    })
}

/// Möbius tone curve (as in mpv): linear below `j`, smooth roll-off to `peak` -> 1.0.
#[inline]
fn mobius(x: f32, peak: f32) -> f32 {
    const J: f32 = 0.3;
    if x <= J {
        return x;
    }
    let a = -J * J * (peak - 1.0) / (J * J - 2.0 * J + peak);
    let b = (J * J - 2.0 * J * peak + peak) / (peak - 1.0).max(1e-6);
    let scale = (b * b + 2.0 * b * J + J * J) / (b - a);
    scale * (x + a) / (x + b)
}

/// Tone-map `w` x `h` pixels. `src` rows: RGB48LE bytes with `src_stride` bytes per row.
/// `dst` rows: `dst_bpp` (3 = RGB, 4 = RGBA) bytes per pixel, `dst_stride` bytes per row.
pub fn tonemap(kind: Hdr, src: &[u8], src_stride: usize, w: usize, h: usize, dst: &mut [u8], dst_stride: usize, dst_bpp: usize) {
    let l = luts();
    let lin = if kind == Hdr::Pq { &l.pq } else { &l.hlg };
    let peak = PEAK_NITS / REF_WHITE_NITS;
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(16);
    let rows_per = h.div_ceil(threads).max(1);
    std::thread::scope(|s| {
        for (ci, chunk) in dst.chunks_mut(rows_per * dst_stride).enumerate() {
            let y0 = ci * rows_per;
            s.spawn(move || {
                for (dy, drow) in chunk.chunks_mut(dst_stride).enumerate() {
                    let y = y0 + dy;
                    if y >= h {
                        break;
                    }
                    let srow = &src[y * src_stride..y * src_stride + w * 6];
                    for x in 0..w {
                        let p = &srow[x * 6..x * 6 + 6];
                        let r = lin[u16::from_le_bytes([p[0], p[1]]) as usize];
                        let g = lin[u16::from_le_bytes([p[2], p[3]]) as usize];
                        let b = lin[u16::from_le_bytes([p[4], p[5]]) as usize];
                        // BT.2020 -> BT.709 primaries (linear light)
                        let r7 = 1.660_491 * r - 0.587_641 * g - 0.072_850 * b;
                        let g7 = -0.124_550 * r + 1.132_900 * g - 0.008_349 * b;
                        let b7 = -0.018_151 * r - 0.100_579 * g + 1.118_730 * b;
                        let o = &mut drow[x * dst_bpp..x * dst_bpp + dst_bpp];
                        for (k, v) in [r7, g7, b7].into_iter().enumerate() {
                            let t = mobius(v.max(0.0), peak).min(1.0);
                            o[k] = l.gamma[(t * 4095.0) as usize];
                        }
                        if dst_bpp == 4 {
                            o[3] = 255;
                        }
                    }
                }
            });
        }
    });
}

/// Pointer that may be shared between worker threads which write disjoint rows.
#[derive(Clone, Copy)]
struct SendPtr(*mut u8);
unsafe impl Send for SendPtr {}
unsafe impl Sync for SendPtr {}

/// Destination 8-bit 4:2:0 picture: planar (YUV420P) or semi-planar (NV12, `v` unused).
pub struct Dst420 {
    pub y: *mut u8,
    pub ys: usize,
    pub u: *mut u8,
    pub us: usize,
    pub v: *mut u8,
    pub vs: usize,
    pub nv12: bool,
}

/// One-pass, all-cores conversion of a 10-bit 4:2:0 HDR picture (YUV420P10LE, BT.2020)
/// to 8-bit 4:2:0 SDR BT.709 (limited range), including tone mapping.
/// `w`, `h` must be even and not larger than the source.
///
/// # Safety
/// Source slices must hold `h` (luma) / `h/2` (chroma) rows of the given strides;
/// destination pointers must be valid for the same picture size.
#[allow(clippy::too_many_arguments)]
pub unsafe fn hdr420p10_to_sdr420(
    kind: Hdr,
    full_range: bool,
    // source is P010 (GPU decoder output): 10-bit values in the high bits, `su` = interleaved UV plane
    p010: bool,
    (sy, sys): (&[u8], usize),
    (su, sus): (&[u8], usize),
    (sv, svs): (&[u8], usize),
    w: usize,
    h: usize,
    dst: &Dst420,
) {
    let l = luts();
    let lin = if kind == Hdr::Pq { &l.pq } else { &l.hlg };
    let (y_off, y_scale, c_scale) = if full_range { (0.0, 1.0 / 1023.0, 1.0 / 1023.0) } else { (64.0, 1.0 / 876.0, 1.0 / 896.0) };
    let (dy, du, dv) = (SendPtr(dst.y), SendPtr(dst.u), SendPtr(dst.v));
    let (dys, dus, dvs, nv12) = (dst.ys, dst.us, dst.vs, dst.nv12);
    let pairs = h / 2;
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(32);
    let per = pairs.div_ceil(threads).max(1);
    // sizes were checked by the caller; reads below skip bounds checks
    assert!(sy.len() >= (h - 1) * sys + w * 2);
    if p010 {
        assert!(su.len() >= (pairs - 1) * sus + w * 2);
    } else {
        assert!(su.len() >= (pairs - 1) * sus + w && sv.len() >= (pairs - 1) * svs + w);
    }
    let shift = if p010 { 6 } else { 0 };
    let (sy, su, sv) = (SendPtr(sy.as_ptr() as *mut u8), SendPtr(su.as_ptr() as *mut u8), SendPtr(sv.as_ptr() as *mut u8));
    std::thread::scope(|s| {
        for t in 0..threads {
            let (p0, p1) = (t * per, ((t + 1) * per).min(pairs));
            if p0 >= p1 {
                break;
            }
            s.spawn(move || {
                let (dy, du, dv, sy, su, sv) = (dy, du, dv, sy, su, sv);
                let px = |p: *const u8, i: usize| ((p.add(i * 2) as *const u16).read_unaligned() >> shift) as f32;
                let lin_at = |e: f32| *lin.get_unchecked((e.clamp(0.0, 1.0) * 65535.0) as usize);
                for by in p0..p1 {
                    let (cu, cv) = (su.0.add(by * sus) as *const u8, sv.0.add(by * svs) as *const u8);
                    let rows = [sy.0.add(by * 2 * sys) as *const u8, sy.0.add((by * 2 + 1) * sys) as *const u8];
                    let outs = [dy.0.add(by * 2 * dys), dy.0.add((by * 2 + 1) * dys)];
                    for bx in 0..w / 2 {
                        let (cbv, crv) = if p010 { (px(cu, bx * 2), px(cu, bx * 2 + 1)) } else { (px(cu, bx), px(cv, bx)) };
                        let cb = (cbv - 512.0) * c_scale;
                        let cr = (crv - 512.0) * c_scale;
                        let (cr_r, cg, cb_b) = (1.4746 * cr, -0.164_553 * cb - 0.571_353 * cr, 1.8814 * cb);
                        let (mut ar, mut ag, mut ab) = (0.0f32, 0.0f32, 0.0f32);
                        for k in 0..4 {
                            let (row, x) = (k >> 1, bx * 2 + (k & 1));
                            let yn = (px(rows[row], x) - y_off) * y_scale;
                            // BT.2020 non-constant-luminance YCbCr -> R'G'B' (PQ/HLG encoded) -> linear
                            let (r, g, b) = (lin_at(yn + cr_r), lin_at(yn + cg), lin_at(yn + cb_b));
                            // BT.2020 -> BT.709 primaries, then tone curve + gamma
                            let r8 = curve(l, 1.660_491 * r - 0.587_641 * g - 0.072_850 * b);
                            let g8 = curve(l, -0.124_550 * r + 1.132_900 * g - 0.008_349 * b);
                            let b8 = curve(l, -0.018_151 * r - 0.100_579 * g + 1.118_730 * b);
                            let yy = 0.2126 * r8 + 0.7152 * g8 + 0.0722 * b8;
                            *outs[row].add(x) = (16.0 + 219.0 * yy + 0.5) as u8;
                            ar += r8;
                            ag += g8;
                            ab += b8;
                        }
                        let (r8, g8, b8) = (ar * 0.25, ag * 0.25, ab * 0.25);
                        let yy = 0.2126 * r8 + 0.7152 * g8 + 0.0722 * b8;
                        let ocb = (128.0 + 224.0 * (b8 - yy) / 1.8556 + 0.5).clamp(16.0, 240.0) as u8;
                        let ocr = (128.0 + 224.0 * (r8 - yy) / 1.5748 + 0.5).clamp(16.0, 240.0) as u8;
                        if nv12 {
                            *du.0.add(by * dus + bx * 2) = ocb;
                            *du.0.add(by * dus + bx * 2 + 1) = ocr;
                        } else {
                            *du.0.add(by * dus + bx) = ocb;
                            *dv.0.add(by * dvs + bx) = ocr;
                        }
                    }
                }
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn curve() {
        let p = PEAK_NITS / REF_WHITE_NITS;
        assert!((mobius(0.2, p) - 0.2).abs() < 1e-6);
        assert!((mobius(p, p) - 1.0).abs() < 1e-3);
        assert!(mobius(1.0, p) < 1.0 && mobius(1.0, p) > 0.5);
        // PQ code for 203 nits (~0.58) maps to ~1.0 relative
        let l = luts();
        let v = l.pq[(0.5806 * 65535.0) as usize];
        assert!((v - 1.0).abs() < 0.02, "{v}");
    }
}
