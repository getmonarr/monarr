//! Bounded keyframe extraction and RFC 9649 Lossless WebP (VP8L) sprite-sheet
//! encoding for Jellyfin HLS Trickplay (`tiles.m3u8` + `{index}.webp`).
use std::fs::File;

use anyhow::{bail, ensure, Context, Result};
use containr::TrackKind;

use crate::{
    clock::{rescale, MICROSECONDS},
    input::Input,
    transcode::tone,
    video::{Picture, Video},
};

const MAX_TRICKPLAY_WIDTH: u32 = 640;
const MIN_TRICKPLAY_WIDTH: u32 = 64;
const DEFAULT_TILE_COLS: u32 = 5;
const DEFAULT_TILE_ROWS: u32 = 5;
const MAX_THUMBNAILS: u32 = 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrickplaySpec {
    pub width: u32,
    pub height: u32,
    pub tile_cols: u32,
    pub tile_rows: u32,
    pub interval_ms: u32,
    pub thumbnail_count: u32,
    pub tile_count: u32,
}

impl TrickplaySpec {
    pub fn tiles_per_sheet(&self) -> u32 {
        self.tile_cols * self.tile_rows
    }

    pub fn interval_secs(&self) -> f64 {
        f64::from(self.interval_ms) / 1000.0
    }
}

fn source_dimensions(track: &containr::Track) -> Result<(u32, u32)> {
    let (w, h) = if let Some(v) = track.video() {
        (u32::from(v.width), u32::from(v.height))
    } else {
        let v = track
            .matroska
            .as_ref()
            .and_then(|m| m.video.as_ref())
            .context("missing video dimensions")?;
        (
            u32::try_from(v.pixel_width)?,
            u32::try_from(v.pixel_height)?,
        )
    };
    ensure!(
        (2..=4096).contains(&w) && (2..=4096).contains(&h),
        "unsupported video dimensions for trickplay"
    );
    Ok((w, h))
}

fn compute_spec(
    src_w: u32,
    src_h: u32,
    duration_us: u64,
    sync_count: usize,
    requested_width: u32,
) -> Result<TrickplaySpec> {
    ensure!(
        (MIN_TRICKPLAY_WIDTH..=MAX_TRICKPLAY_WIDTH).contains(&requested_width),
        "requested trickplay width out of bounds"
    );
    let width = (requested_width & !1).max(MIN_TRICKPLAY_WIDTH);
    let scaled_h = ((u64::from(src_h) * u64::from(width) + u64::from(src_w) / 2) / u64::from(src_w))
        .clamp(36, u64::from(MAX_TRICKPLAY_WIDTH)) as u32;
    let height = (scaled_h & !1).max(2);

    // Choose a clean thumbnail interval (10s for full films, 2s for short clips).
    let interval_ms: u32 = if duration_us >= 30_000_000 {
        10_000
    } else if duration_us >= 4_000_000 {
        2_000
    } else {
        1_000
    };
    let raw_thumbs = if duration_us == 0 {
        1
    } else {
        ((duration_us / (u64::from(interval_ms) * 1_000)) as u32).max(1)
    };
    let max_from_sync = (sync_count as u32).max(1);
    let thumbnail_count = raw_thumbs
        .min(max_from_sync.max(raw_thumbs))
        .min(MAX_THUMBNAILS);
    let (tile_cols, tile_rows) = if thumbnail_count == 1 {
        (1, 1)
    } else {
        (DEFAULT_TILE_COLS, DEFAULT_TILE_ROWS)
    };
    let per_sheet = tile_cols * tile_rows;
    let tile_count = thumbnail_count.div_ceil(per_sheet).max(1);
    Ok(TrickplaySpec {
        width,
        height,
        tile_cols,
        tile_rows,
        interval_ms,
        thumbnail_count,
        tile_count,
    })
}

/// Plan trickplay geometry, interval, and tile sheet counts from a verified descriptor.
pub fn plan_trickplay(file: File, requested_width: u32) -> Result<TrickplaySpec> {
    let input = Input::open(file)?;
    let track = input
        .tracks()
        .iter()
        .find(|t| t.kind == TrackKind::Video)
        .context("no video track")?;
    let (src_w, src_h) = source_dimensions(track)?;
    let mut sync_count = 0usize;
    let mut max_end_us = 0u64;
    let origin = match track.edit_list.entries.as_slice() {
        [edit] if edit.media_time >= 0 && edit.media_rate == 65536 => edit.media_time,
        _ => 0,
    };
    for pkt in input.packets(track.id)? {
        let p = pkt?;
        if p.sync {
            sync_count += 1;
        }
        let pts = p.pts.saturating_sub(origin).max(0);
        let dur = i64::try_from(p.duration.unwrap_or(0)).unwrap_or(0);
        if let Ok(end_us) = rescale(pts.saturating_add(dur), track.timebase, MICROSECONDS) {
            if end_us > 0 {
                max_end_us = max_end_us.max(end_us as u64);
            }
        }
    }
    ensure!(sync_count > 0, "video track contains no sync keyframes");
    compute_spec(src_w, src_h, max_end_us, sync_count, requested_width)
}

