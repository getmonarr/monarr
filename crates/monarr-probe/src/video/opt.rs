//! Shared zero-allocation helpers for native video decoding across AVC, HEVC,
//! VP9, and AV1.

use anyhow::{ensure, Context, Result};
use std::borrow::Cow;

/// Resolve the worker-thread budget for video decoding.
/// Respects `RAYON_NUM_THREADS` when explicitly set so capped workers and
/// single-threaded benchmarks stay strictly bounded. Capped at 8 so in-flight
/// frame-threaded decoders stay within bounded RSS and `transcode`'s 32-frame
/// output queue limit (`max_depth <= 16` + `threads <= 8` + 1 <= 25).
pub(crate) fn thread_budget() -> usize {
    if let Ok(raw) = std::env::var("RAYON_NUM_THREADS") {
        if let Ok(n) = raw.trim().parse::<usize>() {
            return n.clamp(1, 8);
        }
    }
    1
}

/// Validate and iterate over length-prefixed NAL units (AVCC / HVCC) in a
/// single pass with zero `Vec` allocation per packet.
pub(crate) fn iter_length_prefixed_nals<'a>(
    mut data: &'a [u8],
    prefix: usize,
    mut on_nal: impl FnMut(&'a [u8]) -> Result<()>,
) -> Result<()> {
    ensure!((1..=4).contains(&prefix), "invalid NAL length size");
    ensure!(!data.is_empty(), "empty video sample");
    let mut units = 0usize;
    while !data.is_empty() {
        let head = data.get(..prefix).context("short NAL prefix")?;
        let size = head.iter().fold(0usize, |n, &b| (n << 8) | usize::from(b));
        units += 1;
        ensure!(size > 0 && units <= 4096, "invalid NAL length or count");
        let end = prefix.checked_add(size).context("NAL overflow")?;
        let nal = data.get(prefix..end).context("truncated NAL")?;
        on_nal(nal)?;
        data = &data[end..];
    }
    Ok(())
}

/// Find the starting index of the next emulation-prevention sequence
/// (`00 00 03`) at or after `i`, skipping ahead by 2 whenever `bytes[i + 1] != 0`.
fn find_epb(bytes: &[u8], mut i: usize) -> Option<usize> {
    let end = bytes.len();
    while i + 2 < end {
        if bytes[i + 1] != 0 {
            i += 2;
            continue;
        }
        if bytes[i] == 0 && bytes[i + 2] == 3 {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Remove H.264/HEVC emulation-prevention bytes (`00 00 03` -> `00 00`).
/// Borrows `payload` directly when no EPB sequence is present; otherwise
/// reuses `scratch` to avoid per-packet heap allocations.
pub(crate) fn strip_epb_into<'a>(payload: &'a [u8], scratch: &'a mut Vec<u8>) -> Cow<'a, [u8]> {
    let Some(mut pos) = find_epb(payload, 0) else {
        return Cow::Borrowed(payload);
    };

    scratch.clear();
    scratch.reserve(payload.len());
    let mut run_start = 0usize;
    loop {
        scratch.extend_from_slice(&payload[run_start..pos + 2]);
        run_start = pos + 3;
        match find_epb(payload, run_start) {
            Some(next) => pos = next,
            None => {
                if run_start < payload.len() {
                    scratch.extend_from_slice(&payload[run_start..]);
                }
                break;
            }
        }
    }
    Cow::Borrowed(scratch.as_slice())
}

/// Pack 10/12-bit `u16` plane samples into tightly packed little-endian bytes
/// with a single allocation (shared by HEVC and AV1 high-bit-depth decode).
pub(crate) fn pack_u16_le(samples: &[u16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// Strip row padding from a strided plane into a tightly packed `Vec<u8>`
/// using bulk row copies (used by VP9 decode).
pub(crate) fn strip_stride(data: &[u8], stride: usize, row_bytes: usize, rows: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(row_bytes * rows);
    for row in data.chunks(stride).take(rows) {
        if let Some(slice) = row.get(..row_bytes) {
            out.extend_from_slice(slice);
        }
    }
    out
}
