// AMD FSR 4.0.2 ML Frame Generation multi-frame compositor (pass190) time-t variant.
// Adapts PengVIn's time-tilted pass190 interpolation (GPL-3.0-or-later) to DXIL (SM 6.6)
// so AMD's stock amd_fidelityfx_framegeneration_dx12.dll 4.0.2 can generate 3x and 4x frames
// from a single ML network pass per real frame.
//
// Compile-time defines:
//   MFG_STRIDE : 11544 (4k model) or 23064 (8k model)
//   MFG_T      : interpolation time in (0, 1), e.g. 0.33333334f, 0.66666669f, 0.25f, 0.75f
//   MFG_LEAN   : weight tilt power (default 2.0f, matches PengVIn default)

#ifndef MFG_STRIDE
#define MFG_STRIDE 11544u
#endif
#ifndef MFG_T
#define MFG_T 0.5f
#endif
#ifndef MFG_LEAN
#define MFG_LEAN 2.0f
#endif

cbuffer CsFrameInterpolationConstants : register(b0) {
    uint2  renderSize;
    uint2  displaySize;
    int    reset;
    uint   backBufferTransferFunction;
    int    hudlessAttachedFactor;
    int    dispatchFlags;
    float2 minMaxLuminance;
    float2 generationRectMinUV;
    float2 generationRectMaxUV;
    uint2  _pad1;
    float3 debugBarColor;
    uint   _pad2;
};

cbuffer CsTensorSizes : register(b1) {
    uint4 tensorSizes[92];
};

SamplerState       g_sampler_linear              : register(s0);
Texture2D<float4>  r_input_rgb0                  : register(t1);
Texture2D<float4>  r_input_rgb1                  : register(t2);
Texture2D<half2>   rw_output_flow_0to05          : register(t3);
Texture2D<half2>   rw_output_flow_1to05          : register(t4);
Texture2D<uint2>   r_input_packed_splatted0to05  : register(t5);
Texture2D<uint2>   r_input_packed_splatted1to05  : register(t6);
Texture2D<float4>  r_hudless_ui                  : register(t7);

RWByteAddressBuffer ScratchBuffer                : register(u0);
RWTexture2D<float4> rw_prediction                : register(u1);

static float2 unpack_half2(uint packed) {
    return float2(f16tof32(packed & 0xffffu), f16tof32(packed >> 16u));
}

static float sample_splat_valid(Texture2D<uint2> tex, float2 uv) {
    uint4 r = tex.GatherRed(g_sampler_linear, uv);
    uint4 g = tex.GatherGreen(g_sampler_linear, uv);
    float4 ok = float4(r != 2080340991u) * float4(float4(g) >= 1.0f);
    uint w, h;
    tex.GetDimensions(w, h);
    float2 f = frac(float2(w, h) * uv + 0.5f);
    float top = lerp(ok.w, ok.z, f.x);
    float bot = lerp(ok.x, ok.y, f.x);
    return lerp(top, bot, f.y);
}

static float2 load_splat_flow(Texture2D<uint2> tex, float2 uv, float imgW) {
    uint w, h;
    tex.GetDimensions(w, h);
    float2 dim = float2(w, h);
    float half_step = (dim.x / imgW) * 0.5f;
    int2 coord = int2(dim * uv - half_step);
    uint packed = tex.Load(int3(coord, 0)).x;
    float2 v = unpack_half2(packed);
    return (v.x == 65504.0f) ? float2(0.0f, 0.0f) : v;
}

static float3 decode_srgb(float3 c) {
    float3 hi = pow(max(c * (1.0f / 1.055f) + (0.055f / 1.055f), 0.0f), 2.4f);
    float3 lo = c * (1.0f / 12.92f);
    return select(c <= 0.04045f, lo, hi);
}

static float3 decode_pq(float3 c, float max_lum) {
    float3 p = pow(max(c, 0.0f), 1.0f / 78.84375f);
    float3 num = saturate(p - 0.8359375f);
    float3 den = 18.8515625f - 18.6875f * p;
    return pow(max(num / den, 0.0f), 1.0f / 0.1593017578125f) * (10000.0f / max_lum);
}

