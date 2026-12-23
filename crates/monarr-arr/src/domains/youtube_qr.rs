//! Zero-dependency ISO/IEC 18004 QR Code matrix encoder (Byte mode, Versions 1–6).
//! Used to render scannable QR codes in the Web UI for Google Device OAuth sign-in.

use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QrMatrix {
    pub size: usize,
    pub rows: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EccLevel {
    L,
    M,
}

impl EccLevel {
    const fn format_bits(self) -> u16 {
        match self {
            EccLevel::L => 0b01,
            EccLevel::M => 0b00,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct VersionSpec {
    version: usize,
    ecc: EccLevel,
    size: usize,
    alignment: Option<usize>,
    num_blocks: usize,
    data_cw_per_block: usize,
    ec_cw_per_block: usize,
    max_byte_len: usize,
}

const SPECS: &[VersionSpec] = &[
    VersionSpec {
        version: 1,
        ecc: EccLevel::M,
        size: 21,
        alignment: None,
        num_blocks: 1,
        data_cw_per_block: 16,
        ec_cw_per_block: 10,
        max_byte_len: 14,
    },
    VersionSpec {
        version: 2,
        ecc: EccLevel::M,
        size: 25,
        alignment: Some(18),
        num_blocks: 1,
        data_cw_per_block: 28,
        ec_cw_per_block: 16,
        max_byte_len: 26,
    },
    VersionSpec {
        version: 3,
        ecc: EccLevel::M,
        size: 29,
        alignment: Some(22),
        num_blocks: 1,
        data_cw_per_block: 44,
        ec_cw_per_block: 26,
        max_byte_len: 42,
    },
    VersionSpec {
        version: 4,
        ecc: EccLevel::M,
        size: 33,
        alignment: Some(26),
        num_blocks: 2,
        data_cw_per_block: 32,
        ec_cw_per_block: 18,
        max_byte_len: 62,
    },
    VersionSpec {
        version: 5,
        ecc: EccLevel::M,
        size: 37,
        alignment: Some(30),
        num_blocks: 2,
        data_cw_per_block: 43,
        ec_cw_per_block: 24,
        max_byte_len: 84,
    },
    VersionSpec {
        version: 6,
        ecc: EccLevel::M,
        size: 41,
        alignment: Some(34),
        num_blocks: 4,
        data_cw_per_block: 27,
        ec_cw_per_block: 16,
        max_byte_len: 106,
    },
    VersionSpec {
        version: 6,
        ecc: EccLevel::L,
        size: 41,
        alignment: Some(34),
        num_blocks: 2,
        data_cw_per_block: 68,
        ec_cw_per_block: 18,
        max_byte_len: 134,
    },
];

/// Encode a UTF-8 string (up to 134 bytes) into a QR code module matrix.
pub fn encode_qr_matrix(data: &str) -> Option<QrMatrix> {
    let bytes = data.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let spec = SPECS.iter().find(|s| bytes.len() <= s.max_byte_len)?;

    let total_data_cw = spec.num_blocks * spec.data_cw_per_block;
    let data_codewords = build_byte_mode_codewords(bytes, total_data_cw);
    let interleaved = interleave_with_ec(&data_codewords, spec);

    let (base_modules, is_function) = build_function_grid(spec);
    let mut best_grid: Option<Vec<Vec<bool>>> = None;
    let mut best_penalty = u32::MAX;

    for mask_id in 0u8..8 {
        let mut grid = base_modules.clone();
        place_data_bits(&mut grid, &is_function, &interleaved, mask_id);
        write_format_bits(&mut grid, spec.ecc, mask_id);
        let penalty = compute_penalty(&grid);
        if penalty < best_penalty {
            best_penalty = penalty;
            best_grid = Some(grid);
        }
    }

    let grid = best_grid?;
    let rows = grid
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|dark| if dark { '1' } else { '0' })
                .collect::<String>()
        })
        .collect();
    Some(QrMatrix {
        size: spec.size,
        rows,
    })
}

fn build_byte_mode_codewords(bytes: &[u8], target_codewords: usize) -> Vec<u8> {
    let mut bits: Vec<bool> = Vec::with_capacity(target_codewords * 8);
    // Mode indicator: 0100 (Byte mode)
    push_bits(&mut bits, 0b0100, 4);
    // Character count indicator: 8 bits for Versions 1–9
    push_bits(&mut bits, bytes.len() as u32, 8);
    for &b in bytes {
        push_bits(&mut bits, u32::from(b), 8);
    }

    let target_bits = target_codewords * 8;
    let terminator = (target_bits.saturating_sub(bits.len())).min(4);
    push_bits(&mut bits, 0, terminator);
    while !bits.len().is_multiple_of(8) {
        bits.push(false);
    }

    let mut cw = Vec::with_capacity(target_codewords);
    for chunk in bits.chunks(8) {
        let mut val = 0u8;
        for &bit in chunk {
            val = (val << 1) | u8::from(bit);
        }
        cw.push(val);
    }
    let mut pad_toggle = false;
    while cw.len() < target_codewords {
        cw.push(if pad_toggle { 0x11 } else { 0xEC });
        pad_toggle = !pad_toggle;
    }
    cw
}

fn push_bits(bits: &mut Vec<bool>, val: u32, count: usize) {
    for i in (0..count).rev() {
        bits.push(((val >> i) & 1) != 0);
    }
}

fn interleave_with_ec(data_cw: &[u8], spec: &VersionSpec) -> Vec<u8> {
    let gen = rs_generator(spec.ec_cw_per_block);
    let mut data_blocks: Vec<&[u8]> = Vec::with_capacity(spec.num_blocks);
    let mut ec_blocks: Vec<Vec<u8>> = Vec::with_capacity(spec.num_blocks);

    for b in 0..spec.num_blocks {
        let start = b * spec.data_cw_per_block;
        let block = &data_cw[start..start + spec.data_cw_per_block];
        ec_blocks.push(rs_compute_ec(block, &gen));
        data_blocks.push(block);
    }

    let mut out =
        Vec::with_capacity(spec.num_blocks * (spec.data_cw_per_block + spec.ec_cw_per_block));
    for i in 0..spec.data_cw_per_block {
        for blk in &data_blocks {
            out.push(blk[i]);
        }
    }
    for i in 0..spec.ec_cw_per_block {
        for ec in &ec_blocks {
            out.push(ec[i]);
        }
    }
    out
}

fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut res = 0u8;
    while b > 0 {
        if (b & 1) != 0 {
            res ^= a;
        }
        let hi = a & 0x80;
        a <<= 1;
        if hi != 0 {
            a ^= 0x1D; // 0x11D primitive polynomial
        }
        b >>= 1;
    }
    res
}

