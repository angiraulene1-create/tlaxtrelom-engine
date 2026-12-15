// SPDX-License-Identifier: MIT
// Copyright (c) 2026 angiraulene1-create
//
// Pipeline de renderizado para mallas estáticas, geometría virtual transmitida
// y politopos N-D proyectados. El mismo shader sirve a 2D, 2.5D, 3D, 4D, 4.5D
// y 5D: la diferencia está en la matriz view-projection y en `params`.
//
// Entrega COLOR LINEAL de rango alto al target HDR del frame; el tone-mapping
// vive exclusivamente en `present.wgsl`.

struct LightSlots {
    // Cuatro ranuras fijas, en el mismo orden que `LightSlots` en Rust
    // (assert de tamaño en `renderer.rs`).
    pos: array<vec4<f32>, 4>,   // xyz = posición, w = alcance en metros
    color: array<vec4<f32>, 4>, // rgb = radiancia, w = 1 si la ranura existe
};

struct SceneUniforms {
    view_proj: mat4x4<f32>,
    camera_pos: vec4<f32>, // xyz = posición de cámara, w = tiempo
    light_dir: vec4<f32>,  // xyz = dirección de luz, w = ojo (0:izq, 1:der, 2:mono)
    // x = tiempo, y = código de dimensión, z = blend del modo fraccionario
    // (3.5d orto↔persp, 4.5d 3D↔4D), w = unlit (1 = 2D)
    params: vec4<f32>,
    // x = inicio de la niebla, y = rampa, z = densidad máxima (metros)
    fog: vec4<f32>,
    // x = apertura de confort de la sesión XR (1 = sin viñeta, 0.4 = máxima
    // chiusura); yzw reservado. Alimenta la viñeta anti-cinetosis del fragment.
    comfort: vec4<f32>,
    // Luces puntuales editables del `SceneDocument`; vacías en la demo.
    lights: LightSlots,
    // View-projection del volumen de la key light (módulo `shadows` del Rust).
    // El orden importa: `SceneUniforms` en Rust espeja campo a campo este struct.
    shadow_vp: mat4x4<f32>,
    // x = mapa activo, y = lado de un texel en coordenadas de textura,
    // z = holgura por la normal en metros, w = cuánto oscurece la sombra.
    shadow: vec4<f32>,
    // x = metallic, y = roughness, z = emissive, w = ao
    material: vec4<f32>,
};

struct OmniShadowUniforms {
    mats: array<mat4x4<f32>, 24>,
    // Por luz: x = habilitada, y = texel UV, z = bias normal, w = fuerza.
    light_meta: array<vec4<f32>, 4>,
};

@group(0) @binding(0) var<uniform> scene: SceneUniforms;
// Mapa de profundidad de la key light y su comparador, compartidos por los dos
// ojos: la sombra no depende de la cámara.
@group(1) @binding(0) var shadow_map: texture_depth_2d;
@group(1) @binding(1) var shadow_sampler: sampler_comparison;
@group(1) @binding(2) var omni_shadow_map: texture_depth_2d_array;
@group(1) @binding(3) var omni_shadow_sampler: sampler_comparison;
@group(1) @binding(4) var<uniform> omni: OmniShadowUniforms;

struct VertexInput {
    @location(0) position: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) color: vec3<f32>,
    @location(3) material: vec4<f32>,
};

struct VertexOutput {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) world_pos: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) color: vec3<f32>,
    // NDC por ojo (xy/w antes del viewport): en estéreo side-by-side el
    // escissor no entra aquí, así que la viñeta se centra en cada ojo.
    @location(3) ndc: vec2<f32>,
    @location(4) material: vec4<f32>,
};

// Viñeta de confort: en reposo (apertura 1) no toca nada; al cerrarse oscurece
// la periferia hasta 1/4 de brillo en las esquinas. El divisor 0.6 normaliza
// el rango [0.4, 1.0] que garantiza ComfortVignette.
fn comfort_factor(ndc: vec2<f32>, aperture: f32) -> f32 {
    let strength = clamp((1.0 - aperture) / 0.6, 0.0, 1.0);
    if (strength <= 0.0) {
        return 1.0;
    }
    let r = clamp(length(ndc) / 1.4142136, 0.0, 1.0);
    let inner = 0.85 - 0.35 * strength;
    let t = smoothstep(inner, 1.0, r);
    return 1.0 - t * 0.75 * strength;
}