/// Decode only the bounded sync keyframes needed for `tile_index` and encode
/// a lossless RFC 9649 WebP (`RIFF....WEBPVP8L`) sprite sheet.
pub fn render_trickplay_tile_webp(
    file: File,
    requested_width: u32,
    tile_index: u32,
    cancel: impl Fn() -> bool,
) -> Result<Option<Vec<u8>>> {
    let mut input = Input::open(file)?;
    let track = input
        .tracks()
        .iter()
        .find(|t| t.kind == TrackKind::Video)
        .cloned()
        .context("no video track")?;
    let (src_w, src_h) = source_dimensions(&track)?;
    let tone_map = tone::select(&track, tone::Mode::Playback)?;
    let origin = match track.edit_list.entries.as_slice() {
        [edit] if edit.media_time >= 0 && edit.media_rate == 65536 => edit.media_time,
        _ => 0,
    };

    let mut sync_packets = Vec::new();
    let mut max_end_us = 0u64;
    for pkt in input.packets(track.id)? {
        ensure!(!cancel(), "trickplay cancelled");
        let p = pkt?;
        let pts = p.pts.saturating_sub(origin).max(0);
        let at_us = rescale(pts, track.timebase, MICROSECONDS)?.max(0) as u64;
        let dur = i64::try_from(p.duration.unwrap_or(0)).unwrap_or(0);
        let end_us = rescale(pts.saturating_add(dur), track.timebase, MICROSECONDS)?.max(0) as u64;
        max_end_us = max_end_us.max(end_us);
        if p.sync {
            sync_packets.push((at_us, p));
        }
    }
    ensure!(
        !sync_packets.is_empty(),
        "video track contains no keyframes"
    );
    let spec = compute_spec(
        src_w,
        src_h,
        max_end_us,
        sync_packets.len(),
        requested_width,
    )?;
    if tile_index >= spec.tile_count {
        return Ok(None);
    }

    let per_sheet = spec.tiles_per_sheet();
    let start_thumb = tile_index * per_sheet;
    let end_thumb = (start_thumb + per_sheet).min(spec.thumbnail_count);
    let sheet_w = spec.width * spec.tile_cols;
    let sheet_h = spec.height * spec.tile_rows;
    let mut canvas = vec![0u8; (sheet_w as usize) * (sheet_h as usize) * 3];

    let mut last_packet_idx: Option<usize> = None;
    let mut cached_thumb: Option<Vec<u8>> = None;

    for thumb_idx in start_thumb..end_thumb {
        ensure!(!cancel(), "trickplay cancelled");
        let target_us = u64::from(thumb_idx) * u64::from(spec.interval_ms) * 1_000;
        let pkt_pos = sync_packets
            .partition_point(|(at_us, _)| *at_us <= target_us)
            .saturating_sub(1);

        let rgb_thumb = if last_packet_idx == Some(pkt_pos) {
            cached_thumb
                .clone()
                .unwrap_or_else(|| vec![0u8; (spec.width as usize) * (spec.height as usize) * 3])
        } else {
            let bytes = input.read(&sync_packets[pkt_pos].1)?;
            let mut decoder = Video::open(&track)?;
            let mut decoded: Option<Picture> = None;
            decoder.push(Some(&bytes), &mut |pic| {
                if decoded.is_none() {
                    decoded = Some(pic);
                }
                Ok(())
            })?;
            if decoded.is_none() {
                decoder.push(None, &mut |pic| {
                    if decoded.is_none() {
                        decoded = Some(pic);
                    }
                    Ok(())
                })?;
            }
            let Some(mut pic) = decoded else {
                bail!("failed to decode keyframe for trickplay");
            };
            pic.validate()?;
            if let Some(xf) = tone_map {
                pic = xf.apply(pic, &cancel)?;
            }
            let scaled = picture_to_scaled_rgb(&pic, spec.width, spec.height)?;
            last_packet_idx = Some(pkt_pos);
            cached_thumb = Some(scaled.clone());
            scaled
        };

        let slot = thumb_idx - start_thumb;
        let col = slot % spec.tile_cols;
        let row = slot / spec.tile_cols;
        let dst_x0 = (col * spec.width) as usize;
        let dst_y0 = (row * spec.height) as usize;
        let row_bytes = (spec.width as usize) * 3;
        for y in 0..(spec.height as usize) {
            let src_off = y * row_bytes;
            let dst_off = ((dst_y0 + y) * (sheet_w as usize) + dst_x0) * 3;
            canvas[dst_off..dst_off + row_bytes]
                .copy_from_slice(&rgb_thumb[src_off..src_off + row_bytes]);
        }
    }

    let webp = encode_webp_rgb(sheet_w, sheet_h, &canvas)?;
    Ok(Some(webp))
}

