// SPDX-License-Identifier: MIT
// Copyright (c) 2026 angiraulene1-create
//! Volumen de la luz sombreadora: dónde se proyecta y con qué retícula.
//!
//! La key light del motor es direccional, así que sus sombras caben en UN mapa
//! de profundidad ortográfico. Como el mundo se dibuja en espacio local con
//! origen por segmento (ver `coords.rs`), ese mapa puede seguir a la cámara y
//! encuadrar un cubo fijo de [`SHADOW_VOLUME_RADIUS`] metros en vez de intentar
//! abarcar un sector de 100 km, donde cada texel mediría decenas de metros y la
//! sombra no existiría.
//!
//! Lo único delicado es la retícula. Si el volumen se desliza con la cámara,
//! los texeles se mueven bajo la superficie y el error de profundidad de cada
//! píxel tiembla entre frames (*shadow shimmer*): se ve como granos que
//! parpadean en todo lo sombreado, y lo quita [`snap_to_texel`], que ancla la
//! rejilla del mapa al mundo en lugar de anclarla al centro de cámara.
//!
//! Las ranuras editables son puntuales y no tienen dirección, así que se
//! sombrea con seis pirámides por foco ([`omni_jobs`]) guardadas en las capas
//! 1.. de un array de profundidad. Esos mapas no siguen a nadie: se montan al
//! hornear la escena y se copian al final del pase de depth, cuando la
//! dirección de la key light sigue necesitando el suyo.

use crate::scene::{SceneLight, LIGHT_MARKER_SIZE, MAX_SCENE_LIGHTS};
use crate::xr::{look_at_forward, multiply, orthographic, perspective};

/// Lado del mapa de profundidad, en texeles. 1024² de `Depth32Float` son 4 MiB
/// y dan un texel de ~8 cm en un volumen de 40 m: de sobra para un iGPU.
pub const SHADOW_MAP_TEXELS: u32 = 1024;

/// Semilado, en metros, del cubo ortográfico que sigue a la cámara. Fuera de él
/// no hay sombra proyectada, y a esa distancia el suelo ya lo domina la niebla
/// (`SceneUniforms::fog`).
pub const SHADOW_VOLUME_RADIUS: f32 = 40.0;

/// Lado de un texel del volumen de producción, en metros.
pub const SHADOW_TEXEL_METERS: f32 = 2.0 * SHADOW_VOLUME_RADIUS / SHADOW_MAP_TEXELS as f32;

/// Holgura, en metros, que el punto receptor se desplaza por su normal antes de
/// proyectarse al mapa (*normal offset*): dos texeles, que es lo que cuesta
/// interpolar la profundidad en un PCF 3×3.
pub const SHADOW_NORMAL_BIAS: f32 = 2.0 * SHADOW_TEXEL_METERS;

/// Lo que el shader de escena necesita para sombrear: la matriz de la luz y
/// cuatro escalares. Se copia tal cual a `SceneUniforms`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShadowLight {
    /// View-projection left-handed, con profundidad 0..1, del volumen de luz.
    pub view_proj: [f32; 16],
    /// 1 si el receptor debe consultar el mapa; 0 en 2D, apagado o sin luz.
    pub enabled: f32,
    /// Lado de un texel en coordenadas de textura `[0, 1]`, para el PCF.
    pub texel: f32,
    /// Holgura en metros ([`SHADOW_NORMAL_BIAS`]).
    pub normal_bias: f32,
    /// Cuánto oscurece la sombra: 1 opaca, 0 sin efecto.
    pub strength: f32,
}

/// Identidad: con el mapa apagado el uniform nunca lleva basura.
const IDENTITY: [f32; 16] = [
    1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
];

impl ShadowLight {
    /// Mapa desactivado. También es el valor de reserva cuando la cámara o la
    /// luz llegan locas, para que un `NaN` no se propague al uniform.
    pub const OFF: Self = Self {
        view_proj: IDENTITY,
        enabled: 0.0,
        texel: 1.0 / SHADOW_MAP_TEXELS as f32,
        normal_bias: SHADOW_NORMAL_BIAS,
        strength: 1.0,
    };

