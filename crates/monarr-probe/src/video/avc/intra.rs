//! 8-bit progressive H.264 intra prediction writing directly into the
//! decoded `PaddedFrame` plane (I_16x16, I_8x8, I_4x4, Chroma 8x8).

/// I_16x16 luma intra prediction (H.264 §8.3.3) written directly into `plane[base..]`.
#[inline]
pub(crate) fn predict_i16x16(
    plane: &mut [u8],
    base: usize,
    stride: usize,
    mode: u8,
    has_above: bool,
    has_left: bool,
    has_above_left: bool,
) {
    match mode {
        0 => {
            // Vertical
            let mut above = [128u8; 16];
            if has_above {
                above.copy_from_slice(&plane[base - stride..base - stride + 16]);
            }
            for r in 0..16 {
                let off = base + r * stride;
                plane[off..off + 16].copy_from_slice(&above);
            }
        }
        1 => {
            // Horizontal
            for r in 0..16 {
                let off = base + r * stride;
                let v = if has_left { plane[off - 1] } else { 128 };
                plane[off..off + 16].fill(v);
            }
        }
        2 => {
            // DC
            let dc = match (has_above, has_left) {
                (true, true) => {
                    let mut sum = 16u32;
                    let top = &plane[base - stride..base - stride + 16];
                    for &p in top {
                        sum += u32::from(p);
                    }
                    for r in 0..16 {
                        sum += u32::from(plane[base + r * stride - 1]);
                    }
                    (sum >> 5) as u8
                }
                (true, false) => {
                    let mut sum = 8u32;
                    for &p in &plane[base - stride..base - stride + 16] {
                        sum += u32::from(p);
                    }
                    (sum >> 4) as u8
                }
                (false, true) => {
                    let mut sum = 8u32;
                    for r in 0..16 {
                        sum += u32::from(plane[base + r * stride - 1]);
                    }
                    (sum >> 4) as u8
                }
                (false, false) => 128,
            };
            for r in 0..16 {
                let off = base + r * stride;
                plane[off..off + 16].fill(dc);
            }
        }
        3 => {
            // Plane
            let mut above = [128i32; 16];
            let mut left = [128i32; 16];
            if has_above {
                for (i, slot) in above.iter_mut().enumerate() {
                    *slot = i32::from(plane[base - stride + i]);
                }
            }
            if has_left {
                for (r, slot) in left.iter_mut().enumerate() {
                    *slot = i32::from(plane[base + r * stride - 1]);
                }
            }
            let al = if has_above_left {
                i32::from(plane[base - stride - 1])
            } else {
                128
            };
            let mut h = 0i32;
            let mut v = 0i32;
            for i in 0..8 {
                let a_neg = if i < 7 { above[6 - i] } else { al };
                let l_neg = if i < 7 { left[6 - i] } else { al };
                h += (i as i32 + 1) * (above[8 + i] - a_neg);
                v += (i as i32 + 1) * (left[8 + i] - l_neg);
            }
            let a_val = 16 * (above[15] + left[15]);
            let b_val = (5 * h + 32) >> 6;
            let c_val = (5 * v + 32) >> 6;
            for y in 0..16 {
                let off = base + y * stride;
                let row = &mut plane[off..off + 16];
                let base_y = a_val + c_val * (y as i32 - 7) + 16;
                for (x, p) in row.iter_mut().enumerate() {
                    *p = ((base_y + b_val * (x as i32 - 7)) >> 5).clamp(0, 255) as u8;
                }
            }
        }
        _ => {
            for r in 0..16 {
                let off = base + r * stride;
                plane[off..off + 16].fill(128);
            }
        }
    }
}

