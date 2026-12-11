// World-locked test scene, written straight into the encoder's NV12 buffer.
// One thread fills a 2x2 block: four luma samples and one chroma sample.
#include <metal_stdlib>
using namespace metal;

struct Params {
    float4 fov[2];      // tan of the left, right, up and down angles per eye
    float4 head_q;      // head orientation (x, y, z, w)
    float4 head_p;      // head position in meters
    float4 eye_q[2];    // eye orientation relative to the head
    float4 eye_p[2];    // eye position relative to the head
    float4 ctl[2];      // controller positions; w = 1 when tracked
    float4 screen[3];   // desktop screen: center (w = 1 when shown), right and up half extents
    float4 fov_center;  // foveation: center size (xy) and center shift (zw)
    float4 fov_edge;    // foveation: edge ratio (xy) and eye size ratio (zw)
    uint eye_w;         // encoded eye size
    uint eye_h;
    uint foveated;
    uint full_range;
    uint scene;         // 0: test scene with eye badges; 1: dim room for the desktop
    uint eye_offset;    // 0: left or stereo, 1: right eye only
    uint flip_y;        // non-zero writes row 0 at the bottom for direct surface swapchains
    uint pad;
};

// The port of ALVR's CompressAxisAlignedPixelShader: a point of the encoded eye (mirrored for the right
// eye, divided by the eye size ratio) to the point of the full view it shows.
static float2 foveated_to_view(float2 e, float4 fov_center, float4 fov_edge) {
    float2 cs = fov_center.xy, sh = fov_center.zw, er = fov_edge.xy;
    float2 c0 = (1.0 - cs) / 2.0;
    float2 c1 = (er - 1.0) * c0 * (sh + 1.0) / er;
    float2 c2 = (er - 1.0) * cs + 1.0;
    float2 lo = c0 * (sh + 1.0) / c2;
    float2 hi = c0 * (sh - 1.0) / c2 + 1.0;
    float2 center = e * c2 / er + c1;
    float2 g1 = e / lo;
    float2 g2 = (1.0 - e) / (1.0 - hi);
    float2 left_edge = g1 * center + (1.0 - g1) * (e * c2);
    float2 right_edge = g2 * center + (1.0 - g2) * ((e - 1.0) * c2 + 1.0);
    return select(select(center, right_edge, e > hi), left_edge, e < lo);
}

// How many full-view pixels one encoded pixel spans on each axis at `e` (a point of the encoded
// eye as `foveated_to_view` takes it): 1 in the center, the edge ratio at the edges. An encoded
// pixel stands for the average of that many view pixels, so a feature thinner than that must not
// be sampled at one point: it would show in some pixels and miss others. The decoded and unwarped
// picture then shows a thin line as a row of dots.
static float2 compression(float2 e, float4 fov_center, float4 fov_edge) {
    const float h = 1.0 / 128.0;
    float2 lo = max(e - h, 0.0);
    float2 hi = min(e + h, 1.0);
    float2 slope = (foveated_to_view(hi, fov_center, fov_edge) - foveated_to_view(lo, fov_center, fov_edge)) / (hi - lo);
    // The slope in the center, where one encoded pixel is one view pixel
    float2 center = ((fov_edge.xy - 1.0) * fov_center.xy + 1.0) / fov_edge.xy;
    return max(slope / center, 1.0);
}

// The most taps along one axis of an encoded pixel that `compose` takes. A bilinear tap averages
// two texels, so three taps cover the edge ratio of 5 that the default foveation gives the vertical axis.
constant uint MAX_TAPS = 3;

static float3 qrot(float4 q, float3 v) {
    float3 t = 2.0 * cross(q.xyz, v);
    return v + q.w * t + cross(q.xyz, t);
}

static float4 qmul(float4 a, float4 b) {
    return float4(a.w * b.xyz + b.w * a.xyz + cross(a.xyz, b.xyz), a.w * b.w - dot(a.xyz, b.xyz));
}

