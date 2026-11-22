// SPDX-License-Identifier: MIT
// Copyright (c) 2026 angiraulene1-create
//! Parser Wavefront (`.obj`) puro y sin dependencias, para el modo edición.
//!
//! Lee el subconjunto que produce cualquier exportador razonable: vértices
//! (`v`), normales (`vn`) y caras (`f`). Todo lo demás (`vt`, `usemtl`, `g`,
//! `s`, `o`, `mtllib`) se ignora: el pipeline no tiene UVs ni materiales aún,
//! y el color lo pone el objeto, no el `mtl`.
//!
//! La salida es un [`ImportedMesh`] en **espacio local** del objeto: las
//! posiciones quedan tal cual vienen del archivo (el editor las coloca con la
//! transformación del objeto), así que el resultado es determinista y cabe en
//! el presupuesto `u16` de índices que impone `mesh.rs`.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{bail, Context, Result};

use crate::mesh::MeshVertex;
use crate::scene::ImportedMesh;

/// Colores base neutros: `bake` los reemplaza por el color del objeto, así que
/// solo importan para el round-trip de disco.
const WHITE: [f32; 3] = [1.0; 3];

/// Número máximo de caras que se aceptan antes de considerar el archivo
/// malicioso o basura. Con 3 vértices por triángulo queda bajo el techo `u16`
/// de `ImportedMesh`.
const MAX_FACES: usize = 20_000;

/// Analiza una cara `f`: separa cada token `a/vt/vn` en sus índices.
/// Un token puede ser `a`, `a/b` (solo posición), `a//c` (posición + normal) o
/// `a/b/c`. `vt` (b) se descarta. Índices negativos son relativos al último
/// elemento leído (`1`-based, como manda el formato).
fn parse_face_ref(tok: &str, npos: usize, nnorm: usize) -> Result<(usize, Option<usize>)> {
    let mut parts = tok.split('/');
    let p = parts
        .next()
        .and_then(|s| s.parse::<i64>().ok())
        .context("cara con índice de posición vacío o inválido")?;
    if p == 0 {
        bail!("índice de posición 0 (OBJ es 1-based)");
    }
    let pi = resolve(p, npos)?;
    // Segundo campo: uv (descartado). Tercero: normal.
    let norm_raw = match parts.next() {
        None => None,
        // `a//c`: el segundo campo es uv vacío, el tercero es la normal.
        Some("") => parts.next().and_then(|s| s.parse::<i64>().ok()),
        Some(s) => s.parse::<i64>().ok(),
    };
    let nidx = match norm_raw {
        None => None,
        Some(0) => bail!("índice de normal 0 (OBJ es 1-based)"),
        Some(raw) => Some(resolve(raw, nnorm).context("índice de normal fuera de rango")?),
    };
    Ok((pi, nidx))
}

/// Resuelve un índice OBJ (1-based, negativo relativo) a 0-based.
fn resolve(raw: i64, count: usize) -> Result<usize> {
    if raw > 0 {
        let i = (raw - 1) as usize;
        if i >= count {
            bail!("índice de posición {raw} fuera de rango ({count} vértices)");
        }
        Ok(i)
    } else {
        let back = raw.unsigned_abs() as usize;
        if back > count {
            bail!("índice negativo {raw} fuera de rango ({count} vértices)");
        }
        Ok(count - back)
    }
}

