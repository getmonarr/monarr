//! A fixed 1,000 nit HDR to 100 nit SDR transform for tagged video.
//! BT.2100 PQ or HLG, BT.2446-1 Method A, then linear-light BT.2020 to
//! BT.709 with gamut clipping. See docs/NATIVE_MEDIA.md for references.
use super::Picture;
use anyhow::{bail, ensure, Result};
use containr::{ContainerColour, Track};
use std::sync::OnceLock;

pub(super) const SDR: ContainerColour = ContainerColour {
    primaries: Some(1),
    transfer: Some(1),
    matrix: Some(1),
    full_range: Some(false),
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    // Refuse to alter the appearance of an existing offline recipe.
    Preserve,
    // Preserve SDR and map supported HDR in transient AVC streams.
    Playback,
    // Require a known HDR transfer on explicit file conversion requests.
    ToSdr,
}

#[derive(Clone, Copy)]
pub(crate) enum Transfer {
    Pq,
    Hlg,
}

/// Verify a `DOVIDecoderConfigurationRecord` (`dvcC`/`dvvC`) describes Dolby Vision
/// Profile 8.1: single-layer (`el_present_flag == 0`, `bl_present_flag == 1`) with an
/// HDR10 PQ / BT.2020 backward-compatible base layer (`dv_profile == 8`,
/// `dv_bl_signal_compatibility_id == 1`).
fn is_dovi_profile_8_1_record(dovi: &[u8]) -> bool {
    if dovi.len() < 5 || dovi[0] != 1 {
        return false;
    }
    let dv_profile = (dovi[2] >> 1) & 0x7f;
    let el_present = (dovi[3] >> 1) & 1;
    let bl_present = dovi[3] & 1;
    let bl_compat_id = (dovi[4] >> 4) & 0x0f;
    dv_profile == 8 && el_present == 0 && bl_present == 1 && bl_compat_id == 1
}

fn mp4_dovi_profile_8_1(raw_sample_entry: &[u8]) -> Option<bool> {
    // VisualSampleEntry header is 8-byte box header + 78-byte fixed visual header = 86 bytes.
    let mut rest = raw_sample_entry.get(86..)?;
    let mut found = None;
    while !rest.is_empty() {
        if rest.len() < 8 {
            return Some(false);
        }
        let sz = u32::from_be_bytes(rest[..4].try_into().ok()?) as usize;
        if sz < 8 || sz > rest.len() {
            return Some(false);
        }
        let tag = &rest[4..8];
        if matches!(tag, b"dvvC" | b"dvcC") {
            if found.is_some() || !is_dovi_profile_8_1_record(&rest[8..sz]) {
                return Some(false);
            }
            found = Some(true);
        }
        rest = &rest[sz..];
    }
    found
}

fn ebml_vint_id(data: &[u8]) -> Option<(u32, usize)> {
    let first = *data.first()?;
    let len = first.leading_zeros() as usize + 1;
    if len > 4 || data.len() < len {
        return None;
    }
    let mut id = 0u32;
    for &b in &data[..len] {
        id = (id << 8) | u32::from(b);
    }
    Some((id, len))
}

fn ebml_vint_len(data: &[u8]) -> Option<(usize, usize)> {
    let first = *data.first()?;
    let len = first.leading_zeros() as usize + 1;
    if len > 8 || data.len() < len {
        return None;
    }
    let mask = 0xffu8 >> len;
    let mut val = u64::from(first & mask);
    let mut all_ones = (first & mask) == mask;
    for &b in &data[1..len] {
        val = (val << 8) | u64::from(b);
        all_ones &= b == 0xff;
    }
    if all_ones {
        return None;
    }
    usize::try_from(val).ok().map(|v| (v, len))
}