    /// Key light sombreadora que sigue a `center` con la dirección `dir`, que
    /// aquí se normaliza. Apagada si la dirección es nula, está por debajo del
    /// suelo o cualquiera de los dos llega con `NaN`/infinito.
    pub fn key_light(center: [f32; 3], dir: [f32; 3]) -> Self {
        let d = normalize(dir);
        let usable =
            d.iter().all(|v| v.is_finite()) && center.iter().all(|v| v.is_finite()) && d[1] > 0.0;
        if !usable {
            return Self::OFF;
        }
        Self {
            view_proj: shadow_view_projection(center, d, SHADOW_VOLUME_RADIUS, SHADOW_MAP_TEXELS),
            enabled: 1.0,
            ..Self::OFF
        }
    }
}

/// Matriz de la key light: mira contra `dir` desde una distancia segura y
/// encuadra un cuadrado de `2 * radius` alrededor de `center`.
///
/// `dir` es la dirección HACIA la luz (la misma de `SceneUniforms::light_dir`
/// en el shader) y debe venir normalizada.
pub fn shadow_view_projection(
    center: [f32; 3],
    dir: [f32; 3],
    radius: f32,
    texels: u32,
) -> [f32; 16] {
    let radius = if radius.is_finite() {
        radius.max(0.5)
    } else {
        1.0
    };
    let texels = texels.max(1);
    let dir = normalize(dir);
    // Una luz cenital con `up = +Y` no define eje derecho: se bascula a +Z,
    // ortogonal igual y con rejilla estable.
    let up = if dir[0].abs() + dir[2].abs() < 1e-3 {
        [0.0f32, 0.0, if dir[1] >= 0.0 { -1.0 } else { 1.0 }]
    } else {
        [0.0f32, 1.0, 0.0]
    };
    let dist = 4.0 * radius;
    let eye = [
        center[0] + dir[0] * dist,
        center[1] + dir[1] * dist,
        center[2] + dir[2] * dist,
    ];
    let view = look_at_forward(eye, center, up);
    // Orto cuadrada: con `aspect = 1` el ancho vale lo mismo que el alto.
    let proj = orthographic(1.0, radius, dist - 2.0 * radius, dist + 2.0 * radius);
    let mut m = multiply(&proj, &view);
    snap_to_texel(&mut m, &view, radius, 2.0 * radius / texels as f32);
    m
}

/// Ancla la retícula del mapa al mundo antes de que la cámara se mueva.
///
/// En espacio de luz, `clip_x = (p·r − eye·r) / hw`, y `eye·r` es exactamente
/// lo que guarda la columna de traslación de la vista (`view[12..14] = −basis·
/// eye`), así que se puede cuantizar sin recomponer la base: sustituir `eye·r`
/// por su múltiplo de texel deja el texel de cualquier punto fijo
/// independiente del centro de cámara. Queda el eje `z` sin cuantizar porque
/// solo afecta a la profundidad, donde temblar un centímetro no se ve.
fn snap_to_texel(m: &mut [f32; 16], view: &[f32; 16], half_width: f32, texel_meters: f32) {
    if half_width <= 0.0 || !texel_meters.is_finite() || texel_meters <= 0.0 {
        return;
    }
    for axis in 0..2 {
        let along = -view[12 + axis];
        if !along.is_finite() {
            continue;
        }
        let snapped = (along / texel_meters).round() * texel_meters;
        m[12 + axis] += (along - snapped) / half_width;
    }
}

fn normalize(a: [f32; 3]) -> [f32; 3] {
    let len = (a[0] * a[0] + a[1] * a[1] + a[2] * a[2]).sqrt();
    if len < 1e-6 {
        return [0.0, 0.0, 0.0];
    }
    [a[0] / len, a[1] / len, a[2] / len]
}

// ── Sombras de las ranuras editables ─────────────────────────────────────────
//
// Una luz puntual no tiene dirección, así que su sombra cabe en un cubo: seis
// pirámides de 90° ancladas al propio foco. No siguen a la cámara (el foco ya
// está quieto en el documento), así que las matrices se calculan una vez al
// hornear la escena y no por frame.

/// Lado de una cara del mapa cúbico, en texeles. Cuatro luces por seis caras a
/// 192² son 3,7 MiB de `Depth32Float`: el mapa direccional sigue siendo la
/// mitad gorda del presupuesto.
pub const OMNI_TEXELS: u32 = 192;

/// Caras por mapa cúbico.
pub const OMNI_FACES: usize = 6;

