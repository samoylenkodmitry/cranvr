// 11-bit Khronos EAC-NV12 encoder (`GL_COMPRESSED_R11_EAC` luma + `GL_COMPRESSED_RG11_EAC` chroma)
// with per-block temporal deadzone, XOR delta output, and SIMD-coalesced dirty-band bitmasks.
// Reads full-precision `R16Unorm` / `RG16Unorm` textures produced by `pattern.metal` in the same
// Metal command buffer.
#include <metal_stdlib>
using namespace metal;

constant int kEacMod[16][8] = {
    {-3, -6, -9, -15, 2, 5, 8, 14},
    {-3, -7, -10, -13, 2, 6, 9, 12},
    {-2, -5, -8, -13, 1, 4, 7, 12},
    {-2, -4, -6, -13, 1, 3, 5, 12},
    {-3, -6, -8, -12, 2, 5, 7, 11},
    {-3, -7, -9, -11, 2, 6, 8, 10},
    {-4, -7, -8, -11, 3, 6, 7, 10},
    {-3, -5, -8, -11, 2, 4, 7, 10},
    {-2, -6, -8, -10, 1, 5, 7, 9},
    {-2, -5, -8, -10, 1, 4, 7, 9},
    {-2, -4, -8, -10, 1, 3, 7, 9},
    {-2, -5, -7, -10, 1, 4, 6, 9},
    {-3, -4, -7, -10, 2, 3, 6, 9},
    {-1, -2, -3, -10, 0, 1, 2, 9},
    {-4, -6, -8, -9, 3, 5, 7, 8},
    {-3, -5, -7, -9, 2, 4, 6, 8}
};

struct EacParams {
    uint width;      // visible combined stereo luma width
    uint height;     // visible luma height
    uint band_rows;  // luma rows per dirty band (multiple of 8)
    uint key;        // non-zero writes absolute blocks instead of XOR deltas
    uint tol;        // 11-bit luma temporal deadzone tolerance (8 ~= 1.0 8-bit LSB)
    uint uv_tol;     // 11-bit chroma temporal deadzone tolerance
    uint pad[2];
};

static inline ulong bswap64(ulong x) {
    return ((x & 0x00000000000000FFul) << 56) |
           ((x & 0x000000000000FF00ul) << 40) |
           ((x & 0x0000000000FF0000ul) << 24) |
           ((x & 0x00000000FF000000ul) << 8) |
           ((x & 0x000000FF00000000ul) >> 8) |
           ((x & 0x0000FF0000000000ul) >> 24) |
           ((x & 0x00FF000000000000ul) >> 40) |
           ((x & 0xFF00000000000000ul) >> 56);
}

// Returns `0` to keep the encoded block when every sample stays inside the tight error floor, or
// when the delta matches zero-mean high-pass temporal dithering (capped coherent mean shift,
// bounded MAE, no sharp single-pixel edge jump). Otherwise returns the `dirty_words` counter slot
// identifying the rejecting check: `4` mean shift, `5` MAE, `6` peak pixel delta.
static inline uint prev_block_reject(ulong prev_le, thread const float v[16], float tol) {
    ulong word = bswap64(prev_le);
    int base = int((word >> 56) & 0xFFul);
    int mult = int((word >> 52) & 0xFul);
    uint tbl = uint((word >> 48) & 0xFul);
    int center = base * 8 + 4;
    int scale = mult == 0 ? 1 : mult * 8;
    float max_e = 0.0f;
    float abs_sum = 0.0f;
    float signed_sum = 0.0f;
    for (int x = 0; x < 4; x++) {
        for (int y = 0; y < 4; y++) {
            uint idx = uint((word >> (45 - (x * 4 + y) * 3)) & 0x7ul);
            float pv = float(clamp(center + kEacMod[tbl][idx] * scale, 0, 2047));
            float d = v[y * 4 + x] - pv;
            float ad = fabs(d);
            max_e = max(max_e, ad);
            abs_sum += ad;
            signed_sum += d;
        }
    }
    if (max_e <= min(tol, 12.0f)) {
        return 0u;
    }
    if (fabs(signed_sum) > min(tol * 0.35f, 16.0f) * 16.0f) {
        return 4u;
    }
    if (abs_sum > tol * (16.0f * 0.90f)) {
        return 5u;
    }
    if (max_e > min(tol * 2.50f, 80.0f)) {
        return 6u;
    }
    return 0u;
}

static inline void record_y_reject(device atomic_uint *dirty_words, uint reject_slot) {
    uint c_mean = simd_sum(uint(reject_slot == 4u));
    uint c_mae = simd_sum(uint(reject_slot == 5u));
    uint c_max = simd_sum(uint(reject_slot == 6u));
    if (simd_is_first()) {
        if (c_mean != 0u) {
            atomic_fetch_add_explicit(&dirty_words[4], c_mean, memory_order_relaxed);
        }
        if (c_mae != 0u) {
            atomic_fetch_add_explicit(&dirty_words[5], c_mae, memory_order_relaxed);
        }
        if (c_max != 0u) {
            atomic_fetch_add_explicit(&dirty_words[6], c_max, memory_order_relaxed);
        }
    }
}