fn rs_generator(degree: usize) -> Vec<u8> {
    let mut poly = vec![1u8];
    let mut root = 1u8;
    for _ in 0..degree {
        let mut next = vec![0u8; poly.len() + 1];
        for (i, &coef) in poly.iter().enumerate() {
            next[i] ^= coef;
            next[i + 1] ^= gf_mul(coef, root);
        }
        poly = next;
        root = gf_mul(root, 2);
    }
    poly
}

fn rs_compute_ec(data: &[u8], gen: &[u8]) -> Vec<u8> {
    let ec_len = gen.len() - 1;
    let mut rem = vec![0u8; ec_len];
    for &b in data {
        let factor = b ^ rem[0];
        rem.rotate_left(1);
        rem[ec_len - 1] = 0;
        for (r, &g) in rem.iter_mut().zip(gen.iter().skip(1)) {
            *r ^= gf_mul(g, factor);
        }
    }
    rem
}

fn build_function_grid(spec: &VersionSpec) -> (Vec<Vec<bool>>, Vec<Vec<bool>>) {
    let n = spec.size;
    let mut modules = vec![vec![false; n]; n];
    let mut is_fn = vec![vec![false; n]; n];

    // Three 7x7 finder patterns + 1px white separators
    place_finder(&mut modules, &mut is_fn, 0, 0);
    place_finder(&mut modules, &mut is_fn, 0, n - 7);
    place_finder(&mut modules, &mut is_fn, n - 7, 0);

    // Alignment pattern (Versions 2–6 have a single center alignment at (c, c))
    if let Some(c) = spec.alignment {
        for dy in -2isize..=2 {
            for dx in -2isize..=2 {
                let y = (c as isize + dy) as usize;
                let x = (c as isize + dx) as usize;
                let dist = dy.abs().max(dx.abs());
                modules[y][x] = dist != 1;
                is_fn[y][x] = true;
            }
        }
    }

    // Timing patterns along row 6 and col 6
    for i in 8..(n - 8) {
        let dark = i % 2 == 0;
        if !is_fn[6][i] {
            modules[6][i] = dark;
            is_fn[6][i] = true;
        }
        if !is_fn[i][6] {
            modules[i][6] = dark;
            is_fn[i][6] = true;
        }
    }

    // Dark module
    modules[4 * spec.version + 9][8] = true;
    is_fn[4 * spec.version + 9][8] = true;

    // Reserve format information cells. The timing patterns already hold index 6.
    is_fn[8][..=8].fill(true);
    is_fn[8][(n - 8)..].fill(true);
    for row in &mut is_fn[..=8] {
        row[8] = true;
    }
    for row in &mut is_fn[(n - 7)..n] {
        row[8] = true;
    }

    (modules, is_fn)
}

