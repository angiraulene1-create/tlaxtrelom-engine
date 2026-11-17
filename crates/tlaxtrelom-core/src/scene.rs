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
use crate::mesh::{push_box, push_disc_xy, push_quad_xy, push_tri, MeshVertex};

/// Magic `TLXS` en LE: documento de escena del editor.
pub const TLXSC_MAGIC: u32 = 0x5358_4c54;
/// Versión del formato. Un cambio de layout exige subir este número.
pub const TLXSC_VERSION: u16 = 1;
/// Tope de objetos por documento: con 16 B por objeto el archivo completo
/// queda acotado y `bake` no puede crecer sin límite.
pub const MAX_SCENE_OBJECTS: usize = 4096;

/// Primitiva de un objeto editable.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrimitiveKind {
    Cube,
    Quad,
    Disc,
    Pyramid,
}

impl PrimitiveKind {
    pub const ALL: [Self; 4] = [Self::Cube, Self::Quad, Self::Disc, Self::Pyramid];

    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Cube),
            1 => Some(Self::Quad),
            2 => Some(Self::Disc),
            3 => Some(Self::Pyramid),
            _ => None,
        }
    }

    pub fn next(self) -> Self {
        Self::ALL[(self as usize + 1) % Self::ALL.len()]
    }

    /// Radios base de la primitiva en espacio local (para el bounding que usa
    /// la selección por rayo del editor).
    fn local_radius(self) -> f32 {
        match self {
            Self::Cube => (0.75f32).sqrt(), // semidiagonal de cubo unitario
            Self::Quad => (0.5f32).sqrt(),
            Self::Disc => 0.5,
            Self::Pyramid => (1.0f32 / 3.0).sqrt() + 0.5,
        }
    }
}

/// Segmentos del disco horneado (mismo orden que la escena 2D de demo).
pub const DISC_SEGMENTS: u16 = 24;

/// Objeto del documento: primitiva + transformación afín + color.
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
}

impl SceneObject {
    /// Centro y radio del bounding sphere en espacio de mundo local.
    pub fn bound(&self) -> ([f32; 3], f32) {
        let radius = self.kind.local_radius() * self.scale_max();
        (self.position, radius)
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
        Ok(())
    }
}

/// Documento editable completo: la unidad que manipula el editor y que el
/// pipeline de assets cocina a páginas TLXG.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SceneDocument {
    pub objects: Vec<SceneObject>,
}

impl SceneDocument {
    pub fn validate(&self) -> Result<()> {
        if self.objects.len() > MAX_SCENE_OBJECTS {
            bail!(
                "demasiados objetos: {} (máximo {MAX_SCENE_OBJECTS})",
                self.objects.len()
            );
        }
        for o in &self.objects {
            o.validate()?;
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
                },
                SceneObject {
                    kind: PrimitiveKind::Cube,
                    position: [0.0, 1.0, 8.0],
                    rotation: [0.0; 3],
                    scale: [2.0, 2.0, 2.0],
                    color: [0.08, 0.65, 0.85],
                },
                SceneObject {
                    kind: PrimitiveKind::Disc,
                    position: [-3.0, 0.02, 10.0],
                    rotation: [-std::f32::consts::FRAC_PI_2, 0.0, 0.0],
                    scale: [2.4, 2.4, 1.0],
                    color: [0.95, 0.45, 0.12],
                },
                SceneObject {
                    kind: PrimitiveKind::Pyramid,
                    position: [3.0, 0.0, 11.0],
                    rotation: [0.0; 3],
                    scale: [2.0, 2.0, 2.0],
                    color: [0.15, 0.85, 0.40],
                },
            ],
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
            let (lv, li) = local_primitive(o.kind);
            if vertices.len() + lv.len() > usize::from(u16::MAX) {
                bail!(
                    "la escena supera el presupuesto de {} vértices (índices u16)",
                    u16::MAX
                );
            }
            let base = vertices.len() as u16;
            let color = if selected.contains(&i) {
                highlight(o.color)
            } else {
                o.color
            };
            for v in lv {
                vertices.push(MeshVertex::new(
                    world_point(v.position, o),
                    world_normal(v.normal, o),
                    color,
                ));
            }
            if li
                .iter()
                .any(|&k| k as usize + usize::from(base) >= vertices.len())
            {
                bail!("horneado interno: índice fuera de rango en objeto {i}");
            }
            indices.extend(li.iter().map(|k| base + k));
        }
        Ok((vertices, indices))
    }
}

