// SPDX-License-Identifier: MIT
// Copyright (c) 2026 angiraulene1-create
//! Documento de escena editable y su formato de disco `.tlxscene`.
//!
//! Una escena editable es una lista plana de primitivas con transformación y
//! color por objeto. El documento es **puro**: no toca GPU ni ventana, así que
//! puede validarse, cocinarse y probarse en headless. El horneado (`bake`)
//! produce exactamente el par `(Vec<MeshVertex>, Vec<u16>)` que el renderer
//! consume, con el mismo presupuesto de índices `u16` que `mesh.rs`.
//!
//! El formato TLXSC es canónico y determinista (regla de `docs/07-estabilidad.md`
//! §4): bytes LE fijos, `f32` bit a bit, sin campos derivables, y un pie FNV-1a
//! sobre todo el archivo. Un archivo re-cocinado produce los mismos bytes; si
//! no, está corrupto y se rechaza en carga, no tres frames después.

use std::path::Path;

use anyhow::{bail, Context, Result};

use crate::hal::hash64;
use crate::mesh::{
    push_box, push_cone_solid, push_cylinder, push_disc_xy, push_quad_xy, push_tri, push_uv_sphere,
    MeshVertex,
};
use crate::shadows::ShadowSphere;

/// Magic `TLXS` en LE: documento de escena del editor.
pub const TLXSC_MAGIC: u32 = 0x5358_4c54;
/// Versión del formato. Un cambio de layout exige subir este número.
///
/// 2 añade la tabla de mallas importadas tras los registros de objetos y usa 2
/// de los 3 bytes reservados del registro como `mesh_index`.
/// 3 añade material PBR por objeto al registro (68 B). v2 se carga por compatibilidad.
pub const TLXSC_VERSION: u16 = 3;
/// Tope de objetos por documento: con 16 B por objeto el archivo completo
/// queda acotado y `bake` no puede crecer sin límite.
pub const MAX_SCENE_OBJECTS: usize = 4096;

/// Primitiva de un objeto editable. Los cuatro primeros (`Cube`..`Pyramid`) son
/// los históricos; `Sphere`/`Cylinder`/`Cone` amplían el pincel procedural y
/// `Mesh` es la única variante que **no** genera geometría: apunta por
/// [`SceneObject::mesh_index`] a una malla del pool del documento.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrimitiveKind {
    Cube,
    Quad,
    Disc,
    Pyramid,
    Sphere,
    Cylinder,
    Cone,
    /// Geometría arbitraria importada (OBJ) guardada en `SceneDocument::meshes`.
    Mesh,
    /// Punto de luz. No es pincel: se crea con `L`. Reaprovecha los campos del
    /// registro —color = radiancia, `scale_max` = alcance en metros— así que el
    /// layout TLXSC no cambia: los archivos viejos nunca contienen este `kind`.
    Light,
}

impl PrimitiveKind {
    /// Las siete primitivas procedurales ciclables con el pincel. `Mesh` y
    /// `Light` quedan fuera: solo existen como importación o como fuente de luz.
    pub const ALL: [Self; 7] = [
        Self::Cube,
        Self::Quad,
        Self::Disc,
        Self::Pyramid,
        Self::Sphere,
        Self::Cylinder,
        Self::Cone,
    ];

    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Cube),
            1 => Some(Self::Quad),
            2 => Some(Self::Disc),
            3 => Some(Self::Pyramid),
            4 => Some(Self::Sphere),
            5 => Some(Self::Cylinder),
            6 => Some(Self::Cone),
            7 => Some(Self::Mesh),
            8 => Some(Self::Light),
            _ => None,
        }
    }

    pub fn next(self) -> Self {
        Self::ALL[(self as usize + 1) % Self::ALL.len()]
    }

    /// Radios base de la primitiva en espacio local (para el bounding que usa
    /// la selección por rayo del editor). `Mesh` no tiene radio fijo: su
    /// bounding sale del pool ([`SceneObject::bound`] lo consulta).
    fn local_radius(self) -> f32 {
        match self {
            Self::Cube => (0.75f32).sqrt(), // semidiagonal de cubo unitario
            Self::Quad => (0.5f32).sqrt(),
            Self::Disc => 0.5,
            Self::Pyramid => (1.0f32 / 3.0).sqrt() + 0.5,
            Self::Sphere => 0.5,
            Self::Cylinder => (0.5f32 * 0.5 + 0.25).sqrt(), // radio 0.5, alta 1
            Self::Cone => 0.75,
            Self::Mesh => 0.5, // sobrescrito por el radio real del pool
            Self::Light => LIGHT_PICK_RADIUS,
        }
    }
}

/// Segmentación de las primitivas curvas horneadas (equilátera, como el disco).
pub const CURVE_SEGMENTS: u16 = 24;

/// Tope de luces por documento: el bloque de uniforms del shader reserva
/// exactamente tantas ranuras, así que admitir más ocultaría luz que la GPU no
/// puede ver.
pub const MAX_SCENE_LIGHTS: usize = 4;

/// Arista del cubo marcador que `bake` dibuja en la posición de cada luz.
/// Público porque `shadows` deriva de él el plano near de los mapas cúbicos:
/// la bombilla no puede taparse a sí misma.
pub const LIGHT_MARKER_SIZE: f32 = 0.24;

/// Radio de selección del marcador de una luz: la semidiagonal del cubo es
/// 0.208, así que 0.24 da holgura suficiente para pincharlo desde lejos.
const LIGHT_PICK_RADIUS: f32 = LIGHT_MARKER_SIZE;

/// Segmentos del disco horneado (mismo orden que la escena 2D de demo).
pub const DISC_SEGMENTS: u16 = 24;

/// Material PBR por objeto: `[metallic, roughness, emissive, ao]`.
pub const DEFAULT_OBJECT_MATERIAL: [f32; 4] = [0.0, 0.5, 0.0, 1.0];

/// Objeto del documento: primitiva + transformación afín + color + material.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SceneObject {
    pub kind: PrimitiveKind,
    /// Posición local respecto del anclaje del mundo, en metros.
    pub position: [f32; 3],
    /// Rotación euler XYZ en radianes.
    pub rotation: [f32; 3],
    /// Escala por eje; cada componente en (0, 1000].
    pub scale: [f32; 3],
    /// Color lineal por vértice (puede superar 1.0: el pipeline es HDR).
    pub color: [f32; 3],
    /// Índice de la malla en `SceneDocument::meshes` cuando `kind == Mesh`;
    /// ignorado (y forzado a 0 al serializar) en las primitivas procedurales.
    pub mesh_index: u16,
    /// Material PBR: metallic, roughness, emissive, ao.
    pub material: [f32; 4],
}