fn place_finder(modules: &mut [Vec<bool>], is_fn: &mut [Vec<bool>], top: usize, left: usize) {
    let n = modules.len() as isize;
    for dy in -1isize..=7 {
        for dx in -1isize..=7 {
            let y = top as isize + dy;
            let x = left as isize + dx;
            if y < 0 || x < 0 || y >= n || x >= n {
                continue;
            }
            let yu = y as usize;
            let xu = x as usize;
            is_fn[yu][xu] = true;
            let in_finder = (0..=6).contains(&dy) && (0..=6).contains(&dx);
            let dark = in_finder
                && (dy == 0
                    || dy == 6
                    || dx == 0
                    || dx == 6
                    || ((2..=4).contains(&dy) && (2..=4).contains(&dx)));
            modules[yu][xu] = dark;
        }
    }
}

fn place_data_bits(grid: &mut [Vec<bool>], is_fn: &[Vec<bool>], codewords: &[u8], mask_id: u8) {
    let n = grid.len();
    let total_bits = codewords.len() * 8;
    let mut bit_idx = 0usize;
    let mut upward = true;
    let mut right = (n - 1) as isize;

    while right >= 1 {
        if right == 6 {
            right = 5;
        }
        for step in 0..n {
            let y = if upward { n - 1 - step } else { step };
            for dx in 0..2 {
                let x = (right - dx) as usize;
                if is_fn[y][x] {
                    continue;
                }
                let raw_bit = if bit_idx < total_bits {
                    let byte = codewords[bit_idx / 8];
                    ((byte >> (7 - (bit_idx % 8))) & 1) != 0
                } else {
                    false
                };
                bit_idx += 1;
                let invert = match mask_id {
                    0 => (y + x).is_multiple_of(2),
                    1 => y % 2 == 0,
                    2 => x.is_multiple_of(3),
                    3 => (y + x).is_multiple_of(3),
                    4 => ((y / 2) + (x / 3)).is_multiple_of(2),
                    5 => ((y * x) % 2) + ((y * x) % 3) == 0,
                    6 => (((y * x) % 2) + ((y * x) % 3)).is_multiple_of(2),
                    7 => (((y + x) % 2) + ((y * x) % 3)).is_multiple_of(2),
                    _ => false,
                };
                grid[y][x] = raw_bit ^ invert;
            }
        }
        upward = !upward;
        right -= 2;
    }
}

fn write_format_bits(grid: &mut [Vec<bool>], ecc: EccLevel, mask_id: u8) {
    let data = (ecc.format_bits() << 3) | u16::from(mask_id & 0x07);
    let mut rem = data << 10;
    for i in (0..5).rev() {
        if ((rem >> (i + 10)) & 1) != 0 {
            rem ^= 0b10100110111 << i;
        }
    }
    let bits = ((data << 10) | rem) ^ 0b101010000010010;
    let n = grid.len();

    // ISO/IEC 18004 Figure 25: bit 14 (MSB) -> bit 0 (LSB), leaving timing (6,8)/(8,6)
    // and mandatory dark module (n-8,8) untouched.
    let copy1 = [
        (8, 0),
        (8, 1),
        (8, 2),
        (8, 3),
        (8, 4),
        (8, 5),
        (8, 7),
        (8, 8),
        (7, 8),
        (5, 8),
        (4, 8),
        (3, 8),
        (2, 8),
        (1, 8),
        (0, 8),
    ];
    let copy2 = [
        (n - 1, 8),
        (n - 2, 8),
        (n - 3, 8),
        (n - 4, 8),
        (n - 5, 8),
        (n - 6, 8),
        (n - 7, 8),
        (8, n - 8),
        (8, n - 7),
        (8, n - 6),
        (8, n - 5),
        (8, n - 4),
        (8, n - 3),
        (8, n - 2),
        (8, n - 1),
    ];
    grid[n - 8][8] = true;
    for i in 0..15 {
        let dark = ((bits >> (14 - i)) & 1) != 0;
        let (r1, c1) = copy1[i];
        let (r2, c2) = copy2[i];
        grid[r1][c1] = dark;
        grid[r2][c2] = dark;
    }
}

