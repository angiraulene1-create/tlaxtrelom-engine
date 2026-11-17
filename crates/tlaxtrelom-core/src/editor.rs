// SPDX-License-Identifier: MIT
// Copyright (c) 2026 angiraulene1-create
//! Núcleo del editor interactivo de escenas.
//!
//! Deliberadamente **puro**: no toca `wgpu`, `winit` ni el filesystem. El
//! host (`main.rs`) traduce eventos a estas llamadas y vuelve a hornear la
//! malla cuando algo cambia. Así la lógica de selección, gizmos y undo es
//! testeable headless, igual que el `SceneDocument` que edita.
//!
//! Modelo de edición: un objeto seleccionado, tres modos de gizmo
//! ([`GizmoMode`]) y un *pincel* ([`PrimitiveKind`]) para crear. Un arrastre
//! completo (begin→stroke*→end) es **una** entrada de undo, no una por cada
//! evento de ratón.

use crate::mesh::{push_box, push_tri, MeshVertex};
use crate::scene::{PrimitiveKind, SceneDocument, SceneObject};

/// Herramienta de manipulación del objeto seleccionado.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GizmoMode {
    /// Traslación en el plano horizontal relativo a la cámara.
    Move,
    /// Guiñada (yaw) con X, cabeceo (pitch) con Y.
    Rotate,
    /// Escala uniforme; arrastrar hacia arriba crece.
    Scale,
}

/// Máximo de pasos de undo en memoria. Cada entrada es un documento plano,
/// con lo que el techo es `MAX_SCENE_OBJECTS × 52 B × 32` ≈ 6 MiB en el peor
/// caso: acotado sin tocar disco.
pub const MAX_UNDO_STEPS: usize = 32;

/// Color por defecto del pincel, por primitiva (paleta de la demo).
pub fn brush_color(kind: PrimitiveKind) -> [f32; 3] {
    match kind {
        PrimitiveKind::Cube => [0.08, 0.65, 0.85],
        PrimitiveKind::Quad => [0.10, 0.55, 0.90],
        PrimitiveKind::Disc => [0.95, 0.45, 0.12],
        PrimitiveKind::Pyramid => [0.15, 0.85, 0.40],
    }
}

// ── Gizmo visible ───────────────────────────────────────────────────────────
//
// El gizmo se **hornea en la malla de escena** (misma vía que el realce de
// selección): sin un pase ni pipeline nuevos, se ve en los siete modos
// dimensionales por construcción. A cambio, respeta la profundidad: si un
// objeto esconde el gizmo, el objeto manda, como en cualquier motor sin
// `depth_test off`.
//
// Colores sobre 1.0 a propósito: el pipeline es HDR y el gizmo debe leerse
// más brillante que la geometría editada.

/// Colores canónicos de los ejes X/Y/Z, potenciados para HDR.
fn axis_color(axis: usize) -> [f32; 3] {
    match axis {
        0 => [2.0, 0.35, 0.35],
        1 => [0.35, 2.0, 0.35],
        _ => [0.35, 0.35, 2.0],
    }
}

/// Color del cubo central: pista del modo activo.
pub fn gizmo_hub_color(mode: GizmoMode) -> [f32; 3] {
    match mode {
        GizmoMode::Move => [2.0, 1.7, 0.3],
        GizmoMode::Rotate => [0.4, 1.8, 2.0],
        GizmoMode::Scale => [1.9, 1.9, 1.9],
    }
}