fn mkv_block_addition_is_dovi_8_1(body: &[u8]) -> bool {
    let mut rest = body;
    let mut type_ok = false;
    let mut dovi_ok = false;
    while !rest.is_empty() {
        let Some((id, id_len)) = ebml_vint_id(rest) else {
            return false;
        };
        rest = &rest[id_len..];
        let Some((sz, sz_len)) = ebml_vint_len(rest) else {
            return false;
        };
        rest = &rest[sz_len..];
        if sz > rest.len() {
            return false;
        }
        let payload = &rest[..sz];
        rest = &rest[sz..];
        match id {
            // BlockAddIDType (`0x41ed`): `"dvvC"` (`0x64767643`) or `"dvcC"` (`0x64766343`).
            0x41ed => {
                let mut code = 0u64;
                if payload.is_empty() || payload.len() > 8 {
                    return false;
                }
                for &b in payload {
                    code = (code << 8) | u64::from(b);
                }
                if !matches!(code, 0x6476_7643 | 0x6476_6343) {
                    return false;
                }
                type_ok = true;
            }
            // BlockAddIDExtraData (`0x41ee`): `DOVIDecoderConfigurationRecord`.
            0x41ee => {
                if !is_dovi_profile_8_1_record(payload) {
                    return false;
                }
                dovi_ok = true;
            }
            _ => {}
        }
    }
    type_ok && dovi_ok
}

fn validate_auxiliary_layers(track: &Track) -> Result<bool> {
    let mut is_dovi_8_1 = false;

    if let Some(m) = track.matroska.as_ref() {
        let mut saw_mapping = false;
        let mut has_nonzero_max_add = false;
        for e in &m.extra {
            if e.id == 0x41e4 {
                if saw_mapping || !mkv_block_addition_is_dovi_8_1(&e.body) {
                    bail!("unsupported auxiliary video layers");
                }
                saw_mapping = true;
                is_dovi_8_1 = true;
            } else if e.id == 0x55ee && (e.body.len() > 8 || e.body.iter().any(|&v| v != 0)) {
                has_nonzero_max_add = true;
            }
        }
        if has_nonzero_max_add && !saw_mapping {
            bail!("unsupported auxiliary video layers");
        }
    }

    if let Some(entry) = track.sample_entries.first() {
        let mp4_dovi = mp4_dovi_profile_8_1(&entry.raw);
        if mp4_dovi == Some(false) {
            bail!("unsupported auxiliary video layers");
        }
        if mp4_dovi == Some(true) {
            is_dovi_8_1 = true;
        }
    }

    if let Some(f) = track.codec() {
        match &f.0 {
            b"dva1" | b"dvav" => bail!("unsupported auxiliary video layers"),
            b"dvhe" | b"dvh1" if !is_dovi_8_1 => bail!("unsupported auxiliary video layers"),
            _ => {}
        }
    }

    Ok(is_dovi_8_1)
}

pub(crate) fn select(track: &Track, mode: Mode) -> Result<Option<Transfer>> {
    let c = track.colour().unwrap_or_default();
    let is_dovi_8_1 = validate_auxiliary_layers(track)?;
    if !is_dovi_8_1
        && c.primaries != Some(9)
        && !matches!(c.transfer, Some(16 | 18))
        && !matches!(c.matrix, Some(9 | 10 | 14))
    {
        ensure!(mode != Mode::ToSdr, "tone mapping requires tagged HDR");
        return Ok(None);
    }
    ensure!(mode != Mode::Preserve, "HDR requires tone mapping");
    // Default missing container ColourRange (`None`) to Limited/TV (`16..235`).
    let limited_range = !c.full_range.unwrap_or(false);
    let bt2020_ok = if is_dovi_8_1 {
        matches!(c.primaries, Some(9) | None) && matches!(c.matrix, Some(9) | None)
    } else {
        c.primaries == Some(9) && c.matrix == Some(9)
    };
    ensure!(
        bt2020_ok && limited_range,
        "expected limited-range BT.2020 non-constant luminance"
    );
    match c.transfer {
        Some(16) => Ok(Some(Transfer::Pq)),
        None if is_dovi_8_1 => Ok(Some(Transfer::Pq)),
        Some(18) if !is_dovi_8_1 => Ok(Some(Transfer::Hlg)),
        _ => bail!("expected a PQ or HLG transfer"),
    }
}

