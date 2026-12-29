//! Whisper's acoustic tower. Evaluate every position in a 30-second window,
//! including the padding used when these checkpoints were trained.
use super::{
    math::{add, gelu, softmax, HEAD},
    matrix::matmul_serial,
    model::{Attention, Block, Linear, Model},
};
use anyhow::{ensure, Result};
use rayon::prelude::*;

pub const STEPS: usize = 1500;

impl Model {
    pub(super) fn features(&self, audio: &[f32]) -> Result<Vec<f32>> {
        ensure!(
            !audio.is_empty() && audio.len() <= 480_000,
            "invalid speech window"
        );
        let mut padded = vec![0.; 480_000];
        padded[..audio.len()].copy_from_slice(audio);
        let mel = self
            .mel
            .compute(&padded)
            .map_err(|e| anyhow::anyhow!("speech features: {e}"))?;
        let width = self.width;
        let mut x = convolve(&self.conv[0], &mel, 1);
        x = convolve(&self.conv[1], &x, 2);
        ensure!(
            x.len() == STEPS * width,
            "invalid speech feature dimensions"
        );
        add(&mut x, &self.positions);
        Ok(x)
    }

    pub fn encode(&self, audio: &[f32]) -> Result<Vec<f32>> {
        let mut x = self.features(audio)?;
        for layer in &self.encoder {
            let norm = layer.attention.norm.apply(&x);
            let mixed = layer.attention.mix_heads(&norm);
            add(&mut x, &layer.attention.output.project(&mixed, STEPS));
            layer.feed_forward(&mut x, STEPS);
        }
        let result = self.post.apply(&x);
        ensure!(super::math::all_finite(&result), "invalid speech features");
        Ok(result)
    }
}

impl Block {
    pub fn feed_forward(&self, x: &mut [f32], rows: usize) {
        let mut hidden = self.up.project(&self.norm.apply(x), rows);
        gelu(&mut hidden);
        add(x, &self.down.project(&hidden, rows));
    }
}

// Flatten the three samples for each input channel in checkpoint order.
// The first and last convolution taps read zero outside the input.
fn convolve(layer: &Linear, input: &[f32], stride: usize) -> Vec<f32> {
    let n = layer.weights.len() / (layer.bias.len() * 3);
    let steps = input.len() / n;
    let rows = steps.div_ceil(stride);
    let mut taps = vec![0.; rows * 3 * n];
    for (i, dst) in taps.chunks_exact_mut(3 * n).enumerate() {
        let t = i * stride;
        let cur = &input[t * n..(t + 1) * n];
        for (tap, &v) in dst.as_chunks_mut::<3>().0.iter_mut().zip(cur) {
            tap[1] = v;
        }
        if t > 0 {
            for (tap, &v) in dst
                .as_chunks_mut::<3>()
                .0
                .iter_mut()
                .zip(&input[(t - 1) * n..])
            {
                tap[0] = v;
            }
        }
        if t + 1 < steps {
            for (tap, &v) in dst
                .as_chunks_mut::<3>()
                .0
                .iter_mut()
                .zip(&input[(t + 1) * n..])
            {
                tap[2] = v;
            }
        }
    }
    let mut result = layer.project(&taps, rows);
    gelu(&mut result);
    result
}

// The attention kernel visits every step of one head in order. Collect
// contiguous 64-channel rows once instead of striding through the whole tower.
pub fn by_head(x: &[f32], steps: usize) -> Vec<f32> {
    let width = x.len() / steps;
    let mut heads = vec![0.; x.len()];
    for (h, dst) in heads.chunks_exact_mut(steps * HEAD).enumerate() {
        for (row, src) in dst
            .as_chunks_mut::<HEAD>()
            .0
            .iter_mut()
            .zip(x.chunks_exact(width))
        {
            row.copy_from_slice(&src[h * HEAD..(h + 1) * HEAD]);
        }
    }
    heads
}

impl Attention {
    fn mix_heads(&self, input: &[f32]) -> Vec<f32> {
        let width = input.len() / STEPS;
        let mut result = by_head(&self.query.project(input, STEPS), STEPS);
        let keys = by_head(&self.key.project(input, STEPS), STEPS);
        let values = by_head(&self.value.project(input, STEPS), STEPS);
        // Each worker needs only a tile of scores. No T x T matrix per head.
        const TILE: usize = 96;
        const PER_HEAD: usize = HEAD * STEPS;
        result.par_chunks_mut(PER_HEAD).enumerate().for_each_init(
            || vec![0.; TILE * STEPS],
            |scratch, (h, dst)| {
                let range = h * PER_HEAD..(h + 1) * PER_HEAD;
                let k = &keys[range.clone()];
                let v = &values[range];
                // Once the scores are computed the tile no longer needs its queries.
                for tile in dst.chunks_mut(TILE * HEAD) {
                    let rows = tile.len() / HEAD;
                    let scores = &mut scratch[..rows * STEPS];
                    matmul_serial(tile, k, scores, rows, HEAD, STEPS, true);
                    for row in scores.as_chunks_mut::<STEPS>().0 {
                        softmax(row);
                    }
                    matmul_serial(scores, v, tile, rows, STEPS, HEAD, false);
                }
            },
        );
        let mut mixed = keys;
        for (h, src) in result.as_chunks::<PER_HEAD>().0.iter().enumerate() {
            for (row, y) in src
                .as_chunks::<HEAD>()
                .0
                .iter()
                .zip(mixed.chunks_exact_mut(width))
            {
                y[h * HEAD..(h + 1) * HEAD].copy_from_slice(row);
            }
        }
        mixed
    }
}
