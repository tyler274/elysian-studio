struct Uniforms {
    mvp: mat4x4<f32>,
    model: mat4x4<f32>,
    light_dir: vec4<f32>,
    tint_alpha: vec4<f32>,
};

@group(0) @binding(0)
var<uniform> uniforms: Uniforms;

struct VsIn {
    @location(0) position: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) color: vec3<f32>,
};

struct VsOut {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) color: vec3<f32>,
    @location(1) alpha: f32,
};

@vertex
fn vs_main(in: VsIn) -> VsOut {
    var out: VsOut;
    out.clip_position = uniforms.mvp * vec4<f32>(in.position, 1.0);
    let n = normalize((uniforms.model * vec4<f32>(in.normal, 0.0)).xyz);
    let light = normalize(uniforms.light_dir.xyz);
    let ndl = max(dot(n, light), 0.0);
    let hemi = 0.28 + 0.14 * n.z;
    let shade = clamp(hemi + 0.68 * ndl, 0.20, 1.06);
    out.color = clamp(in.color * shade + uniforms.tint_alpha.xyz, vec3<f32>(0.0), vec3<f32>(1.0));
    out.alpha = uniforms.tint_alpha.w;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    return vec4<f32>(in.color, in.alpha);
}
