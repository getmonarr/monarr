//! Strict display-order decoders for local MP4 and Matroska video tracks.
//! One input sample must account for exactly one displayed picture. A codec
//! refusal, missing picture or dimension change prevents a native success.
mod avc;
mod core;
mod opt;

use anyhow::{anyhow, bail, ensure, Context, Result};
use containr::{CodecConfig, Track};
use rust_h264::{
    decoder::{Decoder as AvcDirectDecoder, OrderedDecoder},
    nal::{parse_avcc_config, parse_sps_info, NalUnit, NalUnitType},
    threading::ThreadedDecoder as AvcThreadedDecoder,
};

use crate::input::Input;

const MAX_PIXELS: usize = 4096 * 2304;

#[derive(Clone)]
pub(crate) struct Picture {
    pub width: u32,
    pub height: u32,
    pub planes: [Vec<u8>; 3],
    pub depth: u32,
}

impl Picture {
    pub(crate) fn validate(&self) -> Result<()> {
        let w = self.width as usize;
        let h = self.height as usize;
        ensure!(
            w > 0
                && h > 0
                && w <= 4096
                && h <= 4096
                && w * h <= MAX_PIXELS
                && matches!(self.depth, 8 | 10 | 12),
            "unsupported picture geometry"
        );
        for (i, plane) in self.planes.iter().enumerate() {
            let n = if i == 0 {
                w * h
            } else {
                w.div_ceil(2) * h.div_ceil(2)
            };
            ensure!(
                plane.len() == n * if self.depth == 8 { 1 } else { 2 },
                "incomplete video plane"
            );
        }
        Ok(())
    }
}

pub(crate) enum AvcDecoder {
    FastNative(Box<avc::FastAvcDecoder>),
    Direct(Box<AvcDirectDecoder>),
    Ordered(Box<OrderedDecoder>),
    Threaded(Box<AvcThreadedDecoder>),
}

impl AvcDecoder {
    fn decode_nal(
        &mut self,
        nal: &NalUnit<'_>,
        emit: &mut impl FnMut(Picture) -> Result<()>,
    ) -> Result<()> {
        let mut emit_h264 = |f: rust_h264::decoder::Frame| {
            emit(Picture {
                width: f.width,
                height: f.height,
                depth: 8,
                planes: [f.y, f.u, f.v],
            })
        };
        match self {
            Self::FastNative(dec) => dec.decode_nal(nal, emit),
            Self::Direct(dec) => {
                if let Some(f) = dec
                    .decode_nal(nal)
                    .map_err(|e| anyhow!("AVC decode: {e:?}"))?
                {
                    emit_h264(f)?;
                }
                Ok(())
            }
            Self::Ordered(dec) => {
                for f in dec
                    .decode_nal(nal)
                    .map_err(|e| anyhow!("AVC decode: {e:?}"))?
                {
                    emit_h264(f)?;
                }
                Ok(())
            }
            Self::Threaded(dec) => {
                for f in dec
                    .decode_nal(nal)
                    .map_err(|e| anyhow!("AVC decode: {e:?}"))?
                {
                    emit_h264(f)?;
                }
                Ok(())
            }
        }
    }

    fn flush(&mut self, emit: &mut impl FnMut(Picture) -> Result<()>) -> Result<()> {
        let mut emit_h264 = |f: rust_h264::decoder::Frame| {
            emit(Picture {
                width: f.width,
                height: f.height,
                depth: 8,
                planes: [f.y, f.u, f.v],
            })
        };
        match self {
            Self::FastNative(dec) => dec.flush(emit),
            Self::Direct(dec) => {
                if let Some(f) = dec.flush() {
                    emit_h264(f)?;
                }
                Ok(())
            }
            Self::Ordered(dec) => {
                for f in dec.flush() {
                    emit_h264(f)?;
                }
                Ok(())
            }
            Self::Threaded(dec) => {
                for f in dec.flush() {
                    emit_h264(f)?;
                }
                Ok(())
            }
        }
    }
}

pub(crate) enum Video {
    Avc {
        decoder: AvcDecoder,
        length_size: usize,
        rbsp_scratch: Vec<u8>,
    },
    Hevc(Box<rust_h265::Decoder>, usize),
    Vp9(Box<rusty_vp9::Vp9Decoder>),
    Av1(Box<fabric_av1::Decoder>),
}

fn validate_avc_sps(nal: &NalUnit<'_>) -> Result<rust_h264::nal::SpsInfo> {
    let sps = parse_sps_info(nal).map_err(|_| anyhow!("bad AVC sequence"))?;
    ensure!(
        sps.progressive
            && sps.chroma_format == 1
            && sps.bit_depth_luma == 8
            && sps.bit_depth_chroma == 8
            && sps.coded_width <= 4096
            && sps.coded_height <= 4096
            && u64::from(sps.coded_width) * u64::from(sps.coded_height) <= MAX_PIXELS as u64
            && sps.reference_frames <= 16,
        "unsupported AVC sequence"
    );
    Ok(sps)
}

impl Video {
    pub(crate) fn open(t: &Track) -> Result<Self> {
        Self::open_with_threads(t, opt::thread_budget())
    }

