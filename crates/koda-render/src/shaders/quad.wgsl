// Pass 1: Instanced SDF rounded rectangles & borders (zero MSAA).
// Generates 6 vertices per QuadInstance via @builtin(vertex_index).

struct FrameUniforms {
    viewport_size: vec2<f32>,
    mono_atlas_size: vec2<f32>,
    color_atlas_size: vec2<f32>,
    surface_flags: u32,
    _pad: u32,
};

@group(0) @binding(0)
var<uniform> uniforms: FrameUniforms;

struct QuadInput {
    @location(0) bounds: vec4<f32>,
    @location(1) color: u32,
    @location(2) border_color: u32,
    @location(3) corner_radius: f32,
    @location(4) border_width_and_flags: u32,
};

struct VertexOutput {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) local_pos: vec2<f32>,
    @location(1) size: vec2<f32>,
    @location(2) fill_color: vec4<f32>,
    @location(3) border_color: vec4<f32>,
    @location(4) corner_radius: f32,
    @location(5) border_width: f32,
};

fn srgb_channel_to_linear(c: f32) -> f32 {
    if (c <= 0.04045) {
        return c / 12.92;
    }
    return pow((c + 0.055) / 1.055, 2.4);
}

fn unpack_rgba8(packed: u32) -> vec4<f32> {
    let r = f32(packed & 0xFFu) / 255.0;
    let g = f32((packed >> 8u) & 0xFFu) / 255.0;
    let b = f32((packed >> 16u) & 0xFFu) / 255.0;
    let a = f32((packed >> 24u) & 0xFFu) / 255.0;
    if ((uniforms.surface_flags & 1u) != 0u) {
        return vec4<f32>(
            srgb_channel_to_linear(r),
            srgb_channel_to_linear(g),
            srgb_channel_to_linear(b),
            a,
        );
    }
    return vec4<f32>(r, g, b, a);
}

@vertex
fn vs_main(@builtin(vertex_index) vertex_index: u32, inst: QuadInput) -> VertexOutput {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 1.0),
    );
    let corner = corners[vertex_index];
    let size = max(inst.bounds.zw, vec2<f32>(0.0, 0.0));
    let px = inst.bounds.xy + corner * size;

    let inv_vp = 1.0 / max(uniforms.viewport_size, vec2<f32>(1.0, 1.0));
    let ndc = vec2<f32>(
        px.x * inv_vp.x * 2.0 - 1.0,
        1.0 - px.y * inv_vp.y * 2.0,
    );

    var out: VertexOutput;
    out.clip_position = vec4<f32>(ndc, 0.0, 1.0);
    out.local_pos = corner * size;
    out.size = size;
    out.fill_color = unpack_rgba8(inst.color);
    out.border_color = unpack_rgba8(inst.border_color);
    out.corner_radius = max(inst.corner_radius, 0.0);
    out.border_width = f32(inst.border_width_and_flags & 0xFFFFu) * (1.0 / 16.0);
    return out;
}

fn rounded_box_sdf(p: vec2<f32>, half_size: vec2<f32>, radius: f32) -> f32 {
    let q = abs(p) - (half_size - vec2<f32>(radius, radius));
    return length(max(q, vec2<f32>(0.0, 0.0))) + min(max(q.x, q.y), 0.0) - radius;
}

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    let half_size = in.size * 0.5;
    let radius = min(in.corner_radius, min(half_size.x, half_size.y));
    let p = in.local_pos - half_size;
    let dist = rounded_box_sdf(p, half_size, radius);

    // Analytic screen-space anti-aliasing (1px transition, zero MSAA).
    let outer_alpha = 1.0 - smoothstep(-0.5, 0.5, dist);
    if (outer_alpha <= 0.001) {
        discard;
    }

    var color = in.fill_color;
    if (in.border_width > 0.0) {
        let inner_alpha = 1.0 - smoothstep(-0.5, 0.5, dist + in.border_width);
        let fill_pm = vec4<f32>(in.fill_color.rgb * in.fill_color.a, in.fill_color.a);
        let border_pm = vec4<f32>(in.border_color.rgb * in.border_color.a, in.border_color.a);
        let mixed = mix(border_pm, fill_pm, inner_alpha);
        return mixed * outer_alpha;
    }

    let a = color.a * outer_alpha;
    return vec4<f32>(color.rgb * a, a);
}
