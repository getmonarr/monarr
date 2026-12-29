//! Import the original multilingual whisper.cpp checkpoints supported by Monarr.
//! Stream each tensor into its final allocation. Do not write, serialize or cache a second model.
use super::model::Weights;
use anyhow::{ensure, Result};
use half::{
    f16,
    slice::{HalfBitsSliceExt, HalfFloatSliceExt},
};
use std::collections::HashMap;
use std::io::Read;

fn word(reader: &mut impl Read) -> Result<usize> {
    let mut b = [0; 4];
    reader.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b) as usize)
}

fn bytes(reader: &mut impl Read, len: usize) -> Result<Vec<u8>> {
    let mut data = vec![0; len];
    reader.read_exact(&mut data)?;
    Ok(data)
}

pub(super) type Schema = HashMap<String, (String, Vec<usize>)>;

// Count only shapes from the fixed schema. A forced GPU job never needs
// the expanded CPU model. F16 and quantized matrices stay compact during
// upload, with a second check for the device buffers once the model loads.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(super) fn storage_bytes(schema: &Schema, precision: usize) -> u64 {
    schema
        .iter()
        .map(|(name, (_, shape))| {
            let n = shape.iter().product::<usize>() as u64;
            match precision {
                _ if shape.len() != 2 || !name.ends_with(".weight") => n * 4,
                0 => n * 4,
                1 => n * 2,
                _ => n / 32 * block_bytes(precision) as u64,
            }
        })
        .sum()
}

// The GGML dimensions are stored fastest-axis first. The shared descriptors
// below use row-major order. Validate every expected weight before load, as
// partial checkpoints must never be treated as trained weights.
pub(super) fn schema(
    width: usize,
    encoder_layers: usize,
    decoder_layers: usize,
    mels: usize,
    tokens: usize,
) -> Schema {
    let mut map = HashMap::new();
    let mut add = |source: &str, target: &str, shape: Vec<usize>| {
        map.insert(source.to_string(), (target.to_string(), shape));
    };
    for (name, shape) in [
        ("encoder.conv1.weight", vec![width, mels, 3]),
        ("encoder.conv1.bias", vec![width]),
        ("encoder.conv2.weight", vec![width, width, 3]),
        ("encoder.conv2.bias", vec![width]),
        ("encoder.positional_embedding", vec![1500, width]),
        ("decoder.positional_embedding", vec![448, width]),
        ("decoder.token_embedding.weight", vec![tokens, width]),
    ] {
        add(name, name, shape);
    }
    for (tower, norm, layers) in [
        ("encoder", "ln_post", encoder_layers),
        ("decoder", "ln", decoder_layers),
    ] {
        for field in ["weight", "bias"] {
            add(
                &format!("{tower}.{norm}.{field}"),
                &format!("{tower}.layer_norm.{field}"),
                vec![width],
            );
        }
        for i in 0..layers {
            let mut block = |key: &str, dest: &str, shape: Vec<usize>| {
                add(
                    &format!("{tower}.blocks.{i}.{key}"),
                    &format!("{tower}.layers.{i}.{dest}"),
                    shape,
                )
            };
            for (src, dst) in [("attn", "self_attn"), ("cross_attn", "encoder_attn")] {
                if src == "cross_attn" && tower == "encoder" {
                    continue;
                }
                for field in ["weight", "bias"] {
                    block(
                        &format!("{src}_ln.{field}"),
                        &format!("{dst}_layer_norm.{field}"),
                        vec![width],
                    );
                }
                for (a, b) in [
                    ("query", "q_proj"),
                    ("key", "k_proj"),
                    ("value", "v_proj"),
                    ("out", "out_proj"),
                ] {
                    block(
                        &format!("{src}.{a}.weight"),
                        &format!("{dst}.{b}.weight"),
                        vec![width, width],
                    );
                    if a != "key" {
                        block(
                            &format!("{src}.{a}.bias"),
                            &format!("{dst}.{b}.bias"),
                            vec![width],
                        );
                    }
                }
            }
            for field in ["weight", "bias"] {
                block(
                    &format!("mlp_ln.{field}"),
                    &format!("final_layer_norm.{field}"),
                    vec![width],
                );
            }
            for (src, dst, m, n) in [
                ("mlp.0", "fc1", width * 4, width),
                ("mlp.2", "fc2", width, width * 4),
            ] {
                block(
                    &format!("{src}.weight"),
                    &format!("{dst}.weight"),
                    vec![m, n],
                );
                block(&format!("{src}.bias"), &format!("{dst}.bias"), vec![m]);
            }
        }
    }
    map
}

