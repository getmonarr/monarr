//! Dense row-major projections and attention. Keep scheduling on the speech
//! worker's Rayon pool, with one matrix multiplication per worker at a time.
use ndarray::{linalg::general_mat_mul, ArrayView2, ArrayViewMut2};
use rayon::prelude::*;

/// Overwrite C with A[M,K] times B[K,N], or the transpose of B[N,K].
/// Use this entry point for attention heads that already run in parallel.
pub(super) fn matmul_serial(
    a: &[f32],
    b: &[f32],
    out: &mut [f32],
    m: usize,
    k: usize,
    n: usize,
    transpose_b: bool,
) {
    let a = ArrayView2::from_shape((m, k), a).expect("left matrix shape");
    // Swapping the view's strides avoids copying or transposing the weights.
    let b = if transpose_b {
        ArrayView2::from_shape((n, k), b)
            .expect("weight matrix shape")
            .reversed_axes()
    } else {
        ArrayView2::from_shape((k, n), b).expect("right matrix shape")
    };
    let mut c = ArrayViewMut2::from_shape((m, n), out).expect("output matrix shape");
    general_mat_mul(1.0, &a, &b, 0.0, &mut c);
}

/// Parallelize large projections over disjoint output rows. Splitting the
/// reduction dimension would change the summation order with the thread count.
pub(super) fn matmul(
    a: &[f32],
    b: &[f32],
    out: &mut [f32],
    m: usize,
    k: usize,
    n: usize,
    transpose_b: bool,
) {
    let threads = rayon::current_num_threads();
    if threads < 2 || m < 64 || m.saturating_mul(n).saturating_mul(k) < 1_000_000 {
        return matmul_serial(a, b, out, m, k, n, transpose_b);
    }
    assert_eq!(m.checked_mul(k), Some(a.len()));
    assert_eq!(m.checked_mul(n), Some(out.len()));
    let rows = m.div_ceil(threads).next_multiple_of(8).max(64);
    out.par_chunks_mut(rows * n)
        .zip(a.par_chunks(rows * k))
        .for_each(|(c, a)| matmul_serial(a, b, c, c.len() / n, k, n, transpose_b));
}

// A single matrix-vector call is faster than repeatedly dispatching small
// row groups. The transposed view applies attention to the cached values.
#[cfg(target_os = "macos")]
pub(super) fn matvec(x: &[f32], weights: &[f32], out: &mut [f32], transpose: bool) {
    use ndarray::{linalg::general_mat_vec_mul, ArrayView1, ArrayViewMut1};
    let w = if transpose {
        ArrayView2::from_shape((x.len(), out.len()), weights)
            .expect("transposed projection shape")
            .reversed_axes()
    } else {
        ArrayView2::from_shape((out.len(), x.len()), weights).expect("projection shape")
    };
    general_mat_vec_mul(
        1.,
        &w,
        &ArrayView1::from(x),
        0.,
        &mut ArrayViewMut1::from(out),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projections_and_attention_overwrite_partial_tiles() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        pool.install(|| {
            for (m, k, n) in [(1, 5, 3), (6, 0, 7), (15, 11, 17), (137, 95, 97)] {
                let values = |len| (0..len).map(|i| (i % 19) as f32 - 9.0).collect::<Vec<_>>();
                let a = values(m * k);
                let b = values(k * n);
                for transpose in [false, true] {
                    let mut out = vec![f32::NAN; m * n];
                    matmul(&a, &b, &mut out, m, k, n, transpose);
                    for i in 0..m {
                        for j in 0..n {
                            let expected: f32 = (0..k)
                                .map(|r| {
                                    let offset = if transpose { j * k + r } else { r * n + j };
                                    a[i * k + r] * b[offset]
                                })
                                .sum();
                            assert_eq!(out[i * n + j], expected);
                        }
                    }
                }
            }
        });
    }
}