// 1 on a grid line, 0 between lines. `footprint` is the size of one output pixel in the unit of
// `v`. A line that is thinner than the pixel spreads over the pixel and gets as much dimmer as it
// gets wider, so it keeps its weight and shows as a continuous line.
static float grid(float v, float step, float width, float footprint) {
    float d = abs(fract(v / step + 0.5) - 0.5) * step;
    float half_width = max(width, 0.5 * footprint);
    return width / half_width * (1.0 - smoothstep(0.0, half_width, d));
}

static float sphere(float3 o, float3 d, float3 c, float r) {
    float3 oc = o - c;
    float b = dot(oc, d);
    float h = b * b - (dot(oc, oc) - r * r);
    return h < 0.0 ? -1.0 : -b - sqrt(h);
}

// `px` is the size of one output pixel, as a tangent of the view angle; it picks the mip level.
static float3 shade(float3 o, float3 d, constant Params &p, uint eye, float2 uv, float px, texture2d<float, access::sample> desk) {
    float3 col;
    if (p.scene == 0) {
        // A fixed badge per eye (left red, right blue) that the probe checks
        if (uv.x > 0.08 && uv.x < 0.14 && uv.y > 0.46 && uv.y < 0.54) {
            return eye == 0 ? float3(1.0, 0.1, 0.1) : float3(0.1, 0.2, 1.0);
        }
        // Sky: latitude and longitude lines every 15 degrees, brighter every 45
        float lon = atan2(d.x, -d.z) * 57.29578;
        float lat = asin(clamp(d.y, -1.0, 1.0)) * 57.29578;
        col = mix(float3(0.05, 0.07, 0.12), float3(0.25, 0.45, 0.8), saturate(d.y * 0.5 + 0.5));
        // The angle of one pixel in degrees. Longitude lines cover more degrees of longitude the
        // nearer they are to the poles: the pixel's size is that of its latitude.
        float pixel = px * 57.29578;
        float lon_pixel = pixel / max(sqrt(1.0 - d.y * d.y), 0.05);
        col = mix(col, float3(0.8), 0.5 * max(grid(lon, 15.0, 0.25, lon_pixel), grid(lat, 15.0, 0.25, pixel)));
        col = mix(col, float3(1.0, 0.85, 0.4), 0.8 * max(grid(lon, 45.0, 0.5, lon_pixel), grid(lat, 45.0, 0.5, pixel)));
    } else {
        // A dim room, so the screen stands out
        col = mix(float3(0.02, 0.02, 0.03), float3(0.07, 0.08, 0.1), saturate(d.y * 0.5 + 0.5));
    }

    float nearest = 1e9;
    // Floor at y = 0: 50 cm checkers with green lines every meter
    if (d.y < -1e-4) {
        float t = -o.y / d.y;
        if (t > 0.0) {
            nearest = t;
            float3 h = o + t * d;
            float2 cell = floor(h.xz / 0.5);
            float3 floor_col = mix(float3(0.25), float3(0.6), fmod(abs(cell.x + cell.y), 2.0));
            // One pixel covers this much of the floor, along the ray's long axis
            float spot = min(t * px / max(abs(d.y), 0.05), 1.0);
            floor_col = mix(floor_col, float3(0.1, 0.8, 0.3), max(grid(h.x, 1.0, 0.01, spot), grid(h.z, 1.0, 0.01, spot)));
            floor_col *= p.scene == 0 ? 1.0 : 0.3;
            col = mix(floor_col, col, saturate(t / 40.0));
        }
    }

    // The desktop screen: a flat rectangle that shows the captured display
    if (p.screen[0].w > 0.5) {
        float3 c = p.screen[0].xyz, r = p.screen[1].xyz, u = p.screen[2].xyz;
        float3 n = cross(r, u);
        float facing = dot(d, n);
        if (abs(facing) > 1e-6) {
            float t = dot(c - o, n) / facing;
            if (t > 0.0 && t < nearest) {
                float3 h = o + t * d - c;
                float x = dot(h, r) / dot(r, r);
                float y = dot(h, u) / dot(u, u);
                if (abs(x) <= 1.0 && abs(y) <= 1.0) {
                    constexpr sampler s(filter::linear, mip_filter::linear, address::clamp_to_edge, coord::normalized);
                    nearest = t;
                    // texels under one output pixel, for the mip level
                    float footprint = t * px / max(abs(facing) / length(n), 0.25);
                    float texels = footprint * float(desk.get_width()) / (2.0 * length(r));
                    col = desk.sample(s, float2((x + 1.0) * 0.5, (1.0 - y) * 0.5), level(max(log2(texels), 0.0))).rgb;
                }
            }
        }
    }

    // Controllers: 4 cm balls, yellow left and cyan right
    for (uint i = 0; i < 2; i++) {
        if (p.ctl[i].w > 0.5) {
            float t = sphere(o, d, p.ctl[i].xyz, 0.04);
            if (t > 0.0 && t < nearest) {
                nearest = t;
                col = i == 0 ? float3(1.0, 0.8, 0.1) : float3(0.1, 0.9, 1.0);
            }
        }
    }
    return col;
}

