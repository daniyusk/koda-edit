// Pass 2 (Dual-Source Subpixel LCD): Active when scale_factor == 1.0 and
// Features::DUAL_SOURCE_BLENDING is supported. Handles Subpixel LCD (3x-wide
// R8Unorm), grayscale mono (R8Unorm), and color emojis (Rgba8UnormSrgb) in a
// single instanced draw call.
enable dual_source_blending;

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
    @location(1) texel_coord: vec2<f32>,
    @location(2) fg_color: vec4<f32>,
    @location(3) fg_luma: f32,
    @location(4) @interpolate(flat) atlas_kind: u32,
    @location(5) @interpolate(flat) subpixel_origin: vec2<f32>,
};

struct DualSourceOutput {
    @location(0) @blend_src(0) color: vec4<f32>,
    @location(0) @blend_src(1) blend: vec4<f32>,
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

fn perceptual_coverage_vec3(cov: vec3<f32>, luma: f32) -> vec3<f32> {
    let gamma = mix(1.22, 0.82, clamp(luma, 0.0, 1.0));
    return pow(clamp(cov, vec3<f32>(0.0), vec3<f32>(1.0)), vec3<f32>(gamma));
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
    // For SubpixelLcd, atlas_uv_rect stores [u_min, v_min, u_min + pixel_w * 3, v_max].
    // Pass logical pixel offset within the glyph so fragment shader addresses exact (3*x + c) texels.
    out.texel_coord = vec2<f32>(corner.x * ((uv_rect.z - uv_rect.x) / 3.0), corner.y * (uv_rect.w - uv_rect.y));
    out.fg_color = unpacked[0];
    out.fg_luma = unpacked[1].x;
    out.atlas_kind = atlas_kind;
    out.subpixel_origin = uv_rect.xy;
    return out;
}

@fragment
fn fs_main(in: VertexOutput) -> DualSourceOutput {
    var out: DualSourceOutput;

    if (in.atlas_kind == 1u) {
        let tex = textureSampleLevel(color_atlas, atlas_sampler, in.uv, 0.0);
        let a = tex.a * in.fg_color.a;
        if (a <= 0.001) {
            discard;
        }
        out.color = vec4<f32>(tex.rgb * in.fg_color.a, a);
        out.blend = vec4<f32>(a, a, a, a);
        return out;
    }

    if (in.atlas_kind == 2u) {
        let max_coord = vec2<i32>(textureDimensions(mono_atlas)) - vec2<i32>(1, 1);
        let px = i32(floor(in.texel_coord.x));
        let py = clamp(i32(in.subpixel_origin.y) + i32(floor(in.texel_coord.y)), 0, max_coord.y);
        let base_x = i32(in.subpixel_origin.x) + px * 3;
        let rx = clamp(base_x, 0, max_coord.x);
        let gx = clamp(base_x + 1, 0, max_coord.x);
        let bx = clamp(base_x + 2, 0, max_coord.x);

        let raw_mask = vec3<f32>(
            textureLoad(mono_atlas, vec2<i32>(rx, py), 0).r,
            textureLoad(mono_atlas, vec2<i32>(gx, py), 0).r,
            textureLoad(mono_atlas, vec2<i32>(bx, py), 0).r,
        );
        let mask = perceptual_coverage_vec3(raw_mask, in.fg_luma) * in.fg_color.a;
        let mask_a = max(mask.r, max(mask.g, mask.b));
        if (mask_a <= 0.001) {
            discard;
        }
        out.color = vec4<f32>(in.fg_color.rgb * mask, mask_a);
        out.blend = vec4<f32>(mask, mask_a);
        return out;
    }

    let raw_cov = textureSampleLevel(mono_atlas, atlas_sampler, in.uv, 0.0).r;
    let cov = perceptual_coverage_vec3(vec3<f32>(raw_cov), in.fg_luma).r;
    let a = cov * in.fg_color.a;
    if (a <= 0.001) {
        discard;
    }
    out.color = vec4<f32>(in.fg_color.rgb * a, a);
    out.blend = vec4<f32>(a, a, a, a);
    return out;
}
