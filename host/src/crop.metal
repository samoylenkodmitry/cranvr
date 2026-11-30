#include <metal_stdlib>
using namespace metal;

// Must match CropParams in crop.rs (32 bytes).
struct CropParams {
    uint cx;
    uint cy;
    uint cw;
    uint ch;
    uint dst_w;
    uint dst_h;
    uint flip;
    uint pad;
};

static float box_avg_r(texture2d<float, access::read> tex, float x0, float x1, float y0, float y1, uint max_x, uint max_y) {
    uint ix0 = uint(floor(x0));
    uint ix1 = min(uint(ceil(x1)), max_x);
    uint iy0 = uint(floor(y0));
    uint iy1 = min(uint(ceil(y1)), max_y);
    float sum = 0.0;
    float wsum = 0.0;
    for (uint iy = iy0; iy < iy1; ++iy) {
        float wy = min(y1, float(iy + 1)) - max(y0, float(iy));
        for (uint ix = ix0; ix < ix1; ++ix) {
            float wx = min(x1, float(ix + 1)) - max(x0, float(ix));
            float w = wx * wy;
            sum += tex.read(uint2(ix, iy)).r * w;
            wsum += w;
        }
    }
    return wsum > 0.0 ? sum / wsum : 0.0;
}

static float2 box_avg_rg(texture2d<float, access::read> tex, float x0, float x1, float y0, float y1, uint max_x, uint max_y) {
    uint ix0 = uint(floor(x0));
    uint ix1 = min(uint(ceil(x1)), max_x);
    uint iy0 = uint(floor(y0));
    uint iy1 = min(uint(ceil(y1)), max_y);
    float2 sum = float2(0.0);
    float wsum = 0.0;
    for (uint iy = iy0; iy < iy1; ++iy) {
        float wy = min(y1, float(iy + 1)) - max(y0, float(iy));
        for (uint ix = ix0; ix < ix1; ++ix) {
            float wx = min(x1, float(ix + 1)) - max(x0, float(ix));
            float w = wx * wy;
            sum += tex.read(uint2(ix, iy)).rg * w;
            wsum += w;
        }
    }
    return wsum > 0.0 ? sum / wsum : float2(0.5);
}

// Crops an NV12 full-range display capture (plane 0 = R8Unorm Y, plane 1 = RG8Unorm CbCr)
// to [cx, cy, cw, ch] and writes directly into an encoder NV12 buffer of size [dst_w, dst_h].
// Exact 1:1 read when crop size equals destination size; continuous box area-average when scaled.
// Dispatched with one thread per 2x2 luma block (= 1 chroma pixel).
kernel void crop_nv12(
    texture2d<float, access::read> src_y [[texture(0)]],
    texture2d<float, access::read> src_uv [[texture(1)]],
    texture2d<float, access::write> dst_y [[texture(2)]],
    texture2d<float, access::write> dst_uv [[texture(3)]],
    constant CropParams &p [[buffer(0)]],
    uint2 gid [[thread_position_in_grid]]
) {
    uint uv_w = p.dst_w >> 1;
    uint uv_h = p.dst_h >> 1;
    if (gid.x >= uv_w || gid.y >= uv_h) {
        return;
    }

    if (p.cw == p.dst_w && p.ch == p.dst_h) {
        uint dx0 = gid.x << 1;
        uint dy0 = gid.y << 1;
        for (uint oy = 0; oy < 2; ++oy) {
            uint dy = dy0 + oy;
            uint sy = p.flip != 0 ? (p.cy + p.ch - 1 - dy) : (p.cy + dy);
            for (uint ox = 0; ox < 2; ++ox) {
                uint dx = dx0 + ox;
                float luma = src_y.read(uint2(p.cx + dx, sy)).r;
                dst_y.write(float4(luma, 0.0, 0.0, 1.0), uint2(dx, dy));
            }
        }
        uint scx_uv = p.cx >> 1;
        uint scy_uv = p.cy >> 1;
        uint sch_uv = p.ch >> 1;
        uint suv_y = p.flip != 0 ? (scy_uv + sch_uv - 1 - gid.y) : (scy_uv + gid.y);
        float2 uv = src_uv.read(uint2(scx_uv + gid.x, suv_y)).rg;
        dst_uv.write(float4(uv.x, uv.y, 0.0, 1.0), gid);
        return;
    }

    float sx_scale = float(p.cw) / float(p.dst_w);
    float sy_scale = float(p.ch) / float(p.dst_h);
    uint max_sx = p.cx + p.cw;
    uint max_sy = p.cy + p.ch;

    uint dx0 = gid.x << 1;
    uint dy0 = gid.y << 1;
    for (uint oy = 0; oy < 2; ++oy) {
        uint dy = dy0 + oy;
        uint eff_dy = p.flip != 0 ? (p.dst_h - 1 - dy) : dy;
        float y0 = float(p.cy) + float(eff_dy) * sy_scale;
        float y1 = float(p.cy) + float(eff_dy + 1) * sy_scale;
        for (uint ox = 0; ox < 2; ++ox) {
            uint dx = dx0 + ox;
            float x0 = float(p.cx) + float(dx) * sx_scale;
            float x1 = float(p.cx) + float(dx + 1) * sx_scale;
            float luma = box_avg_r(src_y, x0, x1, y0, y1, max_sx, max_sy);
            dst_y.write(float4(luma, 0.0, 0.0, 1.0), uint2(dx, dy));
        }
    }

    uint scx_uv = p.cx >> 1;
    uint scy_uv = p.cy >> 1;
    uint max_uv_x = (p.cx + p.cw) >> 1;
    uint max_uv_y = (p.cy + p.ch) >> 1;
    uint eff_uv_y = p.flip != 0 ? (uv_h - 1 - gid.y) : gid.y;
    float ux0 = float(scx_uv) + float(gid.x) * sx_scale;
    float ux1 = float(scx_uv) + float(gid.x + 1) * sx_scale;
    float uy0 = float(scy_uv) + float(eff_uv_y) * sy_scale;
    float uy1 = float(scy_uv) + float(eff_uv_y + 1) * sy_scale;
    float2 uv = box_avg_rg(src_uv, ux0, ux1, uy0, uy1, max_uv_x, max_uv_y);
    dst_uv.write(float4(uv.x, uv.y, 0.0, 1.0), gid);
}