/// Primitiva local en el espacio del objeto (centro en el origen, tamaño 1).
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
    }
    (v, i)
}

/// Bytes de un objeto en el formato TLXSC (52 B: kind u8 + 3 pad + 12 f32 LE).
const RECORD_BYTES: usize = 52;
/// Pie de digest: FNV-1a sobre todos los bytes previos.
const FOOTER_BYTES: usize = 8;

impl SceneDocument {
    /// Hash FNV-1a del documento canónico: la misma unidad que el pipeline de
    /// assets usa para detectar cambios entre cocinados.
    pub fn digest(&self) -> u64 {
        hash64(&self.to_bytes(), 0)
    }

    /// Serialización canónica: campos fijos, orden fijo, `f32` bit a bit.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.objects.len() * RECORD_BYTES + 8 + FOOTER_BYTES);
        out.extend_from_slice(&TLXSC_MAGIC.to_le_bytes());
        out.extend_from_slice(&TLXSC_VERSION.to_le_bytes());
        out.extend_from_slice(&(self.objects.len() as u16).to_le_bytes());
        for o in &self.objects {
            out.push(o.kind as u8);
            out.extend_from_slice(&[0; 3]); // pad reservado, siempre cero
            for arr in [o.position, o.rotation, o.scale, o.color] {
                for f in arr {
                    out.extend_from_slice(&f.to_le_bytes());
                }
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
        if version != TLXSC_VERSION {
            bail!("versión TLXSC no soportada: {version} (vigente {TLXSC_VERSION})");
        }
        let count = u16::from_le_bytes([bytes[6], bytes[7]]) as usize;
        if count > MAX_SCENE_OBJECTS {
            bail!("recuento de objetos imposible: {count} > {MAX_SCENE_OBJECTS}");
        }
        let expected = 8 + count * RECORD_BYTES + FOOTER_BYTES;
        if bytes.len() != expected {
            bail!(
                "longitud TLXSC incoherente: {} B, se esperaban {expected} B",
                bytes.len()
            );
        }
        let body = &bytes[..bytes.len() - FOOTER_BYTES];
        let mut footer = [0u8; 8];
        footer.copy_from_slice(&bytes[body.len()..]);
        let stored = u64::from_le_bytes(footer);
        let actual = hash64(body, 0);
        if stored != actual {
            bail!("digest TLXSC no coincide: archivo truncado o alterado");
        }

        let mut objects = Vec::with_capacity(count);
        for (i, rec) in body[8..].chunks_exact(RECORD_BYTES).enumerate() {
            let kind = PrimitiveKind::from_u8(rec[0])
                .with_context(|| format!("objeto {i}: primitiva inválida {}", rec[0]))?;
            if rec[1..4] != [0; 3] {
                bail!("objeto {i}: bytes reservados distintos de cero (archivo no canónico)");
            }
            let mut floats = [0.0f32; 12];
            for (slot, chunk) in floats.iter_mut().zip(rec[4..].chunks_exact(4)) {
                let mut raw = [0u8; 4];
                raw.copy_from_slice(chunk);
                *slot = f32::from_le_bytes(raw);
            }
            let o = SceneObject {
                kind,
                position: [floats[0], floats[1], floats[2]],
                rotation: [floats[3], floats[4], floats[5]],
                scale: [floats[6], floats[7], floats[8]],
                color: [floats[9], floats[10], floats[11]],
            };
            o.validate()
                .with_context(|| format!("objeto {i} fuera de rango"))?;
            objects.push(o);
        }
        Ok(Self { objects })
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
                })
                .collect(),
        }
    }

    #[test]
    fn starter_scene_validates_and_bakes_within_budget() {
        let s = SceneDocument::starter();
        s.validate().expect("starter válida");
        // Mismo digest que `tlaxtrelom_tools.scene.starter_scene()`: si un
        // literal de la starter cambia, Python o Rust fallarán primero.
        assert_eq!(s.digest(), 0x7c74_be80_9530_47b0);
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
        assert_eq!(bytes.len(), 8 + 7 * RECORD_BYTES + FOOTER_BYTES);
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
                };
                4096
            ],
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
            }],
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
            }],
        };
        assert_eq!(fixture.digest(), 0xb9d5_7523_b875_da53);
    }
}
