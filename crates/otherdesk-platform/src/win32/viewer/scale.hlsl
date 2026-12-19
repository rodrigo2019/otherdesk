// Match screen::resize_with: sample at pixel centres, clamp at each edge.
// No filtering or gamma conversion in the texture view.
Texture2D<float4> source : register(t0);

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

float4 catmull(float t) {
    float t2 = t * t;
    float t3 = t2 * t;
    return float4(-0.5 * t + t2 - 0.5 * t3,
                   1 - 2.5 * t2 + 1.5 * t3,
                   0.5 * t + 2 * t2 - 1.5 * t3,
                  -0.5 * t2 + 0.5 * t3);
}

float4 pixel(Vertex input) : SV_Target {
    uint w, h;
    source.GetDimensions(w, h);
    int2 size = int2(w, h);
    float2 p = input.uv * size - 0.5;
    int2 base = int2(floor(p)) - 1;
    float4 wx = catmull(frac(p.x)), wy = catmull(frac(p.y));
    float3 rgb = 0;
    [unroll] for (int y = 0; y < 4; ++y) {
        [unroll] for (int x = 0; x < 4; ++x) {
            int2 at = clamp(base + int2(x, y), int2(0, 0), size - 1);
            rgb += source.Load(int3(at, 0)).rgb * (wx[x] * wy[y]);
        }
    }
    return float4(rgb, 1);
}