fn picture_to_scaled_rgb(pic: &Picture, dst_w: u32, dst_h: u32) -> Result<Vec<u8>> {
    let src_w = pic.width as usize;
    let src_h = pic.height as usize;
    let chroma_w = src_w.div_ceil(2);
    let shift = pic.depth.saturating_sub(8);
    let read_sample = |plane: &[u8], idx: usize| -> i32 {
        if pic.depth == 8 {
            i32::from(plane[idx])
        } else {
            i32::from(u16::from_le_bytes([plane[2 * idx], plane[2 * idx + 1]]) >> shift)
        }
    };
    let [y_plane, u_plane, v_plane] = &pic.planes;
    let mut out = vec![0u8; (dst_w as usize) * (dst_h as usize) * 3];
    for dy in 0..(dst_h as usize) {
        let sy = (dy * src_h / (dst_h as usize)).min(src_h - 1);
        let cy = (sy / 2).min(src_h.div_ceil(2) - 1);
        for dx in 0..(dst_w as usize) {
            let sx = (dx * src_w / (dst_w as usize)).min(src_w - 1);
            let cx = (sx / 2).min(chroma_w - 1);
            let y_val = read_sample(y_plane, sy * src_w + sx);
            let u_val = read_sample(u_plane, cy * chroma_w + cx) - 128;
            let v_val = read_sample(v_plane, cy * chroma_w + cx) - 128;

            // BT.709 limited-range YCbCr -> RGB888
            let c = (y_val - 16).max(0) * 298;
            let r = ((c + 459 * v_val + 128) >> 8).clamp(0, 255) as u8;
            let g = ((c - 55 * u_val - 136 * v_val + 128) >> 8).clamp(0, 255) as u8;
            let b = ((c + 541 * u_val + 128) >> 8).clamp(0, 255) as u8;
            let off = (dy * (dst_w as usize) + dx) * 3;
            out[off] = r;
            out[off + 1] = g;
            out[off + 2] = b;
        }
    }
    Ok(out)
}

struct LsbBitWriter {
    buf: Vec<u8>,
    acc: u64,
    bits: u32,
}

impl LsbBitWriter {
    fn with_capacity(bytes: usize) -> Self {
        Self {
            buf: Vec::with_capacity(bytes),
            acc: 0,
            bits: 0,
        }
    }

    #[inline]
    fn write_bits(&mut self, val: u32, count: u32) {
        debug_assert!(count <= 24);
        let masked = u64::from(val) & ((1u64 << count) - 1);
        self.acc |= masked << self.bits;
        self.bits += count;
        while self.bits >= 8 {
            self.buf.push(self.acc as u8);
            self.acc >>= 8;
            self.bits -= 8;
        }
    }

    /// Write an 8-bit canonical Huffman codeword (MSB-first canonical order) into
    /// the LSB-first VP8L bitstream.
    #[inline]
    fn write_canonical_8(&mut self, sym: u8) {
        self.write_bits(u32::from(sym.reverse_bits()), 8);
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bits > 0 {
            self.buf.push(self.acc as u8);
        }
        self.buf
    }
}

/// Write a normal VP8L Prefix Code where symbols `0..256` have code length `8`
/// and any remaining symbols `256..alphabet_size` have code length `0`.
fn write_flat_256_prefix_tree(w: &mut LsbBitWriter, alphabet_size: usize) {
    // Normal code length code (`simple_code_length_code = 0`).
    w.write_bits(0, 1);
    // `kCodeLengthCodeOrder = [17, 18, 0, 1, 2, 3, 4, 5, 16, 6, 7, 8, ...]`.
    // Send the first 12 entries (`num_code_lengths - 4 = 8`): give `0` (index 2)
    // length 1 (`code 0`) and `8` (index 11) length 1 (`code 1`).
    w.write_bits(12 - 4, 4);
    for idx in 0..12 {
        let len = if idx == 2 || idx == 11 { 1 } else { 0 };
        w.write_bits(len, 3);
    }
    // `use_max_symbol = 0` -> read all `alphabet_size` code lengths.
    w.write_bits(0, 1);
    for sym in 0..alphabet_size {
        // Canonical 1-bit code: `0` -> length 0, `1` -> length 8.
        w.write_bits(u32::from(sym < 256), 1);
    }
}

