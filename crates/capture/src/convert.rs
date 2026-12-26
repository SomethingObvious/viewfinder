//! Raw camera frames to packed RGB24.

use crate::{Error, Pixels, Result};

/// YCbCr to full-range RGB in 1/1024ths.
#[derive(Clone, Copy)]
struct Matrix {
    /// What black is sent as.
    black: i32,
    luma: i32,
    to_red: i32,
    green_less_blue: i32,
    green_less_red: i32,
    to_blue: i32,
}

const fn matrix(bt709: bool, full: bool) -> Matrix {
    let (black, luma, [to_red, green_less_blue, green_less_red, to_blue]) = match (bt709, full) {
        (false, false) => (16, 1192, [1634, 401, 833, 2066]),
        (true, false) => (16, 1192, [1836, 218, 546, 2163]),
        (false, true) => (0, 1024, [1436, 352, 731, 1815]),
        (true, true) => (0, 1024, [1613, 192, 479, 1900]),
    };
    Matrix {
        black,
        luma,
        to_red,
        green_less_blue,
        green_less_red,
        to_blue,
    }
}

#[expect(
    clippy::inline_always,
    reason = "inlined into the AVX2 build of each loop"
)]
#[inline(always)]
fn rgb(m: Matrix, luma: u8, cb: u8, cr: u8) -> [u8; 3] {
    let base = (i32::from(luma) - m.black) * m.luma + 512;
    let blue = i32::from(cb) - 128;
    let red = i32::from(cr) - 128;
    let px = |sum: i32| (sum >> 10).clamp(0, 255) as u8;
    [
        px(base + m.to_red * red),
        px(base - m.green_less_blue * blue - m.green_less_red * red),
        px(base + m.to_blue * blue),
    ]
}

/// Replaces `out` with the frame as RGB24.
/// # Errors
/// Fails on an odd size the layout can't take, or a short `src`.
#[expect(unsafe_code, reason = "calling the AVX2 build of the loop")]
pub fn to_rgb(
    pixels: Pixels,
    (width, height): (u32, u32),
    (bt709, full): (bool, bool),
    src: &[u8],
    out: &mut Vec<u8>,
) -> Result<()> {
    let (w, h) = (width as usize, height as usize);
    let short = || Error::Failed(format!("a {width}x{height} {pixels:?} frame came in short"));
    let (bytes, even) = match pixels {
        Pixels::Nv12 => (w * h + w * h.div_euclid(2), (w | h).is_multiple_of(2)),
        Pixels::Yuy2 => (w * h * 2, w.is_multiple_of(2)),
        Pixels::Grey => (w * h, true),
        Pixels::Grey16 => (w * h * 2, true),
        Pixels::Rgb => (w * h * 3, true),
    };
    if w == 0 || h == 0 || !even {
        return Err(short());
    }
    let src = src.get(..bytes).ok_or_else(short)?;
    // Every byte is written below, so a frame the same size as the last skips the zeroing.
    out.resize(w * h * 3, 0);
    let m = matrix(bt709, full);
    match pixels {
        Pixels::Grey => grey(src.iter().copied(), out),
        Pixels::Grey16 => grey16(src, out),
        Pixels::Rgb => out.copy_from_slice(src),
        _ if std::arch::is_x86_feature_detected!("avx2") => {
            // SAFETY: the CPU has AVX2, checked just above.
            unsafe { colour_avx2(pixels, w, m, src, out) }
        }
        _ => colour(pixels, w, m, src, out),
    }
    Ok(())
}

#[target_feature(enable = "avx2")]
fn colour_avx2(pixels: Pixels, w: usize, m: Matrix, src: &[u8], out: &mut [u8]) {
    colour(pixels, w, m, src, out);
}

#[expect(
    clippy::inline_always,
    reason = "inlined into the AVX2 build, which only then compiles it for AVX2"
)]
#[inline(always)]
fn colour(pixels: Pixels, w: usize, m: Matrix, src: &[u8], out: &mut [u8]) {
    let pair = |y0, u, y1, v| {
        let ([r0, g0, b0], [r1, g1, b1]) = (rgb(m, y0, u, v), rgb(m, y1, u, v));
        [r0, g0, b0, r1, g1, b1]
    };
    if pixels == Pixels::Yuy2 {
        for (&[y0, u, y1, v], o) in src.as_chunks::<4>().0.iter().zip(out.as_chunks_mut().0) {
            *o = pair(y0, u, y1, v);
        }
        return;
    }
    let (luma, chroma) = src.split_at(out.len().div_euclid(3));
    let rows = luma
        .chunks_exact(w)
        .zip(chroma.chunks_exact(w).flat_map(|uv| [uv, uv]))
        .zip(out.chunks_exact_mut(w * 3));
    for ((ys, uv), o) in rows {
        let pairs = ys.as_chunks::<2>().0.iter().zip(uv.as_chunks::<2>().0);
        for ((&[y0, y1], &[u, v]), o) in pairs.zip(o.as_chunks_mut::<6>().0) {
            *o = pair(y0, u, y1, v);
        }
    }
}