fn normalize(v: [f32; 3]) -> [f32; 3] {
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if len < 1e-9 {
        return [0.0, 1.0, 0.0];
    }
    [v[0] / len, v[1] / len, v[2] / len]
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

/// Convierte el contenido UTF-8 de un `.obj` en una malla local lista para el
/// pool del documento. Triangula en abanico, deduplica vértices suaves por
/// `(posición, normal)` y usa normales planas cuando una cara no declara `vn`.
///
/// Falla (nunca devuelve geometría a medias) si el archivo no tiene vértices o
/// caras, si una cara referencia índices inexistentes, o si el resultado no es
/// horneable dentro del presupuesto `u16`.
pub fn parse_obj(text: &str) -> Result<ImportedMesh> {
    let mut positions: Vec<[f32; 3]> = Vec::new();
    let mut normals: Vec<[f32; 3]> = Vec::new();
    // Guardamos las caras como tokens en crudo: hay que conocer el total de
    // `v`/`vn` antes de resolver ningún índice.
    let mut faces: Vec<Vec<String>> = Vec::new();

    for (lineno, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut it = line.split_whitespace();
        match it.next() {
            Some("v") => {
                let (x, y, z) = read3(&mut it)
                    .with_context(|| format!("línea {}: vértice 'v' incompleto", lineno + 1))?;
                positions.push([x, y, z]);
            }
            Some("vn") => {
                let (x, y, z) = read3(&mut it)
                    .with_context(|| format!("línea {}: normal 'vn' incompleta", lineno + 1))?;
                normals.push([x, y, z]);
            }
            Some("f") => {
                let tokens: Vec<String> = it.map(str::to_string).collect();
                if tokens.len() < 3 {
                    bail!("línea {}: cara con menos de 3 vértices", lineno + 1);
                }
                if faces.len() >= MAX_FACES {
                    bail!("línea {}: demasiadas caras (> {MAX_FACES})", lineno + 1);
                }
                faces.push(tokens);
            }
            // `vt`, `usemtl`, `mtllib`, `g`, `s`, `o`, `p`: ignorados.
            _ => {}
        }
    }

    if positions.is_empty() {
        bail!("el OBJ no declara ningún vértice 'v'");
    }
    if faces.is_empty() {
        bail!("el OBJ no declara ninguna cara 'f'");
    }

    let npos = positions.len();
    let nnorm = normals.len();
    let mut vertices: Vec<MeshVertex> = Vec::new();
    let mut indices: Vec<u16> = Vec::new();
    let mut smooth: HashMap<(u32, u32), u16> = HashMap::new();

    for (fidx, tokens) in faces.iter().enumerate() {
        // Resuelve todos losrefs de la cara primero; así un índice inválido
        // aborta antes de escribir geometría parcial.
        let mut refs: Vec<(usize, Option<usize>)> = Vec::with_capacity(tokens.len());
        for tok in tokens {
            refs.push(
                parse_face_ref(tok, npos, nnorm)
                    .with_context(|| format!("cara {} ({tok})", fidx + 1))?,
            );
        }
        // Abanico desde el primer vértice: vale para triángulos y polys.
        for i in 1..refs.len() - 1 {
            let tri = [refs[0], refs[i], refs[i + 1]];
            let tri_normals = [tri[0].1, tri[1].1, tri[2].1];
            if let (Some(n0), Some(n1), Some(n2)) = (tri_normals[0], tri_normals[1], tri_normals[2])
            {
                // Suave: cada vértice es (posición, normal) deduplicado.
                for (pos, nrm) in [(tri[0].0, n0), (tri[1].0, n1), (tri[2].0, n2)] {
                    let key = (pos as u32, nrm as u32);
                    let idx = match smooth.get(&key) {
                        Some(&v) => v,
                        None => {
                            let v = vertices.len() as u16;
                            vertices.push(MeshVertex::new(
                                positions[pos],
                                normalize(normals[nrm]),
                                WHITE,
                            ));
                            smooth.insert(key, v);
                            v
                        }
                    };
                    indices.push(idx);
                }
            } else {
                // Plana: normal por triángulo, vértices no compartidos.
                let p0 = positions[tri[0].0];
                let p1 = positions[tri[1].0];
                let p2 = positions[tri[2].0];
                let n = normalize(cross(sub(p1, p0), sub(p2, p0)));
                for p in [p0, p1, p2] {
                    let v = vertices.len() as u16;
                    vertices.push(MeshVertex::new(p, n, WHITE));
                    indices.push(v);
                }
            }
        }
    }

    ImportedMesh::new(vertices, indices).context("el OBJ resultó no horneable")
}

/// Tamaño máximo de `.obj` que se lee de disco: 32 MiB dan de sobra para el
/// techo de caras y evitan que un archivo basura tumbe el editor.
const MAX_OBJ_BYTES: u64 = 32 * 1024 * 1024;

/// Lee un `.obj` de disco y lo parsea. Error accionable (nunca pánico) si la
/// ruta no existe, no es UTF-8 o pasa de [`MAX_OBJ_BYTES`].
pub fn read_obj(path: &Path) -> Result<ImportedMesh> {
    let size = std::fs::metadata(path)
        .with_context(|| format!("no se pudo abrir {}", path.display()))?
        .len();
    if size > MAX_OBJ_BYTES {
        bail!(
            "{} hace {size} B: el límite de importación es {MAX_OBJ_BYTES} B",
            path.display()
        );
    }
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("no se pudo leer {}", path.display()))?;
    parse_obj(&text).with_context(|| format!("no se pudo parsear {}", path.display()))
}