// Fracción de la key light que llega a un punto: 1 = despejado, 0 = tapado.
// PCF 3×3, nueve comparaciones con filtro y su media: es lo que da borde blando
// en vez de diente de sierra.
fn shadow_factor(world_pos: vec3<f32>, n: vec3<f32>) -> f32 {
    if (scene.shadow.x < 0.5) {
        return 1.0;
    }
    // Holgura por la normal: el receptor se desplaza ~2 texeles hacia la luz
    // antes de proyectarse. Sin ella la superficie se sombra a sí misma con
    // rayas (acné), porque el depth interpolado nunca coincide con el guardado.
    let p = scene.shadow_vp * vec4<f32>(world_pos + n * scene.shadow.z, 1.0);
    // En WebGPU el clip +Y es arriba y la fila 0 de la textura también: de ahí
    // que la segunda componente se voltee al pasar a coordenadas de textura.
    let uv = vec2<f32>(p.x * 0.5 + 0.5, 0.5 - p.y * 0.5);
    if (any(uv < vec2<f32>(0.0, 0.0)) || any(uv > vec2<f32>(1.0, 1.0)) || p.z > 1.0) {
        // Fuera del volumen de la luz no hay nada proyectado: se ilumina igual.
        return 1.0;
    }
    let t = scene.shadow.y;
    var sum = 0.0;
    for (var oy: i32 = -1; oy <= 1; oy = oy + 1) {
        for (var ox: i32 = -1; ox <= 1; ox = ox + 1) {
            sum = sum + textureSampleCompareLevel(
                shadow_map, shadow_sampler, uv + vec2<f32>(f32(ox), f32(oy)) * t, p.z);
        }
    }
    return mix(1.0, sum / 9.0, scene.shadow.w);
}

fn omni_face_index(dir: vec3<f32>) -> i32 {
    let a = abs(dir);
    if (a.x >= a.y && a.x >= a.z) {
        return select(1, 0, dir.x >= 0.0);
    }
    if (a.y >= a.x && a.y >= a.z) {
        return select(3, 2, dir.y >= 0.0);
    }
    return select(5, 4, dir.z >= 0.0);
}

fn omni_shadow_factor(li: i32, world_pos: vec3<f32>, n: vec3<f32>) -> f32 {
    let m = omni.light_meta[li];
    if (m.x < 0.5) {
        return 1.0;
    }
    let lp = scene.lights.pos[li].xyz;
    let to_frag = world_pos - lp;
    let face = omni_face_index(to_frag);
    let idx = li * 6 + face;
    let p = omni.mats[idx] * vec4<f32>(world_pos + n * m.z, 1.0);
    let uv = vec2<f32>(p.x * 0.5 + 0.5, 0.5 - p.y * 0.5);
    if (any(uv < vec2<f32>(0.0, 0.0)) || any(uv > vec2<f32>(1.0, 1.0)) || p.z > 1.0 || p.w <= 0.0) {
        return 1.0;
    }
    let t = m.y;
    let layer = i32(1 + idx);
    var sum = 0.0;
    for (var oy: i32 = -1; oy <= 1; oy = oy + 1) {
        for (var ox: i32 = -1; ox <= 1; ox = ox + 1) {
            sum = sum + textureSampleCompareLevel(
                omni_shadow_map,
                omni_shadow_sampler,
                uv + vec2<f32>(f32(ox), f32(oy)) * t,
                layer,
                p.z,
            );
        }
    }
    return mix(1.0, sum / 9.0, m.w);
}

@vertex
fn vs_main(model: VertexInput) -> VertexOutput {
    var out: VertexOutput;
    out.world_pos = model.position;
    out.normal = normalize(model.normal);
    out.color = model.color;
    out.material = model.material;
    out.clip_pos = scene.view_proj * vec4<f32>(model.position, 1.0);
    let w = select(-1.0e-6, out.clip_pos.w, abs(out.clip_pos.w) >= 1.0e-6);
    out.ndc = out.clip_pos.xy / w;
    return out;
}

fn fresnel_schlick(cos_theta: f32, f0: vec3<f32>) -> vec3<f32> {
    return f0 + (vec3<f32>(1.0) - f0) * pow(clamp(1.0 - cos_theta, 0.0, 1.0), 5.0);
}

fn distribution_ggx(n_dot_h: f32, roughness: f32) -> f32 {
    let a = roughness * roughness;
    let a2 = a * a;
    let denom = n_dot_h * n_dot_h * (a2 - 1.0) + 1.0;
    return a2 / max(3.14159265 * denom * denom, 1.0e-5);
}

fn geometry_schlick_ggx(n_dot_v: f32, roughness: f32) -> f32 {
    let r = roughness + 1.0;
    let k = (r * r) / 8.0;
    return n_dot_v / max(n_dot_v * (1.0 - k) + k, 1.0e-5);
}