    fn open_with_threads(t: &Track, threads: usize) -> Result<Self> {
        let threads = threads.clamp(1, 8);
        let private = t.matroska.as_ref().and_then(|m| m.codec_private.as_deref());
        match (
            t.codec_id(),
            t.codec_config(),
            t.codec().map(|f| f.0).as_ref(),
        ) {
            (Some("V_MPEG4/ISO/AVC"), _, _) | (_, Some(CodecConfig::Avc(_)), _) => {
                let data = match t.codec_config() {
                    Some(CodecConfig::Avc(v)) => v.as_slice(),
                    _ => private.context("missing AVC configuration")?,
                };
                let config = parse_avcc_config(data).map_err(|e| anyhow!("{e}"))?;
                ensure!(
                    !config.sps_nals.is_empty()
                        && config.sps_nals.len() <= 32
                        && !config.pps_nals.is_empty(),
                    "ambiguous AVC parameter sets"
                );
                let mut sps_opt = None;
                for sps_nal in &config.sps_nals {
                    let parsed = validate_avc_sps(sps_nal)?;
                    if sps_opt.is_none() {
                        sps_opt = Some(parsed);
                    }
                }
                let sps = sps_opt.context("missing AVC SPS")?;
                let no_reorder = (sps.profile == 66
                    && sps.max_reorder_frames.is_none_or(|r| r == 0))
                    || sps.max_reorder_frames == Some(0);
                // Prefer FastNative for 1..=3 threads (faster and ~2x lower CPU/RSS than
                // rust_h264's ThreadedDecoder at 2T); use ThreadedDecoder at >= 4 threads
                // or when FastNative falls back (e.g. CAVLC / custom scaling) with > 1 thread.
                let fast_opt = if threads < 4 || t.sample_count == 1 {
                    avc::FastAvcDecoder::try_open(&config.sps_nals, &config.pps_nals)
                        .ok()
                        .flatten()
                } else {
                    None
                };
                let decoder = if let Some(fast) = fast_opt {
                    AvcDecoder::FastNative(Box::new(fast))
                } else if threads > 1 && t.sample_count != 1 {
                    let depth = if no_reorder {
                        1
                    } else if let Some(reorder) = sps.max_reorder_frames {
                        reorder.clamp(1, 16) as usize
                    } else {
                        16
                    };
                    let mut dec = AvcDecoder::Threaded(Box::new(
                        AvcThreadedDecoder::with_max_depth(threads, depth),
                    ));
                    for n in config.sps_nals.iter().chain(&config.pps_nals) {
                        dec.decode_nal(n, &mut |_| Ok(()))
                            .map_err(|_| anyhow!("invalid AVC parameter set"))?;
                    }
                    dec
                } else {
                    let mut dec = if no_reorder {
                        AvcDecoder::Direct(Box::new(AvcDirectDecoder::new()))
                    } else if let Some(reorder) = sps.max_reorder_frames {
                        AvcDecoder::Ordered(Box::new(OrderedDecoder::with_max_depth(
                            reorder.clamp(1, 16) as usize,
                        )))
                    } else {
                        AvcDecoder::Ordered(Box::new(OrderedDecoder::new()))
                    };
                    for n in config.sps_nals.iter().chain(&config.pps_nals) {
                        dec.decode_nal(n, &mut |_| Ok(()))
                            .map_err(|_| anyhow!("invalid AVC parameter set"))?;
                    }
                    dec
                };
                Ok(Self::Avc {
                    decoder,
                    length_size: config.length_size,
                    rbsp_scratch: Vec::new(),
                })
            }
            (Some("V_MPEGH/ISO/HEVC"), _, _)
            | (_, Some(CodecConfig::Hevc(_)), _)
            | (_, _, Some(b"hev1" | b"hvc1" | b"dvhe" | b"dvh1")) => {
                let data = match t.codec_config() {
                    Some(CodecConfig::Hevc(v)) => v.as_slice(),
                    _ => private.context("missing HEVC configuration")?,
                };
                ensure!(
                    data.len() >= 23 && data[0] == 1,
                    "invalid HEVC configuration"
                );
                let mut dec = rust_h265::Decoder::with_limits(rust_h265::DecodeLimits {
                    max_picture_pixels: MAX_PIXELS as u64,
                    max_picture_memory_bytes: 512 * 1024 * 1024,
                })
                .with_display_order();
                if threads > 1 {
                    dec = dec.with_threads(threads);
                }
                let mut dec = Box::new(dec);
                let mut rest = &data[23..];
                for _ in 0..data[22] {
                    let head = rest.get(..3).context("truncated HEVC array")?;
                    let kind = head[0] & 63;
                    ensure!(
                        (32..=40).contains(&kind) || kind == 62,
                        "unexpected HEVC header NAL"
                    );
                    let count = u16::from_be_bytes([head[1], head[2]]);
                    rest = &rest[3..];
                    ensure!(count <= 256, "too many HEVC headers");
                    for _ in 0..count {
                        let size = u16::from_be_bytes(
                            rest.get(..2)
                                .context("missing HEVC header length")?
                                .try_into()?,
                        ) as usize;
                        let bytes = rest.get(2..2 + size).context("truncated HEVC header")?;
                        ensure!(
                            !bytes.is_empty() && (bytes[0] >> 1 & 63) == kind,
                            "inconsistent HEVC header NAL type"
                        );
                        if matches!(kind, 35..=38 | 62) {
                            rest = &rest[2 + size..];
                            continue;
                        }
                        let nal = rust_h265::parse_nal(bytes).context("invalid HEVC header")?;
                        if (32..=34).contains(&kind) {
                            ensure!(nal.nuh_layer_id == 0, "inconsistent HEVC layer");
                        } else if nal.nuh_layer_id != 0 {
                            rest = &rest[2 + size..];
                            continue;
                        }
                        dec.decode_nal(&nal)
                            .map_err(|e| anyhow!("HEVC header: {e:?}"))?;
                        rest = &rest[2 + size..];
                    }
                }
                ensure!(rest.is_empty(), "trailing HEVC configuration data");
                Ok(Self::Hevc(dec, usize::from(data[21] & 3) + 1))
            }
            (Some("V_VP9"), _, _) | (_, _, Some(b"vp09")) => {
                Ok(Self::Vp9(Box::new(rusty_vp9::Vp9Decoder::new())))
            }
            (Some("V_AV1"), _, _) | (_, Some(CodecConfig::Av1(_)), _) => {
                let extra = match t.codec_config() {
                    Some(CodecConfig::Av1(v)) => Some(v.as_slice()),
                    _ => private,
                };
                let decoder = match extra {
                    Some(v) => fabric_av1::Decoder::from_av1c(v)?,
                    None => fabric_av1::Decoder::new(),
                };
                Ok(Self::Av1(Box::new(decoder)))
            }
            _ => bail!("unsupported video codec"),
        }
    }