/// Capas del array de profundidad que comparte todo el subsistema: la 0 guarda
/// el volumen de la key light y las siguientes, seis por ranura editable, las
/// caras de ésas.
pub const OMNI_LAYERS: u32 = 1 + MAX_SCENE_LIGHTS as u32 * OMNI_FACES as u32;

/// Plano near de las pirámides. Traga entero el marcador cúbico que `bake`
/// dibuja en cada foco (semidiagonal 0,208 m): sin ese hueco la bombilla se
/// taparía a sí misma y la escena entera saldría en sombra.
pub const OMNI_NEAR: f32 = LIGHT_MARKER_SIZE * 1.5;

/// Alcance máximo que se sombrea desde una ranura editable, en metros. La luz
/// sigue llegando más lejos —el término de iluminación no se recorta aquí—,
/// pero a partir de esta distancia su sombra deja de calcularse, igual que el
/// volumen direccional se acaba en [`SHADOW_VOLUME_RADIUS`].
pub const OMNI_MAX_REACH: f32 = 25.0;

/// Techo de esferas que se examinan al repartir trabajo: en un documento
/// grande las más lejanas al punto de interés se descartan antes de llegar
/// aquí (ver [`crate::scene::SceneDocument::caster_spheres`]).
pub const OMNI_MAX_CASTERS: usize = 128;

/// Esfera oclusora en el mismo espacio que los vértices de escena.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShadowSphere {
    pub center: [f32; 3],
    pub radius: f32,
}