kernel void pattern(texture2d<float, access::write> luma [[texture(0)]],
                    texture2d<float, access::write> chroma [[texture(1)]],
                    texture2d<float, access::sample> desk [[texture(2)]],
                    constant Params &p [[buffer(0)]],
                    uint2 gid [[thread_position_in_grid]]) {
    uint width = luma.get_width();
    if (gid.x * 2 >= width || gid.y * 2 >= p.eye_h) {
        return;
    }
    float3 sum = float3(0.0);
    for (uint k = 0; k < 4; k++) {
        uint2 px = gid * 2 + uint2(k & 1, k >> 1);
        uint right_half = px.x >= p.eye_w ? 1 : 0;
        uint eye = right_half + p.eye_offset;
        float2 uv = float2((float(px.x - right_half * p.eye_w) + 0.5) / float(p.eye_w), (float(px.y) + 0.5) / float(p.eye_h));
        // The size of this pixel in the full view, as a multiple of the center's pixel
        float squeeze = 1.0;
        if (p.foveated != 0) {
            // the right eye is stored mirrored, so its outer edge is at the frame's right side
            float2 e = float2(eye == 1 ? 1.0 - uv.x : uv.x, uv.y) / p.fov_edge.zw;
            float2 c = compression(e, p.fov_center, p.fov_edge);
            squeeze = max(c.x, c.y);
            float2 v = foveated_to_view(e, p.fov_center, p.fov_edge);
            uv = float2(eye == 1 ? 1.0 - v.x : v.x, v.y);
        }
        float4 f = p.fov[eye];
        float3 ray_eye = normalize(float3(mix(f.x, f.y, uv.x), mix(f.z, f.w, uv.y), -1.0));
        float3 ray = normalize(qrot(qmul(p.head_q, p.eye_q[eye]), ray_eye));
        float3 origin = p.head_p.xyz + qrot(p.head_q, p.eye_p[eye].xyz);
        // The scene has no texels to average. It filters its thin features by the pixel's size.
        float pixel = (f.y - f.x) / float(p.eye_w);
        float3 rgb = saturate(shade(origin, ray, p, eye, uv, pixel * squeeze, desk));
        float y = dot(rgb, float3(0.2126, 0.7152, 0.0722));
        uint2 dst_px = p.flip_y != 0 ? uint2(px.x, p.eye_h - 1 - px.y) : px;
        luma.write(float4(p.full_range != 0 ? y : (16.0 + 219.0 * y) / 255.0), dst_px);
        sum += rgb;
    }
    // BT.709 chroma from the average of the four samples
    float3 rgb = sum * 0.25;
    float y = dot(rgb, float3(0.2126, 0.7152, 0.0722));
    float2 c = float2((rgb.b - y) / 1.8556, (rgb.r - y) / 1.5748);
    c = p.full_range != 0 ? c + 0.5 : (c * 224.0 + 128.0) / 255.0;
    uint2 dst_c = p.flip_y != 0 ? uint2(gid.x, (p.eye_h >> 1) - 1 - gid.y) : gid;
    chroma.write(float4(c, 0.0, 0.0), dst_c);
}