/// I_4x4 luma intra prediction (H.264 §8.3.1.2) written directly into `plane[base..]`.
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn predict_i4x4(
    plane: &mut [u8],
    base: usize,
    stride: usize,
    mode: u8,
    has_above: bool,
    has_left: bool,
    has_above_left: bool,
    has_above_right: bool,
) {
    let mut a = [128u16; 8];
    if has_above {
        let top = &plane[base - stride..base - stride + 8];
        for i in 0..4 {
            a[i] = u16::from(top[i]);
        }
        if has_above_right {
            for i in 4..8 {
                a[i] = u16::from(top[i]);
            }
        } else {
            let fill = a[3];
            a[4..8].fill(fill);
        }
    }
    let mut l = [128u16; 4];
    if has_left {
        for r in 0..4 {
            l[r] = u16::from(plane[base + r * stride - 1]);
        }
    }
    let al = if has_above_left {
        u16::from(plane[base - stride - 1])
    } else {
        128
    };

    let mut out = [0u8; 16];
    match mode {
        0 => {
            let row = [a[0] as u8, a[1] as u8, a[2] as u8, a[3] as u8];
            for r in 0..4 {
                let off = base + r * stride;
                plane[off..off + 4].copy_from_slice(&row);
            }
            return;
        }
        1 => {
            for (r, &lv) in l.iter().enumerate() {
                let off = base + r * stride;
                plane[off..off + 4].fill(lv as u8);
            }
            return;
        }
        2 => {
            let dc = match (has_above, has_left) {
                (true, true) => {
                    ((a[0] + a[1] + a[2] + a[3] + l[0] + l[1] + l[2] + l[3] + 4) >> 3) as u8
                }
                (true, false) => ((a[0] + a[1] + a[2] + a[3] + 2) >> 2) as u8,
                (false, true) => ((l[0] + l[1] + l[2] + l[3] + 2) >> 2) as u8,
                (false, false) => 128,
            };
            for r in 0..4 {
                let off = base + r * stride;
                plane[off..off + 4].fill(dc);
            }
            return;
        }
        3 => {
            // Diagonal Down-Left
            for y in 0..4 {
                for x in 0..4 {
                    out[y * 4 + x] = if x == 3 && y == 3 {
                        ((a[6] + 3 * a[7] + 2) >> 2) as u8
                    } else {
                        let i = x + y;
                        ((a[i] + 2 * a[i + 1] + a[i + 2] + 2) >> 2) as u8
                    };
                }
            }
        }
        4 => {
            // Diagonal Down-Right
            let r = [l[3], l[2], l[1], l[0], al, a[0], a[1], a[2], a[3]];
            for y in 0..4 {
                for x in 0..4 {
                    let i = 3 + x - y;
                    out[y * 4 + x] = ((r[i] + 2 * r[i + 1] + r[i + 2] + 2) >> 2) as u8;
                }
            }
        }
        5 => {
            // Vertical-Right
            out[0] = ((al + a[0] + 1) >> 1) as u8;
            out[1] = ((a[0] + a[1] + 1) >> 1) as u8;
            out[2] = ((a[1] + a[2] + 1) >> 1) as u8;
            out[3] = ((a[2] + a[3] + 1) >> 1) as u8;
            out[4] = ((l[0] + 2 * al + a[0] + 2) >> 2) as u8;
            out[5] = ((al + 2 * a[0] + a[1] + 2) >> 2) as u8;
            out[6] = ((a[0] + 2 * a[1] + a[2] + 2) >> 2) as u8;
            out[7] = ((a[1] + 2 * a[2] + a[3] + 2) >> 2) as u8;
            out[8] = ((al + 2 * l[0] + l[1] + 2) >> 2) as u8;
            out[9] = out[0];
            out[10] = out[1];
            out[11] = out[2];
            out[12] = ((l[0] + 2 * l[1] + l[2] + 2) >> 2) as u8;
            out[13] = out[4];
            out[14] = out[5];
            out[15] = out[6];
        }
        6 => {
            // Horizontal-Down
            out[0] = ((al + l[0] + 1) >> 1) as u8;
            out[1] = ((l[0] + 2 * al + a[0] + 2) >> 2) as u8;
            out[2] = ((al + 2 * a[0] + a[1] + 2) >> 2) as u8;
            out[3] = ((a[0] + 2 * a[1] + a[2] + 2) >> 2) as u8;
            out[4] = ((l[0] + l[1] + 1) >> 1) as u8;
            out[5] = ((al + 2 * l[0] + l[1] + 2) >> 2) as u8;
            out[6] = out[0];
            out[7] = out[1];
            out[8] = ((l[1] + l[2] + 1) >> 1) as u8;
            out[9] = ((l[0] + 2 * l[1] + l[2] + 2) >> 2) as u8;
            out[10] = out[4];
            out[11] = out[5];
            out[12] = ((l[2] + l[3] + 1) >> 1) as u8;
            out[13] = ((l[1] + 2 * l[2] + l[3] + 2) >> 2) as u8;
            out[14] = out[8];
            out[15] = out[9];
        }
        7 => {
            // Vertical-Left
            for y in 0..4 {
                for x in 0..4 {
                    let i = x + (y >> 1);
                    out[y * 4 + x] = if y & 1 == 0 {
                        ((a[i] + a[i + 1] + 1) >> 1) as u8
                    } else {
                        ((a[i] + 2 * a[i + 1] + a[i + 2] + 2) >> 2) as u8
                    };
                }
            }
        }
        8 => {
            // Horizontal-Up
            for y in 0..4 {
                for x in 0..4 {
                    let zh = x + 2 * y;
                    out[y * 4 + x] = if zh < 5 {
                        let i = y + (x >> 1);
                        if zh & 1 == 0 {
                            ((l[i] + l[i + 1] + 1) >> 1) as u8
                        } else {
                            ((l[i] + 2 * l[i + 1] + l[i + 2] + 2) >> 2) as u8
                        }
                    } else if zh == 5 {
                        ((l[2] + 3 * l[3] + 2) >> 2) as u8
                    } else {
                        l[3] as u8
                    };
                }
            }
        }
        _ => out.fill(128),
    }

    for r in 0..4 {
        let off = base + r * stride;
        plane[off..off + 4].copy_from_slice(&out[r * 4..r * 4 + 4]);
    }
}