fn geometry_smith(n_dot_v: f32, n_dot_l: f32, roughness: f32) -> f32 {
    return geometry_schlick_ggx(n_dot_v, roughness) * geometry_schlick_ggx(n_dot_l, roughness);
}

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    let albedo = max(in.color, vec3<f32>(0.0));
    let vignette = comfort_factor(in.ndc, scene.comfort.x);

    // Modo 2D: la escena ya viene compuesta en NDC; se presenta plana.
    if (scene.params.w > 0.5) {
        return vec4<f32>(albedo * vignette, 1.0);
    }

    let light = normalize(scene.light_dir.xyz);
    let n = normalize(in.normal);
    let view_dir = normalize(scene.camera_pos.xyz - in.world_pos);
    let shadow = shadow_factor(in.world_pos, n);
    // Material por vértice, con uniform global como multiplicador/base.
    let metallic = clamp(in.material.x * (0.5 + scene.material.x), 0.0, 1.0);
    let roughness = clamp(max(in.material.y, scene.material.y), 0.04, 1.0);
    let emissive = max(in.material.z + scene.material.z, 0.0);
    let ao = clamp(in.material.w * scene.material.w, 0.0, 1.0);

    let f0 = mix(vec3<f32>(0.04), albedo, vec3<f32>(metallic));
    let n_dot_v = max(dot(n, view_dir), 0.0);

    // Key light PBR (GGX + Smith + Schlick)
    let half_dir = normalize(light + view_dir);
    let n_dot_l = max(dot(n, light), 0.0);
    let n_dot_h = max(dot(n, half_dir), 0.0);
    let v_dot_h = max(dot(view_dir, half_dir), 0.0);
    let ndf = distribution_ggx(n_dot_h, roughness);
    let g = geometry_smith(n_dot_v, n_dot_l, roughness);
    let f = fresnel_schlick(v_dot_h, f0);
    let spec = (ndf * g * f) / max(4.0 * n_dot_v * n_dot_l, 1.0e-5);
    let k_s = f;
    let k_d = (vec3<f32>(1.0) - k_s) * (1.0 - metallic);
    let direct = (k_d * albedo / 3.14159265 + spec) * n_dot_l * 2.2 * shadow;

    let ambient = vec3<f32>(0.06 + 0.08 * max(n.y, 0.0)) * albedo * ao;
    let fill_dir = normalize(vec3<f32>(-light.x, 0.35, -light.z));
    let fill_ndl = max(dot(n, fill_dir), 0.0);
    let fill = albedo * fill_ndl * 0.12;

    let rim = pow(1.0 - n_dot_v, 4.0) * (0.04 + 0.12 * (1.0 - roughness)) * (1.0 - metallic);

    var lit = ambient + direct + fill + vec3<f32>(rim) + albedo * emissive;

    // Luces editables del documento: difusa + especular PBR simple.
    for (var i: i32 = 0; i < 4; i = i + 1) {
        let reach = max(scene.lights.pos[i].w, 0.05);
        let to_light = scene.lights.pos[i].xyz - in.world_pos;
        let d = length(to_light);
        let ldir = to_light / max(d, 1.0e-5);
        let ndotp = max(dot(n, ldir), 0.0);
        let falloff = clamp(1.0 - d / reach, 0.0, 1.0);
        let attenuation = (falloff * falloff) * scene.lights.color[i].w;
        let sh = omni_shadow_factor(i, in.world_pos, n);
        let h = normalize(ldir + view_dir);
        let ndh = max(dot(n, h), 0.0);
        let vdh = max(dot(view_dir, h), 0.0);
        let f_p = fresnel_schlick(vdh, f0);
        let spec_p = (distribution_ggx(ndh, roughness) * geometry_smith(n_dot_v, ndotp, roughness) * f_p)
            / max(4.0 * n_dot_v * ndotp, 1.0e-5);
        let kd_p = (vec3<f32>(1.0) - f_p) * (1.0 - metallic);
        let radiance = scene.lights.color[i].rgb * attenuation * sh;
        lit += (kd_p * albedo / 3.14159265 + spec_p) * radiance * ndotp;
    }

    // Niebla de distancia exponencial suave para acentuar profundidad espacial.
    let dist = length(scene.camera_pos.xyz - in.world_pos);
    let fog = clamp((dist - scene.fog.x) / max(scene.fog.y, 1.0), 0.0, scene.fog.z);
    let fog_color = vec3<f32>(0.004, 0.006, 0.012);
    lit = mix(lit, fog_color, fog);

    return vec4<f32>(lit * vignette, 1.0);
}