impl SceneObject {
    /// Centro y radio del bounding sphere en espacio de mundo local. Para
    /// `Mesh` el radio sale del pool (`meshes`); si el índice no está (aún) en
    /// el pool, cae al radio procedural de reserva: nunca revienta. `Light` es
    /// la excepción que **no** escala con `scale_max`: ahí la escala guarda el
    /// alcance de la luz, y el marcador pinchable mantiene su tamaño fijo.
    pub fn bound(&self, meshes: &MeshPool) -> ([f32; 3], f32) {
        if self.kind == PrimitiveKind::Light {
            return (self.position, self.kind.local_radius());
        }
        let local = match self.kind {
            PrimitiveKind::Mesh => meshes
                .get(self.mesh_index as usize)
                .map(|m| m.radius)
                .unwrap_or_else(|| self.kind.local_radius()),
            _ => self.kind.local_radius(),
        };
        (self.position, local * self.scale_max())
    }

    pub fn scale_max(&self) -> f32 {
        self.scale[0].max(self.scale[1]).max(self.scale[2])
    }

    /// Valora las invariantes del tipo: finito, escala y color en rango.
    pub fn validate(&self) -> Result<()> {
        for (name, v) in [
            ("position", self.position),
            ("rotation", self.rotation),
            ("scale", self.scale),
            ("color", self.color),
        ] {
            if v.iter().any(|x| !x.is_finite()) {
                bail!("objeto {:?}: {name} no es finito", self.kind);
            }
        }
        if self.position.iter().any(|x| x.abs() > 1e5) {
            bail!(
                "objeto {:?}: posición fuera de ±100 km (offset local f32)",
                self.kind
            );
        }
        if self.scale.iter().any(|s| !(0.001..=1000.0).contains(s)) {
            bail!("objeto {:?}: escala fuera de [0.001, 1000]", self.kind);
        }
        if self.color.iter().any(|c| !(0.0..=4.0).contains(c)) {
            bail!("objeto {:?}: color fuera de [0, 4]", self.kind);
        }
        if self.kind == PrimitiveKind::Light && self.color.iter().all(|c| *c <= 0.0) {
            bail!("luz sin radiancia: el color debe tener algún canal positivo");
        }
        for (name, (v, lo, hi)) in [
            ("metallic", (self.material[0], 0.0, 1.0)),
            ("roughness", (self.material[1], 0.02, 1.0)),
            ("emissive", (self.material[2], 0.0, 16.0)),
            ("ao", (self.material[3], 0.0, 1.0)),
        ] {
            if !v.is_finite() || !(lo..=hi).contains(&v) {
                bail!(
                    "objeto {:?}: material.{name} fuera de [{lo}, {hi}]",
                    self.kind
                );
            }
        }
        Ok(())
    }
}

/// Punto de luz listo para el shader, extraído de un objeto [`PrimitiveKind::Light`].
///
/// Es la única representación que necesita el GPU: el resto del objeto
/// (rotación, escala por eje) son datos del documento. El color **es** la
/// intensidad —radiancia lineal por canal, 0..4— y el alcance sale de
/// `scale_max`, de modo que escalar la luz con el gizmo ensancha su radio.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SceneLight {
    pub position: [f32; 3],
    pub color: [f32; 3],
    pub range: f32,
}

/// Malla arbitraria importada (OBJ) que un objeto `Mesh` instancia. Los
/// vértices están en **espacio local** de la primitiva (origen en el centro,
/// sin la transformación del objeto): `bake` les aplica después la posición,
/// rotación y escala del objeto igual que a las primitivas procedurales.
#[derive(Clone, Debug, PartialEq)]
pub struct ImportedMesh {
    /// Vértices locales (posición + normal + color base).
    pub vertices: Vec<MeshVertex>,
    /// Índices de triángulo dentro de `vertices`.
    pub indices: Vec<u16>,
    /// Radio de la bounding sphere local (máxima distancia al origen de las
    /// posiciones): alimenta el bounding del objeto sin rehorneado por frame.
    pub radius: f32,
}

impl ImportedMesh {
    /// Reconstruye la malla a partir de vértices e índices, calculando el radio
    /// local. Devuelve `None` si la geometría no es horneable (vacía, índices
    /// fuera de rango, o más vértices de los que caben en un `u16`).
    pub fn new(vertices: Vec<MeshVertex>, indices: Vec<u16>) -> Option<Self> {
        let radius = mesh_radius(&vertices);
        let mesh = Self {
            vertices,
            indices,
            radius,
        };
        mesh.validate().ok().map(|_| mesh)
    }

    pub fn validate(&self) -> Result<()> {
        if self.vertices.is_empty() {
            bail!("malla importada vacía");
        }
        if self.vertices.len() > usize::from(u16::MAX) {
            bail!(
                "malla importada de {} vértices supera el presupuesto u16 ({})",
                self.vertices.len(),
                u16::MAX
            );
        }
        if self.indices.len() % 3 != 0 {
            bail!(
                "malla importada con {} índices: no son triángulos completos",
                self.indices.len()
            );
        }
        if !self.radius.is_finite() || self.radius <= 0.0 {
            bail!("radio de malla inválido: {}", self.radius);
        }
        for v in &self.vertices {
            if !v.position.iter().all(|x| x.is_finite()) || !v.normal.iter().all(|x| x.is_finite())
            {
                bail!("malla importada con vértice no finito");
            }
        }
        let n = self.vertices.len() as u16;
        if self.indices.iter().any(|&k| k >= n) {
            bail!("malla importada con índice fuera de rango");
        }
        Ok(())
    }
}

/// Pool de mallas importadas del documento. Los objetos `Mesh` lo referencian
/// por índice; una malla puede ser instanciada por varios objetos.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MeshPool {
    pub meshes: Vec<ImportedMesh>,
}

impl MeshPool {
    pub fn get(&self, index: usize) -> Option<&ImportedMesh> {
        self.meshes.get(index)
    }

    pub fn len(&self) -> usize {
        self.meshes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.meshes.is_empty()
    }

    /// Devuelve el índice de una malla ya presente (misma geometría) o añade la
    /// nueva y devuelve su índice.
    pub fn intern(&mut self, mesh: ImportedMesh) -> u16 {
        let dup = self
            .meshes
            .iter()
            .position(|m| *m == mesh)
            .map(|p| p as u16);
        match dup {
            Some(i) => i,
            None => {
                let i = self.meshes.len() as u16;
                self.meshes.push(mesh);
                i
            }
        }
    }

    fn validate(&self) -> Result<()> {
        if self.meshes.len() > usize::from(u16::MAX) {
            bail!(
                "demasiadas mallas importadas: {} (máximo {})",
                self.meshes.len(),
                u16::MAX
            );
        }
        for (i, m) in self.meshes.iter().enumerate() {
            m.validate()
                .with_context(|| format!("malla importada {i} inválida"))?;
        }
        Ok(())
    }
}

/// Radio de la bounding sphere local de unos vértices.
fn mesh_radius(vertices: &[MeshVertex]) -> f32 {
    vertices
        .iter()
        .map(|v| {
            let [x, y, z] = v.position;
            (x * x + y * y + z * z).sqrt()
        })
        .fold(0.0f32, f32::max)
        .max(1e-3)
}

/// Documento editable completo: la unidad que manipula el editor y que el
/// pipeline de assets cocina a páginas TLXG.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SceneDocument {
    pub objects: Vec<SceneObject>,
    /// Mallas importadas referenciadas por los objetos de tipo `Mesh`. Vacío
    /// en una escena de solo primitivas: entonces el archivo es idéntico byte a
    /// byte al formato v1 salvo por el campo de versión.
    pub meshes: MeshPool,
}