// Game frames: copy each eye of the game's swapchain images into the encoder's NV12 buffer,
// with the same foveation, and remap if the game rendered a different field of view.
struct ComposeParams {
    float4 fov[2];      // tangents of the stream's views (left, right, up, down)
    float4 src_fov[2];  // tangents the game rendered with
    float4 src_rect[2]; // the game's image rect, in normalized texture coordinates (x, y, w, h)
    float4 fov_center;
    float4 fov_edge;
    uint eye_w;
    uint eye_h;
    uint foveated;
    uint full_range;
    uint eye_offset;
    uint flip_y;
    uint pad[2];
};

// One tap of `compose`: the game's color at the point of the full view that the encoded eye
// position `pe` shows (in pixels of the encoded eye, as a fraction of a pixel after its corner).
static float3 compose_tap(float2 pe, uint eye, constant ComposeParams &p, texture2d<float, access::sample> left,
                          texture2d<float, access::sample> right, sampler s) {
    float2 uv = pe / float2(p.eye_w, p.eye_h);
    if (p.foveated != 0) {
        float2 e = float2(eye == 1 ? 1.0 - uv.x : uv.x, uv.y) / p.fov_edge.zw;
        float2 v = foveated_to_view(e, p.fov_center, p.fov_edge);
        uv = float2(eye == 1 ? 1.0 - v.x : v.x, v.y);
    }
    float4 f = p.fov[eye];
    float2 t = float2(mix(f.x, f.y, uv.x), mix(f.z, f.w, uv.y));
    float4 g = p.src_fov[eye];
    float2 src = float2((t.x - g.x) / (g.y - g.x), (g.z - t.y) / (g.z - g.w));
    float4 r = p.src_rect[eye];
    float2 tex = r.xy + src * r.zw;
    // the game's image already holds display values (sRGB swapchains read as plain unorm)
    float3 rgb = eye == 0 ? left.sample(s, tex, level(0)).rgb : right.sample(s, tex, level(0)).rgb;
    return any(src < 0.0) || any(src > 1.0) ? float3(0.0) : rgb;
}

// Exact piecewise IEC 61966-2-1 sRGB transfer functions. Clamping the pow bases avoids NaN in the
// unselected lane under fast-math, and keeping the linear toe exact removes dark-level steps across
// the single-tap to multi-tap foveation boundary.
static inline half3 srgb_to_linear_h(half3 c) {
    half3 x = saturate(c);
    half3 hi = pow(max((x + 0.055h) * (1.0h / 1.055h), half3(1e-4h)), half3(2.4h));
    return select(hi, x * (1.0h / 12.92h), x <= 0.04045h);
}

static inline float3 srgb_to_linear_f(float3 c) {
    float3 x = saturate(c);
    float3 hi = pow(max((x + 0.055) / 1.055, float3(1e-7)), float3(2.4));
    return select(hi, x * (1.0 / 12.92), x <= 0.04045);
}

static inline float3 linear_to_srgb_f(float3 l) {
    float3 x = saturate(l);
    float3 hi = fma(1.055, pow(max(x, float3(1e-7)), float3(1.0 / 2.4)), -0.055);
    return select(hi, x * 12.92, x <= 0.0031308);
}

static inline half2 bt709_chroma_h(half3 rgb, half y) {
    return half2((rgb.b - y) * half(1.0 / 1.8556), (rgb.r - y) * half(1.0 / 1.5748));
}

static inline half3 bt709_ycbcr_to_srgb_h(half y, half2 c) {
    half r = fma(1.5748h, c.y, y);
    half b = fma(1.8556h, c.x, y);
    half g = fma(-0.187324h, c.x, fma(-0.468124h, c.y, y));
    return saturate(half3(r, g, b));
}

