// Each subgroup owns one row. The largest model has 1280 channels,
// or ten four-component vectors per lane.
@compute @workgroup_size(32)
fn dec_norm(@builtin(subgroup_invocation_id) lane: u32) {
    let n = p.a.x;
    let count = n / 128u;
    let state = p.a.y / 4u;
    var word = p.b.z / 4u;
    if p.b.y != 0u && p.c.x != 0u {
        let prediction = min(u32(x[p.c.x].x), p.c.y - 1u);
        word += prediction * (n / 4u);
    }
    var row: array<vec4<f32>, 10>;
    var total = 0.0;
    for (var j = 0u; j < count; j++) {
        let i = lane + 32u * j;
        if p.b.y != 0u {
            row[j] = matrix(word + i) + w[p.b.w / 4u + i];
            x[state + i] = row[j];
        } else {
            row[j] = x[state + i];
        }
        total += dot(row[j], vec4<f32>(1.0));
    }
    let mean = subgroupAdd(total) / f32(n);
    var squares = 0.0;
    for (var j = 0u; j < count; j++) {
        row[j] -= vec4<f32>(mean);
        squares += dot(row[j], row[j]);
    }
    let inv = inverseSqrt(subgroupAdd(squares) / f32(n) + 1e-5);
    for (var j = 0u; j < count; j++) {
        let i = lane + 32u * j;
        x[p.a.z / 4u + i] = row[j] * inv * w[p.a.w / 4u + i] + w[p.b.x / 4u + i];
    }
}

// One subgroup owns four adjacent rows and writes a single packed result.
// Clamp the ignored logits in the last vector to the last vocabulary row.
@compute @workgroup_size(32)
fn dec_project(@builtin(workgroup_id) g: vec3<u32>,
               @builtin(subgroup_invocation_id) lane: u32) {
    let dst = select(p.b, select(p.c,p.d,g.y == 2u),g.y != 0u);
    let cols = p.a.y / 4u;
    let rows = min(vec4<u32>(4u * g.x) + vec4<u32>(0u, 1u, 2u, 3u), vec4<u32>(p.a.z - 1u));
    let base = vec4<u32>(dst.y / 4u) + rows * cols;
    var acc = vec4<f32>(0.0);
    for (var i = lane; i < cols; i += 32u) {
        let v = x[p.a.x / 4u + i];
        acc += vec4<f32>(dot(matrix(base.x + i), v), dot(matrix(base.y + i), v),
                         dot(matrix(base.z + i), v), dot(matrix(base.w + i), v));
    }
    var y = subgroupAdd(acc);
    if lane == 0u {
        let to = dst.x / 4u + g.x;
        if dst.z != 0xffffffffu { y += w[dst.z / 4u + g.x]; }
        if p.a.w == 1u { y += x[to]; }
        if p.a.w == 2u { y = gelu(y); }
        x[to] = y;
    }
}

// One lane per frame. Save a stable, unnormalized softmax for each tile
// as 16 vectors of weighted values followed by (peak, denominator, 0, 0).
@compute @workgroup_size(32)
fn dec_attend(@builtin(workgroup_id) g: vec3<u32>,
              @builtin(subgroup_invocation_id) lane: u32) {
    let frame = 32u * g.x + lane;
    let steps = p.a.y;
    let head = 16u * g.y;
    let offset = min(frame, steps - 1u) * (p.a.x / 4u) + head;
    let q = p.a.w / 4u + head;
    let k = p.b.x / 4u + offset;
    let v = p.b.y / 4u + offset;
    let dst = p.b.z / 4u + 17u * (g.y * p.a.z + g.x);
    var score = 0.0;
    for (var i = 0u; i < 16u; i++) {
        score += dot(x[q + i], x[k + i]);
    }
    let scaled = select(-1e20, score * 0.125, frame < steps);
    let peak = subgroupMax(scaled);
    let weight = exp(scaled - peak);
    let denom = subgroupAdd(weight);
    for (var i = 0u; i < 16u; i++) {
        let sum = subgroupAdd(weight * x[v + i]);
        if lane == 0u { x[dst + i] = sum; }
    }
    if lane == 0u { x[dst + 16u] = vec4<f32>(peak, denom, 0.0, 0.0); }
}

// At most 47 tiles for 1500 frames. Rescale the partial sums to the
// global peak before normalizing, including the final incomplete tile.
@compute @workgroup_size(32)
fn dec_merge(@builtin(workgroup_id) g: vec3<u32>,
             @builtin(subgroup_invocation_id) lane: u32) {
    let tiles = p.a.y;
    let base = p.a.x / 4u + 17u * g.y * tiles;
    var local_peak = -1e20;
    for (var t = lane; t < tiles; t += 32u) {
        local_peak = max(local_peak, x[base + 17u * t + 16u].x);
    }
    let peak = subgroupMax(local_peak);
    var sum = vec4<f32>(0.0);
    var denom = 0.0;
    for (var t = lane; t < tiles; t += 32u) {
        let at = base + 17u * t;
        let info = x[at + 16u];
        let scale = exp(info.x - peak);
        sum += scale * x[at + g.x];
        denom += scale * info.y;
    }
    let y = subgroupAdd(sum) / subgroupAdd(denom);
    if lane == 0u { x[p.a.z / 4u + 16u * g.y + g.x] = y; }
}

// A hint for the next projection. Never used to publish text or timestamps.
// Each lane scans complete vectors then the subgroup selects the first
// maximum. Task tokens can never be the next word. An inaccurate hint only
// causes another dispatch, the CPU confirms every token before use.
@compute @workgroup_size(32)
fn dec_predict(@builtin(subgroup_invocation_id) lane: u32) {
    var peak = vec4f(-1e30);
    var index = vec4u(0);
    for (var i = lane; i < p.a.y / 4u; i += 32u) {
        // Skip the end-of-text and control-token block. The CPU also
        // handles the final partial vector and the timestamp mass rule.
        if i >= p.a.z / 4u && i < p.a.w / 4u { continue; }
        let value = x[p.a.x + i];
        index = select(index, vec4u(4u * i) + vec4u(0, 1, 2, 3), value > peak);
        peak = max(peak, value);
    }
    let top = subgroupMax(max(max(peak.x, peak.y), max(peak.z, peak.w)));
    let ids = select(vec4u(0xffffffffu), index, peak == vec4f(top));
    let choice = subgroupMin(min(min(ids.x, ids.y), min(ids.z, ids.w)));
    if lane == 0u {
        x[p.a.x + (p.a.y + 3u) / 4u] = vec4f(f32(choice), 0.0, 0.0, 0.0);
    }
}