// A Metal block starts with a word containing two binary16 values (scale,
// minimum). The remaining bytes retain GGML's exact order and bit encoding.
pub(super) fn block_bytes(dtype: usize) -> usize {
    match dtype {
        2 | 3 => 20, // Q4: 16 nibble pairs
        6 | 7 => 24, // Q5: 32 high bits, then 16 nibble pairs
        8 => 36,     // Q8: 32 signed bytes
        _ => unreachable!("validated GGML quantization"),
    }
}

// Read the codes from the end of each block so the dense loader and CPU
// recovery use identical arithmetic despite different header padding.
#[inline]
fn decode_block(src: &[u8], dtype: usize, dst: &mut [f32; 32]) {
    let scale = f16::from_le_bytes([src[0], src[1]]).to_f32();
    if dtype == 8 {
        for (value, &byte) in dst.iter_mut().zip(&src[src.len() - 32..]) {
            *value = scale * f32::from(byte as i8);
        }
        return;
    }
    let minimum = if matches!(dtype, 3 | 7) {
        f16::from_le_bytes([src[2], src[3]]).to_f32()
    } else {
        0.
    };
    let origin = match dtype {
        2 => 8,
        6 => 16,
        _ => 0,
    };
    let offset = src.len() - 16;
    let high = if matches!(dtype, 6 | 7) {
        u32::from_le_bytes(src[offset - 4..offset].try_into().expect("Q5 bitmap"))
    } else {
        0
    };
    for (j, &pair) in src[offset..].iter().enumerate() {
        let lo = u32::from(pair & 15) | (((high >> j) & 1) << 4);
        let hi = u32::from(pair >> 4) | (((high >> (j + 16)) & 1) << 4);
        dst[j] = scale * (lo as i32 - origin) as f32 + minimum;
        dst[j + 16] = scale * (hi as i32 - origin) as f32 + minimum;
    }
}

fn unpack(reader: impl Read, elements: usize, dtype: usize) -> Result<Vec<f32>> {
    unpack_blocks::<false>(reader, elements, dtype, &mut Vec::new())
}

fn unpack_blocks<const COMPACT: bool>(
    mut reader: impl Read,
    elements: usize,
    dtype: usize,
    staged: &mut Vec<u8>,
) -> Result<Vec<f32>> {
    ensure!(elements.is_multiple_of(32), "partial GGML block");
    let size = match dtype {
        2 => 18,
        3 => 20,
        6 => 22,
        7 => 24,
        8 => 34,
        _ => anyhow::bail!("unsupported GGML quantization"),
    };
    let blocks = elements / 32;
    let stride = block_bytes(dtype);
    let mut out = if COMPACT {
        staged.resize(blocks * stride, 0);
        Vec::new()
    } else {
        vec![0.; elements]
    };
    const BATCH: usize = 4096;
    let mut scratch = vec![0u8; size * BATCH];
    for start in (0..blocks).step_by(BATCH) {
        let count = BATCH.min(blocks - start);
        let bytes = &mut scratch[..count * size];
        if COMPACT {
            let batch = &mut staged[start * stride..(start + count) * stride];
            if size == stride {
                // Q4_1 and Q5_1 already have the full affine header.
                reader.read_exact(batch)?;
            } else {
                reader.read_exact(bytes)?;
                // Adding -0 preserves the sign of a Q8 zero product in Metal.
                let pad = if dtype == 8 { f16::NEG_ZERO } else { f16::ZERO };
                for (src, dst) in bytes.chunks_exact(size).zip(batch.chunks_exact_mut(stride)) {
                    dst[..2].copy_from_slice(&src[..2]);
                    dst[2..4].copy_from_slice(&pad.to_le_bytes());
                    dst[4..].copy_from_slice(&src[2..]);
                }
            }
            for block in batch.chunks_exact(stride) {
                let scale = f16::from_le_bytes([block[0], block[1]]).to_f32();
                let minimum = f16::from_le_bytes([block[2], block[3]]).to_f32();
                // Certify all 32 codes at once. Large or non-finite scales
                // require checking the actual products, including zero codes.
                if scale.abs() * 128. + minimum.abs() <= 65504. {
                    continue;
                }
                let mut values = [0.; 32];
                decode_block(block, dtype, &mut values);
                ensure!(
                    values.iter().all(|v| v.abs() <= 65504.),
                    "invalid GGML quantized value"
                );
            }
        } else {
            reader.read_exact(bytes)?;
            let batch = &mut out[32 * start..32 * (start + count)];
            for (src, dst) in bytes.chunks_exact(size).zip(batch.as_chunks_mut::<32>().0) {
                decode_block(src, dtype, dst);
            }
            ensure!(
                batch
                    .iter()
                    .fold(true, |valid, x| valid & (x.abs() <= 65504.)),
                "invalid GGML quantized value"
            );
        }
    }
    Ok(out)
}

