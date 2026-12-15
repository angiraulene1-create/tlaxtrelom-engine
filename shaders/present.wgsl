// SPDX-License-Identifier: MIT
// Copyright (c) 2026 angiraulene1-create
//
// Pase de presentación: toma el HDR lineal del frame offscreen, lo expone,
// lo tone-mapea y lo escribe en el swapchain. Es el único punto del pipeline
// que comprime rango dinámico; los pases de escena deben entregar lineal.

struct Present {
    resolution: vec2<f32>,
    time: f32,
    exposure: f32,
    bloom: f32,
    _pad: vec3<f32>,
}

@group(0) @binding(0) var hdr_texture: texture_2d<f32>;
@group(0) @binding(1) var hdr_sampler: sampler;
@group(0) @binding(2) var<uniform> present: Present;

@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    var p = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>( 3.0, -1.0),
        vec2<f32>(-1.0,  3.0),
    );
    return vec4<f32>(p[i], 0.0, 1.0);
}

fn aces(x: vec3<f32>) -> vec3<f32> {
    let a = 2.51;
    let b = 0.03;
    let c = 2.43;
    let d = 0.59;
    let e = 0.14;
    return clamp((x * (a * x + b)) / (x * (c * x + d) + e), vec3<f32>(0.0), vec3<f32>(1.0));
}

// Diente de león (blue-noise aproximado): con destino de 8 bits por canal,
// un gradiente suave bandea si se cuantiza a secas.
fn dither(frag: vec2<f32>) -> f32 {
    let q = fract(frag * vec2<f32>(0.06711056, 0.00583715));
    return fract(52.9829189 * q.x * q.y) - 0.5;
}

fn sample_hdr(uv: vec2<f32>) -> vec3<f32> {
    return max(textureSample(hdr_texture, hdr_sampler, clamp(uv, vec2<f32>(0.0), vec2<f32>(1.0))).rgb, vec3<f32>(0.0));
}

fn luminance(c: vec3<f32>) -> f32 {
    return dot(c, vec3<f32>(0.2126, 0.7152, 0.0722));
}

@fragment
fn fs_main(@builtin(position) frag: vec4<f32>) -> @location(0) vec4<f32> {
    let res = max(present.resolution, vec2<f32>(1.0, 1.0));
    let uv = frag.xy / res;
    let hdr = sample_hdr(uv);
    var color = hdr;
    if (present.bloom > 0.001) {
        let t1 = 1.0 / res;
        let t2 = t1 * 2.0;
        var bloom = vec3<f32>(0.0);
        var wsum = 0.0;
        for (var y: i32 = -2; y <= 2; y = y + 1) {
            for (var x: i32 = -2; x <= 2; x = x + 1) {
                let w = exp(-0.22 * f32(x * x + y * y));
                let s = sample_hdr(uv + vec2<f32>(f32(x), f32(y)) * t2);
                let b = max(s - vec3<f32>(1.0), vec3<f32>(0.0));
                bloom = bloom + b * w;
                wsum = wsum + w;
            }
        }
        bloom = bloom / max(wsum, 1.0e-4);
        // realce fino
        let b2 = max(sample_hdr(uv + vec2<f32>(t1.x, 0.0)) - vec3<f32>(1.0), vec3<f32>(0.0))
               + max(sample_hdr(uv - vec2<f32>(t1.x, 0.0)) - vec3<f32>(1.0), vec3<f32>(0.0))
               + max(sample_hdr(uv + vec2<f32>(0.0, t1.y)) - vec3<f32>(1.0), vec3<f32>(0.0))
               + max(sample_hdr(uv - vec2<f32>(0.0, t1.y)) - vec3<f32>(1.0), vec3<f32>(0.0));
        color = hdr + bloom * present.bloom + (b2 * 0.08 * present.bloom);
    }
    let mapped = aces(color * max(present.exposure, 0.0));
    return vec4<f32>(mapped + dither(frag.xy) / 255.0, 1.0);
}
