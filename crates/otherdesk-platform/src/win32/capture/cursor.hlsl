Texture2D<float4> saved : register(t0);
Texture2D<float4> icon : register(t1);

struct Vertex {
    float4 position : SV_Position;
    float2 uv : TEXCOORD0;
};

Vertex vertex(uint id : SV_VertexID) {
    Vertex result;
    result.uv = float2((id << 1) & 2, id & 2);
    result.position = float4(result.uv * float2(2, -2) + float2(-1, 1), 0, 1);
    return result;
}

float4 pixel(Vertex input) : SV_Target {
    uint w, h;
    saved.GetDimensions(w, h);
    int3 p = int3(input.uv * float2(w, h), 0);
    float3 background = saved.Load(p).rgb;
    float3 black = icon.Load(p).rgb;
    float3 white = icon.Load(p + int3(0, h, 0)).rgb;
    // DrawIconEx on black and white gives both endpoints of alpha blending,
    // including the reversed endpoints of a monochrome invert mask.
    return float4(lerp(black, white, background), 1);
}
