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
pub(super) enum Mode {
    // Refuse to alter the appearance of an existing offline recipe.
    Preserve,
    // Preserve SDR and map supported HDR in transient AVC streams.
    Playback,
    // Require a known HDR transfer on explicit file conversion requests.
    ToSdr,
}

#[derive(Clone, Copy)]
pub(super) enum Transfer {
    Pq,
    Hlg,
}

pub(super) fn select(track: &Track, mode: Mode) -> Result<Option<Transfer>> {
    let c = track.colour().unwrap_or_default();
    if c.primaries != Some(9)
        && !matches!(c.transfer, Some(16 | 18))
        && !matches!(c.matrix, Some(9 | 10 | 14))
    {
        ensure!(mode != Mode::ToSdr, "tone mapping requires tagged HDR");
        return Ok(None);
    }
    ensure!(mode != Mode::Preserve, "HDR requires tone mapping");
    ensure!(
        c.primaries == Some(9) && c.matrix == Some(9) && c.full_range == Some(false),
        "expected limited-range BT.2020 non-constant luminance"
    );
    // Do not republish auxiliary video layers under an SDR description.
    ensure!(
        !track
            .matroska
            .as_ref()
            .is_some_and(|m| m.extra.iter().any(|e| {
                // A zero MaxBlockAdditionID explicitly declares no additions.
                e.id == 0x41e4
                    || (e.id == 0x55ee && (e.body.len() > 8 || e.body.iter().any(|&v| v != 0)))
            }))
            && !track
                .codec()
                .is_some_and(|f| matches!(&f.0, b"dvhe" | b"dvh1" | b"dva1" | b"dvav")),
        "unsupported auxiliary video layers"
    );
    match c.transfer {
        Some(16) => Ok(Some(Transfer::Pq)),
        Some(18) => Ok(Some(Transfer::Hlg)),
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
    pub(super) fn apply(self, pic: Picture, cancel: &impl Fn() -> bool) -> Result<Picture> {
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
}