static float3 decode_scrgb(float3 c, float2 lum) {
    float lo = lum.x * 0.0125f;
    float span = (lum.y - lum.x) * 0.0125f;
    return (c - lo) / span;
}

static float2 tilt_pair(float a, float b, float a0, float a1, float guard) {
    float s = a + b;
    float wa = a * a0;
    float wb = b * a1;
    float r = s / max(wa + wb, guard);
    return float2(wa * r, wb * r);
}

[numthreads(8, 8, 1)]
void main(uint3 tid : SV_DispatchThreadID) {
    uint imgW_u, imgH_u;
    r_input_rgb0.GetDimensions(imgW_u, imgH_u);
    int imgW = (int)imgW_u;
    int imgH = (int)imgH_u;
    if ((int)tid.x >= imgW || (int)tid.y >= imgH) {
        return;
    }

    float px = (float)(int)tid.x + 0.5f;
    float py = (float)(int)tid.y + 0.5f;
    float2 uv = float2(px / (float)imgW, py / (float)imgH);

    bool outside = (uv.x > generationRectMaxUV.x || uv.y > generationRectMaxUV.y ||
                    uv.x < generationRectMinUV.x || uv.y < generationRectMinUV.y);
    float3 col;
    bool is_outside_rect = false;

    if (outside || reset != 0) {
        is_outside_rect = outside;
        col = r_input_rgb1.Load(int3(tid.xy, 0)).rgb;
    } else {
        uint tw = tensorSizes[90].x;
        uint th = tensorSizes[90].y;
        float qx = max(px * 0.25f - 0.5f, 0.0f);
        float qy = max(py * 0.25f - 0.5f, 0.0f);
        uint x0 = min((uint)(int)floor(qx), tw - 1u);
        uint y0 = min((uint)(int)floor(qy), th - 1u);
        uint x1 = min(x0 + 1u, tw - 1u);
        uint y1 = min(y0 + 1u, th - 1u);
        float fx = saturate(qx - (float)(int)x0);
        float fy = saturate(qy - (float)(int)y0);

        uint col0 = x0 * 12u + 12u;
        uint col1 = x1 * 12u + 12u;
        uint row0 = y0 + 1u;
        uint row1 = y1 + 1u;

        float h[6];
        [unroll]
        for (uint k = 0u; k < 6u; k += 2u) {
            uint off = 2u * k;
            float2 w00 = unpack_half2(ScratchBuffer.Load(MFG_STRIDE * row0 + col0 + off));
            float2 w10 = unpack_half2(ScratchBuffer.Load(MFG_STRIDE * row0 + col1 + off));
            float2 w01 = unpack_half2(ScratchBuffer.Load(MFG_STRIDE * row1 + col0 + off));
            float2 w11 = unpack_half2(ScratchBuffer.Load(MFG_STRIDE * row1 + col1 + off));
            float2 w = lerp(lerp(w00, w10, fx), lerp(w01, w11, fx), fy);
            h[k] = w.x;
            h[k + 1u] = w.y;
        }

        const float t = MFG_T;
        const float k0 = 2.0f * t;
        const float k1 = 2.0f * (1.0f - t);
        const float a0 = pow(1.0f - t, MFG_LEAN);
        const float a1 = pow(t, MFG_LEAN);
        const float guard = 1e-6f * min(a0, a1);
        const float m0 = (2.0f * a0) / (a0 + a1);
        const float m1 = (2.0f * a1) / (a0 + a1);

        float v1 = sample_splat_valid(r_input_packed_splatted1to05, uv);
        float v0 = sample_splat_valid(r_input_packed_splatted0to05, uv);
        float2 s0 = load_splat_flow(r_input_packed_splatted0to05, uv, (float)imgW) * k0;
        float2 s1 = load_splat_flow(r_input_packed_splatted1to05, uv, (float)imgW) * k1;

        float2 uv_h = float2(half2(uv));
        float2 f0 = float2(rw_output_flow_0to05.SampleLevel(g_sampler_linear, uv_h, 0.0f)) * k0;
        float2 f1 = float2(rw_output_flow_1to05.SampleLevel(g_sampler_linear, uv_h, 0.0f)) * k1;

        float2 uv_s1 = clamp(uv - s1, generationRectMinUV, generationRectMaxUV);
        float2 uv_s0 = clamp(uv - s0, generationRectMinUV, generationRectMaxUV);
        float2 uv_f0 = clamp(uv + f0, generationRectMinUV, generationRectMaxUV);
        float2 uv_f1 = clamp(uv + f1, generationRectMinUV, generationRectMaxUV);

        float3 rgb1_s1 = r_input_rgb1.SampleLevel(g_sampler_linear, uv_s1, 0.0f).rgb;
        float3 rgb0_s0 = r_input_rgb0.SampleLevel(g_sampler_linear, uv_s0, 0.0f).rgb;
        float3 rgb0_f0 = r_input_rgb0.SampleLevel(g_sampler_linear, uv_f0, 0.0f).rgb;
        float3 rgb1_f1 = r_input_rgb1.SampleLevel(g_sampler_linear, uv_f1, 0.0f).rgb;

        float3 splat_a = lerp(rgb0_s0, rgb1_s1, v1);
        float3 splat_b = lerp(rgb1_s1, rgb0_s0, v0);

        float2 pAB = tilt_pair(h[1], h[0], a0, a1, guard);
        float2 qAB = tilt_pair(h[2], h[3], a0, a1, guard);

        float3 rgb0_p = r_input_rgb0.Load(int3(tid.xy, 0)).rgb;
        float3 rgb1_p = r_input_rgb1.Load(int3(tid.xy, 0)).rgb;
        float h4_half = h[4] * 0.5f;

        col = pAB.y * splat_a
            + pAB.x * splat_b
            + qAB.x * rgb0_f0
            + qAB.y * rgb1_f1
            + h4_half * (m0 * rgb0_p + m1 * rgb1_p);
    }

    if (hudlessAttachedFactor != 0) {
        float3 hudless = r_hudless_ui.Load(int3(tid.xy, 0)).rgb;
        if (is_outside_rect) {
            col = hudless;
        } else {
            float3 cur = r_input_rgb1.Load(int3(tid.xy, 0)).rgb;
            if (any(abs(cur - hudless) > 0.0f)) {
                float3 a = 0.0f, b = 0.0f;
                if (backBufferTransferFunction == 0u) {
                    a = decode_srgb(cur);
                    b = decode_srgb(hudless);
                } else if (backBufferTransferFunction == 1u) {
                    a = decode_pq(cur, minMaxLuminance.y);
                    b = decode_pq(hudless, minMaxLuminance.y);
                } else if (backBufferTransferFunction == 2u) {
                    a = decode_scrgb(cur, minMaxLuminance);
                    b = decode_scrgb(hudless, minMaxLuminance);
                }
                float3 mx = max(a, b);
                float3 mn = min(a, b);
                float3 ratio = select(mx != 0.0f, mn / mx, float3(0.0f, 0.0f, 0.0f));
                float3 diff = saturate((1.0f - ratio) * 10.0f);
                float alpha = max(diff.r, max(diff.g, diff.b));
                if (alpha > 0.001f) {
                    col = lerp(col, hudless, alpha);
                }
            }
        }
    }

    if ((dispatchFlags & 1) != 0) {
        if (tid.x < 16u) {
            col.g = 1.0f;
        } else if (tid.x > displaySize.x - 16u) {
            col += debugBarColor;
        }
    }
    if ((dispatchFlags & 2) != 0) {
        uint barH = (uint)max(32.0f, (float)displaySize.x * 0.015f);
        if (tid.y < barH && reset == 1) {
            col.r = 1.0f;
        }
    }

    rw_prediction[tid.xy] = float4(col, 0.0f);
}