// High-quality 11-bit R11_EAC encoder over row-major 4x4 values in [0, 2047].
// Hits exact 0, 1024 (neutral chroma), and 2047, uses sub-LSB `mult == 0` 11-bit gradients on
// smooth blocks (including table 13 step-1 for dark fog), and searches 4 tables on sharp edges.
static inline ulong encode_eac_r11(thread const float v[16]) {
    float lo = v[0], hi = v[0];
    for (int i = 1; i < 16; i++) {
        lo = min(lo, v[i]);
        hi = max(hi, v[i]);
    }

    // Exact constant endpoints and neutral chroma (table 6: mod[0] = -4, mod[4] = +3).
    if (hi <= 0.25f) {
        return bswap64((0ul << 56) | (6ul << 48));
    }
    if (lo >= 2046.75f) {
        return bswap64((255ul << 56) | (6ul << 48) | 0x0000924924924924ul);
    }
    if (lo >= 1023.6f && hi <= 1024.4f) {
        return bswap64((128ul << 56) | (6ul << 48));
    }

    float mid = 0.5f * (lo + hi);
    int base_c = clamp(int(rint((mid - 4.0f) * 0.125f)), 0, 255);
    float bc = float(base_c * 8 + 4);
    float hspan = max(bc - lo, hi - bc);

    // Exact flat block centered on `base * 8 + 4` (table 13 has mod[4] == 0).
    if (hspan < 0.5f) {
        return bswap64((ulong(base_c) << 56) | (13ul << 48) | 0x0000924924924924ul);
    }

    // Sub-LSB 11-bit gradient mode (`mult == 0`, step down to 1/8 of an 8-bit LSB).
    if (hspan <= 14.5f) {
        uint tbl = (lo >= bc - 3.5f && hi <= bc + 2.5f) ? 13u
                 : (hspan <= 9.0f ? 15u : 0u);
        ulong out = (ulong(base_c) << 56) | (ulong(tbl) << 48);
        for (int x = 0; x < 4; x++) {
            for (int y = 0; y < 4; y++) {
                float d = v[y * 4 + x] - bc;
                uint bi = 0u;
                float be = fabs(d - float(kEacMod[tbl][0]));
                for (uint k = 1; k < 8; k++) {
                    float e = fabs(d - float(kEacMod[tbl][k]));
                    if (e < be) {
                        be = e;
                        bi = k;
                    }
                }
                out |= ulong(bi) << (45 - (x * 4 + y) * 3);
            }
        }
        return bswap64(out);
    }

    // Standard range: search 4 complementary tables {0, 4, 13, 15} for lowest SSE on crisp edges.
    const uint cands[4] = {0u, 4u, 13u, 15u};
    const float max_pos[4] = {14.0f, 11.0f, 9.0f, 8.0f};
    const float max_neg[4] = {15.0f, 12.0f, 10.0f, 9.0f};
    float best_sse = 1e30f;
    ulong best_out = 0ul;
    for (int ci = 0; ci < 4; ci++) {
        uint tbl = cands[ci];
        float m_pos = (hi - bc) / (max_pos[ci] * 8.0f);
        float m_neg = (bc - lo) / (max_neg[ci] * 8.0f);
        uint mult = uint(clamp(ceil(max(m_pos, m_neg)), 1.0f, 15.0f));
        float step = float(mult * 8);
        float lev[8];
        for (uint k = 0; k < 8; k++) {
            lev[k] = clamp(bc + float(kEacMod[tbl][k]) * step, 0.0f, 2047.0f);
        }
        float sse = 0.0f;
        ulong idx_bits = 0ul;
        for (int x = 0; x < 4; x++) {
            for (int y = 0; y < 4; y++) {
                float px = v[y * 4 + x];
                uint bi = 0u;
                float be = fabs(px - lev[0]);
                for (uint k = 1; k < 8; k++) {
                    float e = fabs(px - lev[k]);
                    if (e < be) {
                        be = e;
                        bi = k;
                    }
                }
                sse += be * be;
                idx_bits |= ulong(bi) << (45 - (x * 4 + y) * 3);
            }
        }
        if (sse < best_sse) {
            best_sse = sse;
            best_out = (ulong(base_c) << 56) | (ulong(mult) << 52) | (ulong(tbl) << 48) | idx_bits;
        }
    }
    return bswap64(best_out);
}

static inline void mark_band_dirty(
    device atomic_uint *dirty_words,
    uint band,
    bool is_dirty,
    uint count_slot
) {
    uint lo = (is_dirty && band < 32u) ? (1u << band) : 0u;
    uint hi = (is_dirty && band >= 32u && band < 64u) ? (1u << (band - 32u)) : 0u;
    uint count = simd_sum(uint(is_dirty));
    lo = simd_or(lo);
    hi = simd_or(hi);
    if (simd_is_first()) {
        if (lo != 0u) {
            atomic_fetch_or_explicit(&dirty_words[0], lo, memory_order_relaxed);
        }
        if (hi != 0u) {
            atomic_fetch_or_explicit(&dirty_words[1], hi, memory_order_relaxed);
        }
        if (count != 0u) {
            atomic_fetch_add_explicit(&dirty_words[count_slot], count, memory_order_relaxed);
        }
    }
}