fn grey(levels: impl Iterator<Item = u8>, out: &mut [u8]) {
    for (y, o) in levels.zip(out.as_chunks_mut::<3>().0) {
        *o = [y; 3];
    }
}

/// These cameras use a sliver of the 16 bits and not always the same one, so each frame is
/// stretched from its darkest pixel to its brightest.
fn grey16(src: &[u8], out: &mut [u8]) {
    let levels = src.as_chunks::<2>().0;
    let level = |b: &[u8; 2]| u32::from(u16::from_le_bytes(*b));
    let (low, high) = levels
        .iter()
        .map(level)
        .fold((u32::MAX, 0), |(l, h), v| (l.min(v), h.max(v)));
    let span = high.saturating_sub(low).max(1);
    grey(
        levels
            .iter()
            .map(|b| ((level(b) - low) * 255).div_euclid(span) as u8),
        out,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const SD: (bool, bool) = (false, false);

    fn close(a: &[u8], b: &[u8]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.abs_diff(*y) <= 1)
    }

    #[test]
    fn levels_and_primaries() {
        let (sd, hd) = (matrix(false, false), matrix(true, false));
        assert_eq!(rgb(sd, 16, 128, 128), [0, 0, 0]);
        assert_eq!(rgb(sd, 235, 128, 128), [255, 255, 255]);
        assert_eq!(rgb(hd, 126, 128, 128), [128, 128, 128]);
        assert!(close(&rgb(sd, 81, 90, 240), &[255, 0, 0]));
        assert!(close(&rgb(sd, 145, 54, 34), &[0, 255, 0]));
        assert!(close(&rgb(sd, 41, 240, 110), &[0, 0, 255]));
        assert!(close(&rgb(hd, 63, 102, 240), &[255, 0, 0]));
        assert!(close(&rgb(hd, 173, 42, 26), &[0, 255, 0]));
        assert!(close(&rgb(hd, 32, 240, 118), &[0, 0, 255]));
    }

    #[test]
    fn full_range_keeps_every_level() {
        for bt709 in [false, true] {
            let m = matrix(bt709, true);
            for y in 0..=255 {
                assert_eq!(rgb(m, y, 128, 128), [y; 3]);
            }
        }
        assert!(close(&rgb(matrix(false, true), 76, 85, 255), &[254, 0, 0]));
        assert!(close(&rgb(matrix(true, true), 54, 99, 255), &[254, 0, 0]));
    }

    #[test]
    fn nv12_shares_chroma_across_two_rows_and_two_columns() {
        let mut src = vec![81, 81, 41, 41, 81, 81, 41, 41];
        src.extend([90, 240, 240, 110]);
        let mut out = Vec::new();
        to_rgb(Pixels::Nv12, (4, 2), SD, &src, &mut out).unwrap();
        let red_blue = [255, 0, 0, 255, 0, 0, 0, 0, 255, 0, 0, 255];
        assert!(close(&out, &[red_blue, red_blue].concat()), "{out:?}");
    }

    #[test]
    fn yuy2_pairs_share_chroma() {
        let src = [81, 90, 81, 240, 41, 240, 41, 110];
        let mut out = Vec::new();
        to_rgb(Pixels::Yuy2, (4, 1), SD, &src, &mut out).unwrap();
        assert!(close(&out, &[255, 0, 0, 255, 0, 0, 0, 0, 255, 0, 0, 255]));
    }

    #[test]
    fn grey_cameras_come_out_grey() {
        let mut out = Vec::new();
        to_rgb(Pixels::Grey, (3, 1), SD, &[0, 90, 255], &mut out).unwrap();
        assert_eq!(out, [0, 0, 0, 90, 90, 90, 255, 255, 255]);
        let warm: Vec<u8> = [7000u16, 7050, 7100]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        to_rgb(Pixels::Grey16, (3, 1), SD, &warm, &mut out).unwrap();
        assert_eq!(out, [0, 0, 0, 127, 127, 127, 255, 255, 255]);
        to_rgb(Pixels::Grey16, (1, 1), SD, &[9, 9], &mut out).unwrap();
        assert_eq!(out, [0; 3], "a flat frame has nothing to stretch");
    }

    #[test]
    fn rejects_odd_sizes_and_short_frames() {
        let mut out = Vec::new();
        let mut bad =
            |pixels, size, n: usize| to_rgb(pixels, size, SD, &vec![0; n], &mut out).is_err();
        assert!(bad(Pixels::Yuy2, (3, 1), 6));
        assert!(bad(Pixels::Nv12, (2, 3), 9));
        assert!(bad(Pixels::Nv12, (2, 2), 5));
        assert!(bad(Pixels::Yuy2, (2, 2), 7));
        assert!(bad(Pixels::Yuy2, (0, 2), 0));
        assert!(bad(Pixels::Grey, (3, 3), 8));
        assert!(bad(Pixels::Grey16, (3, 3), 17));
        let black = [16, 16, 16, 16, 128, 128];
        assert!(to_rgb(Pixels::Nv12, (2, 2), (true, false), &black, &mut out).is_ok());
        assert_eq!(out, [0; 12]);
    }
}
