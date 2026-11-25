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
};

@group(0) @binding(0) var<uniform> scene: SceneUniforms;
// Mapa de profundidad de la key light y su comparador, compartidos por los dos
// ojos: la sombra no depende de la cámara.
@group(1) @binding(0) var shadow_map: texture_depth_2d;
@group(1) @binding(1) var shadow_sampler: sampler_comparison;

struct VertexInput {
    @location(0) position: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) color: vec3<f32>,
};

struct VertexOutput {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) world_pos: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) color: vec3<f32>,
    // NDC por ojo (xy/w antes del viewport): en estéreo side-by-side el
    // escissor no entra aquí, así que la viñeta se centra en cada ojo.
    @location(3) ndc: vec2<f32>,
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

@vertex
fn vs_main(model: VertexInput) -> VertexOutput {
    var out: VertexOutput;
    out.world_pos = model.position;
    out.normal = normalize(model.normal);
    out.color = model.color;
    out.clip_pos = scene.view_proj * vec4<f32>(model.position, 1.0);
    let w = select(-1.0e-6, out.clip_pos.w, abs(out.clip_pos.w) >= 1.0e-6);
    out.ndc = out.clip_pos.xy / w;
    return out;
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
    // Solo la key light se ocluye: el relleno, el ambiente, el rim y las
    // puntuales editables siguen dando igual en sombra (v1 deliberado).
    let shadow = shadow_factor(in.world_pos, n);

    // Key light (Lambert) + luz de relleno fría desde el lado opuesto.
    let ndotl = max(dot(n, light), 0.0);
    let ambient = 0.14 + 0.10 * max(n.y, 0.0);
    let diffuse = ndotl * 0.78 * shadow;
    let fill_dir = normalize(vec3<f32>(-light.x, 0.35, -light.z));
    let fill = max(dot(n, fill_dir), 0.0) * 0.22;

    // Especular Blinn-Phong con exponente dependiente del blend dimensional.
    let half_dir = normalize(light + view_dir);
    let spec_power = 24.0 + 40.0 * clamp(scene.params.z, 0.0, 1.0);
    let spec = pow(max(dot(n, half_dir), 0.0), spec_power) * 0.30 * shadow;

    // Rim light: separa siluetas del fondo, especialmente útil en VR.
    let rim = pow(1.0 - max(dot(n, view_dir), 0.0), 3.0) * 0.18;

    var lit = albedo * (ambient + diffuse + fill) + vec3<f32>(spec + rim);

    // Luces editables del documento: Lambert con caída cuadrática recortada al
    // alcance. Las cuatro ranuras se recorren siempre —el bucle no depende de
    // datos dinámicos— y una vacía aporta 0 porque su `color.w` es 0.
    var point = vec3<f32>(0.0);
    for (var i: i32 = 0; i < 4; i = i + 1) {
        let reach = max(scene.lights.pos[i].w, 0.05);
        let to_light = scene.lights.pos[i].xyz - in.world_pos;
        let d = length(to_light);
        let ndotp = max(dot(n, to_light / max(d, 1.0e-5)), 0.0);
        let falloff = clamp(1.0 - d / reach, 0.0, 1.0);
        point += scene.lights.color[i].rgb * ndotp * (falloff * falloff) *
            scene.lights.color[i].w;
    }
    lit += albedo * point;

    // Niebla de distancia exponencial suave para acentuar profundidad espacial.
    // Su color coincide con el clear del frame, así que en present.wgsl se
    // tone-mapea igual que el fondo: la distancia no cambia de tinte.
    let dist = length(scene.camera_pos.xyz - in.world_pos);
    let fog = clamp((dist - scene.fog.x) / max(scene.fog.y, 1.0), 0.0, scene.fog.z);
    let fog_color = vec3<f32>(0.004, 0.006, 0.012);
    lit = mix(lit, fog_color, fog);

    return vec4<f32>(lit * vignette, 1.0);
}
