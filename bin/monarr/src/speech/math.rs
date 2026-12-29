//! Arithmetic shared by the audio and text transformers. The inner loops
//! operate on a fixed number of independent lanes so LLVM can vectorize them.
use super::{
    matrix,
    model::{Linear, Norm},
};
#[cfg(not(target_os = "macos"))]
use rayon::prelude::*;

pub const HEAD: usize = 64;
pub const SCALE: f32 = 0.125; // 1 / sqrt(64)

// A bitwise reduction checks even the final partial vector of a tensor.
pub fn all_finite(x: &[f32]) -> bool {
    x.iter().fold(true, |valid, v| valid & v.is_finite())
}

#[inline]
pub fn dot(a: &[f32], b: &[f32]) -> f32 {
    debug_assert_eq!(a.len(), b.len());
    let (a, ar) = a.as_chunks::<16>();
    let (b, br) = b.as_chunks::<16>();
    let mut lanes = [0.; 16];
    for (x, y) in a.iter().zip(b) {
        for i in 0..16 {
            lanes[i] += x[i] * y[i];
        }
    }
    lanes.iter().sum::<f32>() + ar.iter().zip(br).map(|(x, y)| x * y).sum::<f32>()
}

pub fn add(a: &mut [f32], b: &[f32]) {
    debug_assert_eq!(a.len(), b.len());
    for (x, y) in a.iter_mut().zip(b) {
        *x += y;
    }
}

// Softmax subtracts its maximum, so the exponential is only needed for
// non-positive inputs. Split x into n*ln(2) + r with |r| <= ln(2)/2. Two
// constants keep the reduction accurate for large negative inputs. Values
// below -87 contribute less than 2e-38, even before normalization.
#[inline]
fn exp_neg(x: f32) -> f32 {
    let x = x.max(-87.);
    let n = (x * std::f32::consts::LOG2_E).round_ties_even();
    let r = (x - n * 0.693_145_75) - n * 1.428_606_8e-6;
    let scale = f32::from_bits(((n as i32 + 127) as u32) << 23);
    let tail = 1. / 24. + r * (1. / 120. + r * (1. / 720. + r / 5040.));
    scale * (1. + r * (1. + r * (0.5 + r * (1. / 6. + r * tail))))
}

pub fn gelu(x: &mut [f32]) {
    for v in x {
        // GELU's tanh approximation written as x * sigmoid(2u).
        let z = *v * (1.595_769_2 + 0.071_354_814 * *v * *v);
        let e = exp_neg(-z.abs());
        *v *= (if z >= 0. { 1. } else { e }) / (1. + e);
    }
}

pub fn softmax(row: &mut [f32]) {
    let peak = row.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    // Keep independent partial sums and include the final partial row.
    let (chunks, tail) = row.as_chunks_mut::<16>();
    let mut sums = [0.; 16];
    for x in chunks {
        for j in 0..16 {
            x[j] = exp_neg((x[j] - peak) * SCALE);
            sums[j] += x[j];
        }
    }
    let mut total = sums.iter().sum::<f32>();
    for v in tail {
        *v = exp_neg((*v - peak) * SCALE);
        total += *v;
    }
    let factor = total.recip();
    for v in row {
        *v *= factor;
    }
}

impl Norm {
    pub fn apply(&self, x: &[f32]) -> Vec<f32> {
        let n = self.scale.len();
        let mut out = vec![0.; x.len()];
        for (src, dst) in x.chunks_exact(n).zip(out.chunks_exact_mut(n)) {
            let mean = src.iter().sum::<f32>() / n as f32;
            for (d, v) in dst.iter_mut().zip(src) {
                *d = v - mean;
            }
            let inv = (dot(dst, dst) / n as f32 + 1e-5).sqrt().recip();
            for ((v, w), b) in dst.iter_mut().zip(&self.scale).zip(&self.bias) {
                *v = *v * inv * w + b;
            }
        }
        out
    }
}

impl Linear {
    pub fn project(&self, x: &[f32], rows: usize) -> Vec<f32> {
        let input = x.len() / rows;
        let output = self.weights.len() / input;
        let mut out = vec![0.; rows * output];
        if rows == 1 {
            gemv(x, &self.weights, &mut out);
        } else {
            matrix::matmul(x, &self.weights, &mut out, rows, input, output, true);
        }
        if !self.bias.is_empty() {
            for y in out.chunks_exact_mut(output) {
                add(y, &self.bias);
            }
        }
        out
    }
}

#[cfg(target_os = "macos")]
pub fn gemv(x: &[f32], weights: &[f32], out: &mut [f32]) {
    matrix::matvec(x, weights, out, false);
}

#[cfg(not(target_os = "macos"))]
pub fn gemv(x: &[f32], weights: &[f32], out: &mut [f32]) {
    let width = x.len();
    debug_assert_eq!(weights.len(), out.len() * width);
    let apply = |(ys, ws): (&mut [f32], &[f32])| {
        for (y, row) in ys.iter_mut().zip(ws.chunks_exact(width)) {
            *y = dot(row, x);
        }
    };
    if weights.len() < 512 * 1024 || rayon::current_num_threads() < 2 {
        apply((out, weights));
    } else {
        out.par_chunks_mut(256)
            .zip(weights.par_chunks(256 * width))
            .for_each(apply);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_functions_follow_reference() {
        for i in 0..=87000 {
            let x = -(i as f32) / 1000.;
            let exact = x.exp();
            assert!((exp_neg(x) - exact).abs() <= 3e-7 * exact);
        }
        let mut x = (-4000..=4000).map(|n| n as f32 / 200.).collect::<Vec<_>>();
        let mut expected = x.clone();
        for v in &mut expected {
            *v *= 0.5 * (1. + (0.797_884_6 * *v * (1. + 0.044715 * *v * *v)).tanh());
        }
        gelu(&mut x);
        assert!(x.iter().zip(expected).all(|(a, b)| (a - b).abs() < 2e-6));
        let mut row = [-2000., 8., 8., 0.];
        softmax(&mut row);
        assert!((row.iter().sum::<f32>() - 1.).abs() < 2e-7);
        assert!((row[1] - 1. / (2. + (-1f32).exp())).abs() < 2e-7);
    }
}