// Linear interpolation keeps the hot loop free of logarithms. A finer
// table near black avoids losing the first few visible 10/12-bit levels.
const N: usize = 8192;
struct Table(Box<[f32]>);
impl Table {
    fn new(f: impl Fn(f64) -> f64) -> Self {
        Self((0..=N).map(|i| f(i as f64 / N as f64) as f32).collect())
    }

    #[inline]
    fn get(&self, x: f32) -> f32 {
        let v = x.clamp(0., 1.) * N as f32;
        let i = (v as usize).min(N - 1);
        self.0[i] + (v - i as f32) * (self.0[i + 1] - self.0[i])
    }
}

struct Tables {
    pq: Table,
    hlg: Table,
    ootf: Table,
    knee: Table,
    linear: Table,
    gamma: Table,
}

impl Tables {
    fn get() -> &'static Self {
        static TABLES: OnceLock<Tables> = OnceLock::new();
        TABLES.get_or_init(|| Self {
            pq: Table::new(|x| {
                let v = x.powf(1. / 78.84375);
                let e = (v - 0.8359375).max(0.) / (18.8515625 - 18.6875 * v);
                (10. * e.powf(16384. / 2610.)).min(1.)
            }),
            hlg: Table::new(|x| {
                if x <= 0.5 {
                    x * x / 3.
                } else {
                    (((x - 0.55991073) / 0.17883277).exp() + 0.28466892) / 12.
                }
            }),
            // Encoded on a square-root axis to resolve dark scene values.
            ootf: Table::new(|v| v.powf(2. * (1.2 - 1.))),
            gamma: Table::new(|v| v.powf(2. / 2.4)),
            linear: Table::new(|x| x.powf(2.4)),
            knee: Table::new(|y| {
                let rho = |n: f64| 1. + 32. * (n / 10000.).powf(1. / 2.4);
                let (hdr, sdr) = (rho(1000.), rho(100.));
                let p = ((hdr - 1.) * y).ln_1p() / hdr.ln();
                let c = if p <= 0.7399 {
                    1.077 * p
                } else if p < 0.9909 {
                    (-1.151 * p + 2.7811) * p - 0.6302
                } else {
                    0.5 * (p + 1.)
                };
                (sdr.powf(c) - 1.) / (sdr - 1.)
            }),
        })
    }

    #[inline]
    fn gamma(&self, x: f32) -> f32 {
        self.gamma.get(x.max(0.).sqrt())
    }

    #[inline]
    fn pixel(&self, transfer: Transfer, y: f32, cb: f32, cr: f32) -> [f32; 3] {
        let r = y + 1.4746 * cr;
        let b = y + 1.8814 * cb;
        let g = (y - 0.2627 * r - 0.0593 * b) / 0.678;
        let luma = |[r, g, b]: [f32; 3]| 0.2627 * r + 0.678 * g + 0.0593 * b;
        let rgb = match transfer {
            Transfer::Pq => [r, g, b].map(|v| self.pq.get(v)),
            Transfer::Hlg => {
                let scene = [r, g, b].map(|v| self.hlg.get(v));
                let gain = self.ootf.get(luma(scene).sqrt());
                scene.map(|v| gain * v)
            }
        };
        let hdr = rgb.map(|v| self.gamma(v));
        let y = luma(hdr);
        let sdr = self.knee.get(y);
        let scale = if y > 0. { sdr / (1.1 * y) } else { 0. };
        let red = scale * (hdr[0] - y);
        let adjusted = sdr - (red * (0.1 / 1.4746)).max(0.);
        let [r, g, b] = hdr.map(|v| self.linear.get(adjusted + (v - y) * scale));
        // Preserve the neutral axis when rounding matrix coefficients.
        let r709 = self.gamma(1.660491 * r - 0.587641 * g - 0.072850 * b);
        let g709 = self.gamma(-0.124550 * r + 1.1329 * g - 0.008350 * b);
        let b709 = self.gamma(-0.018151 * r - 0.100579 * g + 1.11873 * b);
        let l = 0.2126 * r709 + 0.7152 * g709 + 0.0722 * b709;
        [l, (b709 - l) / 1.8556, (r709 - l) / 1.5748]
    }
}

