struct Output { @builtin(position) position: vec4<f32>, @location(0) uv: vec2<f32> }
@vertex fn vertex(@builtin(vertex_index) index: u32) -> Output {
    let uv = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    var out: Output;
    out.position = vec4<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    out.uv = uv;
    return out;
}
struct Settings { crop: vec4<f32>, range: vec4<f32> }
@group(0) @binding(0) var y_plane: texture_2d<f32>;
@group(0) @binding(1) var uv_plane: texture_2d<f32>;
@group(0) @binding(2) var filtering: sampler;
@group(0) @binding(3) var<uniform> settings: Settings;
@group(0) @binding(4) var v_plane: texture_2d<f32>;
@fragment fn fragment(input: Output) -> @location(0) vec4<f32> {
    var uv_position = input.uv;
    let rotation = u32(settings.range.z);
    if rotation == 1u { uv_position = vec2<f32>(input.uv.y, 1.0 - input.uv.x); }
    if rotation == 2u { uv_position = vec2<f32>(1.0 - input.uv.x, 1.0 - input.uv.y); }
    if rotation == 3u { uv_position = vec2<f32>(1.0 - input.uv.y, input.uv.x); }
    let coordinates = uv_position * settings.crop.xy + settings.crop.zw;
    var y = textureSample(y_plane, filtering, coordinates).r;
    var uv = textureSample(uv_plane, filtering, coordinates).rg;
    let flags = u32(settings.range.w);
    if (flags & 2u) != 0u {
        uv = vec2<f32>(uv.r, textureSample(v_plane, filtering, coordinates).r);
    }
    let p010 = (flags & 1u) != 0u;
    let maximum = select(255.0, 1023.0, p010);
    let sample_scale = select(1.0, 65535.0 / 65472.0, p010);
    y *= sample_scale;
    uv = uv * sample_scale - vec2<f32>(select(128.0, 512.0, p010) / maximum);
    if settings.range.x < 0.5 {
        y = (y - select(16.0, 64.0, p010) / maximum) * (maximum / select(219.0, 876.0, p010));
        uv *= maximum / select(224.0, 896.0, p010);
    }
    // HDR10 carries PQ-coded components. Convert BT.2020 non-constant
    // luminance directly to nonlinear RGB for the ST2084 swapchain.
    if (flags & 4u) != 0u {
        let pq = vec3<f32>(
            y + 1.4746 * uv.y,
            y - 0.164553 * uv.x - 0.571353 * uv.y,
            y + 1.8814 * uv.x);
        return vec4<f32>(clamp(pq, vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
    }
    var rgb = clamp(vec3<f32>(
        y + 1.5748 * uv.y,
        y - 0.187324 * uv.x - 0.468124 * uv.y,
        y + 1.8556 * uv.x), vec3<f32>(0.0), vec3<f32>(1.0));
    if settings.range.y > 0.5 {
        rgb = select(pow((rgb + 0.055) / 1.055, vec3<f32>(2.4)), rgb / 12.92, rgb <= vec3<f32>(0.04045));
    }
    return vec4<f32>(rgb, 1.0);
}
