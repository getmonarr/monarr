// One Apple SIMD group owns a full frame. Compute the variance around
// the measured mean, preserving precision when channels nearly agree.
@compute @workgroup_size(32)
fn enc_norm(@builtin(workgroup_id) g: vec3u, @builtin(local_invocation_index) lane: u32) {
    let n = p.b.x / 4u;
    let src = p.a.x / 4u + g.x * n;
    let dst = p.a.w / 4u + g.x * n;
    var total = vec4f(0.0);
    for (var i = lane; i < n; i += 32u) {
        total += x[src + i];
    }
    let mean = subgroupAdd(dot(total, vec4f(1.0))) / f32(p.b.x);
    var variance = 0.0;
    for (var i = lane; i < n; i += 32u) {
        let v = x[src + i] - mean;
        variance += dot(v, v);
    }
    let inv = inverseSqrt(subgroupAdd(variance) / f32(p.b.x) + 1e-5);
    for (var i = lane; i < n; i += 32u) {
        let scale = w[p.a.y / 4u + i];
        let bias = w[p.a.z / 4u + i];
        x[dst + i] = (x[src + i] - mean) * inv * scale + bias;
    }
}

// One 64 × 64 output tile. A and B have 16 input channels per panel.
// Each lane reuses one B matrix for four rows in each half of the tile.
var<workgroup> enc_a: array<vec4f, 256>;
var<workgroup> enc_b: array<mat4x4f, 64>;

fn enc_store(dst: u32, op: u32, v: vec4f) {
    if op == 1u {
        x[dst] += v;
    } else if op == 2u {
        x[dst] = gelu(v);
    } else {
        x[dst] = v;
    }
}

@compute @workgroup_size(16, 8)
fn enc_mul(@builtin(workgroup_id) g: vec3u, @builtin(local_invocation_id) id: vec3u,
           @builtin(local_invocation_index) tid: u32) {
    // All pitches here count vec4s. Attention uses row-major Q/K/V with
    // adjacent heads, but scores are packed as [head, query, key].
    let m = p.b.x;
    let k = p.b.y / 4u;
    let n = p.b.z / 4u;
    let op = p.b.w;
    let d = p.c.x / 4u;
    let head = g.z * 16u;
    let a_stride = select(k, d, op == 3u);
    let c_stride = select(n, d, op == 4u);
    let a = p.a.x / 4u + select(head, g.z * m * k, op == 4u);
    let b = p.a.y / 4u + head;
    let c = p.a.z / 4u + select(head, g.z * m * n, op == 3u);
    let row = g.y * 64u;
    let col = g.x * 16u;
    var s0 = vec4f(0.0);
    var s1 = vec4f(0.0);
    var s2 = vec4f(0.0);
    var s3 = vec4f(0.0);
    var s4 = vec4f(0.0);
    var s5 = vec4f(0.0);
    var s6 = vec4f(0.0);
    var s7 = vec4f(0.0);
    for (var base = 0u; base < k; base += 4u) {
        let r = row + tid / 4u;
        let t = base + tid % 4u;
        var top = vec4f(0.0);
        var bottom = vec4f(0.0);
        if r < m && t < k {
            let src = a + r * a_stride + t;
            top = x[src];
            if r + 32u < m {
                bottom = x[src + 32u * a_stride];
            }
        }
        enc_a[tid] = top;
        enc_a[tid + 128u] = bottom;
        if tid < 64u {
            let j = col + tid / 4u;
            var bv: mat4x4f;
            if j < n && t < k {
                if op == 4u {
                    // Scores times V. The four rows are successive time steps.
                    let off = b + 4u * t * d + j;
                    bv = mat4x4f(x[off], x[off+d], x[off+2u*d], x[off+3u*d]);
                } else if op == 3u {
                    let off = b + 4u * j * d + t;
                    bv = transpose(mat4x4f(x[off], x[off+d], x[off+2u*d], x[off+3u*d]));
                } else {
                    let off = b + 4u * j * k + t;
                    if matrix_type != 0u {
                        bv = transpose(mat4x4f(matrix(off), matrix(off+k), matrix(off+2u*k), matrix(off+3u*k)));
                    } else {
                        bv = transpose(mat4x4f(w[off], w[off+k], w[off+2u*k], w[off+3u*k]));
                    }
                }
            }
            // Adjacent lanes consume adjacent output columns.
            enc_b[16u * (tid % 4u) + tid / 4u] = bv;
        }
        workgroupBarrier();
        for (var i = 0u; i < 4u; i++) {
            let tile = enc_b[16u * i + id.x];
            let j = 16u * id.y + i;
            s0 += tile * enc_a[j];
            s1 += tile * enc_a[j + 4u];
            s2 += tile * enc_a[j + 8u];
            s3 += tile * enc_a[j + 12u];
            s4 += tile * enc_a[j + 128u];
            s5 += tile * enc_a[j + 132u];
            s6 += tile * enc_a[j + 136u];
            s7 += tile * enc_a[j + 140u];
        }
        workgroupBarrier();
    }
    let r = row + 4u * id.y;
    let j = col + id.x;
    // Frame count, batch lengths and all channel counts are multiples of four.
    if r < m && j < n {
        var bias = vec4f(0.0);
        if p.a.w != 0xffffffffu {
            bias = w[p.a.w / 4u + j];
        }
        let dst = c + r * c_stride + j;
        enc_store(dst, op, s0 + bias);
        enc_store(dst + c_stride, op, s1 + bias);
        enc_store(dst + 2u*c_stride, op, s2 + bias);
        enc_store(dst + 3u*c_stride, op, s3 + bias);
        if r + 32u < m {
            let lower = dst + 32u * c_stride;
            enc_store(lower, op, s4 + bias);
            enc_store(lower + c_stride, op, s5 + bias);
            enc_store(lower + 2u*c_stride, op, s6 + bias);
            enc_store(lower + 3u*c_stride, op, s7 + bias);
        }
    }
}

// Scores are packed in contiguous rows of 1500 frames. Each lane owns its
// strided elements for all three passes, including the final partial group.
@compute @workgroup_size(32)
fn enc_softmax(@builtin(workgroup_id) g: vec3u, @builtin(local_invocation_index) lane: u32) {
    let start = p.a.x / 4u + g.x * 375u;
    var hi = vec4f(-1e20);
    for (var i = lane; i < 375u; i += 32u) {
        hi = max(hi, x[start + i]);
    }
    let peak = subgroupMax(max(max(hi.x, hi.y), max(hi.z, hi.w)));
    var total = vec4f(0.0);
    for (var i = lane; i < 375u; i += 32u) {
        let e = exp((x[start + i] - peak) * 0.125);
        total += e;
        x[start + i] = e;
    }
    let inv = 1.0 / subgroupAdd(dot(total, vec4f(1.0)));
    for (var i = lane; i < 375u; i += 32u) {
        x[start + i] *= inv;
    }
}
