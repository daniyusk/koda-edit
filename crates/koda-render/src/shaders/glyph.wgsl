// Pass 2 (Standard): Instanced mono (R8Unorm with perceptual gamma) and
// color (Rgba8UnormSrgb COLRv0/COLRv1) glyphs in a single draw call.

struct FrameUniforms {
    viewport_size: vec2<f32>,
    mono_atlas_size: vec2<f32>,
    color_atlas_size: vec2<f32>,
    surface_flags: u32,
    _pad: u32,
};

@group(0) @binding(0)
var<uniform> uniforms: FrameUniforms;

@group(1) @binding(0)
var mono_atlas: texture_2d<f32>;

@group(1) @binding(1)
var color_atlas: texture_2d<f32>;

@group(1) @binding(2)
var atlas_sampler: sampler;

struct GlyphInput {
    @location(0) pos_size: vec4<f32>,
    @location(1) atlas_uv_packed: vec2<u32>,
    @location(2) color: u32,
    @location(3) atlas_page_and_flags: u32,
};

struct VertexOutput {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) fg_color: vec4<f32>,
    @location(2) fg_luma: f32,
    @location(3) @interpolate(flat) atlas_kind: u32,
};

fn srgb_channel_to_linear(c: f32) -> f32 {
    if (c <= 0.04045) {
        return c / 12.92;
    }
    return pow((c + 0.055) / 1.055, 2.4);
}

fn unpack_color_and_luma(packed: u32) -> array<vec4<f32>, 2> {
    let sr = f32(packed & 0xFFu) / 255.0;
    let sg = f32((packed >> 8u) & 0xFFu) / 255.0;
    let sb = f32((packed >> 16u) & 0xFFu) / 255.0;
    let a = f32((packed >> 24u) & 0xFFu) / 255.0;
    let luma = 0.2126 * sr + 0.7152 * sg + 0.0722 * sb;
    var color = vec4<f32>(sr, sg, sb, a);
    if ((uniforms.surface_flags & 1u) != 0u) {
        color = vec4<f32>(
            srgb_channel_to_linear(sr),
            srgb_channel_to_linear(sg),
            srgb_channel_to_linear(sb),
            a,
        );
    }
    return array<vec4<f32>, 2>(color, vec4<f32>(luma, 0.0, 0.0, 0.0));
}

fn unpack_uv_rect(packed: vec2<u32>) -> vec4<f32> {
    let u_min = f32(packed.x & 0xFFFFu);
    let v_min = f32((packed.x >> 16u) & 0xFFFFu);
    let u_max = f32(packed.y & 0xFFFFu);
    let v_max = f32((packed.y >> 16u) & 0xFFFFu);
    return vec4<f32>(u_min, v_min, u_max, v_max);
}

// Perceptual gamma / stem-contrast compensation:
// light text on dark themes gets slightly boosted coverage; dark text on light
// themes avoids excessive thinning when composited in linear space.
fn perceptual_coverage(coverage: f32, luma: f32) -> f32 {
    let gamma = mix(1.22, 0.82, clamp(luma, 0.0, 1.0));
    return pow(clamp(coverage, 0.0, 1.0), gamma);
}

@vertex
fn vs_main(@builtin(vertex_index) vertex_index: u32, inst: GlyphInput) -> VertexOutput {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 1.0),
    );
    let corner = corners[vertex_index];
    let size = max(inst.pos_size.zw, vec2<f32>(0.0, 0.0));
    let px = inst.pos_size.xy + corner * size;

    let inv_vp = 1.0 / max(uniforms.viewport_size, vec2<f32>(1.0, 1.0));
    let ndc = vec2<f32>(
        px.x * inv_vp.x * 2.0 - 1.0,
        1.0 - px.y * inv_vp.y * 2.0,
    );

    let atlas_kind = inst.atlas_page_and_flags & 3u;
    let uv_rect = unpack_uv_rect(inst.atlas_uv_packed);
    let atlas_dims = select(uniforms.mono_atlas_size, uniforms.color_atlas_size, atlas_kind == 1u);
    let inv_atlas = 1.0 / max(atlas_dims, vec2<f32>(1.0, 1.0));
    let uv_texel = mix(uv_rect.xy, uv_rect.zw, corner);

    let unpacked = unpack_color_and_luma(inst.color);

    var out: VertexOutput;
    out.clip_position = vec4<f32>(ndc, 0.0, 1.0);
    out.uv = uv_texel * inv_atlas;
    out.fg_color = unpacked[0];
    out.fg_luma = unpacked[1].x;
    out.atlas_kind = atlas_kind;
    return out;
}

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    if (in.atlas_kind == 1u) {
        let tex = textureSampleLevel(color_atlas, atlas_sampler, in.uv, 0.0);
        let alpha_scale = in.fg_color.a;
        let out_a = tex.a * alpha_scale;
        if (out_a <= 0.001) {
            discard;
        }
        return vec4<f32>(tex.rgb * alpha_scale, out_a);
    }

    let raw_cov = textureSampleLevel(mono_atlas, atlas_sampler, in.uv, 0.0).r;
    let cov = perceptual_coverage(raw_cov, in.fg_luma);
    let a = cov * in.fg_color.a;
    if (a <= 0.001) {
        discard;
    }
    return vec4<f32>(in.fg_color.rgb * a, a);
}
