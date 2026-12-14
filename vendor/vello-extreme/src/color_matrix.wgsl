struct Stage {
    linear: mat4x4<f32>,
    bias: vec4<f32>,
}
struct Parameters {
    count: vec4<u32>,
    stages: array<Stage, 8>,
}
@group(0) @binding(0) var image: texture_2d<f32>;
@group(0) @binding(1) var<uniform> params: Parameters;

@vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let xy = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4<f32>(xy * 2.0 - 1.0, 0.0, 1.0);
}

@fragment fn fs(@builtin(position) p: vec4<f32>) -> @location(0) vec4<f32> {
    let src = textureLoad(image, vec2<i32>(p.xy), 0);
    var c = vec4<f32>(src.rgb / max(src.a, 1.0 / 255.0), src.a);
    for (var i = 0u; i < params.count.x; i++) {
        let stage = params.stages[i];
        c = floor(clamp(stage.linear * c + stage.bias, vec4<f32>(0.0), vec4<f32>(1.0)) * 255.0 + 0.5) / 255.0;
    }
    return vec4<f32>(c.rgb * c.a, c.a);
}