kernel void encode_eac11_y_delta(
    texture2d<float, access::read> luma [[texture(0)]],
    device ulong *prev_y [[buffer(0)]],
    device ulong *out_y [[buffer(1)]],
    device atomic_uint *dirty_words [[buffer(2)]],
    constant EacParams &p [[buffer(3)]],
    uint2 gid [[thread_position_in_grid]]
) {
    uint bwx = (p.width + 3u) >> 2;
    uint bwy = (p.height + 3u) >> 2;
    bool in_bounds = gid.x < bwx && gid.y < bwy;
    bool dirty = false;
    uint reject_slot = 0u;
    uint band = (gid.y * 4u) / p.band_rows;
    if (in_bounds) {
        float yv[16];
        for (uint dy = 0; dy < 4; dy++) {
            uint py = min(gid.y * 4u + dy, p.height - 1u);
            for (uint dx = 0; dx < 4; dx++) {
                uint px = min(gid.x * 4u + dx, p.width - 1u);
                yv[dy * 4 + dx] = saturate(luma.read(uint2(px, py)).r) * 2047.0f;
            }
        }
        uint idx = gid.y * bwx + gid.x;
        if (p.key != 0u) {
            ulong cur = encode_eac_r11(yv);
            prev_y[idx] = cur;
            out_y[idx] = cur;
            dirty = true;
        } else {
            ulong prev = prev_y[idx];
            reject_slot = p.tol > 0u ? prev_block_reject(prev, yv, float(p.tol)) : 0u;
            if (p.tol > 0u && reject_slot == 0u) {
                out_y[idx] = 0ul;
            } else {
                ulong cur = encode_eac_r11(yv);
                ulong diff = cur ^ prev;
                prev_y[idx] = cur;
                out_y[idx] = diff;
                dirty = diff != 0ul;
            }
        }
    }
    mark_band_dirty(dirty_words, band, dirty, 2u);
    record_y_reject(dirty_words, reject_slot);
}

kernel void encode_eac11_uv_delta(
    texture2d<float, access::read> chroma [[texture(0)]],
    device ulong2 *prev_uv [[buffer(0)]],
    device ulong2 *out_uv [[buffer(1)]],
    device atomic_uint *dirty_words [[buffer(2)]],
    constant EacParams &p [[buffer(3)]],
    uint2 gid [[thread_position_in_grid]]
) {
    uint cw = (p.width + 1u) >> 1;
    uint ch = (p.height + 1u) >> 1;
    uint bwx = (cw + 3u) >> 2;
    uint bwy = (ch + 3u) >> 2;
    bool in_bounds = gid.x < bwx && gid.y < bwy;
    bool dirty = false;
    uint band = (gid.y * 8u) / p.band_rows;
    if (in_bounds) {
        float u[16], v[16];
        for (uint dy = 0; dy < 4; dy++) {
            uint py = min(gid.y * 4u + dy, ch - 1u);
            for (uint dx = 0; dx < 4; dx++) {
                uint px = min(gid.x * 4u + dx, cw - 1u);
                float2 c = chroma.read(uint2(px, py)).rg;
                // Map neutral 0.5 to exact 1024.0 so flat gray hits table 6 (-4) with zero shift.
                u[dy * 4 + dx] = clamp((c.x - 0.5f) * 2047.0f + 1024.0f, 0.0f, 2047.0f);
                v[dy * 4 + dx] = clamp((c.y - 0.5f) * 2047.0f + 1024.0f, 0.0f, 2047.0f);
            }
        }
        uint idx = gid.y * bwx + gid.x;
        if (p.key != 0u) {
            ulong2 cur = ulong2(encode_eac_r11(u), encode_eac_r11(v));
            prev_uv[idx] = cur;
            out_uv[idx] = cur;
            dirty = true;
        } else {
            ulong2 prev = prev_uv[idx];
            bool keep_u = p.uv_tol > 0u && prev_block_reject(prev.x, u, float(p.uv_tol)) == 0u;
            bool keep_v = p.uv_tol > 0u && prev_block_reject(prev.y, v, float(p.uv_tol)) == 0u;
            ulong cur_u = keep_u ? prev.x : encode_eac_r11(u);
            ulong cur_v = keep_v ? prev.y : encode_eac_r11(v);
            ulong2 cur = ulong2(cur_u, cur_v);
            ulong2 diff = cur ^ prev;
            prev_uv[idx] = cur;
            out_uv[idx] = diff;
            dirty = (diff.x | diff.y) != 0ul;
        }
    }
    mark_band_dirty(dirty_words, band, dirty, 3u);
}