static inline half restore_luma_h(half y, half2 c, half target_lin_y, half3 ky) {
    half3 rec = bt709_ycbcr_to_srgb_h(y, c);
    half cur_lin_y = dot(srgb_to_linear_h(rec), ky);
    half denom = 2.2h * dot(max(rec, 0.08h), ky);
    return saturate(y + (target_lin_y - cur_lin_y) / denom);
}

static void write_nv12_block(texture2d<half, access::write> luma,
                             texture2d<half, access::write> chroma,
                             uint2 base,
                             uint2 gid,
                             half3 c00,
                             half3 c10,
                             half3 c01,
                             half3 c11,
                             bool full_range,
                             uint eye_h,
                             bool flip_y) {
    // Adjust BT.709 weights by under 2e-4 in fp16 so their sum equals 1.0h.
    const half3 ky = half3(0.21264648h, 0.71533203h, 0.07202148h);
    half y00 = dot(c00, ky);
    half y10 = dot(c10, ky);
    half y01 = dot(c01, ky);
    half y11 = dot(c11, ky);
    half2 ch00 = bt709_chroma_h(c00, y00);
    half2 ch10 = bt709_chroma_h(c10, y10);
    half2 ch01 = bt709_chroma_h(c01, y01);
    half2 ch11 = bt709_chroma_h(c11, y11);
    half2 c = (ch00 + ch10 + ch01 + ch11) * 0.25h;

    // Smooth and neutral-gray blocks exit here with standard BT.709 values.
    // Saturated color edges run a 3-step SharpYUV update. Each step restores linear luminance on Y.
    // The first two steps adjust shared Cb and Cr from the sRGB error so dark edges do not flare.
    half2 c_range = max(max(ch00, ch10), max(ch01, ch11)) - min(min(ch00, ch10), min(ch01, ch11));
    if (max(c_range.x, c_range.y) > 0.03h) {
        half tl00 = dot(srgb_to_linear_h(c00), ky);
        half tl10 = dot(srgb_to_linear_h(c10), ky);
        half tl01 = dot(srgb_to_linear_h(c01), ky);
        half tl11 = dot(srgb_to_linear_h(c11), ky);
        for (uint it = 0; it < 3; it++) {
            y00 = restore_luma_h(y00, c, tl00, ky);
            y10 = restore_luma_h(y10, c, tl10, ky);
            y01 = restore_luma_h(y01, c, tl01, ky);
            y11 = restore_luma_h(y11, c, tl11, ky);
            if (it < 2) {
                half3 err = (c00 - bt709_ycbcr_to_srgb_h(y00, c))
                          + (c10 - bt709_ycbcr_to_srgb_h(y10, c))
                          + (c01 - bt709_ycbcr_to_srgb_h(y01, c))
                          + (c11 - bt709_ycbcr_to_srgb_h(y11, c));
                half3 avg_err = err * 0.25h;
                half ey = dot(avg_err, ky);
                c = clamp(c + 0.55h * bt709_chroma_h(avg_err, ey), half2(-0.5h), half2(0.5h));
            }
        }
    }

    if (!full_range) {
        const half scale_y = half(219.0 / 255.0);
        const half bias_y = half(16.0 / 255.0);
        y00 = fma(y00, scale_y, bias_y);
        y10 = fma(y10, scale_y, bias_y);
        y01 = fma(y01, scale_y, bias_y);
        y11 = fma(y11, scale_y, bias_y);
    }
    uint y_top = flip_y ? (eye_h - 1 - base.y) : base.y;
    uint y_bot = flip_y ? (eye_h - 2 - base.y) : (base.y + 1);
    luma.write(half4(y00), uint2(base.x, y_top));
    luma.write(half4(y10), uint2(base.x + 1, y_top));
    luma.write(half4(y01), uint2(base.x, y_bot));
    luma.write(half4(y11), uint2(base.x + 1, y_bot));

    c = full_range ? (c + 0.5h) : fma(c, half(224.0 / 255.0), half(128.0 / 255.0));
    uint cy = flip_y ? ((eye_h >> 1) - 1 - gid.y) : gid.y;
    chroma.write(half4(saturate(c), 0.0h, 0.0h), uint2(gid.x, cy));
}

