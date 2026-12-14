// Each segment is relative to its first endpoint to preserve small offsets.
struct Segment {
    ctrl: vec4f,
    end: vec2f,
    radius: f32,
    // A negative scale identifies the last segment of an open stroke.
    scale: f32,
}
struct PairList {
    vertices: array<vec4f, 5>,
    count: u32,
}
@group(0) @binding(0) var<storage, read> segments: array<Segment>;
@group(0) @binding(1) var<storage, read_write> output_pairs: array<PairList>;

fn evaluate(s: Segment, t: f32) -> vec2f {
    let u = 1.0 - t;
    return 3.0 * t * u * (u * s.ctrl.xy + t * s.ctrl.zw) + t * t * t * s.end;
}

fn steps(s: Segment) -> u32 {
    // Linear interpolation error <= max |B''| / (8 n^2).
    let a = length(s.ctrl.zw - 2.0 * s.ctrl.xy);
    let b = length(s.end - 2.0 * s.ctrl.zw + s.ctrl.xy);
    return u32(clamp(ceil(sqrt(48.0 * abs(s.scale) * max(a, b))), 1.0, 5.0));
}

@compute @workgroup_size(64)
fn expand(@builtin(global_invocation_id) gid: vec3u) {
    let i = gid.x;
    if i >= arrayLength(&segments) { return; }
    output_pairs[i].count = 0u;
    let s = segments[i];
    let n = steps(s);
    if n > 4u { return; }
    var incoming = evaluate(s, 1.0 / f32(n));
    if i > 0u {
        let prev = segments[i - 1u];
        if prev.scale > 0.0 {
            incoming = prev.end - evaluate(prev, 1.0 - 1.0 / f32(steps(prev)));
        }
    }
    var p = vec2f(0.0);
    for (var j = 0u; j < n; j += 1u) {
        let q = evaluate(s, f32(j + 1u) / f32(n));
        let outgoing = q - p;
        if min(length(incoming), length(outgoing)) < 1e-7 { return; }
        let u = normalize(incoming);
        let v = normalize(outgoing);
        let denom = 1.0 + dot(u, v);
        // Reversals and short inner edges go back to the upstream stroker.
        if denom < 0.125 { return; }
        let tangent = (u + v) * (s.radius / denom);
        let off = vec2f(-tangent.y, tangent.x);
        if 2.0 * abs(dot(off, v)) >= min(length(incoming), length(outgoing)) { return; }
        output_pairs[i].vertices[j] = vec4f(p + off, p - off);
        p = q;
        incoming = outgoing;
    }
    if s.scale < 0.0 {
        let u = normalize(incoming) * s.radius;
        let off = vec2f(-u.y, u.x);
        output_pairs[i].vertices[n] = vec4f(p + off, p - off);
        output_pairs[i].count = n + 1u;
    } else {
        output_pairs[i].count = n;
    }
}
