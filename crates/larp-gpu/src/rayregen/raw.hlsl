// The passes around FSR Ray Regeneration where it is given the reflections as traced.
// Ported from PengVIn 0.3.0 (GPL-3.0-or-later), apps/pengvin/src/setup/rr/prepare.comp and
// compose.comp. Changed: HLSL, and `step` for reflections traced at the full resolution.
#define RS "RootConstants(num32BitConstants=12, b0), DescriptorTable(SRV(t0, numDescriptors=7), UAV(u0, numDescriptors=5))"
cbuffer Constants : register(b0) {
    int2 size;
    float2 tan_half;
    float4 previous_z;
    uint reset;
    uint step;
    float2 inv_full;
};

static const uint untraced = 1u << 29;
static const int2 around[4] = { int2(-1, 0), int2(1, 0), int2(0, -1), int2(0, 1) };

#if PREPARE

Texture2D<float4> radiance : register(t0);
Texture2D<float4> hit : register(t1);
Texture2D<float> depth : register(t2);
Texture2D<float4> motion : register(t3);
Texture2D<float4> normal_gloss : register(t4);
Texture2D<float4> specular : register(t5);
Texture2D<uint> rays : register(t6);
RWTexture2D<float> linear_depth : register(u0);
RWTexture2D<float4> motion_vectors : register(u1);
RWTexture2D<float4> normals : register(u2);
RWTexture2D<float4> albedo : register(u3);
RWTexture2D<float4> noisy : register(u4);

float2 oct_normal(uint ray) {
    return float2(ray & 4095u, (ray >> 12) & 4095u) / 4095.0;
}

int2 source_pixel(int2 p, uint ray, float z) {
    if ((ray & untraced) == 0u || ray == 0xffffffffu) return p;
    int2 best = int2(-1, -1);
    float error = 0.02;
    [unroll] for (int i = 0; i < 4; ++i) {
        int2 q = clamp(p + around[i], int2(0, 0), size - 1);
        uint candidate = rays[q];
        float delta = abs(depth[q] - z) / max(z, 0.01);
        float2 diff = oct_normal(candidate) - oct_normal(ray);
        float score = delta + dot(diff, diff);
        if ((candidate & untraced) == 0u && score < error) {
            error = score;
            best = q;
        }
    }
    return best;
}

bool finite3(float3 v) {
    // Bits, not isnan: the compiler may assume there are none.
    return all((asuint(v) & 0x7f800000u) != 0x7f800000u);
}

[RootSignature(RS)]
[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    int2 p = int2(id.xy);
    if (any(p >= size)) return;
    uint ray = rays[p];
    int2 q = step == 2 ? p * 2 + int2((uint2(ray >> 24, ray >> 25)) & 1u) : p;
    float z = depth[p];
    float2 xy = ((float2(q) + 0.5) * inv_full * 2.0 - 1.0) * float2(1.0, -1.0) * tan_half;
    float dz = dot(previous_z, float4(xy * z, z, 1.0)) - z;
    float2 mv = motion[q].xy * inv_full;
    float4 material = normal_gloss[q];
    uint3 bytes = uint3(round(material.gba * 255.0));
    uint bits = bytes.x | (bytes.y << 8) | (bytes.z << 16);
    float2 oct = float2(bits & 4095u, bits >> 12) / 4095.0;
    float3 encoded = specular[q].rgb;
    float3 squared = encoded * encoded;
    int2 src = source_pixel(p, ray, z);
    bool valid = ray != 0xffffffffu && src.x >= 0 && z > 0.01 && z < 5000.0;
    if (!valid) src = p;
    float distance = hit[src].x;
    float3 color = radiance[src].rgb;
    if (!valid || !finite3(color) || !(abs(dz) < 65504.0) || !all(abs(mv) < 65504.0)) {
        z = 0.0;
        mv = float2(0.0, 0.0);
        dz = 0.0;
        color = float3(0.0, 0.0, 0.0);
        distance = 0.0;
    }
    float roughness = 1.0 - material.r;
    float3 guide = float3(oct, roughness);
    float4 signal = float4(color, distance >= 0.0 && distance < 65504.0 ? distance : 65504.0);
    bool traced = (ray & untraced) == 0u;
    bool stable = z > 0.0 && roughness <= 0.18 && all(abs(mv) < 0.25 * inv_full);
    float age = stable && traced ? 1.0 : 0.0;
    if (stable && reset == 0) {
        float previous_age = motion_vectors[p].w;
        float previous_depth = linear_depth[p];
        float3 delta = normals[p].xyz - guide;
        if (previous_age > 0.0 && abs(previous_depth - (z + dz)) < 0.01 * z && dot(delta, delta) < 0.001) {
            float4 prior = noisy[p];
            if (!traced && previous_age == 1.0) {
                signal = prior;
                age = 2.0;
            } else if (traced && abs(signal.w - prior.w) <= 0.25 * max(max(signal.w, prior.w), 0.01)) {
                float3 change = abs(signal.rgb - prior.rgb);
                float3 peak = max(signal.rgb, prior.rgb);
                float error = max(change.r, max(change.g, change.b)) / (0.012 + max(peak.r, max(peak.g, peak.b)));
                signal.rgb = lerp(signal.rgb, prior.rgb, 0.68 * (1.0 - smoothstep(0.4, 1.0, error)));
            }
        }
    }
    linear_depth[p] = z;
    motion_vectors[p] = float4(mv, dz, age);
    normals[p] = float4(guide, 0.0);
    albedo[p] = float4(squared * (2.0 - squared), 1.0);
    noisy[p] = signal;
}

#else

Texture2D<float4> filtered : register(t0);
Texture2D<float4> noisy : register(t1);
Texture2D<float4> normals : register(t2);
Texture2D<uint> rays : register(t3);
Texture2D<float> depth : register(t4);
RWTexture2D<float3> radiance : register(u0);

[RootSignature(RS)]
[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    int2 p = int2(id.xy);
    if (any(p >= size)) return;
    if ((rays[p] & untraced) != 0u) return;
    float3 guide = normals[p].xyz;
    float z = depth[p];
    if (z == 0.0) return;
    float3 source = noisy[p].rgb;
    if (guide.z <= 0.18) {
        radiance[p] = source;
        return;
    }
    float3 clean = filtered[p].rgb;
    if (any((asuint(clean) & 0x7f800000u) == 0x7f800000u)) return;
    float3 low = source, high = source;
    [unroll] for (int i = 0; i < 4; ++i) {
        int2 q = clamp(p + around[i], int2(0, 0), size - 1);
        float3 delta = normals[q].xyz - guide;
        if (abs(depth[q] - z) <= 0.02 * z && dot(delta, delta) <= 0.01) {
            float3 near_color = noisy[q].rgb;
            low = min(low, near_color);
            high = max(high, near_color);
        }
    }
    radiance[p] = lerp(source, clamp(clean, low, high), smoothstep(0.18, 0.52, guide.z));
}

#endif