fn compute_penalty(grid: &[Vec<bool>]) -> u32 {
    let n = grid.len();
    let mut penalty = 0u32;

    // Rule 1: 5+ consecutive same-colored modules in rows and columns
    for row in &grid[..n] {
        let mut run_color = row[0];
        let mut run_len = 1u32;
        for &cell in &row[1..n] {
            if cell == run_color {
                run_len += 1;
            } else {
                if run_len >= 5 {
                    penalty += 3 + (run_len - 5);
                }
                run_color = cell;
                run_len = 1;
            }
        }
        if run_len >= 5 {
            penalty += 3 + (run_len - 5);
        }
    }
    for x in 0..n {
        let mut run_color = grid[0][x];
        let mut run_len = 1u32;
        for row in grid.iter().skip(1) {
            if row[x] == run_color {
                run_len += 1;
            } else {
                if run_len >= 5 {
                    penalty += 3 + (run_len - 5);
                }
                run_color = row[x];
                run_len = 1;
            }
        }
        if run_len >= 5 {
            penalty += 3 + (run_len - 5);
        }
    }

    // Rule 2: 2x2 blocks of same color
    for y in 0..(n - 1) {
        for x in 0..(n - 1) {
            let c = grid[y][x];
            if grid[y][x + 1] == c && grid[y + 1][x] == c && grid[y + 1][x + 1] == c {
                penalty += 3;
            }
        }
    }

    // Rule 3: 1:1:3:1:1 finder-like ratio with 4 light modules on either side
    for y in 0..n {
        for x in 0..=(n.saturating_sub(11)) {
            if matches_rule3_row(grid, y, x) {
                penalty += 40;
            }
        }
    }
    for x in 0..n {
        for y in 0..=(n.saturating_sub(11)) {
            if matches_rule3_col(grid, y, x) {
                penalty += 40;
            }
        }
    }

    // Rule 4: balance of dark modules vs 50%
    let dark_count: usize = grid.iter().flat_map(|r| r.iter()).filter(|&&d| d).count();
    let total = n * n;
    let pct = (dark_count * 100) / total;
    let prev5 = (pct / 5) * 5;
    let next5 = prev5 + 5;
    let k = prev5.abs_diff(50).min(next5.abs_diff(50)) / 5;
    penalty += (k as u32) * 10;

    penalty
}

fn matches_rule3_row(grid: &[Vec<bool>], y: usize, x: usize) -> bool {
    const A: [bool; 11] = [
        true, false, true, true, true, false, true, false, false, false, false,
    ];
    const B: [bool; 11] = [
        false, false, false, false, true, false, true, true, true, false, true,
    ];
    let slice = &grid[y][x..x + 11];
    slice == A || slice == B
}