/// Encode an opaque RGB888 buffer (`width * height * 3` bytes) as a valid
/// RFC 9649 WebP Lossless (`VP8L`) image.
pub fn encode_webp_rgb(width: u32, height: u32, rgb: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        (1..=16384).contains(&width) && (1..=16384).contains(&height),
        "WebP dimensions out of range"
    );
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(3))
        .context("WebP pixel count overflow")?;
    ensure!(rgb.len() == expected, "RGB buffer size mismatch");

    let mut bw = LsbBitWriter::with_capacity(expected + 256);
    // VP8L 5-byte header: signature 0x2f, 14-bit width-1, 14-bit height-1, alpha=0, version=0.
    bw.write_bits(0x2f, 8);
    bw.write_bits(width - 1, 14);
    bw.write_bits(height - 1, 14);
    bw.write_bits(0, 1);
    bw.write_bits(0, 3);

    // No transforms (0), no color cache (0), single Huffman meta-group (0).
    bw.write_bits(0, 1);
    bw.write_bits(0, 1);
    bw.write_bits(0, 1);

    // 5 prefix trees: Green (256 + 24 = 280), Red (256), Blue (256), Alpha (simple 255), Distance (simple 0).
    write_flat_256_prefix_tree(&mut bw, 280);
    write_flat_256_prefix_tree(&mut bw, 256);
    write_flat_256_prefix_tree(&mut bw, 256);
    // Alpha tree: simple 1-symbol code with 8-bit symbol 255 (consumes 0 bits per pixel).
    bw.write_bits(1, 1); // simple_code_length_code = 1
    bw.write_bits(0, 1); // num_symbols - 1 = 0 (1 symbol)
    bw.write_bits(1, 1); // is_first_8bits = 1
    bw.write_bits(255, 8); // symbol0 = 255
                           // Distance tree: simple 1-symbol code with 1-bit symbol 0.
    bw.write_bits(1, 1); // simple_code_length_code = 1
    bw.write_bits(0, 1); // num_symbols - 1 = 0
    bw.write_bits(0, 1); // is_first_8bits = 0
    bw.write_bits(0, 1); // symbol0 = 0

    for px in rgb.as_chunks::<3>().0 {
        // VP8L literal order is Green, Red, Blue, Alpha (0 bits).
        bw.write_canonical_8(px[1]);
        bw.write_canonical_8(px[0]);
        bw.write_canonical_8(px[2]);
    }

    let vp8l = bw.finish();
    let pad = vp8l.len() & 1;
    let riff_size = u32::try_from(4 + 8 + vp8l.len() + pad).context("WebP RIFF size overflow")?;
    let chunk_size = u32::try_from(vp8l.len()).context("WebP VP8L chunk overflow")?;

    let mut out = Vec::with_capacity(8 + riff_size as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WEBP");
    out.extend_from_slice(b"VP8L");
    out.extend_from_slice(&chunk_size.to_le_bytes());
    out.extend_from_slice(&vp8l);
    if pad == 1 {
        out.push(0);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn encode_webp_rgb_produces_valid_riff_vp8l_container() {
        let rgb = vec![
            255, 0, 0, // red
            0, 255, 0, // green
            0, 0, 255, // blue
            255, 255, 255, // white
        ];
        let webp = encode_webp_rgb(2, 2, &rgb).unwrap();
        assert_eq!(&webp[0..4], b"RIFF");
        assert_eq!(&webp[8..12], b"WEBP");
        assert_eq!(&webp[12..16], b"VP8L");
        let riff_len = u32::from_le_bytes(webp[4..8].try_into().unwrap()) as usize;
        assert_eq!(riff_len + 8, webp.len());
        assert_eq!(webp[20], 0x2f);
        // If ffmpeg/libwebp is available on PATH, verify bit-exact RGB24 decoding as well.
        if let Ok(mut child) = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "webp_pipe",
                "-i",
                "pipe:0",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgb24",
                "pipe:1",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
        {
            use std::io::Write as _;
            child.stdin.take().unwrap().write_all(&webp).unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(
                out.status.success(),
                "libwebp/ffmpeg failed to decode VP8L: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(out.stdout, rgb);
        }
    }

    #[test]
    fn render_trickplay_tile_decodes_keyframe_and_emits_webp() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/gray-silence.mp4");
        let spec = plan_trickplay(File::open(&fixture).unwrap(), 160).unwrap();
        assert_eq!(spec.width, 160);
        assert!(spec.height >= 36 && spec.height.is_multiple_of(2));
        assert_eq!(spec.tile_count, 1);

        let tile = render_trickplay_tile_webp(File::open(&fixture).unwrap(), 160, 0, || false)
            .unwrap()
            .expect("tile 0");
        assert_eq!(&tile[0..4], b"RIFF");
        assert_eq!(&tile[8..16], b"WEBPVP8L");
        assert!(
            render_trickplay_tile_webp(File::open(&fixture).unwrap(), 160, 99, || false)
                .unwrap()
                .is_none()
        );
    }
}
