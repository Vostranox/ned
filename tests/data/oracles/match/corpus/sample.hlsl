#define MAX_LIGHTS 16
#include "common.hlsli"

namespace Demo
{

    enum LightKind : int
    {
        Directional = 0,
        Point = 1,
        Spot = 2,
    };

    struct Light
    {
        float3 position : POSITION;
        float3 color : COLOR0;
        uint flags;
    };

    float attenuate(float distance)
    {
        return 1.0f / max(distance * distance, 1e-4f);
    }

} // namespace Demo

Texture2D gAlbedo : register(t0);
SamplerState gSampler : register(s0);
StructuredBuffer<float4> gPositions : register(t1);
RWTexture2D<float4> gOutput : register(u0);
Texture2D gShadowMap
    : register(t2);

static const float kPi = 3.14159265f;

struct VSInput
{
    float3 position : POSITION;
    float3 normal : NORMAL;
    float2 uv : TEXCOORD0;
};

struct PSInput
{
    float4 position : SV_Position;
    float3 normal : NORMAL;
    float2 uv : TEXCOORD0;
};

template<typename T>
T saturatedLerp(T a, T b, float t)
{
    return lerp(a, b, saturate(t));
}

float evalLight(uniform Demo::Light light, float3 normal)
{
    auto contribution = dot(normal, light.position);
    int kind = 1;

    switch (kind)
    {
    case 0:
        contribution += 0.5f;
        break;
    default:
        contribution *= 2.0;
        break;
    }

    [unroll]
    for (int i = 0; i < MAX_LIGHTS; ++i)
    {
        contribution += 0.125f;
    }

    while (contribution < 0.0f)
    {
        contribution = -contribution;
    }

    return saturate(contribution);
}

PSInput vertexMain(VSInput input)
{
    PSInput output;
    output.position = float4(input.position, 1.0f);
    output.normal = input.normal;
    output.uv = input.uv;
    return output;
}

float4 fragmentMain(PSInput input)
    : SV_Target
{
    if (input.uv.x < 0.0f)
        discard;

    float4 albedo = gAlbedo.Sample(gSampler, input.uv);
    float ndotl = evalLight(gLight, normalize(input.normal));
    return albedo * ndotl + float4(0.0, 0x10 / 255.0, 1e-3, 1.0f);
}

[numthreads(8, 8, 1)]
void computeMain(uint3 tid : SV_DispatchThreadID)
{
    gOutput[tid.xy] = float4(sin(tid.x), cos(tid.y), 0.0f, 1.0f);
}