/// Dirección de cada cara y su `up`, en el orden que define la capa: +X, −X,
/// +Y, −Y, +Z, −Z. El `up` está elegido para que ninguna cara salga rodada y
/// para que `look_at_forward` nunca tenga que improvisar un eje.
const OMNI_FACES_DIR: [([f32; 3], [f32; 3]); OMNI_FACES] = [
    ([1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
    ([-1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
    ([0.0, 1.0, 0.0], [0.0, 0.0, -1.0]),
    ([0.0, -1.0, 0.0], [0.0, 0.0, 1.0]),
    ([0.0, 0.0, 1.0], [0.0, 1.0, 0.0]),
    ([0.0, 0.0, -1.0], [0.0, 1.0, 0.0]),
];

/// Capa del array que ocupa la cara `face` de la luz `light`. La 0 está
/// reservada al mapa direccional.
pub fn omni_layer(light: usize, face: usize) -> u32 {
    1 + (light.min(MAX_SCENE_LIGHTS - 1) * OMNI_FACES + face.min(OMNI_FACES - 1)) as u32
}

/// Reciproco del lado de una cara, en coordenadas de textura.
pub fn omni_texel() -> f32 {
    1.0 / OMNI_TEXELS.max(1) as f32
}

/// View-projection de la cara `face` de una luz puntual en `center`, con su
/// propio alcance como plano far.
pub fn omni_face_view_projection(center: [f32; 3], face: usize, reach: f32) -> [f32; 16] {
    let center = [
        if center[0].is_finite() {
            center[0]
        } else {
            0.0
        },
        if center[1].is_finite() {
            center[1]
        } else {
            0.0
        },
        if center[2].is_finite() {
            center[2]
        } else {
            0.0
        },
    ];
    let reach = if reach.is_finite() {
        reach.clamp(OMNI_NEAR * 2.0, OMNI_MAX_REACH)
    } else {
        OMNI_MAX_REACH
    };
    let (dir, up) = OMNI_FACES_DIR[face.min(OMNI_FACES - 1)];
    let target = [center[0] + dir[0], center[1] + dir[1], center[2] + dir[2]];
    multiply(
        &perspective(std::f32::consts::FRAC_PI_2, 1.0, OMNI_NEAR, reach),
        &look_at_forward(center, target, up),
    )
}

/// Una cara con trabajo: qué luz, qué cara, y con qué matriz se dibuja.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OmniJob {
    pub light: usize,
    pub face: usize,
    pub view_proj: [f32; 16],
}

impl OmniJob {
    pub fn layer(&self) -> u32 {
        omni_layer(self.light, self.face)
    }
}

/// Reparte el trabajo: solo las caras de las ranuras que tienen algo delante
/// merecen un pase de depth. Sin casters no hay ninguna; una luz tapada por
/// una esfera a 40 m tampoco la cuenta porque está fuera de su alcance.
pub fn omni_jobs(lights: &[SceneLight], casters: &[ShadowSphere]) -> Vec<OmniJob> {
    let mut jobs = Vec::new();
    for (i, light) in lights.iter().take(MAX_SCENE_LIGHTS).enumerate() {
        let reach = light.range.clamp(OMNI_NEAR * 2.0, OMNI_MAX_REACH);
        for face in 0..OMNI_FACES {
            let m = omni_face_view_projection(light.position, face, light.range);
            let covered = casters.iter().take(OMNI_MAX_CASTERS).any(|s| {
                let v = [
                    s.center[0] - light.position[0],
                    s.center[1] - light.position[1],
                    s.center[2] - light.position[2],
                ];
                let dist = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
                if !(s.radius.is_finite() && dist - s.radius <= reach) {
                    return false;
                }
                // Con una pirámide de 90° simétrica y `w = z` de la vista, los
                // cuatro lados son `|x| ≤ z` y `|y| ≤ z`: basta la holgura del
                // radio para no perder una cara por rozar el borde.
                let q = project(&m, s.center);
                q[3] > -s.radius && q[0].abs() <= q[3] + s.radius && q[1].abs() <= q[3] + s.radius
            });
            if covered {
                jobs.push(OmniJob {
                    light: i,
                    face,
                    view_proj: m,
                });
            }
        }
    }
    jobs
}

/// Aplica la matriz a un punto homogéneo (`w = 1`). La usan [`omni_jobs`] para
/// decidir qué caras tienen trabajo y los tests para comprobar las matrices:
/// la proyección real la hace la GPU.
fn project(m: &[f32; 16], p: [f32; 3]) -> [f32; 4] {
    [
        m[0] * p[0] + m[4] * p[1] + m[8] * p[2] + m[12],
        m[1] * p[0] + m[5] * p[1] + m[9] * p[2] + m[13],
        m[2] * p[0] + m[6] * p[1] + m[10] * p[2] + m[14],
        m[3] * p[0] + m[7] * p[1] + m[11] * p[2] + m[15],
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIR: [f32; 3] = [0.3825, 0.765, 0.4781]; // (0.4, 0.8, 0.5) normalizada
    const R: f32 = 40.0;
    const TEXELS: u32 = 1024;

    fn clip_xy(m: &[f32; 16], p: [f32; 3]) -> [f32; 2] {
        let c = project(m, p);
        assert!(
            (c[3] - 1.0).abs() < 1e-5,
            "una ortográfica no mueve w: {}",
            c[3]
        );
        [c[0] / c[3], c[1] / c[3]]
    }

    /// Eje `x` del espacio de luz: primera fila de la rotación.
    fn light_right(m: &[f32; 16]) -> [f32; 3] {
        normalize([m[0], m[4], m[8]])
    }

    #[test]
    fn the_center_projects_to_the_middle_of_the_map() {
        let m = shadow_view_projection([2.0, 1.0, -3.0], DIR, R, TEXELS);
        let c = project(&m, [2.0, 1.0, -3.0]);
        assert!(
            c[2] > 0.0 && c[2] < 1.0,
            "profundidad fuera de 0..1: {}",
            c[2]
        );
        let xy = clip_xy(&m, [2.0, 1.0, -3.0]);
        assert!(xy[0].abs() < 0.01 && xy[1].abs() < 0.01, "clip {xy:?}");
    }

    #[test]
    fn the_volume_covers_its_radius_and_nothing_beyond_it() {
        let m = shadow_view_projection([0.0, 0.0, 0.0], DIR, R, TEXELS);
        // Caben y tocan el borde: si sobrara resolución el texel sería más
        // gordo de lo necesario.
        for axis in 0..3 {
            for sign in [-1.0f32, 1.0] {
                let mut p = [0.0f32, 0.0, 0.0];
                p[axis] = sign * R;
                let xy = clip_xy(&m, p);
                assert!(
                    xy[0].abs() <= 1.0001 && xy[1].abs() <= 1.0001,
                    "eje {axis} signo {sign}: clip {xy:?}"
                );
            }
        }
        // A 80 m en horizontal ya no hay volumen: ahí la sombra se acaba.
        let far = clip_xy(&m, [80.0, 0.0, 0.0]);
        assert!(
            far[0].abs() > 1.0 || far[1].abs() > 1.0,
            "sigue dentro: {far:?}"
        );
    }

    #[test]
    fn depth_increases_away_from_the_light() {
        let m = shadow_view_projection([0.0, 0.0, 0.0], DIR, R, TEXELS);
        let near = project(&m, [DIR[0] * 20.0, DIR[1] * 20.0, DIR[2] * 20.0]);
        let far = project(&m, [-DIR[0] * 20.0, -DIR[1] * 20.0, -DIR[2] * 20.0]);
        assert!(
            near[2] < far[2],
            "más cerca de la luz debe quedar más cerca en el mapa: {} vs {}",
            near[2],
            far[2]
        );
    }

    #[test]
    fn snapping_keeps_each_texel_put_in_place_while_the_camera_drifts() {
        // El texel mide ~7,8 cm. Derivar la cámara 1 cm (un octavo de texel) no
        // puede mover el texel de un punto fijo, o todo lo sombreado parpadea
        // al andar: ese es TODO el objeto del snap.
        let a = shadow_view_projection([0.0, 0.0, 0.0], DIR, R, TEXELS);
        let drift = 0.01;
        let b = shadow_view_projection([drift, 0.0, -drift], DIR, R, TEXELS);
        for p in [[0.0f32, 0.0, 0.0], [1.0, 0.5, -2.0], [-3.0, 0.0, 4.0]] {
            let ua = clip_xy(&a, p);
            let ub = clip_xy(&b, p);
            assert!(
                (ua[0] - ub[0]).abs() < 1e-4 && (ua[1] - ub[1]).abs() < 1e-4,
                "el texel de {p:?} se deslizó: {ua:?} vs {ub:?}"
            );
        }

        // Un salto de varios texeles sí mueve la retícula: el volumen sigue a
        // la cámara en vez de quedarse clavado.
        let c = shadow_view_projection([5.0, 0.0, 0.0], DIR, R, TEXELS);
        let ua = clip_xy(&a, [0.0, 0.0, 0.0]);
        let uc = clip_xy(&c, [0.0, 0.0, 0.0]);
        assert!(
            (ua[0] - uc[0]).abs() > 0.01 || (ua[1] - uc[1]).abs() > 0.01,
            "el volumen no sigue a la cámara: {ua:?} vs {uc:?}"
        );
    }

    #[test]
    fn one_texel_of_camera_is_exactly_one_texel_of_map() {
        // La rejilla está anclada al mundo: recorrer un texel entero de volumen
        // desplaza el mapeado un texel de clip, ni más ni menos.
        let step = 2.0 / TEXELS as f32;
        let texel_meters = 2.0 * R / TEXELS as f32;
        let a = shadow_view_projection([0.0, 0.0, 0.0], DIR, R, TEXELS);
        let right = light_right(&a);
        let moved = [
            right[0] * texel_meters,
            right[1] * texel_meters,
            right[2] * texel_meters,
        ];
        let b = shadow_view_projection(moved, DIR, R, TEXELS);
        for p in [[0.0f32, 0.0, 0.0], [-1.5, 0.0, 2.0]] {
            let dx = clip_xy(&b, p)[0] - clip_xy(&a, p)[0];
            // El signo es negativo por definición: `clip_x = (p·r − eye·r)/hw`,
            // así que llevar el volumen hacia +r empuja el mundo hacia −x.
            assert!(
                (dx + step).abs() < 1e-5,
                "derivó {dx} en vez de un texel negativo (-{step}) para {p:?}"
            );
        }
    }

    #[test]
    fn a_vertical_light_and_a_broken_one_stay_finite() {
        // Cenital: `up` paralela a `dir`, el caso que rompe un look_at ingenuo.
        let m = shadow_view_projection([0.0, 0.0, 0.0], [0.0, 1.0, 0.0], R, TEXELS);
        assert!(m.iter().all(|v| v.is_finite()), "NaN con luz cenital");
        let xy = clip_xy(&m, [10.0, 0.0, 0.0]);
        assert!(xy[0].abs() < 1.0 && xy[1].abs() < 1.0, "clip {xy:?}");

        // Sin dirección no hay volumen: se apaga en vez de dividir entre cero.
        assert_eq!(
            ShadowLight::key_light([0.0, 0.0, 0.0], [0.0, 0.0, 0.0]),
            ShadowLight::OFF
        );
        // Cámara con basura (un f64 desbordado al restarse): tampoco.
        assert_eq!(
            ShadowLight::key_light([f32::INFINITY, 0.0, 0.0], DIR),
            ShadowLight::OFF
        );
        // Luz por debajo del suelo: no hay nada que proyectar hacia arriba.
        assert_eq!(
            ShadowLight::key_light([0.0, 0.0, 0.0], [0.3, -0.9, 0.3]),
            ShadowLight::OFF
        );
    }

    #[test]
    fn a_key_light_carries_the_pcf_scalars() {
        let light = ShadowLight::key_light([0.0, 1.0, 0.0], DIR);
        assert_eq!(light.enabled, 1.0);
        assert_eq!(light.texel, 1.0 / SHADOW_MAP_TEXELS as f32);
        assert_eq!(light.strength, 1.0);
        // Dos texeles de holgura con el volumen de producción.
        assert_eq!(light.normal_bias, SHADOW_NORMAL_BIAS);
        assert!(
            light.normal_bias > 0.1 && light.normal_bias < 0.2,
            "holgura fuera de sitio: {}",
            light.normal_bias
        );
    }

    // ── Mapas cúbicos de las ranuras editables ───────────────────────────────

    use crate::scene::SceneLight;

    fn bulb(at: [f32; 3], reach: f32) -> SceneLight {
        SceneLight {
            position: at,
            color: [1.0, 1.0, 1.0],
            range: reach,
        }
    }

    fn sphere(at: [f32; 3], radius: f32) -> ShadowSphere {
        ShadowSphere { center: at, radius }
    }

    /// Clip de un punto en la cara `face` de una luz en `at`.
    fn face_clip(at: [f32; 3], face: usize, reach: f32, p: [f32; 3]) -> [f32; 4] {
        project(&omni_face_view_projection(at, face, reach), p)
    }

    #[test]
    fn every_face_frames_a_ninety_degree_pyramid() {
        // La cara +X de un foco en el origen: lo que está delante (x > 0) y
        // dentro del cono cuadra; lo que está al lado o detrás, no.
        let inside = face_clip([0.0; 3], 0, 10.0, [5.0, 0.0, 0.0]);
        assert!(
            inside[3] > 0.0 && inside[0].abs() <= inside[3] && inside[1].abs() <= inside[3],
            "clip {inside:?}"
        );
        let behind = face_clip([0.0; 3], 0, 10.0, [-5.0, 0.0, 0.0]);
        assert!(behind[3] < 0.0, "delante de la cara contraria: {behind:?}");
        let sideways = face_clip([0.0; 3], 0, 10.0, [0.5, 0.0, 4.0]);
        assert!(
            sideways[0].abs() > sideways[3],
            "fuera de la pirámide y cabe igual: {sideways:?}"
        );
        // Bisectriz exacta de 90°: la cara +X mira a +X con `right` = −Z y
        // `up` = +Y, así que el vértice del cono está en (k, k, −k). A 45° el
        // borde roza, no se pasa.
        let edge = face_clip([0.0; 3], 0, 10.0, [4.0, 4.0, -4.0]);
        assert!(
            (edge[0] - edge[3]).abs() < 1e-5 && (edge[1] - edge[3]).abs() < 1e-5,
            "el cono no es de 90°: {edge:?}"
        );
        // Y la profundidad crece al alejarse, con `near` tragando la bombilla.
        let near = face_clip([0.0; 3], 0, 10.0, [1.0, 0.0, 0.0]);
        let far = face_clip([0.0; 3], 0, 10.0, [4.0, 0.0, 0.0]);
        assert!(
            near[2] / near[3] < far[2] / far[3],
            "profundidad invertida: {near:?} vs {far:?}"
        );
        assert!(
            far[2] / far[3] < 1.0,
            "4 m con alcance 10 sale del mapa: {}",
            far[2] / far[3]
        );
    }

    #[test]
    fn the_near_plane_swallows_the_bulb_marker_whole() {
        // El marcador es un cubo de `LIGHT_MARKER_SIZE` centrado en el foco: su
        // semidiagonal es la peor distancia. Si el near no la supera, la luz se
        // sombrearía a sí misma en las seis caras y la escena saldría a oscuras.
        let half_diagonal = LIGHT_MARKER_SIZE * (3.0f32).sqrt() / 2.0;
        assert!(
            OMNI_NEAR > half_diagonal,
            "el near ({OMNI_NEAR}) se come el marcador ({half_diagonal}) pero no lo traga"
        );
    }

    #[test]
    fn jobs_only_cover_the_faces_something_blocks() {
        let light = bulb([0.0, 0.0, 0.0], 8.0);
        // Un cajón a 5 m en +Z solo puede tapar la cara 4.
        let one = omni_jobs(&[light], &[sphere([0.0, 0.0, 5.0], 0.5)]);
        assert_eq!(
            one.iter().map(|j| (j.light, j.face)).collect::<Vec<_>>(),
            vec![(0, 4)]
        );
        // Girado a −Y, la cara 3.
        let other = omni_jobs(&[light], &[sphere([0.0, -5.0, 0.0], 0.5)]);
        assert_eq!(other.iter().map(|j| j.face).collect::<Vec<_>>(), vec![3]);
        // Sin casters no se dibuja nada; con un objeto enorme alrededor del
        // foco, en cambio, no sobra ninguna cara.
        assert!(omni_jobs(&[light], &[]).is_empty());
        assert_eq!(
            omni_jobs(&[light], &[sphere([0.0, 0.0, 0.0], 3.0)]).len(),
            6
        );
    }

    #[test]
    fn jobs_stop_at_the_reach_of_their_light() {
        // A 7 m con un alcance de 6 no hay nada que sombrear: la propia luz ya
        // vale 0 allí, así que su mapa sobra.
        let small = bulb([0.0, 0.0, 0.0], 6.0);
        assert!(omni_jobs(&[small], &[sphere([0.0, 0.0, 7.0], 0.25)]).is_empty());
        // El techo de sombreado corta las luces de documento absurdamente
        // grandes: la sombra se rinde cerca, la iluminación llega lejos.
        let huge = bulb([0.0, 0.0, 0.0], 900.0);
        let m = omni_face_view_projection([0.0; 3], 4, huge.range);
        let q = project(&m, [0.0, 0.0, OMNI_MAX_REACH * 2.0]);
        assert!(
            q[2] / q[3] > 1.0,
            "el far sigue a {} en vez de {OMNI_MAX_REACH}",
            OMNI_MAX_REACH * 2.0
        );
        // Y una esfera más lejos que ese techo no genera trabajo.
        assert!(omni_jobs(&[huge], &[sphere([0.0, 0.0, OMNI_MAX_REACH + 5.0], 0.5)]).is_empty());
    }

    #[test]
    fn layers_are_unique_and_never_touch_the_directional_map() {
        assert_eq!(OMNI_LAYERS, 25);
        assert_eq!(omni_layer(0, 0), 1);
        assert_eq!(omni_layer(3, 5), 24);
        let mut seen = std::collections::HashSet::new();
        for light in 0..MAX_SCENE_LIGHTS {
            for face in 0..OMNI_FACES {
                assert!(seen.insert(omni_layer(light, face)), "capa repetida");
            }
        }
        assert_eq!(seen.len(), (OMNI_LAYERS - 1) as usize);
        assert_eq!(omni_texel(), 1.0 / OMNI_TEXELS as f32);
    }

    #[test]
    fn a_broken_light_or_caster_yields_no_work_instead_of_nan() {
        let broken = bulb([f32::NAN, 0.0, 0.0], f32::NAN);
        let caster = sphere([0.0, 0.0, 4.0], 0.5);
        // La comparación de distancia falla cerrada: sin NaN en el criterio no
        // hay cara, y sin cara no hay pase que pueda llevar basura al uniform.
        assert!(omni_jobs(&[broken], &[caster]).is_empty());
        // Y si alguien construye la matriz igualmente, sale sanitizada.
        let m = omni_face_view_projection([f32::NAN, 0.0, f32::INFINITY], 2, -1.0);
        assert!(
            m.iter().all(|v| v.is_finite()),
            "una matriz con NaN llega al uniform"
        );
        // Radio basura: la esfera no decide nada.
        assert!(omni_jobs(&[bulb([0.0; 3], 8.0)], &[sphere([0.0, 0.0, 1.0], f32::NAN)]).is_empty());
    }
}