    pub(crate) fn push(
        &mut self,
        packet: Option<&[u8]>,
        emit: &mut impl FnMut(Picture) -> Result<()>,
    ) -> Result<()> {
        match self {
            Self::Avc {
                decoder,
                length_size,
                rbsp_scratch,
            } => {
                if let Some(bytes) = packet {
                    opt::iter_length_prefixed_nals(bytes, *length_size, |raw| {
                        let header = raw[0];
                        if header & 0x80 != 0 {
                            return Ok(());
                        }
                        let nal_ref_idc = (header >> 5) & 0x03;
                        let nal_unit_type = NalUnitType::from(header & 0x1F);
                        if !matches!(
                            nal_unit_type,
                            NalUnitType::Sps
                                | NalUnitType::Pps
                                | NalUnitType::Slice
                                | NalUnitType::SliceIdr
                        ) {
                            return Ok(());
                        }
                        let rbsp = opt::strip_epb_into(&raw[1..], rbsp_scratch);
                        let nal = NalUnit {
                            nal_ref_idc,
                            nal_unit_type,
                            rbsp,
                        };
                        if nal_unit_type == NalUnitType::Sps {
                            validate_avc_sps(&nal)?;
                        }
                        decoder.decode_nal(&nal, emit)
                    })?;
                } else {
                    decoder.flush(emit)?;
                }
            }
            Self::Hevc(dec, prefix) => {
                let mut output = |f: rust_h265::Frame| {
                    ensure!(f.chroma_format_idc == 1, "expected HEVC 4:2:0");
                    let plane = |p| match p {
                        rust_h265::PixelData::U8(bytes) => bytes,
                        rust_h265::PixelData::U16(samples) => opt::pack_u16_le(&samples),
                    };
                    emit(Picture {
                        width: f.width,
                        height: f.height,
                        depth: u32::from(f.bit_depth),
                        planes: [plane(f.y), plane(f.u), plane(f.v)],
                    })
                };
                if let Some(bytes) = packet {
                    opt::iter_length_prefixed_nals(bytes, *prefix, |raw| {
                        let nal_type = (raw[0] >> 1) & 63;
                        // Skip non-VCL delimiter/filler and Dolby Vision RPU (`UNSPEC62`) NALs.
                        if matches!(nal_type, 35..=38 | 62) {
                            return Ok(());
                        }
                        let nal = rust_h265::parse_nal(raw).context("bad HEVC sample")?;
                        if matches!(nal_type, 39 | 40) && nal.nuh_layer_id != 0 {
                            return Ok(());
                        }
                        ensure!(nal.nuh_layer_id == 0, "unsupported HEVC layer");
                        dec.decode_nal(&nal)
                            .map_err(|e| anyhow!("HEVC decode: {e:?}"))?;
                        while let Some(f) = dec.next_output() {
                            output(f)?;
                        }
                        Ok(())
                    })?;
                } else {
                    while let Some(f) = dec.flush() {
                        output(f)?;
                    }
                    if let Some(e) = dec.next_error() {
                        return Err(anyhow!("HEVC decode: {e:?}"));
                    }
                }
            }
            Self::Vp9(dec) => {
                if let Some(bytes) = packet {
                    dec.push(bytes, None)?;
                } else {
                    dec.flush();
                }
                loop {
                    let frame = match dec.next_frame() {
                        Ok(f) => f,
                        Err(rusty_vp9::Error::Again | rusty_vp9::Error::Eof) => break,
                        Err(e) => return Err(e.into()),
                    };
                    ensure!(
                        frame.subsampling_x == 1
                            && frame.subsampling_y == 1
                            && frame.planes.len() == 3
                            && frame.strides.len() == 3,
                        "expected VP9 4:2:0"
                    );
                    let mut planes = frame.planes.into_iter();
                    let mut plane = |i: usize| -> Result<Vec<u8>> {
                        let data = planes.next().context("missing VP9 plane")?;
                        let width = if i == 0 {
                            frame.width
                        } else {
                            frame.width.div_ceil(2)
                        } as usize;
                        let height = if i == 0 {
                            frame.height
                        } else {
                            frame.height.div_ceil(2)
                        } as usize;
                        let bytes = width * if frame.bit_depth > 8 { 2 } else { 1 };
                        let stride = frame.strides[i];
                        ensure!(stride >= bytes && stride > 0, "invalid VP9 stride");
                        if bytes == stride {
                            return Ok(data);
                        }
                        Ok(opt::strip_stride(&data, stride, bytes, height))
                    };
                    emit(Picture {
                        width: frame.width,
                        height: frame.height,
                        depth: frame.bit_depth,
                        planes: [plane(0)?, plane(1)?, plane(2)?],
                    })?;
                }
            }
            Self::Av1(dec) => {
                let Some(bytes) = packet else { return Ok(()) };
                for frame in dec.decode(bytes)? {
                    ensure!(
                        frame.subsampling_x
                            && frame.subsampling_y
                            && !frame.monochrome
                            && frame.y_stride == frame.width
                            && frame.uv_stride == frame.chroma_width(),
                        "expected planar AV1 4:2:0"
                    );
                    let plane = |samples| match samples {
                        fabric_av1::Samples::Eight(v) => v,
                        fabric_av1::Samples::High(v) => opt::pack_u16_le(&v),
                    };
                    emit(Picture {
                        width: u32::try_from(frame.width)?,
                        height: u32::try_from(frame.height)?,
                        depth: u32::from(frame.bit_depth),
                        planes: [plane(frame.y), plane(frame.u), plane(frame.v)],
                    })?;
                }
            }
        }
        Ok(())
    }
}