impl Transfer {
    // The caller has validated the plane sizes and even dimensions.
    pub(crate) fn apply(self, pic: Picture, cancel: &impl Fn() -> bool) -> Result<Picture> {
        ensure!(matches!(pic.depth, 10 | 12), "expected high bit depth HDR");
        let (w, h) = (pic.width as usize, pic.height as usize);
        let scale = (1 << (pic.depth - 8)) as f32;
        let max_code = (1u16 << pic.depth) - 1;
        let sample = |plane: &[u8], i: usize| -> Result<f32> {
            let code = u16::from_le_bytes([plane[2 * i], plane[2 * i + 1]]);
            ensure!(code <= max_code, "invalid HDR sample");
            Ok(f32::from(code) / scale)
        };
        let [y, u, v] = &pic.planes;
        let mut luma = vec![0; w * h];
        let mut cb = Vec::with_capacity(w * h / 4);
        let mut cr = Vec::with_capacity(w * h / 4);
        let tables = Tables::get();
        for row in (0..h).step_by(2) {
            if row % 32 == 0 {
                ensure!(!cancel(), "transcode cancelled");
            }
            for x in (0..w).step_by(2) {
                let idx = cb.len();
                let u = (sample(u, idx)? - 128.) / 224.;
                let v = (sample(v, idx)? - 128.) / 224.;
                let p = row * w + x;
                let (mut sum_u, mut sum_v) = (0., 0.);
                for i in [p, p + 1, p + w, p + w + 1] {
                    let [level, blue, red] = tables.pixel(self, (sample(y, i)? - 16.) / 219., u, v);
                    luma[i] = (16. + 219. * level).round().clamp(16., 235.) as u8;
                    sum_u += blue;
                    sum_v += red;
                }
                let chroma = |sum: f32| (128. + 56. * sum).round().clamp(16., 240.) as u8;
                cb.push(chroma(sum_u));
                cr.push(chroma(sum_v));
            }
        }
        Ok(Picture {
            planes: [luma, cb, cr],
            depth: 8,
            ..pic
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        input::Input,
        transcode::{convert, AvcStream, Options},
    };
    use std::{fs::File, io::Write};

    #[test]
    fn native_hdr_levels_and_chroma() -> Result<()> {
        // Independent double-precision reference vectors for neutral steps,
        // a green swatch and a red swatch. Chroma uses one value per 2x2.
        for (curve, steps, expected, red, green) in [
            (
                Transfer::Pq,
                [64, 153, 196, 327, 509, 573, 636, 723],
                [16, 30, 38, 68, 134, 167, 199, 235],
                [125, 68, 191],
                [74, 143, 91],
            ),
            (
                Transfer::Hlg,
                [64, 152, 283, 415, 502, 721, 830, 940],
                [16, 38, 67, 93, 109, 166, 203, 235],
                [107, 103, 149],
                [87, 141, 82],
            ),
        ] {
            for depth in [10, 12] {
                let plane = |samples: &[u16]| {
                    samples
                        .iter()
                        .flat_map(|v| (v << (depth - 10)).to_le_bytes())
                        .collect::<Vec<_>>()
                };
                let pic = || Picture {
                    width: 8,
                    height: 4,
                    depth,
                    planes: [
                        plane(&[steps, steps, [steps[4]; 8], [steps[4]; 8]].concat()),
                        plane(&[512, 512, 512, 512, 390, 390, 390, 390]),
                        plane(&[512, 512, 512, 512, 580, 580, 580, 580]),
                    ],
                };
                let out = curve.apply(pic(), &|| false)?;
                out.validate()?;
                assert_eq!(&out.planes[0][..8], &expected);
                assert_eq!(&out.planes[1][..4], &[128; 4]);
                assert_eq!(&out.planes[2][..4], &[128; 4]);
                assert_eq!([out.planes[0][16], out.planes[1][4], out.planes[2][4]], red);
                let mut g = pic();
                g.planes = [plane(&[steps[3]; 32]), plane(&[562; 8]), plane(&[400; 8])];
                let out = curve.apply(g, &|| false)?;
                assert_eq!(out.planes.map(|p| p[0]), green);
                assert!(curve.apply(pic(), &|| true).is_err());
                let mut invalid = pic();
                invalid.planes[0][1] = 255;
                assert!(curve.apply(invalid, &|| false).is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn native_hdr_conversion_and_playback() -> Result<()> {
        // Three HEVC Main 10 frames, a gray ramp and color bars over silent AAC.
        // The Matroska video starts 21 ms after the first audio packet.
        // Its first displayed picture fills that lead-in without moving the others.
        for (sample, format, lead_in) in [
            (
                &include_bytes!("../../tests/fixtures/hdr-pq.mp4")[..],
                "mkv",
                0,
            ),
            (
                &include_bytes!("../../tests/fixtures/hdr-hlg.mkv")[..],
                "mp4",
                21 * 90,
            ),
        ] {
            let input = || -> Result<File> {
                let mut f = tempfile::tempfile()?;
                f.write_all(sample)?;
                Ok(f)
            };
            let mut opts = Options::new("h264", format)?;
            let mut dest = tempfile::tempfile()?;
            assert!(convert(input()?, &mut dest, &opts, || false).is_err());
            assert_eq!(dest.metadata()?.len(), 0);
            let mut stream = AvcStream::open(input()?, 0., 0, None)?;
            let entry = stream.visual_entry()?;
            assert!(entry.ends_with(b"colrnclx\0\x01\0\x01\0\x01\0"));
            assert_eq!(
                u32::from_be_bytes(entry[..4].try_into()?) as usize,
                entry.len()
            );
            assert_eq!(stream.schedule().count(), 3);
            let mut ticks = 0;
            while let Some(v) = stream.next_packet()? {
                assert_eq!(v.dts, ticks);
                assert_eq!(v.duration, 22_500 + if ticks == 0 { lead_in } else { 0 });
                ticks += u64::from(v.duration);
            }
            assert_eq!(ticks, 67_500 + u64::from(lead_in));
            opts.tone_map = true;
            assert_eq!(convert(input()?, &mut dest, &opts, || false)?, 3);
            let output = Input::open(dest.try_clone()?)?;
            assert_eq!(output.tracks().len(), 2);
            let video = &output.tracks()[0];
            assert_eq!(video.colour(), Some(SDR));
            assert_eq!(video.sample_count, 3);
            if format == "mkv" {
                let report = crate::verify::verify(dest.try_clone()?, || false)?;
                assert_eq!(report["duration_us"], 750_000);
                let last = output.packets(output.tracks()[1].id)?.last().unwrap()?;
                assert_eq!(last.discard_padding, Some(18_000_000));
            }
            assert!(convert(dest, &mut tempfile::tempfile()?, &opts, || false).is_err());
            let mut copy = Options::new("copy", format)?;
            copy.tone_map = true;
            assert!(convert(input()?, &mut tempfile::tempfile()?, &copy, || false).is_err());
        }
        Ok(())
    }

    #[test]
    fn dolby_vision_profile_8_1_and_missing_colour_range_tonemap_to_sdr() -> Result<()> {
        use containr::FourCc;

        let mut f = tempfile::tempfile()?;
        f.write_all(include_bytes!("../../tests/fixtures/hdr-pq.mp4"))?;
        let input = Input::open(f)?;
        let base_track = input.tracks()[0].clone();

        // 1. Missing container ColourRange (`full_range: None`) defaults to Limited/TV (`16..235`).
        let mut missing_range = base_track.clone();
        if let Some(ref mut v) = missing_range.sample_entries[0].video {
            if let Some(ref mut col) = v.colour {
                col.full_range = None;
            }
        }
        assert!(matches!(
            select(&missing_range, Mode::Playback)?,
            Some(Transfer::Pq)
        ));
        // Explicit full-range (`Some(true)`) is still rejected.
        let mut full_range = base_track.clone();
        if let Some(ref mut v) = full_range.sample_entries[0].video {
            if let Some(ref mut col) = v.colour {
                col.full_range = Some(true);
            }
        }
        assert!(select(&full_range, Mode::Playback).is_err());

        // Helper to build a 24-byte `DOVIDecoderConfigurationRecord` (`dvvC` payload).
        let make_dvvc = |profile: u8, el_present: bool, bl_present: bool, compat_id: u8| {
            let mut rec = [0u8; 24];
            rec[0] = 1; // dv_version_major = 1
            rec[1] = 0; // dv_version_minor = 0
            rec[2] = (profile & 0x7f) << 1; // dv_profile (7 bits) + top bit of dv_level
            rec[3] = (1 << 2) | (u8::from(el_present) << 1) | u8::from(bl_present); // rpu=1, el, bl
            rec[4] = (compat_id & 0x0f) << 4;
            let mut atom = Vec::with_capacity(32);
            atom.extend_from_slice(&32u32.to_be_bytes());
            atom.extend_from_slice(b"dvvC");
            atom.extend_from_slice(&rec);
            atom
        };

        // 2. Dolby Vision Profile 8.1 (`dvh1` + `dvvC` profile=8, el=0, bl=1, compat=1) succeeds!
        let mut dv81_mp4 = missing_range.clone();
        dv81_mp4.sample_entries[0].fourcc = FourCc(*b"dvh1");
        dv81_mp4.sample_entries[0]
            .raw
            .extend_from_slice(&make_dvvc(8, false, true, 1));
        let dv81_len = dv81_mp4.sample_entries[0].raw.len() as u32;
        dv81_mp4.sample_entries[0].raw[..4].copy_from_slice(&dv81_len.to_be_bytes());
        assert!(matches!(
            select(&dv81_mp4, Mode::Playback)?,
            Some(Transfer::Pq)
        ));
        assert!(matches!(
            select(&dv81_mp4, Mode::ToSdr)?,
            Some(Transfer::Pq)
        ));

        // 3. Dolby Vision Profile 5 (`compat=0`) and Profile 7 dual-layer (`el=1`) remain rejected!
        for bad_atom in [
            make_dvvc(5, false, true, 0),
            make_dvvc(7, true, true, 1),
            make_dvvc(8, true, true, 1),
        ] {
            let mut bad_track = missing_range.clone();
            bad_track.sample_entries[0].fourcc = FourCc(*b"dvh1");
            bad_track.sample_entries[0].raw.extend_from_slice(&bad_atom);
            let sz = bad_track.sample_entries[0].raw.len() as u32;
            bad_track.sample_entries[0].raw[..4].copy_from_slice(&sz.to_be_bytes());
            assert!(select(&bad_track, Mode::Playback).is_err());
        }

        // 4. Matroska `BlockAdditionMapping` (`0x41e4`) with DV Profile 8.1 `dvvC` succeeds!
        let mut f_mkv = tempfile::tempfile()?;
        f_mkv.write_all(include_bytes!("../../tests/fixtures/hdr-hlg.mkv"))?;
        let mkv_input = Input::open(f_mkv)?;
        let mut dv81_mkv = mkv_input.tracks()[0].clone();
        if let Some(ref mut m) = dv81_mkv.matroska {
            if let Some(ref mut v) = m.video {
                if let Some(ref mut col) = v.colour {
                    col.transfer = Some(16); // PQ
                    col.full_range = None; // missing ColourRange
                }
            }
            let dvvc_payload = &make_dvvc(8, false, true, 1)[8..];
            let mut mapping = Vec::new();
            // 0x41ed (BlockAddIDType) + size 4 + "dvvC"
            mapping.extend_from_slice(&[0x41, 0xed, 0x84]);
            mapping.extend_from_slice(b"dvvC");
            // 0x41ee (BlockAddIDExtraData) + size 24 + DOVIDecoderConfigurationRecord
            mapping.extend_from_slice(&[0x41, 0xee, 0x80 | 24]);
            mapping.extend_from_slice(dvvc_payload);
            m.extra.push(containr::matroska::RawElement {
                id: 0x41e4,
                body: mapping,
            });
        }
        assert!(matches!(
            select(&dv81_mkv, Mode::Playback)?,
            Some(Transfer::Pq)
        ));
        Ok(())
    }
}