impl SceneDocument {
    pub fn validate(&self) -> Result<()> {
        if self.objects.len() > MAX_SCENE_OBJECTS {
            bail!(
                "demasiados objetos: {} (máximo {MAX_SCENE_OBJECTS})",
                self.objects.len()
            );
        }
        self.meshes.validate()?;
        let lights = self
            .objects
            .iter()
            .filter(|o| o.kind == PrimitiveKind::Light)
            .count();
        if lights > MAX_SCENE_LIGHTS {
            bail!(
                "demasiadas luces: {lights} (el shader admite {MAX_SCENE_LIGHTS}; borra alguna con «x»)"
            );
        }
        for o in &self.objects {
            o.validate()?;
            if o.kind == PrimitiveKind::Mesh && o.mesh_index as usize >= self.meshes.len() {
                bail!(
                    "objeto Mesh con mesh_index {} fuera del pool ({} mallas)",
                    o.mesh_index,
                    self.meshes.len()
                );
            }
        }
        Ok(())
    }

    /// Escena de arranque del editor: suelo, un cubo, un disco y una pirámide.
    /// No depende de la demo procedural, para que editar nunca cambie el
    /// `World::demo()` que usan los selftests.
    pub fn starter() -> Self {
        Self {
            objects: vec![
                SceneObject {
                    kind: PrimitiveKind::Quad,
                    position: [0.0, 0.0, 8.0],
                    rotation: [-std::f32::consts::FRAC_PI_2, 0.0, 0.0],
                    scale: [24.0, 24.0, 1.0],
                    color: [0.05, 0.09, 0.14],
                    mesh_index: 0,
                    material: DEFAULT_OBJECT_MATERIAL,
                },
                SceneObject {
                    kind: PrimitiveKind::Cube,
                    position: [0.0, 1.0, 8.0],
                    rotation: [0.0; 3],
                    scale: [2.0, 2.0, 2.0],
                    color: [0.08, 0.65, 0.85],
                    mesh_index: 0,
                    material: DEFAULT_OBJECT_MATERIAL,
                },
                SceneObject {
                    kind: PrimitiveKind::Disc,
                    position: [-3.0, 0.02, 10.0],
                    rotation: [-std::f32::consts::FRAC_PI_2, 0.0, 0.0],
                    scale: [2.4, 2.4, 1.0],
                    color: [0.95, 0.45, 0.12],
                    mesh_index: 0,
                    material: DEFAULT_OBJECT_MATERIAL,
                },
                SceneObject {
                    kind: PrimitiveKind::Pyramid,
                    position: [3.0, 0.0, 11.0],
                    rotation: [0.0; 3],
                    scale: [2.0, 2.0, 2.0],
                    color: [0.15, 0.85, 0.40],
                    mesh_index: 0,
                    material: DEFAULT_OBJECT_MATERIAL,
                },
            ],
            meshes: MeshPool::default(),
        }
    }
}

/// Matriz de rotación euler XYZ: aplica X, luego Y, luego Z (v' = Rz·Ry·Rx·v).
fn rotate(v: [f32; 3], r: [f32; 3]) -> [f32; 3] {
    let (sx, cx) = r[0].sin_cos();
    let (sy, cy) = r[1].sin_cos();
    let (sz, cz) = r[2].sin_cos();
    // Rx
    let y = v[1] * cx - v[2] * sx;
    let z = v[1] * sx + v[2] * cx;
    // Ry
    let x = v[0] * cy + z * sy;
    let z = -v[0] * sy + z * cy;
    // Rz
    [x * cz - y * sz, x * sz + y * cz, z]
}

/// Punto local → punto de mundo del objeto (escala, rotación, traslación).
fn world_point(p: [f32; 3], o: &SceneObject) -> [f32; 3] {
    let s = [p[0] * o.scale[0], p[1] * o.scale[1], p[2] * o.scale[2]];
    let r = rotate(s, o.rotation);
    [
        r[0] + o.position[0],
        r[1] + o.position[1],
        r[2] + o.position[2],
    ]
}

/// Normal local → normal de mundo (rotación pura; se renormaliza por si la
/// escala era anisótropa).
fn world_normal(n: [f32; 3], o: &SceneObject) -> [f32; 3] {
    let r = rotate(n, o.rotation);
    let len = (r[0] * r[0] + r[1] * r[1] + r[2] * r[2]).sqrt().max(1e-9);
    [r[0] / len, r[1] / len, r[2] / len]
}

/// Color realzado para la vista previa del objeto seleccionado.
fn highlight(c: [f32; 3]) -> [f32; 3] {
    [
        (c[0] * 1.4 + 0.08).min(4.0),
        (c[1] * 1.4 + 0.08).min(4.0),
        (c[2] * 1.4 + 0.08).min(4.0),
    ]
}

impl SceneDocument {
    /// Hornea el documento a la malla que dibuja el renderer.
    ///
    /// `selected` solo afecta al color (realce para la vista previa del
    /// editor, uno o varios objetos); la geometría es idéntica. Falla si el
    /// documento no valida o si la malla cocida supera el presupuesto de
    /// índices `u16` de `mesh.rs` — mejor un error accionable que truncar la
    /// escena en GPU.
    pub fn bake(&self, selected: &[usize]) -> Result<(Vec<MeshVertex>, Vec<u16>)> {
        self.validate()?;
        let mut vertices: Vec<MeshVertex> = Vec::new();
        let mut indices: Vec<u16> = Vec::new();
        for (i, o) in self.objects.iter().enumerate() {
            let color = if selected.contains(&i) {
                highlight(o.color)
            } else {
                o.color
            };
            match o.kind {
                PrimitiveKind::Mesh => {
                    let m = &self.meshes.meshes[o.mesh_index as usize];
                    bake_into(
                        &mut vertices,
                        &mut indices,
                        &m.vertices,
                        &m.indices,
                        o,
                        color,
                        i,
                    )?;
                }
                PrimitiveKind::Light => {
                    bake_light_marker(&mut vertices, &mut indices, o, color)?;
                }
                kind => {
                    let (lv, li) = local_primitive(kind);
                    bake_into(&mut vertices, &mut indices, &lv, &li, o, color, i)?;
                }
            }
        }
        Ok((vertices, indices))
    }

    /// Las luces del documento en el orden en que aparecen, truncadas al techo
    /// del shader. Un documento que valida nunca tiene más de
    /// [`MAX_SCENE_LIGHTS`]; el `take` es una red de seguridad para cargas de
    /// terceros, no una forma de ignorar el límite.
    pub fn lights(&self) -> Vec<SceneLight> {
        self.objects
            .iter()
            .filter(|o| o.kind == PrimitiveKind::Light)
            .take(MAX_SCENE_LIGHTS)
            .map(|o| SceneLight {
                position: o.position,
                color: o.color,
                range: o.scale_max(),
            })
            .collect()
    }