/// Pirámide de `base` por lado con centro en la base y ápice en `base + dir*h`.
fn push_cone(
    vertices: &mut Vec<MeshVertex>,
    indices: &mut Vec<u16>,
    base: [f32; 3],
    dir: [f32; 3],
    size: f32,
    height: f32,
    color: [f32; 3],
) {
    // Perpendiculares al eje: mismo orden relativo que la pirámide de la demo.
    let (u, w) = match dir {
        d if d[0] != 0.0 => ([0.0, 1.0, 0.0], [0.0, 0.0, 1.0]),
        d if d[1] != 0.0 => ([1.0, 0.0, 0.0], [0.0, 0.0, 1.0]),
        _ => ([1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
    };
    let h = size * 0.5;
    let corners: [[f32; 3]; 4] =
        [[-1.0, -1.0], [1.0, -1.0], [1.0, 1.0], [-1.0, 1.0]].map(|[su, sw]| {
            [
                base[0] + (u[0] * su + w[0] * sw) * h,
                base[1] + (u[1] * su + w[1] * sw) * h,
                base[2] + (u[2] * su + w[2] * sw) * h,
            ]
        });
    let tip = [
        base[0] + dir[0] * height,
        base[1] + dir[1] * height,
        base[2] + dir[2] * height,
    ];
    for k in 0..4 {
        push_tri(
            vertices,
            indices,
            tip,
            corners[(k + 1) % 4],
            corners[k],
            color,
        );
    }
}

/// Geometría del gizmo del objeto `o` en espacio de mundo, con índices desde
/// cero. Barras simétricas por eje (visibles desde cualquier ángulo, sin quads
/// a filo), cubo central según modo, y puntas: conos (mover), anillo de
/// cubos en XZ (rotar) o cubos en los extremos (escalar).
pub fn gizmo_geometry(o: &SceneObject, mode: GizmoMode) -> (Vec<MeshVertex>, Vec<u16>) {
    let (_, radius) = o.bound();
    let len = (radius * 1.8).clamp(0.45, 6.0);
    let th = (len * 0.055).max(0.02);
    let c = o.position;
    let mut v = Vec::new();
    let mut i = Vec::new();

    let hub = (len * 0.14).max(th * 2.2);
    push_box(&mut v, &mut i, c, [hub; 3], gizmo_hub_color(mode));

    for axis in 0..3 {
        let mut size = [th; 3];
        size[axis] = len * 2.0;
        let mut dir = [0.0f32; 3];
        dir[axis] = 1.0;
        push_box(&mut v, &mut i, c, size, axis_color(axis));
        match mode {
            GizmoMode::Move => push_cone(
                &mut v,
                &mut i,
                [
                    c[0] + dir[0] * len,
                    c[1] + dir[1] * len,
                    c[2] + dir[2] * len,
                ],
                dir,
                th * 5.0,
                th * 8.0,
                axis_color(axis),
            ),
            GizmoMode::Scale => {
                let cap = th * 3.0;
                for s in [-1.0, 1.0] {
                    push_box(
                        &mut v,
                        &mut i,
                        [
                            c[0] + dir[0] * len * s,
                            c[1] + dir[1] * len * s,
                            c[2] + dir[2] * len * s,
                        ],
                        [cap; 3],
                        axis_color(axis),
                    );
                }
            }
            GizmoMode::Rotate => {}
        }
    }
    if mode == GizmoMode::Rotate {
        // Anillo horizontal de 10 cubos: leo el plano del yaw que edita X.
        let r = len * 0.85;
        let cap = th * 2.6;
        for k in 0..10 {
            let a = std::f32::consts::TAU * (k as f32 / 10.0);
            push_box(
                &mut v,
                &mut i,
                [c[0] + r * a.cos(), c[1], c[2] + r * a.sin()],
                [cap; 3],
                [0.4, 1.8, 2.0],
            );
        }
    }
    (v, i)
}

/// Estado completo del editor. El host lo posee y lo presta a los handlers.
#[derive(Debug)]
pub struct Editor {
    doc: SceneDocument,
    selected: Option<usize>,
    mode: GizmoMode,
    brush: PrimitiveKind,
    undo: std::collections::VecDeque<SceneDocument>,
    /// Foto del documento al empezar el arrastre actual (`Some` entre
    /// `begin_stroke` y `end_stroke`).
    stroke: Option<SceneDocument>,
    dirty: bool,
}

impl Editor {
    pub fn new(doc: SceneDocument) -> Self {
        Self {
            doc,
            selected: None,
            mode: GizmoMode::Move,
            brush: PrimitiveKind::Cube,
            undo: std::collections::VecDeque::new(),
            stroke: None,
            dirty: false,
        }
    }

    pub fn doc(&self) -> &SceneDocument {
        &self.doc
    }

    pub fn selected(&self) -> Option<usize> {
        self.selected
    }

    pub fn mode(&self) -> GizmoMode {
        self.mode
    }

    pub fn brush(&self) -> PrimitiveKind {
        self.brush
    }

    /// Geometría del gizmo de la selección actual, o `None` sin selección.
    pub fn gizmo(&self) -> Option<(Vec<MeshVertex>, Vec<u16>)> {
        let i = self.selected?;
        let o = self.doc.objects.get(i)?;
        Some(gizmo_geometry(o, self.mode))
    }

    /// La malla que ve el host: documento horneado con realce **más** el
    /// gizmo anclado al seleccionado. Si el presupuesto `u16` no admite el
    /// gizmo, se hornea la escena sola: mejor sin puntero que escena truncada.
    pub fn bake_preview(&self) -> anyhow::Result<(Vec<MeshVertex>, Vec<u16>)> {
        let (mut vertices, mut indices) = self.doc.bake(self.selected)?;
        if let Some((gv, gi)) = self.gizmo() {
            let base = vertices.len();
            if base + gv.len() <= usize::from(u16::MAX) {
                vertices.extend(gv);
                indices.extend(gi.iter().map(|&k| (base + k as usize) as u16));
            }
        }
        Ok((vertices, indices))
    }

    /// La edición exige volver a hornear la malla. El host la limpia tras
    /// reenviar los vértices a GPU.
    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    pub fn select(&mut self, index: Option<usize>) {
        let valid = index.filter(|i| *i < self.doc.objects.len());
        if valid != self.selected {
            self.selected = valid;
            self.dirty = true;
        }
    }

    /// Recorre la selección con Tab: 0, 1, … , n−1, ninguna.
    pub fn select_next(&mut self) {
        let n = self.doc.objects.len();
        if n == 0 {
            self.select(None);
            return;
        }
        let next = match self.selected {
            Some(i) if i + 1 < n => Some(i + 1),
            Some(_) => None,
            None => Some(0),
        };
        self.select(next);
    }

    pub fn set_mode(&mut self, mode: GizmoMode) {
        if mode != self.mode {
            self.mode = mode;
            // El gizmo dibujado cambia con la herramienta: hay que rehornear.
            self.dirty = true;
        }
    }

    /// Rueda del pincel con el botón de ciclo.
    pub fn cycle_brush(&mut self) {
        self.brush = self.brush.next();
    }

    /// Añade el pincel actual en `at` y lo selecciona. Devuelve el índice.
    pub fn add_brush(&mut self, at: [f32; 3]) -> usize {
        self.push_undo();
        let idx = self.doc.objects.len();
        self.doc.objects.push(SceneObject {
            kind: self.brush,
            position: at,
            rotation: [0.0; 3],
            scale: [1.0; 3],
            color: brush_color(self.brush),
        });
        self.selected = Some(idx);
        self.dirty = true;
        idx
    }

    pub fn delete_selected(&mut self) -> bool {
        let Some(i) = self.selected else {
            return false;
        };
        self.push_undo();
        self.doc.objects.remove(i);
        self.selected = None;
        self.dirty = true;
        true
    }

    pub fn undo(&mut self) -> bool {
        let Some(prev) = self.undo.pop_back() else {
            return false;
        };
        self.doc = prev;
        self.stroke = None;
        if let Some(i) = self.selected {
            if i >= self.doc.objects.len() {
                self.selected = None;
            }
        }
        self.dirty = true;
        true
    }

    pub fn undo_depth(&self) -> usize {
        self.undo.len()
    }

    // ── Arrastre (gizmo) ──────────────────────────────────────────────────────

    /// Captura la foto previa al arrastre. Idempotente dentro del mismo.
    pub fn begin_stroke(&mut self) {
        if self.stroke.is_none() && self.selected.is_some() {
            self.stroke = Some(self.doc.clone());
        }
    }

    /// Aplica el delta de ratón (píxeles) al objeto seleccionado según el
    /// modo activo. `yaw` es el yaw de la cámara, para que el gizmo sea
    /// relativo a la vista. Los cambios que romperían las invariantes del
    /// documento se revierten: el editor nunca deja el documento inválido.
    pub fn stroke(&mut self, dx: f32, dy: f32, yaw: f32) {
        let Some(i) = self.selected else {
            return;
        };
        if self.stroke.is_none() {
            self.begin_stroke();
        }
        let before = self.doc.clone();
        {
            let o = &mut self.doc.objects[i];
            match self.mode {
                GizmoMode::Move => {
                    // Gizmo relativo a la vista: dx mueve a lo largo del
                    // vector derecha; arrastrar hacia arriba (dy<0) aleja
                    // el objeto a lo largo del forward de la cámara.
                    // Mismo marco de vectores que el movimiento del jugador.
                    let (s, c) = yaw.sin_cos();
                    const STEP: f32 = 0.02;
                    o.position[0] += dx * STEP * c - dy * STEP * s;
                    o.position[2] += -dx * STEP * s - dy * STEP * c;
                }
                GizmoMode::Rotate => {
                    o.rotation[1] += dx * 0.01;
                    o.rotation[0] += dy * 0.005;
                }
                GizmoMode::Scale => {
                    let f = (1.0 - dy * 0.005).clamp(0.9, 1.1);
                    let m = o.scale_max();
                    let target = (m * f).clamp(0.001, 1000.0);
                    if m > 0.0 {
                        let k = target / m;
                        for s in o.scale.iter_mut() {
                            *s *= k;
                        }
                    }
                }
            }
        }
        if self.doc.objects[i].validate().is_ok() {
            self.dirty = true;
        } else {
            self.doc = before;
        }
    }

    /// Cierra el arrastre: la foto previa entra al historial como **una**
    /// entrada, no una por evento.
    pub fn end_stroke(&mut self) {
        if let Some(prev) = self.stroke.take() {
            if prev != self.doc {
                self.push_snapshot(prev);
            }
        }
    }

    fn push_undo(&mut self) {
        self.push_snapshot(self.doc.clone());
    }

    fn push_snapshot(&mut self, snap: SceneDocument) {
        if self.undo.len() == MAX_UNDO_STEPS {
            self.undo.pop_front();
        }
        self.undo.push_back(snap);
    }

    // ── Selección por rayo ────────────────────────────────────────────────────

    /// Rayo contra bounding spheres de los objetos: el más cercano con
    /// intersección positiva. O(objetos), sin asignaciones.
    pub fn pick(&self, origin: [f32; 3], dir: [f32; 3]) -> Option<usize> {
        let dlen = (dir[0] * dir[0] + dir[1] * dir[1] + dir[2] * dir[2]).sqrt();
        if !(dlen.is_finite() && dlen > 1e-6) {
            return None;
        }
        let d = [dir[0] / dlen, dir[1] / dlen, dir[2] / dlen];
        let mut best: Option<(usize, f32)> = None;
        for (i, o) in self.doc.objects.iter().enumerate() {
            let (c, r) = o.bound();
            let f = [c[0] - origin[0], c[1] - origin[1], c[2] - origin[2]];
            let tca = f[0] * d[0] + f[1] * d[1] + f[2] * d[2];
            let d2 = f[0] * f[0] + f[1] * f[1] + f[2] * f[2] - tca * tca;
            let r2 = r * r;
            if d2 > r2 {
                continue;
            }
            let thc = (r2 - d2).sqrt();
            // Entrada cerca de la cámara; si el origen está dentro de la
            // esfera, la intersección útil es la salida.
            let t = if tca - thc >= 0.0 {
                tca - thc
            } else {
                tca + thc
            };
            if tca + thc < 0.0 {
                continue; // esfera entera detrás de la cámara
            }
            if best.is_none_or(|(_, bt)| t < bt) {
                best = Some((i, t));
            }
        }
        best.map(|(i, _)| i)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::SceneObject;

    fn box_at(position: [f32; 3]) -> SceneObject {
        SceneObject {
            kind: PrimitiveKind::Cube,
            position,
            rotation: [0.0; 3],
            scale: [1.0; 3],
            color: [0.5; 3],
        }
    }

    fn editor(objects: usize) -> Editor {
        let doc = SceneDocument {
            objects: (0..objects)
                .map(|i| box_at([0.0, 0.5, 5.0 + i as f32 * 5.0]))
                .collect(),
        };
        Editor::new(doc)
    }

    #[test]
    fn one_drag_is_one_undo_entry() {
        let mut e = editor(2);
        e.select(Some(0));
        let before = e.doc().digest();
        e.begin_stroke();
        for _ in 0..30 {
            e.stroke(4.0, 1.0, 0.0);
        }
        e.end_stroke();
        assert_ne!(e.doc().digest(), before);
        assert_eq!(e.undo_depth(), 1);
        assert!(e.undo());
        assert_eq!(e.doc().digest(), before, "el arrastre deshace de una vez");
    }

    #[test]
    fn move_gizmo_follows_the_camera_frame() {
        let mut e = editor(1);
        e.set_mode(GizmoMode::Move);
        e.select(Some(0));
        let start = e.doc().objects[0].position;
        // Con yaw 0: +X de ratón = derecha (+x mundo), arrastrar arriba
        // (dy<0) = alejar (+z mundo), coherente con la locomoción del jugador.
        e.stroke(100.0, 0.0, 0.0);
        assert!((e.doc().objects[0].position[0] - (start[0] + 2.0)).abs() < 1e-5);
        e.stroke(0.0, -100.0, 0.0);
        assert!((e.doc().objects[0].position[2] - (start[2] + 2.0)).abs() < 1e-5);

        // Con yaw 90° el marco gira: la misma dx mueve en −z.
        let mut e2 = editor(1);
        e2.select(Some(0));
        let z0 = e2.doc().objects[0].position[2];
        e2.stroke(100.0, 0.0, std::f32::consts::FRAC_PI_2);
        let z1 = e2.doc().objects[0].position[2];
        assert!(
            (z1 - (z0 - 2.0)).abs() < 1e-3,
            "dx con yaw=90° ⇒ {z1} vs {z0}"
        );
    }

    #[test]
    fn rotate_and_scale_gizmos() {
        let mut e = editor(1);
        e.select(Some(0));
        e.set_mode(GizmoMode::Rotate);
        e.stroke(100.0, 0.0, 0.0);
        assert!((e.doc().objects[0].rotation[1] - 1.0).abs() < 1e-5);

        e.set_mode(GizmoMode::Scale);
        let s0 = e.doc().objects[0].scale_max();
        e.stroke(0.0, -100.0, 0.0); // hacia arriba: crece
        let s1 = e.doc().objects[0].scale_max();
        assert!(s1 > s0);

        // El techo de escala se respeta aunque el usuario siga agrandando.
        for _ in 0..200 {
            e.stroke(0.0, -100.0, 0.0);
        }
        assert!(e.doc().objects[0].scale_max() <= 1000.0);
        e.doc().validate().expect("documento válido tras el clamp");
    }

    #[test]
    fn a_stroke_that_would_break_invariants_is_reverted() {
        let mut e = Editor::new(SceneDocument {
            objects: vec![box_at([99_999.0, 0.0, 0.0])],
        });
        e.select(Some(0));
        let before = e.doc().digest();
        e.begin_stroke();
        e.stroke(1e6, 0.0, 0.0); // empujaría |x| > 1e5
        e.end_stroke();
        assert_eq!(e.doc().digest(), before);
        assert_eq!(
            e.undo_depth(),
            0,
            "un stroke revertido no ensucia el historial"
        );
    }

    #[test]
    fn pick_returns_the_nearest_object_on_the_ray() {
        let e = editor(3); // cubos en z = 5, 10, 15
        assert_eq!(e.pick([0.0, 0.5, 0.0], [0.0, 0.0, 1.0]), Some(0));
        // Desde el origen, un rayo hacia atrás no debe seleccionar nada.
        assert_eq!(e.pick([0.0, 0.5, 0.0], [0.0, 0.0, -1.0]), None);
        // Fuera del cono: la esfera de z=10 no toca un rayo muy lateral.
        assert_eq!(e.pick([0.0, 0.5, 0.0], [10.0, 0.0, 1.0]), None);
        // Un origen dentro de una esfera aún la selecciona (t = salida).
        let e2 = editor(1);
        assert_eq!(e2.pick([0.0, 0.5, 5.0], [0.0, 0.0, 1.0]), Some(0));
    }

    #[test]
    fn add_delete_and_tab_cycle_selection() {
        let mut e = editor(2);
        let idx = e.add_brush([1.0, 0.0, 2.0]);
        assert_eq!(idx, 2);
        assert_eq!(e.selected(), Some(2));

        e.select(None);
        e.select_next();
        assert_eq!(e.selected(), Some(0));
        e.select_next();
        e.select_next();
        assert_eq!(e.selected(), Some(2));
        e.select_next();
        assert_eq!(e.selected(), None, "Tab recorre y vuelve a sin-selección");

        e.select(None);
        assert!(!e.delete_selected(), "sin selección no hay nada que borrar");
        e.select(Some(0));
        assert!(e.delete_selected());
        assert_eq!(e.doc().objects.len(), 2);
        assert!(e.undo());
        assert_eq!(e.doc().objects.len(), 3);
    }

    #[test]
    fn undo_history_is_bounded() {
        let mut e = editor(0);
        for i in 0..(MAX_UNDO_STEPS + 8) {
            e.add_brush([i as f32 * 0.1, 0.0, 2.0]);
        }
        assert_eq!(e.undo_depth(), MAX_UNDO_STEPS);
        // Deshacer todos los pasos accesibles deja una escena coherente.
        while e.undo() {}
        assert_eq!(e.doc().objects.len(), 8, "40 altas − 32 pasos de historial");
        assert!(e.doc().validate().is_ok());
    }

    // ── Gizmo visible ─────────────────────────────────────────────────────────

    fn selected_editor(mode: GizmoMode) -> Editor {
        let mut e = editor(1); // cubo en [0, 0.5, 5], escala 1
        e.select(Some(0));
        e.set_mode(mode);
        e.take_dirty();
        e
    }

    #[test]
    fn bake_preview_appends_gizmo_only_with_selection() {
        let e = editor(2);
        let plain = e.doc().bake(None).unwrap();
        assert_eq!(
            e.bake_preview().unwrap().0.len(),
            plain.0.len(),
            "sin selección no hay nada que añadir"
        );
        let mut e = editor(2);
        e.select(Some(1));
        let with = e.bake_preview().unwrap();
        assert!(with.0.len() > plain.0.len(), "el gizmo entra en la malla");
        let n = with.0.len() as u16;
        assert!(
            with.1.iter().all(|k| *k < n),
            "los índices del gizmo no se salen de la malla"
        );
    }

    #[test]
    fn gizmo_bars_reach_past_the_selection_from_its_center() {
        let e = selected_editor(GizmoMode::Move);
        let c = e.doc().objects[0].position;
        let (v, _) = e.gizmo().unwrap();
        for (axis, cc) in c.iter().enumerate() {
            let far = v
                .iter()
                .map(|p| (p.position[axis] - cc).abs())
                .fold(0.0f32, f32::max);
            assert!(
                far > 1.4,
                "eje {axis}: la barra debe sobresalir (far={far})"
            );
            assert!(far < 2.6, "eje {axis}: el gizmo no puede volar (far={far})");
        }
    }

    #[test]
    fn gizmo_mode_changes_geometry_and_hub() {
        let o = box_at([0.0, 0.5, 5.0]);
        let (mv, _) = gizmo_geometry(&o, GizmoMode::Move);
        let (rv, _) = gizmo_geometry(&o, GizmoMode::Rotate);
        let (sv, _) = gizmo_geometry(&o, GizmoMode::Scale);
        assert_ne!(mv.len(), rv.len());
        assert_ne!(rv.len(), sv.len());
        assert_eq!(mv[0].color, gizmo_hub_color(GizmoMode::Move));
        assert_eq!(rv[0].color, gizmo_hub_color(GizmoMode::Rotate));
        assert_eq!(sv[0].color, gizmo_hub_color(GizmoMode::Scale));
    }

    #[test]
    fn gizmo_mode_switch_asks_for_a_rebake() {
        let mut e = editor(1);
        e.select(Some(0));
        assert!(e.take_dirty(), "seleccionar ya ensucia");
        e.set_mode(GizmoMode::Rotate);
        assert!(e.take_dirty(), "cambiar de gizmo debe reenviarse a GPU");
        e.set_mode(GizmoMode::Rotate);
        assert!(!e.take_dirty(), "el mismo modo no ensucia nada");
    }

    #[test]
    fn gizmo_is_skipped_when_the_scene_sits_at_the_vertex_budget() {
        // 2 730 cubos = 65 520 vértices: caben justos, y los ~130 del gizmo
        // ya no — la escena debe hornearse sola, nunca truncada.
        let doc = SceneDocument {
            objects: (0..2730).map(|_| box_at([0.0, 0.5, 5.0])).collect(),
        };
        let mut e = Editor::new(doc);
        e.select(Some(0));
        let (v, i) = e.bake_preview().unwrap();
        assert_eq!(v.len(), 2730 * 24);
        let maxidx = *i.iter().max().unwrap() as usize;
        assert!(maxidx < v.len());
    }
}
