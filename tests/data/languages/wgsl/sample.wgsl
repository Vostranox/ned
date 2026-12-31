// sample.wgsl
struct Out { @builtin(position) pos: vec4<f32> };

@vertex
fn main(@builtin(vertex_index) i: u32) -> Out {
    var out: Out;
    out.pos = vec4<f32>(f32(i), 0.0, 0.0, 1.0);
    return out;
}