    /// Esferas oclusoras de todo lo geométrico del documento, ordenadas de
    /// cerca a lejos respecto de `near` y truncadas a `max`. Sirven para
    /// decidir qué caras de los mapas cúbicos tienen trabajo que renderizar
    /// (módulo `shadows`), no para recortar la geometría del pase de depth:
    /// ese sigue dibujando la malla entera.
    ///
    /// Las luces quedan fuera porque su marcador no tapa nada: proyectarlo
    /// dejaría la bombilla sombreándose a sí misma.
    pub fn caster_spheres(&self, near: [f32; 3], max: usize) -> Vec<ShadowSphere> {
        let mut spheres: Vec<ShadowSphere> = self
            .objects
            .iter()
            .filter(|o| o.kind != PrimitiveKind::Light)
            .map(|o| {
                let (center, radius) = o.bound(&self.meshes);
                ShadowSphere { center, radius }
            })
            .filter(|s| s.radius.is_finite() && s.radius > 0.0)
            .collect();
        spheres.sort_by(|a, b| {
            dist2(a.center, near)
                .partial_cmp(&dist2(b.center, near))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        spheres.truncate(max);
        spheres
    }
}

/// Distancia al cuadrado, para ordenar sin raíz en una comparación estable.
fn dist2(a: [f32; 3], b: [f32; 3]) -> f32 {
    a.iter().zip(b.iter()).map(|(x, y)| (x - y) * (x - y)).sum()
}

/// Vuelca el marcador de una luz: un cubo pequeño autoiluminado fija en la
/// posición de la fuente. Su arista **no** depende de la escala del objeto
/// (esa escala es el alcance de la luz, no su tamaño), así que se escribe en
/// coordenadas de mundo directamente en vez de pasar por `bake_into`.
fn bake_light_marker(
    vertices: &mut Vec<MeshVertex>,
    indices: &mut Vec<u16>,
    o: &SceneObject,
    color: [f32; 3],
) -> Result<()> {
    // `push_box` escribe 4 vértices por cara, no 8 compartidos.
    if vertices.len() + 24 > usize::from(u16::MAX) {
        bail!(
            "la escena supera el presupuesto de {} vértices (índices u16)",
            u16::MAX
        );
    }
    // El marcador se pinta con la propia radiancia de la luz multiplicada, para
    // que sea visible también donde la luz no alcanza. No es geometría de
    // escena: no puede inflar colores por encima del techo de [0, 4].
    let emissive = [
        (color[0] * 3.0).min(4.0),
        (color[1] * 3.0).min(4.0),
        (color[2] * 3.0).min(4.0),
    ];
    let base = vertices.len() as u16;
    let h = LIGHT_MARKER_SIZE * 0.5;
    let p = o.position;
    let verts = [
        ([p[0] - h, p[1] - h, p[2] - h], [0.0, 0.0, -1.0]),
        ([p[0] + h, p[1] - h, p[2] - h], [0.0, 0.0, -1.0]),
        ([p[0] + h, p[1] + h, p[2] - h], [0.0, 0.0, -1.0]),
        ([p[0] - h, p[1] + h, p[2] - h], [0.0, 0.0, -1.0]),
        ([p[0] - h, p[1] - h, p[2] + h], [0.0, 0.0, 1.0]),
        ([p[0] + h, p[1] - h, p[2] + h], [0.0, 0.0, 1.0]),
        ([p[0] + h, p[1] + h, p[2] + h], [0.0, 0.0, 1.0]),
        ([p[0] - h, p[1] + h, p[2] + h], [0.0, 0.0, 1.0]),
        ([p[0] - h, p[1] - h, p[2] - h], [0.0, -1.0, 0.0]),
        ([p[0] + h, p[1] - h, p[2] - h], [0.0, -1.0, 0.0]),
        ([p[0] + h, p[1] - h, p[2] + h], [0.0, -1.0, 0.0]),
        ([p[0] - h, p[1] - h, p[2] + h], [0.0, -1.0, 0.0]),
        ([p[0] - h, p[1] + h, p[2] - h], [0.0, 1.0, 0.0]),
        ([p[0] + h, p[1] + h, p[2] - h], [0.0, 1.0, 0.0]),
        ([p[0] + h, p[1] + h, p[2] + h], [0.0, 1.0, 0.0]),
        ([p[0] - h, p[1] + h, p[2] + h], [0.0, 1.0, 0.0]),
        ([p[0] - h, p[1] - h, p[2] - h], [-1.0, 0.0, 0.0]),
        ([p[0] - h, p[1] + h, p[2] - h], [-1.0, 0.0, 0.0]),
        ([p[0] - h, p[1] + h, p[2] + h], [-1.0, 0.0, 0.0]),
        ([p[0] - h, p[1] - h, p[2] + h], [-1.0, 0.0, 0.0]),
        ([p[0] + h, p[1] - h, p[2] - h], [1.0, 0.0, 0.0]),
        ([p[0] + h, p[1] + h, p[2] - h], [1.0, 0.0, 0.0]),
        ([p[0] + h, p[1] + h, p[2] + h], [1.0, 0.0, 0.0]),
        ([p[0] + h, p[1] - h, p[2] + h], [1.0, 0.0, 0.0]),
    ];
    for (pos, normal) in verts {
        vertices.push(MeshVertex::with_material(
            pos,
            normal,
            emissive,
            [0.0, 0.4, 1.0, 1.0],
        ));
    }
    for face in 0u16..6 {
        let f = base + face * 4;
        indices.extend_from_slice(&[f, f + 1, f + 2, f, f + 2, f + 3]);
    }
    Ok(())
}

/// Vuelca una geometría local (primitiva procedural o malla del pool) ya
/// horneada dentro de `vertices`/`indices`, transformada por el objeto. Falla
/// si el resultado rompe el presupuesto `u16` en vez de truncar la escena.
fn bake_into(
    vertices: &mut Vec<MeshVertex>,
    indices: &mut Vec<u16>,
    lv: &[MeshVertex],
    li: &[u16],
    o: &SceneObject,
    color: [f32; 3],
    obj_index: usize,
) -> Result<()> {
    if vertices.len() + lv.len() > usize::from(u16::MAX) {
        bail!(
            "la escena supera el presupuesto de {} vértices (índices u16)",
            u16::MAX
        );
    }
    let base = vertices.len() as u16;
    for v in lv {
        let mat = [
            (v.material[0] * (0.5 + o.material[0])).clamp(0.0, 1.0),
            v.material[1].max(o.material[1]).clamp(0.02, 1.0),
            (v.material[2] + o.material[2]).clamp(0.0, 16.0),
            (v.material[3] * o.material[3]).clamp(0.0, 1.0),
        ];
        vertices.push(MeshVertex::with_material(
            world_point(v.position, o),
            world_normal(v.normal, o),
            color,
            mat,
        ));
    }
    if li
        .iter()
        .any(|&k| k as usize + usize::from(base) >= vertices.len())
    {
        bail!("horneado interno: índice fuera de rango en objeto {obj_index}");
    }
    indices.extend(li.iter().map(|k| base + k));
    Ok(())
}

/// Primitiva local en el espacio del objeto (centro en el origen, tamaño 1).
/// `Mesh` y `Light` no generan geometría propia: la del `Mesh` vive en el pool
/// y el marcador de la luz se hornea aparte ([`bake_light_marker`]); aquí
/// devuelven vacío por ser la rama exhaustiva del `match`.
pub fn local_primitive(kind: PrimitiveKind) -> (Vec<MeshVertex>, Vec<u16>) {
    let mut v = Vec::new();
    let mut i = Vec::new();
    let white = [1.0; 3];
    match kind {
        PrimitiveKind::Cube => push_box(&mut v, &mut i, [0.0; 3], [1.0; 3], white),
        PrimitiveKind::Quad => push_quad_xy(&mut v, &mut i, [0.0; 3], [1.0, 1.0], white),
        PrimitiveKind::Disc => push_disc_xy(&mut v, &mut i, [0.0; 3], 0.5, DISC_SEGMENTS, white),
        PrimitiveKind::Pyramid => {
            let tip = [0.0, 1.0, 0.0];
            let p0 = [-0.5, 0.0, -0.5];
            let p1 = [0.5, 0.0, -0.5];
            let p2 = [0.5, 0.0, 0.5];
            let p3 = [-0.5, 0.0, 0.5];
            push_tri(&mut v, &mut i, tip, p1, p0, white);
            push_tri(&mut v, &mut i, tip, p2, p1, white);
            push_tri(&mut v, &mut i, tip, p3, p2, white);
            push_tri(&mut v, &mut i, tip, p0, p3, white);
        }
        PrimitiveKind::Sphere => push_uv_sphere(
            &mut v,
            &mut i,
            [0.0; 3],
            0.5,
            CURVE_SEGMENTS,
            CURVE_SEGMENTS,
            white,
        ),
        PrimitiveKind::Cylinder => {
            push_cylinder(&mut v, &mut i, [0.0; 3], 0.5, 1.0, CURVE_SEGMENTS, white)
        }
        PrimitiveKind::Cone => push_cone_solid(
            &mut v,
            &mut i,
            [0.0, -0.5, 0.0],
            0.5,
            1.0,
            CURVE_SEGMENTS,
            white,
        ),
        PrimitiveKind::Mesh | PrimitiveKind::Light => {}
    }
    (v, i)
}

/// Bytes de un objeto en TLXSC v3 (68 B: kind u8 + mesh_index u16 +
/// 1 reservado + 16 `f32` LE, incluye material PBR).
const RECORD_BYTES_V3: usize = 68;
/// Bytes de un objeto en TLXSC v2 (52 B, sin material por objeto).
const RECORD_BYTES_V2: usize = 52;
/// Bytes de un vértice de malla importada en v3 (13 `f32` LE: pos + normal + color + material).
const MESH_VERTEX_BYTES_V3: usize = 52;
/// Bytes de un vértice de malla importada en v2 (9 `f32` LE).
const MESH_VERTEX_BYTES_V2: usize = 36;
/// Pie de digest: FNV-1a sobre todos los bytes previos.
const FOOTER_BYTES: usize = 8;

fn record_bytes(version: u16) -> usize {
    if version >= 3 {
        RECORD_BYTES_V3
    } else {
        RECORD_BYTES_V2
    }
}

fn mesh_vertex_bytes(version: u16) -> usize {
    if version >= 3 {
        MESH_VERTEX_BYTES_V3
    } else {
        MESH_VERTEX_BYTES_V2
    }
}

impl SceneDocument {
    /// Hash FNV-1a del documento canónico: la misma unidad que el pipeline de
    /// assets usa para detectar cambios entre cocinados.
    pub fn digest(&self) -> u64 {
        hash64(&self.to_bytes(), 0)
    }

    /// Serialización canónica: campos fijos, orden fijo, `f32` bit a bit. Tras
    /// los registros de objetos va la tabla de mallas (`u16` de recuento y, por
    /// cada malla, sus vértices e índices en crudo). El radio de cada malla es
    /// derivable, así que **no** se escribe: se recalcula en la carga y así el
    /// archivo sigue canónico.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mesh_bytes: usize = self
            .meshes
            .meshes
            .iter()
            .map(|m| 4 + m.vertices.len() * MESH_VERTEX_BYTES_V3 + m.indices.len() * 2)
            .sum();
        let mut out = Vec::with_capacity(
            8 + self.objects.len() * RECORD_BYTES_V3 + 2 + mesh_bytes + FOOTER_BYTES,
        );
        out.extend_from_slice(&TLXSC_MAGIC.to_le_bytes());
        out.extend_from_slice(&TLXSC_VERSION.to_le_bytes());
        out.extend_from_slice(&(self.objects.len() as u16).to_le_bytes());
        for o in &self.objects {
            out.push(o.kind as u8);
            let idx = if o.kind == PrimitiveKind::Mesh {
                o.mesh_index
            } else {
                0
            };
            out.extend_from_slice(&idx.to_le_bytes());
            out.push(0); // byte reservado, siempre cero
            for f in o
                .position
                .iter()
                .chain(o.rotation.iter())
                .chain(o.scale.iter())
                .chain(o.color.iter())
                .chain(o.material.iter())
            {
                out.extend_from_slice(&f.to_le_bytes());
            }
        }
        // Tabla de mallas.
        out.extend_from_slice(&(self.meshes.meshes.len() as u16).to_le_bytes());
        for m in &self.meshes.meshes {
            out.extend_from_slice(&(m.vertices.len() as u16).to_le_bytes());
            out.extend_from_slice(&(m.indices.len() as u16).to_le_bytes());
            for v in &m.vertices {
                for f in [
                    v.position[0],
                    v.position[1],
                    v.position[2],
                    v.normal[0],
                    v.normal[1],
                    v.normal[2],
                    v.color[0],
                    v.color[1],
                    v.color[2],
                    v.material[0],
                    v.material[1],
                    v.material[2],
                    v.material[3],
                ] {
                    out.extend_from_slice(&f.to_le_bytes());
                }
            }
            for k in &m.indices {
                out.extend_from_slice(&k.to_le_bytes());
            }
        }
        let digest = hash64(&out, 0);
        out.extend_from_slice(&digest.to_le_bytes());
        out
    }

    /// Carga validada: magic, versión, longitud exacta, valores en rango y
    /// digest. Cualquier desviación es un error con contexto, nunca un estado
    /// medio corrompido.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 8 + FOOTER_BYTES {
            bail!("archivo TLXSC demasiado corto ({} B)", bytes.len());
        }
        let magic = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if magic != TLXSC_MAGIC {
            bail!(
                "magic inválido: se esperaba TLXSC (0x{TLXSC_MAGIC:08x}), recibido 0x{magic:08x}"
            );
        }
        let version = u16::from_le_bytes([bytes[4], bytes[5]]);
        if !(2..=TLXSC_VERSION).contains(&version) {
            bail!("versión TLXSC no soportada: {version} (vigente {TLXSC_VERSION})");
        }
        let count = u16::from_le_bytes([bytes[6], bytes[7]]) as usize;
        if count > MAX_SCENE_OBJECTS {
            bail!("recuento de objetos imposible: {count} > {MAX_SCENE_OBJECTS}");
        }
        let rec_bytes = record_bytes(version);
        let body = &bytes[..bytes.len() - FOOTER_BYTES];
        if body.len() < 8 + count * rec_bytes {
            bail!(
                "longitud TLXSC incoherente: {} B, cuerpo más corto que sus {} registros",
                bytes.len(),
                count
            );
        }
        let mut footer = [0u8; 8];
        footer.copy_from_slice(&bytes[body.len()..]);
        let stored = u64::from_le_bytes(footer);
        let actual = hash64(body, 0);
        if stored != actual {
            bail!("digest TLXSC no coincide: archivo truncado o alterado");
        }