// Rebuild a CPU projection from a validated, immutable backup after a GPU
// failure. No checkpoint I/O or dependency on the failed device is needed.
#[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
fn expand(packed: &[u8], dtype: usize) -> Vec<f32> {
    let stride = block_bytes(dtype);
    let mut out = vec![0.; packed.len() / stride * 32];
    for (src, dst) in packed.chunks_exact(stride).zip(out.as_chunks_mut::<32>().0) {
        decode_block(src, dtype, dst);
    }
    out
}

fn read_float(reader: &mut impl Read, n: usize, dtype: usize) -> Result<Vec<f32>> {
    let mut data = vec![0f32; n];
    if dtype == 0 {
        reader.read_exact(bytemuck::cast_slice_mut(&mut data))?;
        #[cfg(target_endian = "big")]
        for x in &mut data {
            *x = f32::from_bits(x.to_bits().swap_bytes());
        }
        ensure!(super::math::all_finite(&data), "non-finite GGML weights");
    } else {
        let mut buffer = vec![0u16; n.min(65536)];
        for chunk in data.chunks_mut(65536) {
            let raw = &mut buffer[..chunk.len()];
            reader.read_exact(bytemuck::cast_slice_mut(raw))?;
            #[cfg(target_endian = "big")]
            for x in raw.iter_mut() {
                *x = x.swap_bytes();
            }
            let half = raw.reinterpret_cast::<f16>();
            // A non-short-circuit reduction lets LLVM check several
            // values together, while this chunk is still in cache.
            ensure!(
                half.iter().fold(true, |valid, x| valid & x.is_finite()),
                "non-finite GGML weights"
            );
            half.convert_to_f32_slice(chunk);
        }
    }
    Ok(data)
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[derive(Default, Debug)]
pub(super) enum Packed {
    #[default]
    Empty,
    Half(Vec<u16>),
    Quant {
        dtype: usize,
        data: Vec<u8>,
    },
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
impl Packed {
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    pub fn elements(&self) -> usize {
        match self {
            Self::Half(x) => x.len(),
            Self::Quant { dtype, data } => data.len() / block_bytes(*dtype) * 32,
            Self::Empty => 0,
        }
    }

    pub fn bytes(&self) -> &[u8] {
        match self {
            Self::Half(x) => bytemuck::cast_slice(x),
            Self::Quant { data, .. } => data,
            Self::Empty => &[],
        }
    }

    pub fn expand(&self) -> Vec<f32> {
        match self {
            Self::Half(x) => {
                let mut out = vec![0.; x.len()];
                x.reinterpret_cast::<f16>().convert_to_f32_slice(&mut out);
                out
            }
            Self::Quant { dtype, data } => expand(data, *dtype),
            Self::Empty => Vec::new(),
        }
    }
}

pub(super) enum Load {
    Full,
    Languages,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    Compact {
        fallback: bool,
    },
}

pub(super) fn load(mut reader: impl Read, filename: &str, mode: Load) -> Result<Weights> {
    let detect = matches!(mode, Load::Languages);
    let profile = monarr_probe::decode::SpeechModel::from_filename(filename)
        .filter(|_| filename.ends_with(".bin"))
        .ok_or_else(|| anyhow::anyhow!("unsupported GGML model"))?;
    let mut header = [0u32; 12];
    for v in &mut header {
        *v = word(&mut reader)? as u32;
    }
    let matrix_type = profile
        .ggml_matrix_type(&header)
        .ok_or_else(|| anyhow::anyhow!("unsupported GGML header or precision"))?;
    let (width, layers, decoder_layers, mels, tokens) = (
        profile.width,
        profile.encoder_layers,
        profile.decoder_layers,
        profile.mels,
        profile.tokens,
    );
    let mut expected = schema(width, layers, decoder_layers, mels, tokens);
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        let bytes = if matches!(mode, Load::Compact { fallback: false }) {
            storage_bytes(&expected, matrix_type)
        } else {
            // Reserve enough memory to run or recover entirely on the CPU.
            storage_bytes(&expected, 0) + super::cpu_workspace(width, decoder_layers)
        };
        super::check_memory(bytes)?;
    }
    ensure!(
        word(&mut reader)? == mels && word(&mut reader)? == 201,
        "invalid mel filterbank"
    );
    let filters = Some(read_float(&mut reader, mels * 201, 0)?);
    let count = word(&mut reader)?;
    ensure!(count == 50257, "expected multilingual Whisper vocabulary");
    let mut vocab = Vec::with_capacity(if detect { 0 } else { count });
    let mut skipped = [0; 512];
    for index in 0..count {
        let len = word(&mut reader)?;
        // Multilingual whisper.cpp stores an empty end-of-vocabulary marker.
        ensure!(
            (1..=512).contains(&len) || (index == 50256 && len == 0),
            "invalid token length"
        );
        if detect {
            reader.read_exact(&mut skipped[..len])?;
        } else {
            vocab.push(bytes(&mut reader, len)?);
        }
    }
    let mut tensors = HashMap::new();
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    let mut staged = HashMap::new();
    while !expected.is_empty() {
        let dims = word(&mut reader)?;
        let name_len = word(&mut reader)?;
        let dtype = word(&mut reader)?;
        ensure!(
            (1..=3).contains(&dims)
                && (1..=128).contains(&name_len)
                && (dtype <= 1 || dtype == matrix_type),
            "bad GGML tensor descriptor"
        );
        let mut shape = (0..dims)
            .map(|_| word(&mut reader))
            .collect::<Result<Vec<_>>>()?;
        shape.reverse();
        let name = String::from_utf8(bytes(&mut reader, name_len)?)?;
        let (mapped, want) = expected
            .remove(&name)
            .ok_or_else(|| anyhow::anyhow!("unexpected or duplicate GGML tensor"))?;
        if name.starts_with("encoder.conv") && name.ends_with(".bias") && shape == [width, 1] {
            shape.pop();
        }
        ensure!(shape == want, "incorrect tensor shape for {name}");
        let matrix = shape.len() == 2 && name.ends_with(".weight");
        if matrix {
            ensure!(dtype == matrix_type, "mixed GGML matrix formats");
        } else {
            ensure!(dtype <= 1, "unsupported quantized bias or convolution");
        }
        let n = shape.iter().product::<usize>();
        let rotate = tokens == 51866 && name == "decoder.token_embedding.weight";
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if matches!(mode, Load::Compact { .. }) && matrix && dtype != 0 {
            let packed = if dtype == 1 {
                // Apple Silicon and GGML both use little-endian binary16.
                let mut raw = vec![0u16; n];
                reader.read_exact(bytemuck::cast_slice_mut(&mut raw))?;
                ensure!(
                    raw.iter().fold(true, |v, x| v & (x & 0x7c00 != 0x7c00)),
                    "non-finite GGML weights"
                );
                if rotate {
                    raw[50358 * width..].rotate_left(width);
                }
                Packed::Half(raw)
            } else {
                let mut blocks = Vec::new();
                unpack_blocks::<true>(&mut reader, n, dtype, &mut blocks)?;
                if rotate {
                    let stride = width / 32 * block_bytes(dtype);
                    blocks[50358 * stride..].rotate_left(stride);
                }
                Packed::Quant {
                    dtype,
                    data: blocks,
                }
            };
            staged.insert(mapped.clone(), packed);
            tensors.insert(mapped, Vec::new());
            continue;
        }
        let mut read = |size| {
            if dtype <= 1 {
                read_float(&mut reader, size, dtype)
            } else {
                unpack(&mut reader, size, dtype)
            }
        };
        let mut data = if detect && name == "decoder.token_embedding.weight" {
            // Validate every value, including unused text tokens, in bounded
            // chunks. Keep only the rows needed by the Base classifier.
            ensure!(profile.kind == 2, "multilingual Base model required");
            let rows = super::language_rows(tokens)?;
            let wanted = (rows.start - 1) * width..rows.end * width;
            let mut selected = Vec::with_capacity(wanted.len());
            const CHUNK: usize = 1 << 17;
            for start in (0..n).step_by(CHUNK) {
                let end = (start + CHUNK).min(n);
                let part = read(end - start)?;
                if start < wanted.end && end > wanted.start {
                    selected.extend_from_slice(
                        &part[wanted.start.saturating_sub(start)..wanted.end.min(end) - start],
                    );
                }
            }
            selected
        } else {
            read(n)?
        };
        if rotate {
            // V3 adds Cantonese at 50358, shifting the task and timestamp
            // tokens by one. The decoder uses the older task IDs. Move Cantonese to
            // the final slot in the tied input/output matrix, retaining it
            // for language detection while restoring the exact task rows.
            let row = data.len() / tokens;
            data[50358 * row..].rotate_left(row);
        }
        tensors.insert(mapped, data);
    }
    ensure!(reader.read(&mut [0])? == 0, "trailing GGML data");
    Ok(Weights {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        staged,
        tensors,
        vocab,
        filters,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checked_block(bytes: &[u8], dtype: usize) -> Vec<f32> {
        let expected = unpack(bytes, 32, dtype).unwrap();
        let mut packed = Vec::new();
        let dense = unpack_blocks::<true>(bytes, 32, dtype, &mut packed).unwrap();
        assert!(dense.is_empty());
        assert_eq!(packed.len(), block_bytes(dtype));
        assert_eq!(&packed[..2], &bytes[..2]);
        let header = if matches!(dtype, 3 | 7) { 4 } else { 2 };
        assert_eq!(&packed[4..], &bytes[header..]);
        let minimum = match dtype {
            3 | 7 => [bytes[2], bytes[3]],
            8 => f16::NEG_ZERO.to_le_bytes(),
            _ => [0, 0],
        };
        assert_eq!(packed[2..4], minimum);
        let restored = expand(&packed, dtype);
        assert!(restored
            .iter()
            .map(|x| x.to_bits())
            .eq(expected.iter().map(|x| x.to_bits())));
        expected
    }

    #[test]
    fn compact_checks_actual_codes_when_the_scale_is_large() {
        let mut b = [0u8; 34];
        b[..2].copy_from_slice(&f16::MIN.to_le_bytes());
        b[2] = 1;
        checked_block(&b, 8);
        b[33] = 2;
        assert!(unpack_blocks::<true>(&b[..], 32, 8, &mut Vec::new()).is_err());
        assert!(unpack_blocks::<true>(&b[..33], 32, 8, &mut Vec::new()).is_err());
    }

    #[test]
    fn compact_recovery_preserves_batch_boundaries() {
        let mut data = vec![0u8; 24 * 4097];
        data[24 * 4096 + 2..24 * 4096 + 4].copy_from_slice(&f16::ONE.to_le_bytes());
        let mut packed = Vec::new();
        unpack_blocks::<true>(&data[..], 32 * 4097, 7, &mut packed).unwrap();
        assert_eq!(expand(&packed, 7), unpack(&data[..], 32 * 4097, 7).unwrap());
        data[24 * 4096 + 2..24 * 4096 + 4].copy_from_slice(&f16::NAN.to_le_bytes());
        assert!(unpack_blocks::<true>(&data[..], 32 * 4097, 7, &mut Vec::new()).is_err());
    }

    #[test]
    fn ggml_layout_requires_all_layers_and_matching_types() {
        assert_eq!(schema(512, 6, 6, 80, 51865).len(), 11 + 6 * (15 + 24));
        assert_eq!(schema(768, 12, 12, 80, 51865).len(), 11 + 12 * (15 + 24));
        assert_eq!(schema(1280, 32, 4, 128, 51866).len(), 587);
        let header = [
            0x67676d6c_u32,
            51865,
            1500,
            512,
            8,
            6,
            448,
            512,
            8,
            6,
            80,
            1,
        ];
        let data = header
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>();
        let short = load(&data[..], "ggml-base.bin", Load::Full).unwrap_err();
        assert_eq!(
            short.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
        assert!(load(&data[..], "ggml-small.bin", Load::Full)
            .unwrap_err()
            .to_string()
            .contains("header"));
    }

    #[test]
    fn ggml_rejects_non_finite_weights_across_batch_boundaries() {
        let mut data = vec![0; 65536 * 2];
        data.extend_from_slice(&f16::INFINITY.to_le_bytes());
        assert!(read_float(&mut &data[..], 65537, 1).is_err());
        assert!(read_float(&mut &f32::NAN.to_le_bytes()[..], 1, 0).is_err());
        let mut block = [0; 24];
        block[2..4].copy_from_slice(&f16::NAN.to_le_bytes());
        assert!(unpack(&block[..], 32, 7).is_err());
    }

    #[test]
    fn ggml_q5_block_orders_both_halves_and_signs() {
        let mut bytes = [0u8; 22];
        bytes[..2].copy_from_slice(&f16::from_f32(0.5).to_le_bytes());
        bytes[2..6].copy_from_slice(&0x80000001u32.to_le_bytes());
        bytes[6] = 0xf1;
        bytes[21] = 0x20;
        let raw = checked_block(&bytes, 6);
        let value = |i: usize| raw[i];
        assert_eq!(
            (value(0), value(1), value(16), value(31)),
            (0.5, -8., -0.5, 1.)
        );
        assert!(unpack(&bytes[..21], 32, 6).is_err());
    }

    #[test]
    fn ggml_affine_and_signed_blocks_are_bounded_and_exact() {
        for (dtype, size, low, high) in [
            (2, 18, -3.5, 3.5),
            (3, 20, -1.5, 5.5),
            (7, 24, 6.5, 5.5),
            (8, 34, -64., 63.5),
        ] {
            let mut b = vec![0u8; size];
            b[..2].copy_from_slice(&f16::from_f32(0.5).to_le_bytes());
            if dtype == 3 || dtype == 7 {
                b[2..4].copy_from_slice(&f16::from_f32(-2.).to_le_bytes());
            }
            if dtype == 7 {
                b[4] = 1;
            }
            if dtype == 8 {
                b[2] = 128;
                b[18] = 127;
            } else {
                b[size - 16] = 0xf1;
            }
            let raw = checked_block(&b, dtype);
            assert_eq!((raw[0], raw[16]), (low, high));
            assert!(unpack(&b[..size - 1], 32, dtype).is_err());
            assert!(unpack(&b[..], 31, dtype).is_err());
            b[..2].copy_from_slice(&f16::NAN.to_le_bytes());
            assert!(unpack(&b[..], 32, dtype).is_err());
            assert!(unpack_blocks::<true>(&b[..], 32, dtype, &mut Vec::new()).is_err());
        }
    }
}