/// I_8x8 luma intra prediction with reference low-pass filtering (H.264 §8.3.2.2).
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn predict_i8x8(
    plane: &mut [u8],
    base: usize,
    stride: usize,
    mode: u8,
    has_above: bool,
    has_left: bool,
    has_above_left: bool,
    has_above_right: bool,
) {
    let al = if has_above_left {
        i32::from(plane[base - stride - 1])
    } else {
        128
    };

    let mut raw_l = [128i32; 8];
    let mut fl = [128i32; 8];
    if has_left {
        for r in 0..8 {
            raw_l[r] = i32::from(plane[base + r * stride - 1]);
        }
        fl[0] = (if has_above_left { al } else { raw_l[0] } + 2 * raw_l[0] + raw_l[1] + 2) >> 2;
        for i in 1..7 {
            fl[i] = (raw_l[i - 1] + 2 * raw_l[i] + raw_l[i + 1] + 2) >> 2;
        }
        fl[7] = (raw_l[6] + 3 * raw_l[7] + 2) >> 2;
    }

    let mut raw_t = [128i32; 16];
    let mut ft = [128i32; 16];
    if has_above {
        let top_len = if has_above_right { 16 } else { 8 };
        for (i, slot) in raw_t.iter_mut().take(top_len).enumerate() {
            *slot = i32::from(plane[base - stride + i]);
        }
        ft[0] = (if has_above_left { al } else { raw_t[0] } + 2 * raw_t[0] + raw_t[1] + 2) >> 2;
        for i in 1..7 {
            ft[i] = (raw_t[i - 1] + 2 * raw_t[i] + raw_t[i + 1] + 2) >> 2;
        }
        if has_above_right {
            ft[7] = (raw_t[6] + 2 * raw_t[7] + raw_t[8] + 2) >> 2;
            for i in 0..7 {
                ft[8 + i] = (raw_t[7 + i] + 2 * raw_t[8 + i] + raw_t[9 + i] + 2) >> 2;
            }
            ft[15] = (raw_t[14] + 3 * raw_t[15] + 2) >> 2;
        } else {
            ft[7] = (raw_t[6] + 3 * raw_t[7] + 2) >> 2;
            ft[8..16].fill(raw_t[7]);
        }
    }

    let flt = if has_above_left {
        if has_left && has_above {
            (raw_l[0] + 2 * al + raw_t[0] + 2) >> 2
        } else {
            al
        }
    } else {
        128
    };

    match mode {
        0 => {
            let row = [
                ft[0] as u8,
                ft[1] as u8,
                ft[2] as u8,
                ft[3] as u8,
                ft[4] as u8,
                ft[5] as u8,
                ft[6] as u8,
                ft[7] as u8,
            ];
            for r in 0..8 {
                let off = base + r * stride;
                plane[off..off + 8].copy_from_slice(&row);
            }
        }
        1 => {
            for (r, &flv) in fl.iter().enumerate() {
                let off = base + r * stride;
                plane[off..off + 8].fill(flv as u8);
            }
        }
        2 => {
            let dc = match (has_above, has_left) {
                (true, true) => {
                    let s: i32 = ft[..8].iter().sum::<i32>() + fl.iter().sum::<i32>();
                    ((s + 8) >> 4) as u8
                }
                (true, false) => ((ft[..8].iter().sum::<i32>() + 4) >> 3) as u8,
                (false, true) => ((fl.iter().sum::<i32>() + 4) >> 3) as u8,
                (false, false) => 128,
            };
            for r in 0..8 {
                let off = base + r * stride;
                plane[off..off + 8].fill(dc);
            }
        }
        3 => {
            for y in 0..8 {
                let off = base + y * stride;
                let row = &mut plane[off..off + 8];
                for (x, p) in row.iter_mut().enumerate() {
                    let i = x + y;
                    *p = if x == 7 && y == 7 {
                        ((ft[14] + 3 * ft[15] + 2) >> 2) as u8
                    } else {
                        ((ft[i] + 2 * ft[i + 1] + ft[i + 2] + 2) >> 2) as u8
                    };
                }
            }
        }
        4 => {
            for y in 0..8 {
                let off = base + y * stride;
                let row = &mut plane[off..off + 8];
                for (x, p) in row.iter_mut().enumerate() {
                    *p = if x > y {
                        let i = x - y - 1;
                        let p0 = if i == 0 { flt } else { ft[i - 1] };
                        ((p0 + 2 * ft[i] + ft[i + 1] + 2) >> 2) as u8
                    } else if x < y {
                        let i = y - x - 1;
                        let p0 = if i == 0 { flt } else { fl[i - 1] };
                        let p2 = fl.get(i + 1).copied().unwrap_or(fl[7]);
                        ((p0 + 2 * fl[i] + p2 + 2) >> 2) as u8
                    } else {
                        ((fl[0] + 2 * flt + ft[0] + 2) >> 2) as u8
                    };
                }
            }
        }
        5 => {
            for y in 0..8 {
                let off = base + y * stride;
                let row = &mut plane[off..off + 8];
                for (x, p) in row.iter_mut().enumerate() {
                    let zv = 2 * x as i32 - y as i32;
                    *p = if zv >= 0 {
                        let i = x - (y >> 1);
                        if zv & 1 == 0 {
                            let prev = if i == 0 { flt } else { ft[i - 1] };
                            ((prev + ft[i] + 1) >> 1) as u8
                        } else {
                            let p0 = if i >= 2 {
                                ft[i - 2]
                            } else if i == 1 {
                                flt
                            } else {
                                fl[0]
                            };
                            let p1 = if i == 0 { flt } else { ft[i - 1] };
                            ((p0 + 2 * p1 + ft[i] + 2) >> 2) as u8
                        }
                    } else if zv == -1 {
                        ((ft[0] + 2 * flt + fl[0] + 2) >> 2) as u8
                    } else {
                        let i = y - 2 * x - 1;
                        let p0 = fl[i];
                        let p1 = if i >= 1 { fl[i - 1] } else { flt };
                        let p2 = if i >= 2 {
                            fl[i - 2]
                        } else if i == 1 {
                            flt
                        } else {
                            ft[0]
                        };
                        ((p0 + 2 * p1 + p2 + 2) >> 2) as u8
                    };
                }
            }
        }
        6 => {
            for y in 0..8 {
                let off = base + y * stride;
                let row = &mut plane[off..off + 8];
                for (x, p) in row.iter_mut().enumerate() {
                    let zh = 2 * y as i32 - x as i32;
                    *p = if zh >= 0 {
                        let i = y - (x >> 1);
                        if zh & 1 == 0 {
                            let prev = if i == 0 { flt } else { fl[i - 1] };
                            ((prev + fl[i] + 1) >> 1) as u8
                        } else {
                            let p0 = if i >= 2 {
                                fl[i - 2]
                            } else if i == 1 {
                                flt
                            } else {
                                ft[0]
                            };
                            let p1 = if i == 0 { flt } else { fl[i - 1] };
                            ((p0 + 2 * p1 + fl[i] + 2) >> 2) as u8
                        }
                    } else if zh == -1 {
                        ((fl[0] + 2 * flt + ft[0] + 2) >> 2) as u8
                    } else {
                        let i = x as i32 - 2 * y as i32;
                        let get_ft = |idx: i32| if idx < 0 { flt } else { ft[idx as usize] };
                        ((get_ft(i - 3) + 2 * get_ft(i - 2) + get_ft(i - 1) + 2) >> 2) as u8
                    };
                }
            }
        }
        7 => {
            for y in 0..8 {
                let off = base + y * stride;
                let row = &mut plane[off..off + 8];
                for (x, p) in row.iter_mut().enumerate() {
                    let i = x + (y >> 1);
                    *p = if y & 1 == 0 {
                        ((ft[i] + ft[i + 1] + 1) >> 1) as u8
                    } else {
                        ((ft[i] + 2 * ft[i + 1] + ft[i + 2] + 2) >> 2) as u8
                    };
                }
            }
        }
        8 => {
            for y in 0..8 {
                let off = base + y * stride;
                let row = &mut plane[off..off + 8];
                for (x, p) in row.iter_mut().enumerate() {
                    let i = y + (x >> 1);
                    *p = if i >= 7 {
                        fl[7] as u8
                    } else if x & 1 == 0 {
                        ((fl[i] + fl[i + 1] + 1) >> 1) as u8
                    } else {
                        let p2 = fl.get(i + 2).copied().unwrap_or(fl[7]);
                        ((fl[i] + 2 * fl[i + 1] + p2 + 2) >> 2) as u8
                    };
                }
            }
        }
        _ => {
            for r in 0..8 {
                let off = base + r * stride;
                plane[off..off + 8].fill(128);
            }
        }
    }
}