fn matches_rule3_col(grid: &[Vec<bool>], y: usize, x: usize) -> bool {
    const A: [bool; 11] = [
        true, false, true, true, true, false, true, false, false, false, false,
    ];
    const B: [bool; 11] = [
        false, false, false, false, true, false, true, true, true, false, true,
    ];
    let mut a_ok = true;
    let mut b_ok = true;
    for i in 0..11 {
        let v = grid[y + i][x];
        if v != A[i] {
            a_ok = false;
        }
        if v != B[i] {
            b_ok = false;
        }
    }
    a_ok || b_ok
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has_finder_at(rows: &[String], top: usize, left: usize) -> bool {
        for dy in 0..7 {
            let bytes = rows[top + dy].as_bytes();
            for dx in 0..7 {
                let expected = if dy == 0
                    || dy == 6
                    || dx == 0
                    || dx == 6
                    || ((2..=4).contains(&dy) && (2..=4).contains(&dx))
                {
                    b'1'
                } else {
                    b'0'
                };
                if bytes[left + dx] != expected {
                    return false;
                }
            }
        }
        true
    }

    #[test]
    fn encodes_google_device_url_and_finder_patterns() {
        let qr = encode_qr_matrix("https://www.google.com/device").expect("QR matrix");
        assert_eq!(qr.size, 29);
        assert_eq!(qr.rows.len(), 29);
        for row in &qr.rows {
            assert_eq!(row.len(), 29);
            assert!(row.bytes().all(|b| b == b'0' || b == b'1'));
        }
        assert!(has_finder_at(&qr.rows, 0, 0));
        assert!(has_finder_at(&qr.rows, 0, qr.size - 7));
        assert!(has_finder_at(&qr.rows, qr.size - 7, 0));
    }

    #[test]
    fn encodes_short_and_long_urls_within_bounds() {
        let short = encode_qr_matrix("https://a.co/x").expect("short QR");
        assert_eq!(short.size, 21);

        let long = encode_qr_matrix(
            "https://www.google.com/device?user_code=ABCD-EFGH&utm_source=monarr_lan_device",
        )
        .expect("long QR");
        assert!(long.size <= 41);
        assert_eq!(long.rows.len(), long.size);

        assert!(encode_qr_matrix("").is_none());
        assert!(encode_qr_matrix(&"x".repeat(200)).is_none());
    }

    fn bch_syndrome(raw_masked: u16) -> u16 {
        let mut rem = raw_masked ^ 0b101010000010010;
        for i in (0..5).rev() {
            if ((rem >> (i + 10)) & 1) != 0 {
                rem ^= 0b10100110111 << i;
            }
        }
        rem
    }

    #[test]
    fn as73_format_bits_match_iso18004_bch_dark_module_and_timing() {
        for spec in SPECS {
            let n = spec.size;
            for mask_id in 0u8..8 {
                let (mut grid, _is_fn) = build_function_grid(spec);
                write_format_bits(&mut grid, spec.ecc, mask_id);
                // Dark module (n-8, 8) must remain dark.
                assert!(
                    grid[n - 8][8],
                    "dark module unset v={} mask={}",
                    spec.version,
                    mask_id
                );
                // Timing patterns at (6, 8) and (8, 6) must stay dark (even index 8).
                assert!(grid[6][8], "row 6 timing overwritten v={}", spec.version);
                assert!(grid[8][6], "col 6 timing overwritten v={}", spec.version);

                let copy1 = [
                    (8, 0),
                    (8, 1),
                    (8, 2),
                    (8, 3),
                    (8, 4),
                    (8, 5),
                    (8, 7),
                    (8, 8),
                    (7, 8),
                    (5, 8),
                    (4, 8),
                    (3, 8),
                    (2, 8),
                    (1, 8),
                    (0, 8),
                ];
                let copy2 = [
                    (n - 1, 8),
                    (n - 2, 8),
                    (n - 3, 8),
                    (n - 4, 8),
                    (n - 5, 8),
                    (n - 6, 8),
                    (n - 7, 8),
                    (8, n - 8),
                    (8, n - 7),
                    (8, n - 6),
                    (8, n - 5),
                    (8, n - 4),
                    (8, n - 3),
                    (8, n - 2),
                    (8, n - 1),
                ];
                let mut f1 = 0u16;
                let mut f2 = 0u16;
                for i in 0..15 {
                    f1 = (f1 << 1) | u16::from(grid[copy1[i].0][copy1[i].1]);
                    f2 = (f2 << 1) | u16::from(grid[copy2[i].0][copy2[i].1]);
                }
                assert_eq!(
                    f1, f2,
                    "format copies differ v={} mask={}",
                    spec.version, mask_id
                );
                assert_eq!(
                    bch_syndrome(f1),
                    0,
                    "nonzero BCH syndrome v={} mask={}",
                    spec.version,
                    mask_id
                );
                let unmasked = f1 ^ 0b101010000010010;
                assert_eq!((unmasked >> 13) & 0x03, spec.ecc.format_bits());
                assert_eq!((unmasked >> 10) & 0x07, u16::from(mask_id));
            }
        }
    }
}