/// Decode every sample and drain the reorder queue. This is also the
/// verification pass for outputs, so never accept a partial decode.
pub(crate) fn decode(
    source: &mut Input,
    track: &Track,
    cancel: &impl Fn() -> bool,
    mut emit: impl FnMut(Picture) -> Result<()>,
) -> Result<u64> {
    let mut decoder = Video::open(track)?;
    let mut geometry = None;
    let mut count = 0u64;
    let mut output = |pic: Picture| {
        pic.validate()?;
        let shape = (pic.width, pic.height, pic.depth);
        ensure!(
            *geometry.get_or_insert(shape) == shape,
            "video geometry changed"
        );
        count += 1;
        ensure!(count <= track.sample_count, "extra decoded pictures");
        emit(pic)
    };
    for packet in source.packets(track.id)? {
        ensure!(!cancel(), "video decode cancelled");
        let packet = packet?;
        ensure!(
            packet.size > 0 && packet.size <= 16 * 1024 * 1024,
            "invalid video sample size"
        );
        decoder
            .push(Some(&source.read(&packet)?), &mut output)
            .with_context(|| format!("video track {}, sample {}", track.id, packet.index))?;
    }
    decoder.push(None, &mut output)?;
    ensure!(
        count > 0 && count == track.sample_count,
        "decoded {count} of {} video pictures",
        track.sample_count
    );
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use containr::TrackKind;
    use std::{borrow::Cow, fs::File, path::Path};

    fn gray_silence_path() -> &'static Path {
        Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/gray-silence.mp4"
        ))
    }

    fn plane_fingerprint(planes: &[Vec<u8>; 3]) -> [u64; 3] {
        // FNV-1a 64-bit hash per plane for concise diagnostics on mismatch.
        planes.each_ref().map(|p| {
            let mut h = 0xcbf2_9ce4_8422_2325u64;
            for &b in p {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
            h
        })
    }

    fn decode_reference_ordered(avcc: &[u8], packets: &[Vec<u8>]) -> Vec<(u32, u32, [Vec<u8>; 3])> {
        let cfg = parse_avcc_config(avcc).expect("valid avcC");
        let mut dec = OrderedDecoder::new();
        for nal in cfg.sps_nals.iter().chain(&cfg.pps_nals) {
            dec.decode_nal(nal).expect("valid parameter set");
        }
        let mut frames = Vec::new();
        for pkt in packets {
            for nal in rust_h264::nal::parse_avcc(pkt, cfg.length_size) {
                for f in dec.decode_nal(&nal).expect("reference decode_nal") {
                    frames.push((f.width, f.height, [f.y, f.u, f.v]));
                }
            }
        }
        for f in dec.flush() {
            frames.push((f.width, f.height, [f.y, f.u, f.v]));
        }
        frames
    }

    #[test]
    fn epb_removal_matches_h264_spec_and_borrows_when_clean() {
        let mut scratch = Vec::new();

        // Clean payload must borrow directly without allocating/copying.
        let clean = [0x01, 0x00, 0x03, 0x00, 0x00, 0x01, 0xFF];
        let out = opt::strip_epb_into(&clean, &mut scratch);
        assert!(matches!(out, Cow::Borrowed(_)));
        assert_eq!(out.as_ptr(), clean.as_ptr());
        assert_eq!(&*out, &clean);

        // Edge cases right after an EPB: consecutive 0x03 and 00 03 must be preserved.
        let cases: &[(&[u8], &[u8])] = &[
            (&[0, 0, 3], &[0, 0]),
            (&[0, 0, 3, 3], &[0, 0, 3]),
            (&[0, 0, 3, 0, 3], &[0, 0, 0, 3]),
            (&[0, 0, 3, 0, 0, 3, 1], &[0, 0, 0, 0, 1]),
            (&[0, 0, 0, 3, 0, 0, 3], &[0, 0, 0, 0, 0]),
            (
                &[1, 2, 0, 0, 3, 4, 5, 0, 0, 3, 0, 1],
                &[1, 2, 0, 0, 4, 5, 0, 0, 0, 1],
            ),
        ];
        for &(input, expected) in cases {
            let rbsp = opt::strip_epb_into(input, &mut scratch);
            assert_eq!(&*rbsp, expected, "input={input:02x?}");
        }

        // Exhaustively compare against rust_h264::nal::parse_avcc for all 6-byte
        // payloads over {0, 1, 2, 3} (4^6 = 4096 cases).
        let mut avcc_pkt = [0u8; 4 + 1 + 6];
        avcc_pkt[3] = 7; // length = 1 header byte + 6 payload bytes
        avcc_pkt[4] = 0x65; // IDR NAL header (forbidden_zero_bit=0)
        for mask in 0u32..4096 {
            for j in 0..6 {
                avcc_pkt[5 + j] = ((mask >> (j * 2)) & 3) as u8;
            }
            let expected = &rust_h264::nal::parse_avcc(&avcc_pkt, 4)[0].rbsp;
            let actual = opt::strip_epb_into(&avcc_pkt[5..], &mut scratch);
            assert_eq!(&*actual, &**expected, "payload={:02x?}", &avcc_pkt[5..]);
        }
    }

    #[test]
    fn opt_helpers_handle_strides_u16_and_nal_bounds() {
        // Padded rows
        let strided = [1, 2, 99, 3, 4, 99, 5, 6, 99];
        assert_eq!(opt::strip_stride(&strided, 3, 2, 3), vec![1, 2, 3, 4, 5, 6]);
        // Unpadded final row
        let unpadded_last = [1, 2, 99, 3, 4, 99, 5, 6];
        assert_eq!(
            opt::strip_stride(&unpadded_last, 3, 2, 3),
            vec![1, 2, 3, 4, 5, 6]
        );

        // u16 little-endian packing
        assert_eq!(
            opt::pack_u16_le(&[0x0000, 0x0102, 0x03FF]),
            vec![0x00, 0x00, 0x02, 0x01, 0xFF, 0x03]
        );

        // iter_length_prefixed_nals rejects invalid prefix, empty, zero-len, truncated
        assert!(opt::iter_length_prefixed_nals(&[1], 0, |_| Ok(())).is_err());
        assert!(opt::iter_length_prefixed_nals(&[1], 5, |_| Ok(())).is_err());
        assert!(opt::iter_length_prefixed_nals(&[], 4, |_| Ok(())).is_err());
        assert!(opt::iter_length_prefixed_nals(&[0, 0, 0, 0], 4, |_| Ok(())).is_err());
        assert!(opt::iter_length_prefixed_nals(&[0, 0, 0, 5, 1, 2], 4, |_| Ok(())).is_err());
    }

    fn assert_avc_file_matches_ordered_decoder(path: &Path) {
        let mut input = Input::open(File::open(path).unwrap()).unwrap();
        let track = input
            .tracks()
            .iter()
            .find(|t| t.kind == TrackKind::Video)
            .cloned()
            .expect("video track");
        let avcc = match track.codec_config() {
            Some(CodecConfig::Avc(v)) => v.clone(),
            other => panic!("expected AVC config, got {other:?}"),
        };

        let mut packets = Vec::new();
        for p in input.packets(track.id).unwrap() {
            packets.push(input.read(&p.unwrap()).unwrap());
        }
        let expected = decode_reference_ordered(&avcc, &packets);
        assert_eq!(expected.len() as u64, track.sample_count);

        let mut actual = Vec::new();
        let count = decode(&mut input, &track, &|| false, |pic| {
            actual.push((pic.width, pic.height, pic.planes));
            Ok(())
        })
        .unwrap();
        assert_eq!(count as usize, expected.len());
        assert_eq!(actual.len(), expected.len());
        for (i, ((aw, ah, ap), (ew, eh, ep))) in actual.iter().zip(&expected).enumerate() {
            assert_eq!((*aw, *ah), (*ew, *eh), "frame {i} dimensions differ");
            assert_eq!(
                plane_fingerprint(ap),
                plane_fingerprint(ep),
                "frame {i} pixel hash differs"
            );
            assert_eq!(ap, ep, "frame {i} pixels differ");
        }
    }

    #[test]
    fn avc_video_matches_ordered_decoder_on_gray_silence() {
        assert_avc_file_matches_ordered_decoder(gray_silence_path());
        if let Ok(extra) = std::env::var("MONARR_VERIFY_AVC_MP4") {
            let p = Path::new(&extra);
            let cfg_input = Input::open(File::open(p).unwrap()).unwrap();
            let track = cfg_input
                .tracks()
                .iter()
                .find(|t| t.kind == TrackKind::Video)
                .expect("video track");
            if let Some(CodecConfig::Avc(v)) = track.codec_config() {
                let cfg = parse_avcc_config(v).unwrap();
                let sps = parse_sps_info(&cfg.sps_nals[0]).unwrap();
                eprintln!(
                    "verified {}: {}x{}, profile={}, ref_frames={}, max_reorder_frames={:?}, samples={}",
                    extra,
                    sps.width,
                    sps.height,
                    sps.profile,
                    sps.reference_frames,
                    sps.max_reorder_frames,
                    track.sample_count
                );
            }
            assert_avc_file_matches_ordered_decoder(p);
        }
    }

    #[test]
    fn avc_video_matches_ordered_decoder_on_bframe_stream() {
        use oxideav_core::{
            CodecId, CodecParameters, Frame, PixelFormat, Rational, VideoFrame, VideoPlane,
        };

        let (w, h) = (64usize, 64usize);
        let mut params = CodecParameters::video(CodecId::new("h264"));
        params.width = Some(w as u32);
        params.height = Some(h as u32);
        params.pixel_format = Some(PixelFormat::Yuv420P);
        params.frame_rate = Some(Rational::new(24, 1));
        params.options.insert("format", "avcc");
        params.options.insert("cabac", "true");
        params.options.insert("bframes", "3");
        params.options.insert("gop", "12");
        params.options.insert("qp", "26");

        let mut enc =
            oxideav_h264::h264_encoder::make_encoder(&params).expect("oxideav h264 encoder");
        let avcc = enc.output_params().extradata.clone();
        assert!(!avcc.is_empty(), "expected AVCC extradata");

        let total_frames = 20usize;
        let mut packets = Vec::new();
        for n in 0..total_frames {
            // Distinct moving pattern per frame so any display-order swap is immediately caught.
            let mut y = vec![0u8; w * h];
            for row in 0..h {
                for col in 0..w {
                    y[row * w + col] = ((row * 3 + col * 2 + n * 17) & 0xFF) as u8;
                }
            }
            let u = vec![(80 + (n * 5) % 100) as u8; (w / 2) * (h / 2)];
            let v = vec![(170 - (n * 4) % 90) as u8; (w / 2) * (h / 2)];
            let frame = Frame::Video(VideoFrame {
                pts: Some(n as i64),
                planes: vec![
                    VideoPlane { data: y, stride: w },
                    VideoPlane {
                        data: u,
                        stride: w / 2,
                    },
                    VideoPlane {
                        data: v,
                        stride: w / 2,
                    },
                ],
            });
            enc.send_frame(&frame).unwrap();
            loop {
                match enc.receive_packet() {
                    Ok(p) => packets.push(p.data),
                    Err(oxideav_core::Error::NeedMore) => break,
                    Err(e) => panic!("encode error: {e}"),
                }
            }
        }
        enc.flush().unwrap();
        loop {
            match enc.receive_packet() {
                Ok(p) => packets.push(p.data),
                Err(oxideav_core::Error::NeedMore | oxideav_core::Error::Eof) => break,
                Err(e) => panic!("flush error: {e}"),
            }
        }
        assert_eq!(packets.len(), total_frames);

        // Clone a template MP4 track and inject our B-frame AVCC configuration.
        let input = Input::open(File::open(gray_silence_path()).unwrap()).unwrap();
        let mut track = input
            .tracks()
            .iter()
            .find(|t| t.kind == TrackKind::Video)
            .cloned()
            .unwrap();
        track.sample_entries[0].codec_config = Some(CodecConfig::Avc(avcc.clone()));
        track.sample_count = packets.len() as u64;

        let expected = decode_reference_ordered(&avcc, &packets);
        assert_eq!(expected.len(), total_frames);

        let mut video = Video::open(&track).expect("Video::open B-frame track");
        let mut actual = Vec::new();
        let mut push_pic = |pic: Picture| {
            pic.validate()?;
            actual.push((pic.width, pic.height, pic.planes));
            Ok(())
        };
        for pkt in &packets {
            video.push(Some(pkt), &mut push_pic).unwrap();
        }
        video.push(None, &mut push_pic).unwrap();

        assert_eq!(actual.len(), expected.len());
        for (i, ((aw, ah, ap), (ew, eh, ep))) in actual.iter().zip(&expected).enumerate() {
            assert_eq!((*aw, *ah), (*ew, *eh), "B-frame {i} dimensions differ");
            assert_eq!(
                plane_fingerprint(ap),
                plane_fingerprint(ep),
                "B-frame {i} display-order pixel hash differs"
            );
            assert_eq!(ap, ep, "B-frame {i} pixels differ");
        }

        // Verify 2T (FastNative) & 4T (ThreadedDecoder) both match OrderedDecoder::new()
        // bit-for-bit in display order on the same B-frame stream.
        for threads in [2usize, 4usize] {
            let mut threaded = Video::open_with_threads(&track, threads).unwrap();
            if threads >= 4 {
                assert!(
                    matches!(
                        threaded,
                        Video::Avc {
                            decoder: AvcDecoder::Threaded(_),
                            ..
                        }
                    ),
                    "expected ThreadedDecoder for threads={threads}"
                );
            } else {
                assert!(
                    matches!(
                        threaded,
                        Video::Avc {
                            decoder: AvcDecoder::FastNative(_),
                            ..
                        }
                    ),
                    "expected FastNative for threads={threads}"
                );
            }
            let mut threaded_out = Vec::new();
            let mut collect = |pic: Picture| {
                pic.validate()?;
                threaded_out.push((pic.width, pic.height, pic.planes));
                Ok(())
            };
            for pkt in &packets {
                threaded.push(Some(pkt), &mut collect).unwrap();
            }
            threaded.push(None, &mut collect).unwrap();
            assert_eq!(threaded_out.len(), expected.len());
            for (i, ((aw, ah, ap), (ew, eh, ep))) in threaded_out.iter().zip(&expected).enumerate()
            {
                assert_eq!((*aw, *ah), (*ew, *eh), "threaded({threads}) frame {i} dims");
                assert_eq!(
                    plane_fingerprint(ap),
                    plane_fingerprint(ep),
                    "threaded({threads}) frame {i} hash"
                );
                assert_eq!(ap, ep, "threaded({threads}) frame {i} pixels");
            }
        }
    }

    #[test]
    fn avc_threaded_matches_ordered_decoder_on_files_and_rejects_inband_sps() {
        let verify_file = |path: &Path| {
            let mut input = Input::open(File::open(path).unwrap()).unwrap();
            let track = input
                .tracks()
                .iter()
                .find(|t| t.kind == TrackKind::Video)
                .cloned()
                .expect("video track");
            let avcc = match track.codec_config() {
                Some(CodecConfig::Avc(v)) => v.clone(),
                other => panic!("expected AVC config, got {other:?}"),
            };
            let mut packets = Vec::new();
            for p in input.packets(track.id).unwrap() {
                packets.push(input.read(&p.unwrap()).unwrap());
            }
            let expected = decode_reference_ordered(&avcc, &packets);

            // Confirm 1T and 2T CABAC streams select FastNative; 4T selects Threaded.
            for threads in [1usize, 2usize] {
                let dec = Video::open_with_threads(&track, threads).unwrap();
                assert!(matches!(
                    dec,
                    Video::Avc {
                        decoder: AvcDecoder::FastNative(_),
                        ..
                    }
                ));
            }

            for threads in [2usize, 4usize] {
                let mut video = Video::open_with_threads(&track, threads).unwrap();
                if threads >= 4 {
                    assert!(matches!(
                        video,
                        Video::Avc {
                            decoder: AvcDecoder::Threaded(_),
                            ..
                        }
                    ));
                }
                let mut actual = Vec::new();
                let mut push_pic = |pic: Picture| {
                    pic.validate()?;
                    actual.push((pic.width, pic.height, pic.planes));
                    Ok(())
                };
                for pkt in &packets {
                    video.push(Some(pkt), &mut push_pic).unwrap();
                }
                video.push(None, &mut push_pic).unwrap();
                assert_eq!(actual.len(), expected.len());
                for (i, ((aw, ah, ap), (ew, eh, ep))) in actual.iter().zip(&expected).enumerate() {
                    assert_eq!((*aw, *ah), (*ew, *eh), "threaded({threads}) frame {i} dims");
                    assert_eq!(ap, ep, "threaded({threads}) frame {i} pixels");
                }
            }

            // Mid-stream in-band SPS must still be rejected cleanly in both FastNative and Threaded modes.
            for threads in [1usize, 4usize] {
                let mut video = Video::open_with_threads(&track, threads).unwrap();
                let inband_sps = [0, 0, 0, 2, 0x67, 0x42];
                assert!(video.push(Some(&inband_sps), &mut |_| Ok(())).is_err());
            }
        };

        verify_file(gray_silence_path());
        if let Ok(extra) = std::env::var("MONARR_VERIFY_AVC_MP4") {
            verify_file(Path::new(&extra));
        }
    }

    #[test]
    fn hevc_threaded_matches_single_thread() {
        use crate::encode::{Codec, Settings, VideoEncoder};
        use containr::FourCc;

        let input = Input::open(File::open(gray_silence_path()).unwrap()).unwrap();
        let mut track = input
            .tracks()
            .iter()
            .find(|t| t.kind == TrackKind::Video)
            .cloned()
            .expect("template video track");

        let (w, h) = (32u16, 32u16);
        let frames = 4usize;
        let mut enc = VideoEncoder::new(
            w,
            h,
            Settings {
                codec: Codec::Hevc,
                fps: (24, 1),
                quality: None,
                preset: Some("veryfast"),
                bitrate: None,
            },
        )
        .unwrap();
        let mut packets = Vec::new();
        for n in 0..frames {
            let pic = Picture {
                width: u32::from(w),
                height: u32::from(h),
                depth: 8,
                planes: [
                    vec![(30 + n * 45) as u8; usize::from(w) * usize::from(h)],
                    vec![128u8; usize::from(w / 2) * usize::from(h / 2)],
                    vec![128u8; usize::from(w / 2) * usize::from(h / 2)],
                ],
            };
            for u in enc.push(Some(pic)).unwrap() {
                packets.push(u.data);
            }
        }
        for u in enc.push(None).unwrap() {
            packets.push(u.data);
        }
        assert_eq!(packets.len(), frames);

        track.sample_count = packets.len() as u64;
        track.sample_entries[0].fourcc = FourCc(*b"hvc1");
        track.sample_entries[0].codec_config = Some(CodecConfig::Hevc(enc.config));

        let decode_with = |threads: usize| {
            let mut dec = Video::open_with_threads(&track, threads).unwrap();
            let mut out = Vec::new();
            let mut on_pic = |pic: Picture| {
                pic.validate()?;
                out.push((pic.width, pic.height, pic.planes));
                Ok(())
            };
            for pkt in &packets {
                dec.push(Some(pkt), &mut on_pic).unwrap();
            }
            dec.push(None, &mut on_pic).unwrap();
            out
        };

        let single = decode_with(1);
        let multi = decode_with(2);
        assert_eq!(single.len(), frames);
        assert_eq!(multi, single);
    }

    fn assert_fast_avc_bitexact(label: &str, avcc: &[u8], packets: &[Vec<u8>]) {
        let expected = decode_reference_ordered(avcc, packets);
        let cfg = parse_avcc_config(avcc).expect("valid avcC");
        let mut fast = avc::FastAvcDecoder::try_open(&cfg.sps_nals, &cfg.pps_nals)
            .expect("try_open")
            .unwrap_or_else(|| panic!("{label}: FastAvcDecoder unexpectedly fell back"));

        let mut actual = Vec::new();
        let mut scratch = Vec::new();
        let mut collect = |pic: Picture| {
            pic.validate()?;
            actual.push((pic.width, pic.height, pic.planes));
            Ok(())
        };
        for (pkt_idx, pkt) in packets.iter().enumerate() {
            opt::iter_length_prefixed_nals(pkt, cfg.length_size, |raw| {
                let header = raw[0];
                if header & 0x80 != 0 {
                    return Ok(());
                }
                let nal_ref_idc = (header >> 5) & 0x03;
                let nal_unit_type = NalUnitType::from(header & 0x1F);
                if !matches!(
                    nal_unit_type,
                    NalUnitType::Pps | NalUnitType::Slice | NalUnitType::SliceIdr
                ) {
                    return Ok(());
                }
                let rbsp = opt::strip_epb_into(&raw[1..], &mut scratch);
                let nal = NalUnit {
                    nal_ref_idc,
                    nal_unit_type,
                    rbsp,
                };
                fast.decode_nal(&nal, &mut collect)
                    .with_context(|| format!("{label} packet {pkt_idx}"))
            })
            .unwrap();
        }
        fast.flush(&mut collect).unwrap();

        assert_eq!(
            actual.len(),
            expected.len(),
            "{label}: frame count mismatch"
        );
        for (fi, ((aw, ah, ap), (ew, eh, ep))) in actual.iter().zip(&expected).enumerate() {
            assert_eq!((*aw, *ah), (*ew, *eh), "{label}: frame {fi} dims differ");
            for (plane_idx, name) in [(0, "Y"), (1, "U"), (2, "V")] {
                if ap[plane_idx] != ep[plane_idx] {
                    let pw = if plane_idx == 0 {
                        *aw as usize
                    } else {
                        (*aw as usize) / 2
                    };
                    let first = ap[plane_idx]
                        .iter()
                        .zip(&ep[plane_idx])
                        .enumerate()
                        .find(|(_, (a, b))| a != b)
                        .unwrap();
                    let diffs = ap[plane_idx]
                        .iter()
                        .zip(&ep[plane_idx])
                        .filter(|(a, b)| a != b)
                        .count();
                    let x = first.0 % pw;
                    let y = first.0 / pw;
                    let (mb_x, mb_y) = if plane_idx == 0 {
                        (x / 16, y / 16)
                    } else {
                        (x / 8, y / 8)
                    };
                    panic!(
                        "{label}: frame {fi} plane {name} mismatch ({diffs} pixels differ); first at ({x},{y}) MB ({mb_x},{mb_y}): fast={} vs ref={}",
                        first.1.0, first.1.1
                    );
                }
            }
        }
    }

    #[test]
    fn fast_avc_decoder_bitexact_vs_rust_h264() {
        use crate::encode::{Codec, Settings, VideoEncoder};
        use oxideav_core::{
            CodecId, CodecParameters, Frame, PixelFormat, Rational, VideoFrame, VideoPlane,
        };

        // 1. gray-silence.mp4 (High Profile CABAC)
        {
            let mut input = Input::open(File::open(gray_silence_path()).unwrap()).unwrap();
            let track = input
                .tracks()
                .iter()
                .find(|t| t.kind == TrackKind::Video)
                .cloned()
                .unwrap();
            let avcc = match track.codec_config() {
                Some(CodecConfig::Avc(v)) => v.clone(),
                _ => panic!("expected AVC"),
            };
            let mut packets = Vec::new();
            for p in input.packets(track.id).unwrap() {
                packets.push(input.read(&p.unwrap()).unwrap());
            }
            assert_fast_avc_bitexact("gray-silence.mp4", &avcc, &packets);
        }

        // 2. FastAvcEncoder output (Main/High CABAC, cropped 80x50)
        {
            let (w, h) = (80u16, 50u16);
            let mut enc = VideoEncoder::new(
                w,
                h,
                Settings {
                    codec: Codec::Avc,
                    fps: (24, 1),
                    quality: Some(23),
                    preset: Some("veryfast"),
                    bitrate: None,
                },
            )
            .unwrap();
            let mut packets = Vec::new();
            for n in 0..10usize {
                let mut y = vec![0u8; usize::from(w) * usize::from(h)];
                for r in 0..usize::from(h) {
                    for c in 0..usize::from(w) {
                        y[r * usize::from(w) + c] = ((r * 5 + c * 3 + n * 19) & 0xFF) as u8;
                    }
                }
                let u = vec![(90 + n * 7) as u8; usize::from(w / 2) * usize::from(h / 2)];
                let v = vec![(160 - n * 6) as u8; usize::from(w / 2) * usize::from(h / 2)];
                for u_pkt in enc
                    .push(Some(Picture {
                        width: u32::from(w),
                        height: u32::from(h),
                        depth: 8,
                        planes: [y, u, v],
                    }))
                    .unwrap()
                {
                    packets.push(u_pkt.data);
                }
            }
            for u_pkt in enc.push(None).unwrap() {
                packets.push(u_pkt.data);
            }
            assert_fast_avc_bitexact("FastAvcEncoder-80x50", &enc.config, &packets);
        }

        // 3. Synthetic 20-frame B-frame CABAC stream (bframes=3)
        {
            let (w, h) = (64usize, 64usize);
            let mut params = CodecParameters::video(CodecId::new("h264"));
            params.width = Some(w as u32);
            params.height = Some(h as u32);
            params.pixel_format = Some(PixelFormat::Yuv420P);
            params.frame_rate = Some(Rational::new(24, 1));
            params.options.insert("format", "avcc");
            params.options.insert("cabac", "true");
            params.options.insert("bframes", "3");
            params.options.insert("gop", "12");
            params.options.insert("qp", "26");
            let mut enc = oxideav_h264::h264_encoder::make_encoder(&params).unwrap();
            let avcc = enc.output_params().extradata.clone();
            let mut packets = Vec::new();
            for n in 0..20usize {
                let mut y = vec![0u8; w * h];
                for r in 0..h {
                    for c in 0..w {
                        y[r * w + c] = ((r * 3 + c * 2 + n * 17) & 0xFF) as u8;
                    }
                }
                let u = vec![(80 + (n * 5) % 100) as u8; (w / 2) * (h / 2)];
                let v = vec![(170 - (n * 4) % 90) as u8; (w / 2) * (h / 2)];
                enc.send_frame(&Frame::Video(VideoFrame {
                    pts: Some(n as i64),
                    planes: vec![
                        VideoPlane { data: y, stride: w },
                        VideoPlane {
                            data: u,
                            stride: w / 2,
                        },
                        VideoPlane {
                            data: v,
                            stride: w / 2,
                        },
                    ],
                }))
                .unwrap();
                loop {
                    match enc.receive_packet() {
                        Ok(p) => packets.push(p.data),
                        Err(oxideav_core::Error::NeedMore) => break,
                        Err(e) => panic!("encode error: {e}"),
                    }
                }
            }
            enc.flush().unwrap();
            loop {
                match enc.receive_packet() {
                    Ok(p) => packets.push(p.data),
                    Err(oxideav_core::Error::NeedMore | oxideav_core::Error::Eof) => break,
                    Err(e) => panic!("flush error: {e}"),
                }
            }
            assert_fast_avc_bitexact("oxideav-bframes3-cabac", &avcc, &packets);
        }

        // 4. Optional external MP4 (e.g. 48-frame 1080p High-Profile input.mp4)
        if let Ok(extra) = std::env::var("MONARR_VERIFY_AVC_MP4") {
            let mut input = Input::open(File::open(Path::new(&extra)).unwrap()).unwrap();
            let track = input
                .tracks()
                .iter()
                .find(|t| t.kind == TrackKind::Video)
                .cloned()
                .unwrap();
            let avcc = match track.codec_config() {
                Some(CodecConfig::Avc(v)) => v.clone(),
                _ => panic!("expected AVC"),
            };
            let mut packets = Vec::new();
            for p in input.packets(track.id).unwrap() {
                packets.push(input.read(&p.unwrap()).unwrap());
            }
            assert_fast_avc_bitexact(&extra, &avcc, &packets);
        }
    }

    #[test]
    fn fast_avc_decoder_transparent_cavlc_fallback() {
        use containr::FourCc;
        use oxideav_core::{
            CodecId, CodecParameters, Frame, PixelFormat, Rational, VideoFrame, VideoPlane,
        };

        let (w, h) = (64usize, 64usize);
        let mut params = CodecParameters::video(CodecId::new("h264"));
        params.width = Some(w as u32);
        params.height = Some(h as u32);
        params.pixel_format = Some(PixelFormat::Yuv420P);
        params.frame_rate = Some(Rational::new(24, 1));
        params.options.insert("format", "avcc");
        params.options.insert("cabac", "false");
        params.options.insert("gop", "8");
        params.options.insert("qp", "26");
        let mut enc = oxideav_h264::h264_encoder::make_encoder(&params).unwrap();
        let avcc = enc.output_params().extradata.clone();
        let mut packets = Vec::new();
        for n in 0..8usize {
            let mut y = vec![0u8; w * h];
            for r in 0..h {
                for c in 0..w {
                    y[r * w + c] = ((r * 3 + c * 5 + n * 17) & 0xFF) as u8;
                }
            }
            let u = vec![(110 + n * 4) as u8; (w / 2) * (h / 2)];
            let v = vec![(145 - n * 3) as u8; (w / 2) * (h / 2)];
            enc.send_frame(&Frame::Video(VideoFrame {
                pts: Some(n as i64),
                planes: vec![
                    VideoPlane { data: y, stride: w },
                    VideoPlane {
                        data: u,
                        stride: w / 2,
                    },
                    VideoPlane {
                        data: v,
                        stride: w / 2,
                    },
                ],
            }))
            .unwrap();
            loop {
                match enc.receive_packet() {
                    Ok(pkt) => packets.push(pkt.data),
                    Err(oxideav_core::Error::NeedMore) => break,
                    Err(e) => panic!("encode error: {e}"),
                }
            }
        }
        enc.flush().unwrap();
        loop {
            match enc.receive_packet() {
                Ok(pkt) => packets.push(pkt.data),
                Err(oxideav_core::Error::NeedMore | oxideav_core::Error::Eof) => break,
                Err(e) => panic!("flush error: {e}"),
            }
        }

        // FastAvcDecoder::try_open cleanly signals fallback (`Ok(None)`) on CAVLC.
        let cfg = parse_avcc_config(&avcc).unwrap();
        assert!(avc::FastAvcDecoder::try_open(&cfg.sps_nals, &cfg.pps_nals)
            .unwrap()
            .is_none());

        // Video::open_with_threads transparently falls back to Direct/Ordered with exact output.
        let input = Input::open(File::open(gray_silence_path()).unwrap()).unwrap();
        let mut track = input
            .tracks()
            .iter()
            .find(|t| t.kind == TrackKind::Video)
            .cloned()
            .unwrap();
        track.sample_count = packets.len() as u64;
        track.sample_entries[0].fourcc = FourCc(*b"avc1");
        track.sample_entries[0].codec_config = Some(CodecConfig::Avc(avcc.clone()));

        let mut video = Video::open_with_threads(&track, 1).unwrap();
        assert!(!matches!(
            video,
            Video::Avc {
                decoder: AvcDecoder::FastNative(_),
                ..
            }
        ));
        let expected = decode_reference_ordered(&avcc, &packets);
        let mut actual = Vec::new();
        let mut collect = |pic: Picture| {
            pic.validate()?;
            actual.push((pic.width, pic.height, pic.planes));
            Ok(())
        };
        for pkt in &packets {
            video.push(Some(pkt), &mut collect).unwrap();
        }
        video.push(None, &mut collect).unwrap();
        assert_eq!(actual, expected, "CAVLC fallback output mismatch");
    }

    #[test]
    fn cross_codec_round_trip_smoke() {
        use crate::encode::{Codec, Settings, VideoEncoder};
        use containr::FourCc;

        let input = Input::open(File::open(gray_silence_path()).unwrap()).unwrap();
        let template = input
            .tracks()
            .iter()
            .find(|t| t.kind == TrackKind::Video)
            .cloned()
            .expect("template video track");

        let (w, h) = (32u16, 32u16);
        let frames = 3usize;
        let make_pic = |n: usize| Picture {
            width: u32::from(w),
            height: u32::from(h),
            depth: 8,
            planes: [
                vec![(40 + n * 40) as u8; usize::from(w) * usize::from(h)],
                vec![128u8; usize::from(w / 2) * usize::from(h / 2)],
                vec![128u8; usize::from(w / 2) * usize::from(h / 2)],
            ],
        };

        for codec in [Codec::Avc, Codec::Hevc, Codec::Vp9, Codec::Av1] {
            let mut enc = VideoEncoder::new(
                w,
                h,
                Settings {
                    codec,
                    fps: (24, 1),
                    quality: None,
                    preset: Some("veryfast"),
                    bitrate: None,
                },
            )
            .unwrap_or_else(|e| panic!("open {codec:?} encoder failed: {e}"));

            let mut packets = Vec::new();
            for n in 0..frames {
                for u in enc.push(Some(make_pic(n))).unwrap() {
                    packets.push(u.data);
                }
            }
            for u in enc.push(None).unwrap() {
                packets.push(u.data);
            }
            assert_eq!(packets.len(), frames, "{codec:?}: encoded packet count");

            let mut track = template.clone();
            track.sample_count = packets.len() as u64;
            match codec {
                Codec::Avc => {
                    track.sample_entries[0].fourcc = FourCc(*b"avc1");
                    track.sample_entries[0].codec_config = Some(CodecConfig::Avc(enc.config));
                }
                Codec::Hevc => {
                    track.sample_entries[0].fourcc = FourCc(*b"hvc1");
                    track.sample_entries[0].codec_config = Some(CodecConfig::Hevc(enc.config));
                }
                Codec::Vp9 => {
                    track.sample_entries[0].fourcc = FourCc(*b"vp09");
                    track.sample_entries[0].codec_config = None;
                }
                Codec::Av1 => {
                    track.sample_entries[0].fourcc = FourCc(*b"av01");
                    track.sample_entries[0].codec_config = Some(CodecConfig::Av1(enc.config));
                }
            }

            let mut dec = Video::open(&track)
                .unwrap_or_else(|e| panic!("Video::open({codec:?}) failed: {e}"));
            let mut decoded = 0usize;
            let mut on_pic = |pic: Picture| {
                pic.validate()?;
                assert_eq!(
                    (pic.width, pic.height, pic.depth),
                    (u32::from(w), u32::from(h), 8)
                );
                decoded += 1;
                Ok(())
            };
            for pkt in &packets {
                dec.push(Some(pkt), &mut on_pic)
                    .unwrap_or_else(|e| panic!("Video::push({codec:?}) failed: {e}"));
            }
            dec.push(None, &mut on_pic)
                .unwrap_or_else(|e| panic!("Video::flush({codec:?}) failed: {e}"));
            assert_eq!(decoded, frames, "{codec:?}: decoded frame count mismatch");
        }
    }

    #[test]
    fn tolerates_repeated_and_in_band_avc_and_hevc_parameter_sets() {
        use crate::encode::{Codec, Settings, VideoEncoder};
        use containr::FourCc;

        let input = Input::open(File::open(gray_silence_path()).unwrap()).unwrap();
        let template = input
            .tracks()
            .iter()
            .find(|t| t.kind == TrackKind::Video)
            .cloned()
            .unwrap();

        // 1. AVC with repeated SPS in avcC AND in-band SPS+PPS prepended to IDR packet
        let mut avc_enc = VideoEncoder::new(
            32,
            32,
            Settings {
                codec: Codec::Avc,
                fps: (24, 1),
                quality: None,
                preset: Some("veryfast"),
                bitrate: None,
            },
        )
        .unwrap();
        let pic = Picture {
            width: 32,
            height: 32,
            depth: 8,
            planes: [
                vec![90u8; 32 * 32],
                vec![128u8; 16 * 16],
                vec![128u8; 16 * 16],
            ],
        };
        let mut avc_pkts: Vec<Vec<u8>> = avc_enc
            .push(Some(pic.clone()))
            .unwrap()
            .into_iter()
            .chain(avc_enc.push(None).unwrap())
            .map(|u| u.data)
            .collect();
        // Extract raw SPS and PPS bytes from avcC (`[1, profile, compat, level, 0xff, 0xe1, sps_len_hi, sps_len_lo, ...]`):
        let avcc = &avc_enc.config;
        let sps_len = u16::from_be_bytes([avcc[6], avcc[7]]) as usize;
        let sps_bytes = avcc[8..8 + sps_len].to_vec();
        let pps_off = 8 + sps_len;
        let pps_len = u16::from_be_bytes([avcc[pps_off + 1], avcc[pps_off + 2]]) as usize;
        let pps_bytes = avcc[pps_off + 3..pps_off + 3 + pps_len].to_vec();

        // Build avcC with 2 repeated SPS entries (`numOfSequenceParameterSets = 2`)
        let mut dup_avcc = Vec::new();
        dup_avcc.extend_from_slice(&avcc[..5]);
        dup_avcc.push(0xe0 | 2);
        for _ in 0..2 {
            dup_avcc.extend_from_slice(&(sps_bytes.len() as u16).to_be_bytes());
            dup_avcc.extend_from_slice(&sps_bytes);
        }
        dup_avcc.extend_from_slice(&avcc[pps_off..]);

        // Prepend length-prefixed in-band SPS + PPS directly onto packet 0
        let mut inband_pkt = Vec::new();
        for ps in [&sps_bytes, &pps_bytes] {
            inband_pkt.extend_from_slice(&(ps.len() as u32).to_be_bytes());
            inband_pkt.extend_from_slice(ps);
        }
        inband_pkt.extend_from_slice(&avc_pkts[0]);
        avc_pkts[0] = inband_pkt;

        let mut avc_track = template.clone();
        avc_track.sample_count = 1;
        avc_track.sample_entries[0].fourcc = FourCc(*b"avc1");
        avc_track.sample_entries[0].codec_config = Some(CodecConfig::Avc(dup_avcc));
        for threads in [1, 4] {
            let mut dec = Video::open_with_threads(&avc_track, threads).unwrap();
            let mut count = 0usize;
            dec.push(Some(&avc_pkts[0]), &mut |p| {
                p.validate()?;
                count += 1;
                Ok(())
            })
            .unwrap();
            dec.push(None, &mut |p| {
                p.validate()?;
                count += 1;
                Ok(())
            })
            .unwrap();
            assert_eq!(count, 1);
        }

        // 2. HEVC with in-band VPS/SPS/PPS + Dolby Vision RPU (`UNSPEC62`) NAL
        let mut hevc_enc = VideoEncoder::new(
            32,
            32,
            Settings {
                codec: Codec::Hevc,
                fps: (24, 1),
                quality: None,
                preset: Some("veryfast"),
                bitrate: None,
            },
        )
        .unwrap();
        let mut hevc_pkts: Vec<Vec<u8>> = hevc_enc
            .push(Some(pic))
            .unwrap()
            .into_iter()
            .chain(hevc_enc.push(None).unwrap())
            .map(|u| u.data)
            .collect();
        // Append a simulated DV RPU NAL (`nal_unit_type = 62` -> `(62 << 1) = 0x7c`, `0x01`)
        let rpu_nal = [0x7cu8, 0x01, 0x19, 0x08, 0x00];
        hevc_pkts[0].extend_from_slice(&(rpu_nal.len() as u32).to_be_bytes());
        hevc_pkts[0].extend_from_slice(&rpu_nal);

        let mut hevc_track = template;
        hevc_track.sample_count = 1;
        hevc_track.sample_entries[0].fourcc = FourCc(*b"dvh1");
        hevc_track.sample_entries[0].codec_config = Some(CodecConfig::Hevc(hevc_enc.config));
        let mut hevc_dec = Video::open(&hevc_track).unwrap();
        let mut hevc_count = 0usize;
        hevc_dec
            .push(Some(&hevc_pkts[0]), &mut |p| {
                p.validate()?;
                hevc_count += 1;
                Ok(())
            })
            .unwrap();
        hevc_dec
            .push(None, &mut |p| {
                p.validate()?;
                hevc_count += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(hevc_count, 1);
    }
}