/// 4:2:0 8x8 chroma intra prediction (H.264 §8.3.4) written directly into `plane[base..]`.
#[inline]
pub(crate) fn predict_chroma_8x8(
    plane: &mut [u8],
    base: usize,
    stride: usize,
    mode: u8,
    has_above: bool,
    has_left: bool,
    has_above_left: bool,
) {
    match mode {
        0 => {
            // DC (per 4x4 sub-block)
            let a0 = has_above.then(|| {
                plane[base - stride..base - stride + 4]
                    .iter()
                    .map(|&v| u32::from(v))
                    .sum::<u32>()
            });
            let a1 = has_above.then(|| {
                plane[base - stride + 4..base - stride + 8]
                    .iter()
                    .map(|&v| u32::from(v))
                    .sum::<u32>()
            });
            let l0 = has_left.then(|| {
                (0..4)
                    .map(|r| u32::from(plane[base + r * stride - 1]))
                    .sum::<u32>()
            });
            let l1 = has_left.then(|| {
                (4..8)
                    .map(|r| u32::from(plane[base + r * stride - 1]))
                    .sum::<u32>()
            });
            let dc00 = match (a0, l0) {
                (Some(a), Some(l)) => ((a + l + 4) >> 3) as u8,
                (Some(v), None) | (None, Some(v)) => ((v + 2) >> 2) as u8,
                (None, None) => 128,
            };
            let dc01 = a1.or(l0).map_or(128, |v| ((v + 2) >> 2) as u8);
            let dc10 = l1.or(a0).map_or(128, |v| ((v + 2) >> 2) as u8);
            let dc11 = match (a1, l1) {
                (Some(a), Some(l)) => ((a + l + 4) >> 3) as u8,
                (Some(v), None) | (None, Some(v)) => ((v + 2) >> 2) as u8,
                (None, None) => 128,
            };
            for r in 0..4 {
                let off = base + r * stride;
                plane[off..off + 4].fill(dc00);
                plane[off + 4..off + 8].fill(dc01);
            }
            for r in 4..8 {
                let off = base + r * stride;
                plane[off..off + 4].fill(dc10);
                plane[off + 4..off + 8].fill(dc11);
            }
        }
        1 => {
            // Horizontal
            for r in 0..8 {
                let off = base + r * stride;
                let v = if has_left { plane[off - 1] } else { 128 };
                plane[off..off + 8].fill(v);
            }
        }
        2 => {
            // Vertical
            let mut above = [128u8; 8];
            if has_above {
                above.copy_from_slice(&plane[base - stride..base - stride + 8]);
            }
            for r in 0..8 {
                let off = base + r * stride;
                plane[off..off + 8].copy_from_slice(&above);
            }
        }
        3 => {
            // Plane
            let mut above = [128i32; 8];
            let mut left = [128i32; 8];
            if has_above {
                for (i, slot) in above.iter_mut().enumerate() {
                    *slot = i32::from(plane[base - stride + i]);
                }
            }
            if has_left {
                for (r, slot) in left.iter_mut().enumerate() {
                    *slot = i32::from(plane[base + r * stride - 1]);
                }
            }
            let al = if has_above_left {
                i32::from(plane[base - stride - 1])
            } else {
                128
            };
            let mut h = 0i32;
            let mut v = 0i32;
            for i in 0..4 {
                let a_neg = if i < 3 { above[2 - i] } else { al };
                let l_neg = if i < 3 { left[2 - i] } else { al };
                h += (i as i32 + 1) * (above[4 + i] - a_neg);
                v += (i as i32 + 1) * (left[4 + i] - l_neg);
            }
            let a_val = 16 * (above[7] + left[7]);
            let b_val = (34 * h + 32) >> 6;
            let c_val = (34 * v + 32) >> 6;
            for y in 0..8 {
                let off = base + y * stride;
                let row = &mut plane[off..off + 8];
                let base_y = a_val + c_val * (y as i32 - 3) + 16;
                for (x, p) in row.iter_mut().enumerate() {
                    *p = ((base_y + b_val * (x as i32 - 3)) >> 5).clamp(0, 255) as u8;
                }
            }
        }
        _ => {
            for r in 0..8 {
                let off = base + r * stride;
                plane[off..off + 8].fill(128);
            }
        }
    }
}