static half3 sample_linear_tap(texture2d<float, access::sample> eye_tex,
                               sampler s,
                               float2 sv,
                               float4 rect) {
    if (any(sv < 0.0) || any(sv > 1.0)) {
        return half3(0.0h);
    }
    return half3(eye_tex.sample(s, fma(sv, rect.zw, rect.xy), level(0)).rgb);
}

static void write_linear_block(texture2d<half, access::write> luma,
                               texture2d<half, access::write> chroma,
                               texture2d<float, access::sample> eye_tex,
                               sampler s,
                               uint2 gid,
                               uint2 src_px,
                               constant ComposeParams &p,
                               uint eye) {
    float4 fov = p.fov[eye];
    float4 src_fov = p.src_fov[eye];
    float4 rect = p.src_rect[eye];
    float2 inv_eye = 1.0 / float2(p.eye_w, p.eye_h);
    float2 inv_g = float2(1.0 / (src_fov.y - src_fov.x), 1.0 / (src_fov.z - src_fov.w));
    float2 src_step = float2((fov.y - fov.x) * inv_g.x, (fov.z - fov.w) * inv_g.y) * inv_eye;
    float2 src_base = float2((fov.x - src_fov.x) * inv_g.x, (src_fov.z - fov.z) * inv_g.y)
        + (float2(src_px) + 0.5) * src_step;
    half3 c00 = sample_linear_tap(eye_tex, s, src_base, rect);
    half3 c10 = sample_linear_tap(eye_tex, s, src_base + float2(src_step.x, 0.0), rect);
    half3 c01 = sample_linear_tap(eye_tex, s, src_base + float2(0.0, src_step.y), rect);
    half3 c11 = sample_linear_tap(eye_tex, s, src_base + src_step, rect);
    write_nv12_block(luma, chroma, gid * 2, gid, c00, c10, c01, c11, p.full_range != 0, p.eye_h, p.flip_y != 0);
}

// Fast 1:1 non-foveated game frame copy using direct integer texel reads.
kernel void compose_copy(texture2d<half, access::write> luma [[texture(0)]],
                         texture2d<half, access::write> chroma [[texture(1)]],
                         texture2d<half, access::read> left [[texture(2)]],
                         texture2d<half, access::read> right [[texture(3)]],
                         constant ComposeParams &p [[buffer(0)]],
                         uint2 gid [[thread_position_in_grid]]) {
    uint2 base = gid * 2;
    if (base.x >= luma.get_width() || base.y >= p.eye_h) {
        return;
    }
    uint right_half = base.x >= p.eye_w ? 1 : 0;
    uint eye = right_half + p.eye_offset;
    uint2 src = uint2(base.x - right_half * p.eye_w, base.y);
    half3 c00, c10, c01, c11;
    if (eye == 0) {
        c00 = left.read(src).rgb;
        c10 = left.read(src + uint2(1, 0)).rgb;
        c01 = left.read(src + uint2(0, 1)).rgb;
        c11 = left.read(src + uint2(1, 1)).rgb;
    } else {
        c00 = right.read(src).rgb;
        c10 = right.read(src + uint2(1, 0)).rgb;
        c01 = right.read(src + uint2(0, 1)).rgb;
        c11 = right.read(src + uint2(1, 1)).rgb;
    }
    write_nv12_block(luma, chroma, base, gid, c00, c10, c01, c11, p.full_range != 0, p.eye_h, p.flip_y != 0);
}