        let mut objects = Vec::with_capacity(count);
        for (i, rec) in body[8..8 + count * rec_bytes]
            .chunks_exact(rec_bytes)
            .enumerate()
        {
            let kind = PrimitiveKind::from_u8(rec[0])
                .with_context(|| format!("objeto {i}: primitiva inválida {}", rec[0]))?;
            let mesh_index = u16::from_le_bytes([rec[1], rec[2]]);
            if rec[3] != 0 {
                bail!("objeto {i}: byte reservado distinto de cero (archivo no canónico)");
            }
            if kind != PrimitiveKind::Mesh && mesh_index != 0 {
                bail!(
                    "objeto {i}: mesh_index {mesh_index} en primitiva {:?} no importada",
                    kind
                );
            }
            let float_count = if version >= 3 { 16 } else { 12 };
            let mut floats = [0.0f32; 16];
            for (slot, chunk) in floats[..float_count]
                .iter_mut()
                .zip(rec[4..4 + float_count * 4].chunks_exact(4))
            {
                let mut raw = [0u8; 4];
                raw.copy_from_slice(chunk);
                *slot = f32::from_le_bytes(raw);
            }
            if version < 3 {
                floats[12..16].copy_from_slice(&DEFAULT_OBJECT_MATERIAL);
            }
            let o = SceneObject {
                kind,
                position: [floats[0], floats[1], floats[2]],
                rotation: [floats[3], floats[4], floats[5]],
                scale: [floats[6], floats[7], floats[8]],
                color: [floats[9], floats[10], floats[11]],
                mesh_index,
                material: [floats[12], floats[13], floats[14], floats[15]],
            };
            o.validate()
                .with_context(|| format!("objeto {i} fuera de rango"))?;
            objects.push(o);
        }