/// Lee los tres primeros `f32` de un separador de tokens (`v w x` usa el `w` de
/// coordenada homogénea que ignoramos, `v` plano lo omite).
fn read3<'a, I: Iterator<Item = &'a str>>(it: &mut I) -> Result<(f32, f32, f32)> {
    let x: f32 = it
        .next()
        .and_then(|s| s.parse().ok())
        .context("falta componente X")?;
    let y: f32 = it
        .next()
        .and_then(|s| s.parse().ok())
        .context("falta componente Y")?;
    let z: f32 = it
        .next()
        .and_then(|s| s.parse().ok())
        .context("falta componente Z")?;
    if !(x.is_finite() && y.is_finite() && z.is_finite()) {
        bail!("coordenada no finita");
    }
    Ok((x, y, z))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CUBE_NORM: &str = "\
v -1 -1  1
v  1 -1  1
v  1  1  1
v -1  1  1
v -1 -1 -1
v  1 -1 -1
v  1  1 -1
v -1  1 -1
vn 0 0 1
vn 0 0 -1
vn 0 1 0
vn 0 -1 0
vn 1 0 0
vn -1 0 0
f 1//1 2//1 3//1 4//1
f 8//2 7//2 6//2 5//2
f 4//3 3//3 7//3 8//3
f 5//4 6//4 2//4 1//4
f 2//5 6//5 7//5 3//5
f 8//6 5//6 1//6 4//6
";

    #[test]
    fn cube_with_normals_dedups_corners() {
        let m = parse_obj(CUBE_NORM).expect("cubo válido");
        assert_eq!(m.indices.len(), 36, "6 caras × 2 triángulos × 3");
        // Cada esquina es (posición, normal) única: 4 × 6 caras.
        assert_eq!(m.vertices.len(), 24);
        assert!(m.radius > 0.0 && m.radius.is_finite());
        m.validate().expect("horneable");
    }

    #[test]
    fn quad_without_normals_is_flat_triangulated() {
        let m = parse_obj("v 0 0 0\nv 1 0 0\nv 1 1 0\nv 0 1 0\nf 1 2 3 4\n").expect("quad");
        assert_eq!(m.indices.len(), 6);
        assert_eq!(
            m.vertices.len(),
            6,
            "sin vn cada triángulo copia sus vértices"
        );
        // Plano XY → normal ±Z.
        let n = m.vertices[0].normal;
        assert!(n[0].abs() < 1e-6 && n[1].abs() < 1e-6 && (n[2].abs() - 1.0) < 1e-6);
    }

    #[test]
    fn negative_indices_resolve() {
        let m = parse_obj("v 0 0 0\nv 1 0 0\nv 1 1 0\nf -3 -2 -1\n").expect("negativos");
        assert_eq!(m.indices.len(), 3);
        assert_eq!(m.vertices.len(), 3);
    }

    #[test]
    fn five_sided_face_fans_into_triangles() {
        // pentágono plano: 3 triángulos (abanico desde v1).
        let obj = "v 0 0 0\nv 1 0 0\nv 1 1 0\nv 0 1 0\nv -1 0 0\nf 1 2 3 4 5\n";
        let m = parse_obj(obj).expect("pentágono");
        assert_eq!(m.indices.len(), 9);
    }

    #[test]
    fn comments_and_junk_lines_are_skipped() {
        let obj = "# comentario\n\nv 0 0 0\nvt 0 0\nv 1 0 0\nusemtl x\nv 1 1 0\nf 1 2 3\n";
        let m = parse_obj(obj).expect("con ruido");
        assert_eq!(m.indices.len(), 3);
    }

    #[test]
    fn empty_input_is_rejected() {
        assert!(parse_obj("").is_err());
        assert!(parse_obj("# solo comentario\n").is_err());
    }

    #[test]
    fn vertices_without_faces_is_rejected() {
        assert!(parse_obj("v 0 0 0\nv 1 0 0\n").is_err());
    }

    #[test]
    fn out_of_range_face_index_is_rejected() {
        assert!(parse_obj("v 0 0 0\nv 1 0 0\nv 1 1 0\nf 1 2 99\n").is_err());
    }

    #[test]
    fn degenerate_face_is_rejected() {
        assert!(parse_obj("v 0 0 0\nv 1 0 0\nf 1 2\n").is_err());
    }
}