kernel void compose(texture2d<half, access::write> luma [[texture(0)]],
                    texture2d<half, access::write> chroma [[texture(1)]],
                    texture2d<float, access::sample> left [[texture(2)]],
                    texture2d<float, access::sample> right [[texture(3)]],
                    constant ComposeParams &p [[buffer(0)]],
                    uint2 gid [[thread_position_in_grid]]) {
    constexpr sampler s(filter::linear, address::clamp_to_zero, coord::normalized);
    uint2 base = gid * 2;
    uint width = luma.get_width();
    if (base.x >= width || base.y >= p.eye_h) {
        return;
    }
    if (p.foveated == 0 && (p.eye_w & 1) == 0) {
        uint right_half = base.x >= p.eye_w ? 1 : 0;
        uint eye = right_half + p.eye_offset;
        uint2 src_px = uint2(base.x - right_half * p.eye_w, base.y);
        if (eye == 0) {
            write_linear_block(luma, chroma, left, s, gid, src_px, p, 0);
        } else {
            write_linear_block(luma, chroma, right, s, gid, src_px, p, 1);
        }
        return;
    }
    half3 block[4];
    for (uint k = 0; k < 4; k++) {
        uint2 px = base + uint2(k & 1, k >> 1);
        uint right_half = px.x >= p.eye_w ? 1 : 0;
        uint eye = right_half + p.eye_offset;
        float2 pe = float2(float(px.x - right_half * p.eye_w), float(px.y));
        // An edge pixel stands for several pixels of the game's image. Averaging taps in linear
        // light keeps a thin bright line visible instead of darkening it under gamma averaging.
        uint2 taps = uint2(1, 1);
        if (p.foveated != 0) {
            float2 uv = (pe + 0.5) / float2(p.eye_w, p.eye_h);
            float2 e = float2(eye == 1 ? 1.0 - uv.x : uv.x, uv.y) / p.fov_edge.zw;
            taps = uint2(clamp(ceil(0.5 * compression(e, p.fov_center, p.fov_edge)), 1.0, float(MAX_TAPS)));
        }
        uint tap_count = taps.x * taps.y;
        float3 rgb;
        if (tap_count == 1) {
            rgb = compose_tap(pe + 0.5, eye, p, left, right, s);
        } else {
            float3 lin_sum = float3(0.0);
            for (uint ty = 0; ty < taps.y; ty++) {
                for (uint tx = 0; tx < taps.x; tx++) {
                    lin_sum += srgb_to_linear_f(compose_tap(pe + (float2(tx, ty) + 0.5) / float2(taps), eye, p, left, right, s));
                }
            }
            rgb = linear_to_srgb_f(lin_sum / float(tap_count));
        }
        block[k] = half3(rgb);
    }
    write_nv12_block(luma, chroma, base, gid, block[0], block[1], block[2], block[3], p.full_range != 0, p.eye_h, p.flip_y != 0);
}

// World-space eye ray and angular pixel size for a skybox override sample.
static float3 sky_ray(uint2 px, uint right_half, uint eye, constant Params &p, thread float &pixel_size) {
    float2 uv = float2((float(px.x - right_half * p.eye_w) + 0.5) / float(p.eye_w), (float(px.y) + 0.5) / float(p.eye_h));
    float squeeze = 1.0;
    if (p.foveated != 0) {
        float2 e = float2(eye == 1 ? 1.0 - uv.x : uv.x, uv.y) / p.fov_edge.zw;
        float2 c = compression(e, p.fov_center, p.fov_edge);
        squeeze = max(c.x, c.y);
        float2 v = foveated_to_view(e, p.fov_center, p.fov_edge);
        uv = float2(eye == 1 ? 1.0 - v.x : v.x, v.y);
    }
    float4 f = p.fov[eye];
    float3 ray_eye = normalize(float3(mix(f.x, f.y, uv.x), mix(f.z, f.w, uv.y), -1.0));
    pixel_size = ((f.y - f.x) / float(p.eye_w)) * squeeze;
    return normalize(qrot(qmul(p.head_q, p.eye_q[eye]), ray_eye));
}

static void write_nv12_chroma(float3 sum, constant Params &p, texture2d<float, access::write> chroma, uint2 gid) {
    float3 rgb = sum * 0.25;
    float y = dot(rgb, float3(0.2126, 0.7152, 0.0722));
    float2 c = float2((rgb.b - y) / 1.8556, (rgb.r - y) / 1.5748);
    c = p.full_range != 0 ? c + 0.5 : (c * 224.0 + 128.0) / 255.0;
    uint2 dst_c = p.flip_y != 0 ? uint2(gid.x, (p.eye_h >> 1) - 1 - gid.y) : gid;
    chroma.write(float4(c, 0.0, 0.0), dst_c);
}

