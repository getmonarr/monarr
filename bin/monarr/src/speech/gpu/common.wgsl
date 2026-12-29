@group(0) @binding(0) var<storage, read> w: array<vec4<f32>>;
@group(0) @binding(1) var<storage, read_write> x: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> matrices: array<vec4<u32>>;
struct Params { a: vec4u, b: vec4u, c: vec4u, d: vec4u }
var<immediate> p: Params;

fn gelu(v: vec4<f32>) -> vec4<f32> {
    // A direct tanh can overflow on Metal for high-magnitude activations.
    let z = v * (vec4f(1.5957692) + 0.071354814 * v * v);
    let e = exp(-min(abs(z), vec4f(87.0)));
    return v * select(e, vec4f(1.0), z >= vec4f(0.0)) / (vec4f(1.0) + e);
}

// Specialize at pipeline creation. Only the original matrix storage changes.
// All formats feed identical f32 values to the same sequence of dot products.
// 0 = dense, 1 = F16. Other values are validated GGML tensor types.
override matrix_type: u32 = 0u;

fn matrix_word(at: u32) -> u32 {
    return matrices[at / 4u][at % 4u];
}

fn matrix(i: u32) -> vec4f {
    if matrix_type > 1u {
        if matrix_type == 8u {
            let block = i / 8u;
            let affine = unpack2x16float(matrix_word(9u * block));
            let q = unpack4xI8(matrix_word(i + block + 1u));
            return vec4f(q) * affine.x + affine.y;
        }
        // Q4/Q5 store quads 0..3 and 4..7 in the low and high nibbles
        // of the same four words, following the affine pair and Q5 bitmap.
        let five = matrix_type == 6u || matrix_type == 7u;
        let stride = select(5u, 6u, five);
        let block = (i / 8u) * stride;
        let affine = unpack2x16float(matrix_word(block));
        let pairs = matrix_word(block + (stride - 4u) + (i & 3u));
        var codes = (pairs >> (i & 4u)) & 0x0f0f0f0fu;
        if five {
            let bits = (matrix_word(block + 1u) >> (4u * (i & 7u))) & 15u;
            // Shift copies by 4, 11, 18 and 25 bits, then retain bit 4
            // of each byte. The four-bit copies cannot overlap.
            codes |= (bits * 0x02040810u) & 0x10101010u;
        }
        let origin = select(select(8i, 16i, five), 0i, (matrix_type & 1u) != 0u);
        let q = unpack4xI8(codes) - vec4i(origin);
        return vec4f(q) * affine.x + affine.y;
    }
    if matrix_type == 1u {
        let packed = matrices[i / 2u];
        let pair = select(packed.xy, packed.zw, (i & 1u) != 0u);
        return vec4f(unpack2x16float(pair.x), unpack2x16float(pair.y));
    }
    return bitcast<vec4f>(matrices[i]);
}