        // Tabla de mallas: recuento u16 y luego cada malla. El cursor debe
        // acabar clavado en el final del cuerpo, o la longitud es incoherente.
        let mut cur = 8 + count * rec_bytes;
        if cur + 2 > body.len() {
            bail!("TLXSC truncado: falta la tabla de mallas");
        }
        let mesh_count = u16::from_le_bytes([body[cur], body[cur + 1]]) as usize;
        cur += 2;
        let mut meshes = Vec::with_capacity(mesh_count.min(1024));
        for mi in 0..mesh_count {
            if cur + 4 > body.len() {
                bail!("TLXSC truncado en la cabecera de la malla {mi}");
            }
            let nv = u16::from_le_bytes([body[cur], body[cur + 1]]) as usize;
            let ni = u16::from_le_bytes([body[cur + 2], body[cur + 3]]) as usize;
            cur += 4;
            let mvb = mesh_vertex_bytes(version);
            let vbytes = nv * mvb;
            let ibytes = ni * 2;
            if cur + vbytes + ibytes > body.len() {
                bail!("TLXSC truncado en la malla {mi}");
            }
            let mut vertices = Vec::with_capacity(nv);
            for rec in body[cur..cur + vbytes].chunks_exact(mvb) {
                let mut f = [0.0f32; 13];
                let fc = if version >= 3 { 13 } else { 9 };
                for (slot, chunk) in f[..fc].iter_mut().zip(rec.chunks_exact(4)) {
                    let mut raw = [0u8; 4];
                    raw.copy_from_slice(chunk);
                    *slot = f32::from_le_bytes(raw);
                }
                if version < 3 {
                    f[9..13].copy_from_slice(&DEFAULT_OBJECT_MATERIAL);
                }
                vertices.push(MeshVertex::with_material(
                    [f[0], f[1], f[2]],
                    [f[3], f[4], f[5]],
                    [f[6], f[7], f[8]],
                    [f[9], f[10], f[11], f[12]],
                ));
            }
            cur += vbytes;
            let mut indices = Vec::with_capacity(ni);
            for chunk in body[cur..cur + ibytes].chunks_exact(2) {
                indices.push(u16::from_le_bytes([chunk[0], chunk[1]]));
            }
            cur += ibytes;
            let mesh = ImportedMesh {
                radius: mesh_radius(&vertices),
                vertices,
                indices,
            };
            mesh.validate()
                .with_context(|| format!("malla importada {mi} inválida"))?;
            meshes.push(mesh);
        }
        if cur != body.len() {
            bail!(
                "longitud TLXSC incoherente: {} B de mallas sin consumir",
                body.len() - cur
            );
        }
        let doc = Self {
            objects,
            meshes: MeshPool { meshes },
        };
        // Revalida el grafo completo: todo `Mesh` apunta a una malla existente.
        doc.validate()
            .context("escena TLXSC con referencias de malla inconsistentes")?;
        Ok(doc)
    }

    pub fn save_file(&self, path: &Path) -> Result<()> {
        let bytes = self.to_bytes();
        std::fs::write(path, bytes)
            .with_context(|| format!("no se pudo escribir {}", path.display()))?;
        Ok(())
    }

    pub fn load_file(path: &Path) -> Result<Self> {
        let bytes =
            std::fs::read(path).with_context(|| format!("no se pudo leer {}", path.display()))?;
        Self::from_bytes(&bytes).with_context(|| format!("escena inválida en {}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(n: usize) -> SceneDocument {
        SceneDocument {
            objects: (0..n)
                .map(|i| SceneObject {
                    kind: PrimitiveKind::ALL[i % 4],
                    position: [i as f32 * 0.1, 0.5, 4.0],
                    rotation: [0.1 * i as f32, 0.0, 0.0],
                    scale: [1.0, 1.5, 1.0],
                    color: [0.2, 0.6, 0.9],
                    mesh_index: 0,
                    material: DEFAULT_OBJECT_MATERIAL,
                })
                .collect(),
            meshes: MeshPool::default(),
        }
    }

    #[test]
    fn starter_scene_validates_and_bakes_within_budget() {
        let s = SceneDocument::starter();
        s.validate().expect("starter válida");
        // Mismo digest que `tlaxtrelom_tools.scene.starter_scene()`: si un
        // literal de la starter cambia, Python o Rust fallarán primero.
        assert_eq!(s.digest(), 6393581171146605000u64);
        let (v, i) = s.bake(&[]).expect("horneable");
        assert!(v.len() < usize::from(u16::MAX));
        assert_eq!(i.len() % 3, 0);
        assert!(i.iter().all(|&k| (k as usize) < v.len()));
        // Las normales horneadas siguen siendo unitarias pese a la escala.
        for vertex in &v {
            let len =
                vertex.normal[0].powi(2) + vertex.normal[1].powi(2) + vertex.normal[2].powi(2);
            assert!(
                (len - 1.0).abs() < 1e-3,
                "normal no unitaria: {:?}",
                vertex.normal
            );
        }
    }

    #[test]
    fn tlxsc_round_trip_is_byte_canonical_and_digest_stable() {
        let s = doc(7);
        let bytes = s.to_bytes();
        assert_eq!(
            bytes.len(),
            8 + 7 * RECORD_BYTES_V3 + 2 + FOOTER_BYTES,
            "8 de cabecera + 7 registros + 2 de recuento de mallas + pie"
        );
        let back = SceneDocument::from_bytes(&bytes).expect("round trip");
        assert_eq!(back, s);
        assert_eq!(
            back.to_bytes(),
            bytes,
            "la re-serialización debe ser idéntica"
        );
        assert_eq!(back.digest(), s.digest());
        // El hash canónico no puede derivar a cero (la carga usa 0 como sentinel
        // de ausencia de digest externo en otros formatos).
        assert_ne!(s.digest(), 0);
    }

    #[test]
    fn tlxsc_rejects_corruption_at_every_boundary() {
        let good = doc(3).to_bytes();

        let mut magic = good.clone();
        magic[0] ^= 0xff;
        assert!(SceneDocument::from_bytes(&magic)
            .unwrap_err()
            .to_string()
            .contains("magic"));

        let mut version = good.clone();
        version[5] = 9;
        assert!(SceneDocument::from_bytes(&version)
            .unwrap_err()
            .to_string()
            .contains("versión"));

        let truncated = &good[..good.len() - 1];
        assert!(SceneDocument::from_bytes(truncated).is_err());

        // Un byte de payload alterado invalida el pie: la corrupción se detecta
        // aunque el resto del contenedor sea coherente.
        let mut flipped = good.clone();
        flipped[20] ^= 0x01;
        assert!(SceneDocument::from_bytes(&flipped)
            .unwrap_err()
            .to_string()
            .contains("digest"));
    }

    #[test]
    fn tlxsc_rejects_out_of_range_payloads() {
        let mut bytes = doc(1).to_bytes();
        // escala NaN en el primer f32 de scale (offset 8 + 4 pad + 24 de los
        // tres pares previos = 36)
        bytes[36..40].copy_from_slice(&f32::NAN.to_le_bytes());
        // recalcular el pie para que el fallo sea de rango, no de digest
        let body_len = bytes.len() - FOOTER_BYTES;
        let digest = hash64(&bytes[..body_len], 0);
        bytes[body_len..].copy_from_slice(&digest.to_le_bytes());
        let err = SceneDocument::from_bytes(&bytes).unwrap_err();
        assert!(err.to_string().contains("rango"), "{err:#}");
    }

    #[test]
    fn bake_stops_at_the_u16_vertex_budget() {
        // 4096 cubos serían 98 304 vértices: el presupuesto de índices u16
        // (mesh.rs) debe devolver un error accionable, no una malla truncada.
        let s = SceneDocument {
            objects: vec![
                SceneObject {
                    kind: PrimitiveKind::Cube,
                    position: [0.0; 3],
                    rotation: [0.0; 3],
                    scale: [1.0; 3],
                    color: [0.5; 3],
                    mesh_index: 0,
                    material: DEFAULT_OBJECT_MATERIAL,
                };
                4096
            ],
            meshes: MeshPool::default(),
        };
        let err = s.bake(&[]).unwrap_err();
        assert!(err.to_string().contains("presupuesto"), "{err}");
    }

    #[test]
    fn selected_object_is_baked_highlighted_and_others_are_not() {
        let s = SceneDocument {
            objects: vec![SceneObject {
                kind: PrimitiveKind::Cube,
                position: [0.0; 3],
                rotation: [0.0; 3],
                scale: [1.0; 3],
                color: [0.1, 0.2, 0.3],
                mesh_index: 0,
                material: DEFAULT_OBJECT_MATERIAL,
            }],
            meshes: MeshPool::default(),
        };
        let (plain, _) = s.bake(&[]).unwrap();
        let (lit, _) = s.bake(&[0]).unwrap();
        assert_eq!(plain.len(), lit.len());
        assert_ne!(plain[0].color, lit[0].color);
        assert!(lit[0].color[0] > plain[0].color[0]);
        // El realce no toca la geometría: mismas posiciones.
        assert!(plain
            .iter()
            .zip(&lit)
            .all(|(a, b)| a.position == b.position));
    }

    fn light(at: [f32; 3], range: f32) -> SceneObject {
        SceneObject {
            kind: PrimitiveKind::Light,
            position: at,
            rotation: [0.0; 3],
            scale: [range; 3],
            color: [1.2, 0.9, 0.6],
            mesh_index: 0,
            material: DEFAULT_OBJECT_MATERIAL,
        }
    }

    #[test]
    fn light_kind_reuses_the_record_without_changing_the_layout() {
        let s = SceneDocument {
            objects: vec![
                light([0.0, 1.5, 6.0], 6.0),
                SceneObject {
                    kind: PrimitiveKind::Cube,
                    position: [1.0, 0.0, 0.0],
                    rotation: [0.0; 3],
                    scale: [1.0; 3],
                    color: [0.5; 3],
                    mesh_index: 0,
                    material: DEFAULT_OBJECT_MATERIAL,
                },
            ],
            meshes: MeshPool::default(),
        };
        s.validate().expect("una luz y un cubo caben");
        let bytes = s.to_bytes();
        assert_eq!(
            bytes.len(),
            8 + 2 * RECORD_BYTES_V3 + 2 + FOOTER_BYTES,
            "el registro de la luz mide lo mismo que cualquier otro"
        );
        let back = SceneDocument::from_bytes(&bytes).expect("round trip");
        assert_eq!(back, s);
        assert_eq!(back.objects[0].kind, PrimitiveKind::Light);
        // Un `kind` 9 sigue siendo inválido: la puerta nueva no afloja el resto.
        let mut bad = bytes.clone();
        bad[8] = 9;
        let body = bad.len() - FOOTER_BYTES;
        let digest = hash64(&bad[..body], 0);
        bad[body..].copy_from_slice(&digest.to_le_bytes());
        assert!(SceneDocument::from_bytes(&bad).is_err());
    }

    #[test]
    fn light_range_and_color_come_from_scale_and_color() {
        let s = SceneDocument {
            objects: vec![light([1.0, 2.0, 3.0], 6.0)],
            meshes: MeshPool::default(),
        };
        let out = s.lights();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].position, [1.0, 2.0, 3.0]);
        assert_eq!(out[0].range, 6.0);
        assert_eq!(out[0].color, [1.2, 0.9, 0.6]);
        // Una luz con todos los canales a 0 no ilumina nada: se rechaza, no se
        // ignora en silencio, para que el editor avise al teclear colores.
        assert!(SceneDocument {
            objects: vec![SceneObject {
                color: [0.0, 0.0, 0.0],
                ..light([0.0; 3], 2.0)
            }],
            meshes: MeshPool::default(),
        }
        .validate()
        .unwrap_err()
        .to_string()
        .contains("radiancia"));
    }

    #[test]
    fn light_cap_is_enforced_at_the_shader_limit() {
        let s = SceneDocument {
            objects: (0..=MAX_SCENE_LIGHTS)
                .map(|i| light([i as f32, 1.5, 6.0], 5.0))
                .collect(),
            meshes: MeshPool::default(),
        };
        let err = s.validate().unwrap_err();
        assert!(err.to_string().contains("luces"), "{err}");
        // Con una menos, la escena valida y todas viajan al uniform.
        let ok = SceneDocument {
            objects: s.objects[..MAX_SCENE_LIGHTS].to_vec(),
            meshes: MeshPool::default(),
        };
        ok.validate().expect("el techo es inclusivo");
        assert_eq!(ok.lights().len(), MAX_SCENE_LIGHTS);
    }

    #[test]
    fn light_bakes_a_fixed_marker_that_ignores_its_range() {
        let near = SceneDocument {
            objects: vec![light([2.0, 1.0, -4.0], 0.5)],
            meshes: MeshPool::default(),
        };
        let far = SceneDocument {
            objects: vec![light([2.0, 1.0, -4.0], 40.0)],
            meshes: MeshPool::default(),
        };
        let (a, ai) = near.bake(&[]).expect("marcador horneable");
        let (b, bi) = far.bake(&[]).expect("marcador horneable");
        // 24 vértices del cubo marcador (4 por cara), los mismos con 0.5 m que
        // con 40 m.
        assert_eq!(a.len(), 24);
        assert_eq!(a.len(), b.len());
        assert_eq!(ai.len(), 36);
        assert_eq!(ai.len(), bi.len());
        assert!(a.iter().zip(&b).all(|(x, y)| x.position == y.position));
        // Centrado en la posición de la luz y con la arista fija.
        let sum = a.iter().fold([0.0f32; 3], |mut acc, v| {
            for (slot, got) in acc.iter_mut().zip(v.position) {
                *slot += got;
            }
            acc
        });
        let n = a.len() as f32;
        let centroid = [sum[0] / n, sum[1] / n, sum[2] / n];
        for (got, want) in centroid.iter().zip([2.0f32, 1.0, -4.0]) {
            assert!(
                (got - want).abs() < 1e-5,
                "el marcador se ancla a la posición de la luz: {centroid:?}"
            );
        }
        let xs: Vec<f32> = a.iter().map(|v| v.position[0]).collect();
        let width = xs
            .iter()
            .fold((f32::MAX, f32::MIN), |acc, &x| (acc.0.min(x), acc.1.max(x)));
        assert!(
            (width.1 - width.0 - LIGHT_MARKER_SIZE).abs() < 1e-6,
            "arista del marcador {} vs {LIGHT_MARKER_SIZE}",
            width.1 - width.0
        );
        // El marcador brilla más que la radiancia de la luz para verse en la
        // oscuridad, sin pasarse del techo de color del documento.
        assert!(a.iter().all(|v| v.color[0] > 1.2 && v.color[0] <= 4.0));
    }

    #[test]
    fn light_bound_stays_pickable_at_any_range() {
        let meshes = MeshPool::default();
        let (_, small) = light([0.0; 3], 0.5).bound(&meshes);
        let (_, huge) = light([0.0; 3], 200.0).bound(&meshes);
        assert_eq!(small, huge, "alcance ≠ tamaño pinchable");
        assert!(
            huge < 1.0,
            "una luz no puede ocupar media escena al pincharla"
        );
    }

    /// Fixture canónico compartido con `python/tlaxtrelom_tools/scene.py`:
    /// una primitiva con valores exactos en `f32`. Si este hash cambia, el
    /// fixture Python cambia con él (regla de `docs/07` §4).
    #[test]
    fn golden_fixture_digest_matches_python_tool() {
        let fixture = SceneDocument {
            objects: vec![SceneObject {
                kind: PrimitiveKind::Cube,
                position: [1.0, 2.5, -3.0],
                rotation: [0.0; 3],
                scale: [2.0, 2.0, 0.5],
                color: [0.25, 0.5, 0.75],
                mesh_index: 0,
                material: DEFAULT_OBJECT_MATERIAL,
            }],
            meshes: MeshPool::default(),
        };
        assert_eq!(fixture.digest(), 13404262330256174969u64);
    }

    /// Segundo fixture compartido con Python: una escena con geometría
    /// importada, para que la tabla de mallas v2 esté verificada byte a byte en
    /// los dos parsers (`scene::GOLDEN_IMPORT_DIGEST`).
    #[test]
    fn golden_import_fixture_matches_python_tool() {
        let fixture = SceneDocument {
            objects: vec![SceneObject {
                kind: PrimitiveKind::Mesh,
                position: [0.0, 1.0, 2.0],
                rotation: [0.0; 3],
                scale: [1.0; 3],
                color: [0.5, 0.5, 0.5],
                mesh_index: 0,
                material: DEFAULT_OBJECT_MATERIAL,
            }],
            meshes: MeshPool {
                meshes: vec![imported_triangle()],
            },
        };
        assert_eq!(fixture.digest(), 9527715343050443570u64);
        // Además del hash, el parser propio ha de tragar el archivo.
        let back = SceneDocument::from_bytes(&fixture.to_bytes()).expect("TLXSC v2 legible");
        assert_eq!(back, fixture);
        assert_eq!(back.meshes.get(0).map(|m| m.radius), Some(1.0));
    }

    /// Tercer fixture compartido con Python: una luz editable, para que el
    /// `kind` 8 signifique exactamente lo mismo en los dos serializadores.
    #[test]
    fn golden_light_fixture_matches_python_tool() {
        let fixture = SceneDocument {
            objects: vec![SceneObject {
                kind: PrimitiveKind::Light,
                position: [0.0, 1.5, 6.0],
                rotation: [0.0; 3],
                scale: [6.0, 6.0, 6.0],
                color: [1.3, 1.18, 0.98],
                mesh_index: 0,
                material: DEFAULT_OBJECT_MATERIAL,
            }],
            meshes: MeshPool::default(),
        };
        assert_eq!(fixture.digest(), 12602585764704644921u64);
        let back = SceneDocument::from_bytes(&fixture.to_bytes()).expect("TLXSC con luz legible");
        assert_eq!(back, fixture);
        assert_eq!(back.lights().len(), 1);
    }

    /// Triángulo canónico del fixture de importación.
    fn imported_triangle() -> ImportedMesh {
        let up = [0.0, 0.0, 1.0];
        let white = [1.0, 1.0, 1.0];
        ImportedMesh::new(
            vec![
                MeshVertex::new([-1.0, 0.0, 0.0], up, white),
                MeshVertex::new([1.0, 0.0, 0.0], up, white),
                MeshVertex::new([0.0, 1.0, 0.0], up, white),
            ],
            vec![0, 1, 2],
        )
        .expect("triángulo horneable")
    }
}