// Six-face cubemap skybox override (OpenVR order Front/Back/Left/Right/Top/Bottom mapped into
// Metal's left-handed cube slices [4, 5, 1, 0, 2, 3], sampled at (d.x, d.y, -d.z)).
kernel void skybox_cube(texture2d<float, access::write> luma [[texture(0)]],
                        texture2d<float, access::write> chroma [[texture(1)]],
                        texturecube<float, access::sample> sky [[texture(2)]],
                        constant Params &p [[buffer(0)]],
                        uint2 gid [[thread_position_in_grid]]) {
    uint width = luma.get_width();
    if (gid.x * 2 >= width || gid.y * 2 >= p.eye_h) {
        return;
    }
    constexpr sampler s(filter::linear, mip_filter::linear, address::clamp_to_edge, coord::normalized);
    float3 sum = float3(0.0);
    for (uint k = 0; k < 4; k++) {
        uint2 px = gid * 2 + uint2(k & 1, k >> 1);
        uint right_half = px.x >= p.eye_w ? 1 : 0;
        uint eye = right_half + p.eye_offset;
        float pixel_size = 0.0;
        float3 d = sky_ray(px, right_half, eye, p, pixel_size);
        float texels = pixel_size * 0.5 * float(sky.get_width());
        float3 rgb = saturate(sky.sample(s, float3(d.x, d.y, -d.z), level(max(log2(texels), 0.0))).rgb);
        float y = dot(rgb, float3(0.2126, 0.7152, 0.0722));
        uint2 dst_px = p.flip_y != 0 ? uint2(px.x, p.eye_h - 1 - px.y) : px;
        luma.write(float4(p.full_range != 0 ? y : (16.0 + 219.0 * y) / 255.0), dst_px);
        sum += rgb;
    }
    write_nv12_chroma(sum, p, chroma, gid);
}

// One- or two-texture equirectangular (lat-long) skybox override. `p.scene != 0` selects stereo
// (slice 0 left eye, slice 1 right eye).
kernel void skybox_equirect(texture2d<float, access::write> luma [[texture(0)]],
                            texture2d<float, access::write> chroma [[texture(1)]],
                            texture2d_array<float, access::sample> sky [[texture(2)]],
                            constant Params &p [[buffer(0)]],
                            uint2 gid [[thread_position_in_grid]]) {
    uint width = luma.get_width();
    if (gid.x * 2 >= width || gid.y * 2 >= p.eye_h) {
        return;
    }
    constexpr sampler s(filter::linear, mip_filter::linear, s_address::repeat, t_address::clamp_to_edge, coord::normalized);
    float3 sum = float3(0.0);
    for (uint k = 0; k < 4; k++) {
        uint2 px = gid * 2 + uint2(k & 1, k >> 1);
        uint right_half = px.x >= p.eye_w ? 1 : 0;
        uint eye = right_half + p.eye_offset;
        float pixel_size = 0.0;
        float3 d = sky_ray(px, right_half, eye, p, pixel_size);
        float lon = atan2(d.x, -d.z);
        float lat = asin(clamp(d.y, -1.0, 1.0));
        float2 uv = float2(lon / 6.2831853 + 0.5, 0.5 - lat / 3.14159265);
        uint slice = p.scene != 0 ? eye : 0;
        float texels = pixel_size * float(sky.get_height()) / 3.14159265;
        float3 rgb = saturate(sky.sample(s, uv, slice, level(max(log2(texels), 0.0))).rgb);
        float y = dot(rgb, float3(0.2126, 0.7152, 0.0722));
        uint2 dst_px = p.flip_y != 0 ? uint2(px.x, p.eye_h - 1 - px.y) : px;
        luma.write(float4(p.full_range != 0 ? y : (16.0 + 219.0 * y) / 255.0), dst_px);
        sum += rgb;
    }
    write_nv12_chroma(sum, p, chroma, gid);
}
