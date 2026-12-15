// SPDX-License-Identifier: MIT
// Copyright (c) 2026 angiraulene1-create
//! Núcleo del editor interactivo de escenas.
//!
//! Deliberadamente **puro**: no toca `wgpu`, `winit` ni el filesystem. El
//! host (`main.rs`) traduce eventos a estas llamadas y vuelve a hornear la
//! malla cuando algo cambia. Así la lógica de selección, gizmos y undo es
//! testeable headless, igual que el `SceneDocument` que edita.
//!
//! Modelo de edición: un **grupo** de objetos seleccionados (gizmo único en su
//! centroide, arrastre grupal), tres modos de gizmo ([`GizmoMode`]) y un
//! *pincel* ([`PrimitiveKind`]) para crear. Un arrastre completo
//! (begin→stroke*→end) es **una** entrada de undo, no una por cada evento de
//! ratón, y [`Editor::redo`] rehace exactamente esa unidad.

use crate::mesh::{push_box, push_tri, MeshVertex};
use crate::scene::{
    ImportedMesh, MeshPool, PrimitiveKind, SceneDocument, SceneObject, MAX_SCENE_LIGHTS,
    MAX_SCENE_OBJECTS,
};
use std::path::{Path, PathBuf};

/// Nombre con el que el editor guarda si se lanzó sin `--scene`.
pub const DEFAULT_SCENE_NAME: &str = "escena.tlxscene";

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
        PrimitiveKind::Sphere => [0.85, 0.30, 0.55],
        PrimitiveKind::Cylinder => [0.40, 0.70, 0.85],
        PrimitiveKind::Cone => [0.95, 0.75, 0.20],
        PrimitiveKind::Mesh => [0.70, 0.70, 0.75],
        // Radiancia tibia: suficiente para iluminar a 6 m sin quemar la escena.
        PrimitiveKind::Light => [1.30, 1.18, 0.98],
    }
}

/// Alcance por defecto de una luz nueva, en metros. Vive en `scale` del objeto,
/// así que el gizmo de escala y el campo numérico la ajustan como cualquier otra
/// primitiva.
pub const DEFAULT_LIGHT_RANGE: f32 = 6.0;

/// Campo de transformación que se está escribiendo a mano. La entrada numérica
/// es absoluta: el valor tecleado reemplaza al componente, aplicado a **toda**
/// la selección.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NumField {
    PosX,
    PosY,
    PosZ,
    /// Escala uniforme: escribe los tres ejes a la vez.
    Scale,
    RotYaw,
    RotPitch,
    Metallic,
    Roughness,
    Emissive,
    Ao,
}

impl NumField {
    /// Siguiente campo al girar con `t`; la secuencia es cíclica.
    pub const fn next(self) -> Self {
        match self {
            NumField::PosX => NumField::PosY,
            NumField::PosY => NumField::PosZ,
            NumField::PosZ => NumField::Scale,
            NumField::Scale => NumField::RotYaw,
            NumField::RotYaw => NumField::RotPitch,
            NumField::RotPitch => NumField::Metallic,
            NumField::Metallic => NumField::Roughness,
            NumField::Roughness => NumField::Emissive,
            NumField::Emissive => NumField::Ao,
            NumField::Ao => NumField::PosX,
        }
    }

    /// Etiqueta corta (para el título de la ventana) del valor que se escribe.
    pub const fn label(self) -> &'static str {
        match self {
            NumField::PosX => "pos X",
            NumField::PosY => "pos Y",
            NumField::PosZ => "pos Z",
            NumField::Scale => "escala",
            NumField::RotYaw => "guiñada",
            NumField::RotPitch => "cabeceo",
            NumField::Metallic => "metallic",
            NumField::Roughness => "roughness",
            NumField::Emissive => "emissive",
            NumField::Ao => "ao",
        }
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
/// cero. Equivale a [`gizmo_at`] en su centro y radio.
pub fn gizmo_geometry(o: &SceneObject, mode: GizmoMode) -> (Vec<MeshVertex>, Vec<u16>) {
    let (_, radius) = o.bound(&MeshPool::default());
    gizmo_at(o.position, radius, mode)
}

/// Gizmo anclado en `center` con alcance según `radius`. Barras simétricas por
/// eje (visibles desde cualquier ángulo, sin quads a filo), cubo central según
/// modo, y puntas: conos (mover), anillo de cubos en XZ (rotar) o cubos en los
/// extremos (escalar).
pub fn gizmo_at(center: [f32; 3], radius: f32, mode: GizmoMode) -> (Vec<MeshVertex>, Vec<u16>) {
    let len = (radius * 1.8).clamp(0.45, 6.0);
    let th = (len * 0.055).max(0.02);
    let c = center;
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
    /// Selección ordenada y sin duplicados; vacía = nada seleccionado.
    selected: Vec<usize>,
    mode: GizmoMode,
    brush: PrimitiveKind,
    undo: std::collections::VecDeque<SceneDocument>,
    /// Inverso de `undo`: pila plana que **cualquier** edición nueva vacía
    /// (tras un fork no hay redo honesto).
    redo: Vec<SceneDocument>,
    /// Foto del documento al empezar el arrastre actual (`Some` entre
    /// `begin_stroke` y `end_stroke`).
    stroke: Option<SceneDocument>,
    /// Última copia de la selección: `c` la llena, `v` la clona con un sesgo.
    clipboard: Vec<SceneObject>,
    /// Sesión de entrada numérica abierta (campo + dígitos tecleados).
    numeric: Option<(NumField, String)>,
    /// Ruta destino de `o`: la fija el host desde `--scene` o la cambia «guardar
    /// como» (`m`). `None` = nunca se ha guardado ni se indicó destino.
    save_path: Option<PathBuf>,
    /// Sesión de escritura de ruta abierta (buffer con el nombre tecleado).
    path_edit: Option<String>,
    /// Si la sesión abierta la abrió `I` (fuente a importar) y no `M` (destino
    /// de guardado). Cambia lo que hace Enter en el host.
    path_import: bool,
    dirty: bool,
}

impl Editor {
    pub fn new(doc: SceneDocument) -> Self {
        Self {
            doc,
            selected: Vec::new(),
            mode: GizmoMode::Move,
            brush: PrimitiveKind::Cube,
            undo: std::collections::VecDeque::new(),
            redo: Vec::new(),
            stroke: None,
            clipboard: Vec::new(),
            numeric: None,
            save_path: None,
            path_edit: None,
            path_import: false,
            dirty: false,
        }
    }

    pub fn doc(&self) -> &SceneDocument {
        &self.doc
    }

    pub fn selected(&self) -> &[usize] {
        &self.selected
    }

    pub fn mode(&self) -> GizmoMode {
        self.mode
    }

    pub fn brush(&self) -> PrimitiveKind {
        self.brush
    }

    /// Geometría del gizmo de la selección: un solo puntero en el **centroide**
    /// del grupo, con alcance por el radio mayor. `None` sin selección.
    pub fn gizmo(&self) -> Option<(Vec<MeshVertex>, Vec<u16>)> {
        if self.selected.is_empty() {
            return None;
        }
        let mut c = [0.0f32; 3];
        let mut radius = 0.0f32;
        for &i in &self.selected {
            let o = self.doc.objects.get(i)?;
            let (oc, or) = o.bound(&self.doc.meshes);
            for (c, v) in c.iter_mut().zip(oc) {
                *c += v;
            }
            radius = radius.max(or);
        }
        let n = self.selected.len() as f32;
        for c in c.iter_mut() {
            *c /= n;
        }
        Some(gizmo_at(c, radius, self.mode))
    }

    /// La malla que ve el host: documento horneado con realce **más** el
    /// gizmo anclado a la selección. Si el presupuesto `u16` no admite el
    /// gizmo, se hornea la escena sola: mejor sin puntero que escena truncada.
    ///
    /// El tercer valor es cuántos índices iniciales son geometría del
    /// documento: el gizmo se añade detrás, y el host lo usa para dejarlo fuera
    /// del pase de sombras (la UI de selección no proyecta).
    pub fn bake_preview(&self) -> anyhow::Result<(Vec<MeshVertex>, Vec<u16>, usize)> {
        let (mut vertices, mut indices) = self.doc.bake(&self.selected)?;
        let casters = indices.len();
        if let Some((gv, gi)) = self.gizmo() {
            let base = vertices.len();
            if base + gv.len() <= usize::from(u16::MAX) {
                vertices.extend(gv);
                indices.extend(gi.iter().map(|&k| (base + k as usize) as u16));
            }
        }
        Ok((vertices, indices, casters))
    }

    /// La edición exige volver a hornear la malla. El host la limpia tras
    /// reenviar los vértices a GPU.
    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    pub fn select(&mut self, index: Option<usize>) {
        let next: Vec<usize> = index
            .filter(|i| *i < self.doc.objects.len())
            .map(|i| vec![i])
            .unwrap_or_default();
        if next != self.selected {
            self.selected = next;
            self.dirty = true;
        }
    }

    /// Alta o baja un índice del conjunto (el Shift+click del host).
    pub fn toggle_selected(&mut self, index: usize) {
        if index >= self.doc.objects.len() {
            return;
        }
        match self.selected.binary_search(&index) {
            Ok(p) => {
                self.selected.remove(p);
            }
            Err(p) => self.selected.insert(p, index),
        }
        self.dirty = true;
    }

    pub fn select_all(&mut self) {
        let all: Vec<usize> = (0..self.doc.objects.len()).collect();
        if all != self.selected {
            self.selected = all;
            self.dirty = true;
        }
    }

    /// Pulso del botón de selección del host. Con `additive` (Shift) alterna la
    /// pertenencia y **no** inicia arrastre; sin él, acertar a un objeto ya
    /// seleccionado mantiene el grupo para moverlo entero, otro objeto
    /// reemplaza la selección, y fallar limpia. Devuelve si debe esperarse un
    /// `end_stroke` al soltar.
    pub fn press_select(&mut self, hit: Option<usize>, additive: bool) -> bool {
        match hit {
            Some(i) if additive => {
                self.toggle_selected(i);
                false
            }
            Some(i) => {
                if !self.selected.contains(&i) {
                    self.select(Some(i));
                }
                !self.selected.is_empty()
            }
            None => {
                self.select(None);
                false
            }
        }
    }

    /// Recorre la selección con Tab: 0, 1, … , n−1, ninguna. Con grupo de más
    /// de un miembro, Tab vuelve a una selección unitaria desde el principio.
    pub fn select_next(&mut self) {
        let n = self.doc.objects.len();
        if n == 0 {
            self.select(None);
            return;
        }
        let next = match self.selected.as_slice() {
            [i] if *i + 1 < n => Some(i + 1),
            [] => Some(0),
            _ => None,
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

    /// Añade el pincel actual en `at` y selecciona solo ese objeto (el recién
    /// creado es lo que querrás mover a continuación). Devuelve el índice.
    pub fn add_brush(&mut self, at: [f32; 3]) -> usize {
        self.push_undo();
        let idx = self.doc.objects.len();
        self.doc.objects.push(SceneObject {
            kind: self.brush,
            position: at,
            rotation: [0.0; 3],
            scale: [1.0; 3],
            color: brush_color(self.brush),
            mesh_index: 0,
            material: crate::scene::DEFAULT_OBJECT_MATERIAL,
        });
        self.selected = vec![idx];
        self.dirty = true;
        idx
    }

    /// Importa una malla (OBJ ya parseado) como objeto `Mesh` en `at`. Es la
    /// unidad editable/persistente de la geometría externa: la malla entra al
    /// pool del documento (deduplicada) y el objeto la referencia.
    ///
    /// Falla **antes** de tocar el historial si el documento resultante no
    /// valida o si hornearla rompería el presupuesto `u16` de vértices: nunca
    /// queda una importación a medias ni un undo fantasma.
    pub fn add_mesh(&mut self, mesh: ImportedMesh, at: [f32; 3]) -> anyhow::Result<usize> {
        if self.doc.objects.len() >= MAX_SCENE_OBJECTS {
            anyhow::bail!("límite de {MAX_SCENE_OBJECTS} objetos: borra algo antes de importar");
        }
        let mut cand = self.doc.clone();
        let mesh_index = cand.meshes.intern(mesh);
        cand.objects.push(SceneObject {
            kind: PrimitiveKind::Mesh,
            position: at,
            rotation: [0.0; 3],
            scale: [1.0; 3],
            color: brush_color(PrimitiveKind::Mesh),
            mesh_index,
            material: crate::scene::DEFAULT_OBJECT_MATERIAL,
        });
        cand.validate()?;
        // Comprueba el presupuesto global horneando el candidato: si no cabe,
        // `bake` devuelve error accionable y el documento real no se enturbia.
        cand.bake(&[])?;
        self.push_undo();
        self.doc = cand;
        let idx = self.doc.objects.len() - 1;
        self.selected = vec![idx];
        self.dirty = true;
        Ok(idx)
    }

    /// Añade una luz puntual en `at` con el alcance y la radiancia por defecto.
    ///
    /// Como [`Editor::add_mesh`], valida y hornea un documento **candidato**
    /// antes de tocar el historial: si la escena ya tiene
    /// [`MAX_SCENE_LIGHTS`] luces o el marcador no cabe en el presupuesto
    /// `u16`, devuelve error sin dejar una edición a medias.
    pub fn add_light(&mut self, at: [f32; 3]) -> anyhow::Result<usize> {
        let lights = self
            .doc
            .objects
            .iter()
            .filter(|o| o.kind == PrimitiveKind::Light)
            .count();
        if lights >= MAX_SCENE_LIGHTS {
            anyhow::bail!(
                "límite de {MAX_SCENE_LIGHTS} luces: borra una con «x» antes de añadir otra"
            );
        }
        let mut cand = self.doc.clone();
        cand.objects.push(SceneObject {
            kind: PrimitiveKind::Light,
            position: at,
            rotation: [0.0; 3],
            scale: [DEFAULT_LIGHT_RANGE; 3],
            color: brush_color(PrimitiveKind::Light),
            mesh_index: 0,
            material: crate::scene::DEFAULT_OBJECT_MATERIAL,
        });
        cand.validate()?;
        cand.bake(&[])?;
        self.push_undo();
        self.doc = cand;
        let idx = self.doc.objects.len() - 1;
        self.selected = vec![idx];
        self.dirty = true;
        Ok(idx)
    }

    /// Borra toda la selección de una: **una** entrada de undo recupera el
    /// grupo completo.
    pub fn delete_selected(&mut self) -> bool {
        if self.selected.is_empty() {
            return false;
        }
        self.push_undo();
        for &i in self.selected.iter().rev() {
            self.doc.objects.remove(i);
        }
        self.selected.clear();
        self.dirty = true;
        true
    }

    pub fn undo(&mut self) -> bool {
        let Some(prev) = self.undo.pop_back() else {
            return false;
        };
        self.redo.push(std::mem::replace(&mut self.doc, prev));
        self.after_history_jump();
        true
    }

    /// Inverso de [`Editor::undo`]; la pila se vacía con cualquier edición
    /// nueva, así que el redo solo existe sobre el historial lineal vigente.
    pub fn redo(&mut self) -> bool {
        let Some(next) = self.redo.pop() else {
            return false;
        };
        self.undo.push_back(std::mem::replace(&mut self.doc, next));
        self.after_history_jump();
        true
    }

    fn after_history_jump(&mut self) {
        self.stroke = None;
        self.selected.retain(|&i| i < self.doc.objects.len());
        self.dirty = true;
    }

    pub fn undo_depth(&self) -> usize {
        self.undo.len()
    }

    pub fn redo_depth(&self) -> usize {
        self.redo.len()
    }

    // ── Copiar / pegar ────────────────────────────────────────────────────────

    /// Guarda una copia de la selección. Devuelve cuántos objetos entraron al
    /// portapapeles (0 si no había nada seleccionado).
    pub fn copy_selection(&mut self) -> usize {
        self.clipboard = self.selected.iter().map(|&i| self.doc.objects[i]).collect();
        self.clipboard.len()
    }

    /// Clona el portapapeles medio metro en +X (para que el pegado se distinga
    /// del original) y selecciona solo los nuevos. Respeta el tope
    /// [`MAX_SCENE_OBJECTS`]: si algo no cabe, pega lo que quepa y nada más.
    pub fn paste(&mut self) -> usize {
        if self.clipboard.is_empty() {
            return 0;
        }
        self.push_undo();
        let headroom = MAX_SCENE_OBJECTS.saturating_sub(self.doc.objects.len());
        let mut nuevos = Vec::new();
        for obj in self.clipboard.iter().take(headroom) {
            let mut obj = *obj;
            obj.position[0] += 0.5;
            nuevos.push(self.doc.objects.len());
            self.doc.objects.push(obj);
        }
        let added = nuevos.len();
        if added > 0 {
            self.selected = nuevos;
            self.dirty = true;
        } else {
            // Nada entró: deshace la foto de undo que acabamos de empujar.
            self.undo.pop_back();
        }
        added
    }

    // ── Entrada numérica de transformaciones ──────────────────────────────────

    /// Estado de la sesión numérica abierta (`t` la avanza, `Enter` la aplica).
    pub fn numeric_field(&self) -> Option<NumField> {
        self.numeric.as_ref().map(|(f, _)| *f)
    }

    /// Texto parcial tecleado hasta ahora.
    pub fn numeric_buffer(&self) -> Option<&str> {
        self.numeric.as_ref().map(|(_, b)| b.as_str())
    }

    /// Abre (o avanza) la sesión numérica sobre la selección. Requiere al menos
    /// un objeto seleccionado; devuelve el campo activo o `None` si no hay nada
    /// que editar.
    pub fn begin_numeric(&mut self) -> Option<NumField> {
        if self.selected.is_empty() {
            self.numeric = None;
            return None;
        }
        let next = match self.numeric {
            None => NumField::PosX,
            Some((f, _)) => f.next(),
        };
        self.numeric = Some((next, String::new()));
        Some(next)
    }

    /// Acepta un carácter tecleado durante la sesión: dígitos, un signo inicial
    /// y un punto decimal. Ignora el resto. Devuelve `true` si modificó el
    /// búfer, para que el host refresque el título.
    pub fn numeric_input(&mut self, ch: char) -> bool {
        let Some((_, buf)) = &mut self.numeric else {
            return false;
        };
        let ok = match ch {
            '0'..='9' => true,
            '.' => !buf.contains('.') && !buf.is_empty(),
            '-' => buf.is_empty(),
            _ => false,
        };
        if ok && buf.len() < 16 {
            buf.push(ch);
        }
        ok
    }

    /// Borra el último dígito tecleado (Retroceso).
    pub fn numeric_backspace(&mut self) -> bool {
        let Some((_, buf)) = &mut self.numeric else {
            return false;
        };
        buf.pop().is_some()
    }

    /// Cancela la sesión sin tocar el documento.
    pub fn numeric_cancel(&mut self) {
        self.numeric = None;
    }

    /// Aplica el valor tecleado a **toda** la selección. Búfer vacío o inválido
    /// = sin cambio **y sesión abierta** (el usuario corrige en vez de empezar
    /// de cero). Un valor válido cierra la sesión; uno fuera de rango revierte
    /// el campo en todos los miembros: nunca deja la escena a medias.
    pub fn numeric_commit(&mut self) -> bool {
        let Some((field, buf)) = self.numeric.as_ref() else {
            return false;
        };
        let field = *field;
        if buf.is_empty() || self.selected.is_empty() {
            return false;
        }
        let Ok(v) = buf.parse::<f32>() else {
            return false;
        };
        let before = self.doc.clone();
        for &i in &self.selected {
            let o = &mut self.doc.objects[i];
            match field {
                NumField::PosX => o.position[0] = v,
                NumField::PosY => o.position[1] = v,
                NumField::PosZ => o.position[2] = v,
                NumField::Scale => o.scale = [v; 3],
                NumField::RotYaw => o.rotation[1] = v,
                NumField::RotPitch => o.rotation[0] = v,
                NumField::Metallic => o.material[0] = v,
                NumField::Roughness => o.material[1] = v,
                NumField::Emissive => o.material[2] = v,
                NumField::Ao => o.material[3] = v,
            }
        }
        if self
            .selected
            .iter()
            .all(|&i| self.doc.objects[i].validate().is_ok())
        {
            self.numeric = None;
            self.push_snapshot(before);
            self.dirty = true;
            true
        } else {
            self.doc = before;
            false
        }
    }

    // ── Ruta de guardado y «guardar como» ─────────────────────────────────────

    /// Fija el destino de `o`. El host lo inicializa con `--scene` (o el nombre
    /// por defecto) al arrancar.
    pub fn set_save_path(&mut self, path: PathBuf) {
        self.save_path = Some(path);
    }

    /// Ruta a la que `o` guarda ahora mismo. `None` si nunca se indicó destino.
    pub fn save_path(&self) -> Option<&Path> {
        self.save_path.as_deref()
    }

    /// Nombre efectivo de guardado: la ruta fijada o el defecto. El host lo usa
    /// para el `save` real (el editor no toca el disco).
    pub fn effective_save_path(&self) -> PathBuf {
        self.save_path
            .clone()
            .unwrap_or_else(|| PathBuf::from(DEFAULT_SCENE_NAME))
    }

    /// Abre la escritura de ruta (`m`), prefilled con el destino actual para que
    /// «guardar como» sea una edición del nombre vigente. Cancela cualquier
    /// sesión numérica abierta: los dos modales no conviven.
    pub fn begin_path_edit(&mut self) {
        self.numeric = None;
        self.path_import = false;
        self.path_edit = Some(self.effective_save_path().display().to_string());
    }

    /// Abre la escritura de ruta para **importar**: búfer vacío (una fuente, no
    /// un destino) y cancela cualquier sesión numérica.
    pub fn begin_import_edit(&mut self) {
        self.numeric = None;
        self.path_import = true;
        self.path_edit = Some(String::new());
    }

    /// Para qué es la ruta que se está tecleando: `m` (destino) o `I` (fuente).
    pub fn path_is_import(&self) -> bool {
        self.path_active() && self.path_import
    }

    /// Lee y cierra el texto de ruta tecleado **sin** tocar el destino de
    /// guardado: para importar la ruta es una fuente. Vacío = sesión abierta.
    pub fn path_take(&mut self) -> Option<String> {
        let trimmed = self.path_edit.as_deref().map(str::trim).unwrap_or("");
        if trimmed.is_empty() {
            return None;
        }
        let out = trimmed.to_string();
        self.path_edit = None;
        self.path_import = false;
        Some(out)
    }

    pub fn path_active(&self) -> bool {
        self.path_edit.is_some()
    }

    /// Texto de ruta tecleado hasta ahora.
    pub fn path_buffer(&self) -> Option<&str> {
        self.path_edit.as_deref()
    }

    /// Añade un carácter imprimible a la ruta (incluye espacio, `/` y `.`).
    /// Rechaza controles y recorta absurdamente largos. Devuelve si aceptó.
    pub fn path_input(&mut self, ch: char) -> bool {
        let Some(buf) = &mut self.path_edit else {
            return false;
        };
        if ch.is_control() || buf.len() >= 512 {
            return false;
        }
        buf.push(ch);
        true
    }

    /// Quita el último carácter de la ruta (Retroceso).
    pub fn path_backspace(&mut self) -> bool {
        let Some(buf) = &mut self.path_edit else {
            return false;
        };
        buf.pop().is_some()
    }

    /// Cancela la escritura de ruta sin tocar el destino.
    pub fn path_cancel(&mut self) {
        self.path_edit = None;
        self.path_import = false;
    }

    /// Fija la ruta al texto tecleado (recortado de espacios) y cierra la
    /// sesión. Vacío = sin cambio y sesión abierta, para que el usuario corrija.
    /// Devuelve la nueva ruta destino.
    pub fn path_commit(&mut self) -> Option<PathBuf> {
        let trimmed = self.path_edit.as_deref().map(str::trim).unwrap_or("");
        if trimmed.is_empty() {
            return None;
        }
        let path = PathBuf::from(trimmed);
        self.save_path = Some(path.clone());
        self.path_edit = None;
        self.path_import = false;
        Some(path)
    }

    // ── Arrastre (gizmo) ──────────────────────────────────────────────────────

    /// Captura la foto previa al arrastre. Idempotente dentro del mismo.
    pub fn begin_stroke(&mut self) {
        if self.stroke.is_none() && !self.selected.is_empty() {
            self.stroke = Some(self.doc.clone());
        }
    }

    /// Aplica el delta de ratón (píxeles) a **toda** la selección según el modo
    /// activo (mover/rotar/escalar en grupo). `yaw` es el yaw de la cámara,
    /// para que el gizmo sea relativo a la vista. Si el resultado rompería las
    /// invariantes de algún objeto, se revierte el golpe entero: el editor
    /// nunca deja el documento inválido ni mueve a medias al grupo.
    pub fn stroke(&mut self, dx: f32, dy: f32, yaw: f32) {
        if self.selected.is_empty() {
            return;
        }
        if self.stroke.is_none() {
            self.begin_stroke();
        }
        let before = self.doc.clone();
        let (s, c) = yaw.sin_cos();
        for &i in &self.selected {
            let o = &mut self.doc.objects[i];
            match self.mode {
                GizmoMode::Move => {
                    // Gizmo relativo a la vista: dx mueve a lo largo del
                    // vector derecha; arrastrar hacia arriba (dy<0) aleja
                    // el objeto a lo largo del forward de la cámara.
                    // Mismo marco de vectores que el movimiento del jugador.
                    const STEP: f32 = 0.02;
                    o.position[0] += dx * STEP * c - dy * STEP * s;
                    o.position[2] += -dx * STEP * s - dy * STEP * c;
                }
                GizmoMode::Rotate => {
                    o.rotation[1] += dx * 0.01;
                    o.rotation[0] += dy * 0.005;
                }
                GizmoMode::Scale => {
                    // Cada miembro escala sobre su propio centro: la
                    // composición se ve igual que seleccionar de uno en uno.
                    let f = (1.0 - dy * 0.005).clamp(0.9, 1.1);
                    let m = o.scale_max();
                    let target = (m * f).clamp(0.001, 1000.0);
                    if m > 0.0 {
                        let k = target / m;
                        for axis in o.scale.iter_mut() {
                            *axis *= k;
                        }
                    }
                }
            }
        }
        let ok = self
            .selected
            .iter()
            .all(|&i| self.doc.objects[i].validate().is_ok());
        if ok {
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
        self.redo.clear();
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
            let (c, r) = o.bound(&self.doc.meshes);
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
            mesh_index: 0,
            material: crate::scene::DEFAULT_OBJECT_MATERIAL,
        }
    }

    fn tiny_cube() -> ImportedMesh {
        crate::obj::parse_obj(
            "v 0 0 0\nv 1 0 0\nv 1 1 0\nv 0 1 0\nv 0 0 1\nv 1 0 1\nv 1 1 1\nv 0 1 1\
             \nf 1 2 3\nf 1 3 4\nf 5 6 7\nf 5 7 8\n",
        )
        .expect("cubo mínimo parseable")
    }

    #[test]
    fn import_adds_a_mesh_object_and_undo_removes_it() {
        let mut e = editor(2);
        let before = e.doc().objects.len();
        let idx = e.add_mesh(tiny_cube(), [0.0, 0.5, 6.0]).expect("importa");
        assert_eq!(e.doc().objects.len(), before + 1);
        assert_eq!(e.doc().objects[idx].kind, PrimitiveKind::Mesh);
        assert_eq!(e.selected().to_vec(), vec![idx]);
        // El pool ganó exactamente una malla y el objeto le apunta.
        assert_eq!(e.doc().meshes.len(), 1);
        assert_eq!(e.doc().objects[idx].mesh_index, 0);
        // Deshacer quita el objeto y revierte el pool.
        assert!(e.undo());
        assert_eq!(e.doc().objects.len(), before);
        assert_eq!(e.doc().meshes.len(), 0);
    }

    #[test]
    fn importing_the_same_mesh_twice_dedups_the_pool() {
        let mut e = editor(0);
        let a = e.add_mesh(tiny_cube(), [0.0, 0.0, 0.0]).unwrap();
        let b = e.add_mesh(tiny_cube(), [2.0, 0.0, 0.0]).unwrap();
        assert_ne!(a, b, "dos objetos distintos");
        assert_eq!(e.doc().objects[a].mesh_index, e.doc().objects[b].mesh_index);
        assert_eq!(e.doc().meshes.len(), 1, "una sola malla en el pool");
    }

    fn editor(objects: usize) -> Editor {
        let doc = SceneDocument {
            objects: (0..objects)
                .map(|i| box_at([0.0, 0.5, 5.0 + i as f32 * 5.0]))
                .collect(),
            ..Default::default()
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
            meshes: MeshPool::default(),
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
        assert_eq!(e.selected(), [2]);

        e.select(None);
        e.select_next();
        assert_eq!(e.selected(), [0]);
        e.select_next();
        e.select_next();
        assert_eq!(e.selected(), [2]);
        e.select_next();
        assert!(
            e.selected().is_empty(),
            "Tab recorre y vuelve a sin-selección"
        );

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
        let plain = e.doc().bake(&[]).unwrap();
        let (v0, i0, cast0) = e.bake_preview().unwrap();
        assert_eq!(
            v0.len(),
            plain.0.len(),
            "sin selección no hay nada que añadir"
        );
        assert_eq!(cast0, i0.len(), "sin gizmo toda la malla proyecta sombra");
        let mut e = editor(2);
        e.select(Some(1));
        let (v, i, casters) = e.bake_preview().unwrap();
        assert!(v.len() > plain.0.len(), "el gizmo entra en la malla");
        let n = v.len() as u16;
        assert!(
            i.iter().all(|k| *k < n),
            "los índices del gizmo no se salen de la malla"
        );
        // El pase de sombras corta justo aquí: el puntero es UI y no proyecta.
        assert_eq!(
            casters,
            plain.1.len(),
            "el gizmo debió quedar fuera del rango de proyectadores"
        );
        assert!(casters < i.len(), "y aun así hay gizmo en la malla");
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
            meshes: MeshPool::default(),
        };
        let mut e = Editor::new(doc);
        e.select(Some(0));
        let (v, i, casters) = e.bake_preview().unwrap();
        assert_eq!(v.len(), 2730 * 24);
        assert_eq!(
            casters,
            i.len(),
            "sin sitio para el gizmo la malla entera sigue proyectando"
        );
        let maxidx = *i.iter().max().unwrap() as usize;
        assert!(maxidx < v.len());
    }

    // ── Multi-selección ───────────────────────────────────────────────────────

    #[test]
    fn toggle_builds_a_group_and_stroke_moves_it_as_a_whole() {
        let mut e = editor(3); // cubos en z = 5, 10, 15
        e.select(Some(0));
        e.toggle_selected(2);
        assert_eq!(e.selected(), [0, 2]);
        e.toggle_selected(2);
        assert_eq!(e.selected(), [0], "Shift otra vez baja del grupo");

        e.toggle_selected(1);
        let (z0, z1) = (
            e.doc().objects[0].position[2],
            e.doc().objects[1].position[2],
        );
        e.stroke(0.0, -100.0, 0.0); // dy<0 con yaw 0 = alejar en +z
        let d0 = e.doc().objects[0].position[2] - z0;
        let d1 = e.doc().objects[1].position[2] - z1;
        assert!(d0 > 1.9 && d1 > 1.9, "el grupo entero se mueve parejo");
        assert!((d0 - d1).abs() < 1e-5);
        assert_eq!(
            e.doc().objects[2].position[2],
            15.0,
            "el no seleccionado queda"
        );
    }

    #[test]
    fn press_select_keeps_the_group_when_hitting_a_member() {
        let mut e = editor(3);
        e.select(Some(0));
        e.toggle_selected(2);
        // Clic sobre el 0: el grupo {0,2} sobrevive para arrastrarlo entero.
        assert!(e.press_select(Some(0), false));
        assert_eq!(e.selected(), [0, 2]);
        // Clic sobre el 1, fuera del grupo: reemplaza.
        assert!(e.press_select(Some(1), false));
        assert_eq!(e.selected(), [1]);
        // Shift+clic sobre el 1: alternativamente sale, sin arrastre.
        assert!(!e.press_select(Some(1), true));
        assert!(e.selected().is_empty());
        // Fallar limpia.
        e.select(Some(1));
        assert!(!e.press_select(None, false));
        assert!(e.selected().is_empty());
    }

    #[test]
    fn delete_removes_the_group_and_one_undo_restores_it() {
        let mut e = editor(4);
        e.select(Some(1));
        e.toggle_selected(2);
        e.toggle_selected(3);
        assert!(e.delete_selected());
        assert_eq!(e.doc().objects.len(), 1);
        assert!(e.undo());
        assert_eq!(
            e.doc().objects.len(),
            4,
            "la borradura grupal es una sola entrada de undo"
        );
        assert!(e.selected().is_empty(), "borrar deja sin selección");
    }

    #[test]
    fn gizmo_anchors_at_the_group_centroid() {
        let mut e = editor(2); // cubos en [0,0.5,5] y [0,0.5,10]
        e.select(Some(0));
        e.toggle_selected(1);
        let (v, _) = e.gizmo().unwrap();
        let hub = [0.0f32, 0.5, 7.5];
        let near = v
            .iter()
            .filter(|p| {
                (p.position[0] - hub[0]).abs() < 0.5
                    && (p.position[1] - hub[1]).abs() < 0.5
                    && (p.position[2] - hub[2]).abs() < 0.5
            })
            .count();
        assert!(near >= 4, "el hub del gizmo debe estar en el centroide");
    }

    // ── Redo ──────────────────────────────────────────────────────────────────

    #[test]
    fn redo_walks_the_drag_back_forward_as_one_unit() {
        let mut e = editor(1);
        e.select(Some(0));
        let start = e.doc().digest();
        e.begin_stroke();
        for _ in 0..12 {
            e.stroke(3.0, -2.0, 0.4);
        }
        e.end_stroke();
        let dragged = e.doc().digest();
        assert_ne!(dragged, start);

        assert!(e.undo());
        assert_eq!(e.doc().digest(), start);
        assert_eq!(e.redo_depth(), 1);
        assert!(e.redo());
        assert_eq!(e.doc().digest(), dragged, "rehace el arrastre de una");
        assert_eq!(e.undo_depth(), 1);
        assert!(!e.redo(), "sin pila no hay redo infinito");
    }

    #[test]
    fn a_new_edit_clears_the_redo_stack() {
        let mut e = editor(2);
        e.select(Some(0));
        assert!(!e.undo(), "sin historial no hay nada que deshacer");
        e.stroke(10.0, 0.0, 0.0);
        e.end_stroke();
        assert!(e.undo());
        assert_eq!(e.redo_depth(), 1);
        e.add_brush([1.0, 1.0, 1.0]); // edición nueva → bifurcación honesta
        assert_eq!(e.redo_depth(), 0, "con fork no hay redo que valer");
        assert!(!e.redo());
    }

    #[test]
    fn history_jumps_keep_selection_in_range() {
        let mut e = editor(3);
        e.select(Some(2));
        e.add_brush([9.0, 0.0, 9.0]); // idx 3 seleccionado
        assert_eq!(e.selected(), [3]);
        assert!(e.undo()); // vuelve a 3 objetos
        assert!(e.selected().is_empty(), "la selección huérfana se purga");
    }

    #[test]
    fn copy_then_paste_duplicates_the_selection() {
        let mut e = editor(3);
        e.toggle_selected(0);
        e.toggle_selected(2);
        assert_eq!(e.copy_selection(), 2);
        assert_eq!(e.paste(), 2);
        assert_eq!(e.doc().objects.len(), 5, "los pegados se suman al final");
        assert_eq!(e.selected(), [3, 4], "el pegado selecciona solo los nuevos");
        // Copia desplazada +0.5 en X respecto a sus originales.
        assert!((e.doc().objects[3].position[0] - 0.5).abs() < 1e-6);
        assert!((e.doc().objects[3].position[2] - 5.0).abs() < 1e-6);
        assert!((e.doc().objects[4].position[0] - 0.5).abs() < 1e-6);
        assert!((e.doc().objects[4].position[2] - 15.0).abs() < 1e-6);
    }

    #[test]
    fn one_paste_is_one_undo_entry() {
        let mut e = editor(2);
        e.select(Some(0));
        let before = e.doc().digest();
        e.copy_selection();
        assert_eq!(e.paste(), 1);
        assert_eq!(e.undo_depth(), 1, "el pegado cuenta como una edición");
        assert_ne!(e.doc().digest(), before);
        assert!(e.undo());
        assert_eq!(e.doc().objects.len(), 2, "un undo retira el pegado entero");
        assert_eq!(e.doc().digest(), before);
    }

    #[test]
    fn paste_without_nothing_to_copy_is_a_no_op() {
        let mut e = editor(2);
        assert_eq!(
            e.copy_selection(),
            0,
            "nada seleccionado, portapapeles vacío"
        );
        assert_eq!(e.paste(), 0);
        assert_eq!(
            e.undo_depth(),
            0,
            "un pegado vacío no envenena el historial"
        );
    }

    #[test]
    fn numeric_session_needs_a_selection_and_cycles_fields() {
        let mut e = editor(2);
        assert_eq!(
            e.begin_numeric(),
            None,
            "sin selección no hay nada que editar"
        );
        e.select(Some(0));
        let seq = [
            e.begin_numeric(),
            e.begin_numeric(),
            e.begin_numeric(),
            e.begin_numeric(),
            e.begin_numeric(),
            e.begin_numeric(),
            e.begin_numeric(),
        ];
        assert_eq!(
            seq,
            [
                Some(NumField::PosX),
                Some(NumField::PosY),
                Some(NumField::PosZ),
                Some(NumField::Scale),
                Some(NumField::RotYaw),
                Some(NumField::RotPitch),
                Some(NumField::Metallic),
            ]
        );
    }

    #[test]
    fn numeric_buffer_accepts_only_well_formed_numbers() {
        let mut e = editor(1);
        e.select(Some(0));
        e.begin_numeric(); // PosX
        e.numeric_input('1');
        e.numeric_input('2');
        e.numeric_input('.');
        e.numeric_input('5');
        assert_eq!(e.numeric_buffer(), Some("12.5"));
        assert!(!e.numeric_input('.'), "segundo punto: rechazado");
        assert!(!e.numeric_input('-'), "signo fuera del inicio: rechazado");
        assert!(!e.numeric_input('x'), "letra: rechazada");
        assert_eq!(e.numeric_buffer(), Some("12.5"));
        e.numeric_backspace();
        assert_eq!(e.numeric_buffer(), Some("12."));
    }

    #[test]
    fn leading_minus_is_accepted_for_negative_positions() {
        let mut e = editor(1);
        e.toggle_selected(0);
        e.begin_numeric(); // PosX
        e.numeric_input('-');
        e.numeric_input('3');
        assert_eq!(e.numeric_buffer(), Some("-3"));
        assert!(e.numeric_commit());
        assert_eq!(e.numeric_field(), None, "aplicado cierra la sesión");
        assert!((e.doc().objects[0].position[0] + 3.0).abs() < 1e-6);
    }

    #[test]
    fn numeric_commit_is_absolute_and_applies_to_the_whole_group() {
        let mut e = editor(2);
        e.toggle_selected(0);
        e.toggle_selected(1);
        e.begin_numeric(); // PosX, primer campo
        for ch in "12.5".chars() {
            e.numeric_input(ch);
        }
        assert!(e.numeric_commit());
        for o in &e.doc().objects {
            assert!(
                (o.position[0] - 12.5).abs() < 1e-6,
                "posición absoluta, no delta: ambas caen en X=12.5"
            );
        }
        assert_eq!(
            e.doc().objects[0].position[2],
            5.0,
            "Y/Z y los demás campos intactos"
        );
    }

    #[test]
    fn numeric_scale_writes_the_three_axes_and_rotation_the_selected_axis() {
        let mut e = editor(1);
        e.select(Some(0));
        // avanza PosX → PosY → PosZ → Scale
        e.begin_numeric();
        e.begin_numeric();
        e.begin_numeric();
        assert_eq!(e.begin_numeric(), Some(NumField::Scale));
        e.numeric_input('2');
        assert!(e.numeric_commit());
        assert_eq!(e.doc().objects[0].scale, [2.0, 2.0, 2.0], "escala uniforme");
        // El commit cerró la sesión: el siguiente `t` vuelve a PosX, así que se
        // avanza PosX → PosY → PosZ → Scale → RotYaw para escribir la guiñada.
        assert_eq!(e.begin_numeric(), Some(NumField::PosX));
        e.begin_numeric();
        e.begin_numeric();
        e.begin_numeric();
        assert_eq!(e.begin_numeric(), Some(NumField::RotYaw));
        e.numeric_input('1');
        assert!(e.numeric_commit());
        assert_eq!(
            e.doc().objects[0].rotation,
            [0.0, 1.0, 0.0],
            "guiñada en eje Y, cabeceo/roll intactos"
        );
    }

    #[test]
    fn numeric_commit_rejects_out_of_range_and_reverts() {
        let mut e = editor(2);
        e.toggle_selected(0);
        e.toggle_selected(1);
        e.begin_numeric(); // PosX
        for ch in "200000".chars() {
            e.numeric_input(ch);
        }
        let before = e.doc().digest();
        assert!(!e.numeric_commit(), "fuera de ±100 km se rechaza");
        assert_eq!(e.doc().digest(), before, "nada se aplica a medias");
        assert_eq!(e.undo_depth(), 0, "un rechazo no ensucia el historial");
    }

    #[test]
    fn empty_numeric_buffer_does_not_commit_and_keeps_the_session() {
        let mut e = editor(1);
        e.select(Some(0));
        e.begin_numeric();
        assert!(!e.numeric_commit(), "búfer vacío: sin cambio");
        assert!(
            e.numeric_field().is_some(),
            "sin valor no se cierra: el usuario puede seguir tecleando"
        );
    }

    #[test]
    fn save_path_defaults_then_follows_set_and_save_as() {
        let mut e = editor(1);
        // Sin destino: el efectivo es el nombre por defecto.
        assert_eq!(e.save_path(), None);
        assert_eq!(e.effective_save_path(), PathBuf::from(DEFAULT_SCENE_NAME));
        // El host fija el destino desde --scene.
        e.set_save_path(PathBuf::from("mi-escena.tlxscene"));
        assert_eq!(e.save_path(), Some(Path::new("mi-escena.tlxscene")));
        assert_eq!(e.effective_save_path(), PathBuf::from("mi-escena.tlxscene"));
        // «guardar como» prefills con el destino vigente.
        e.begin_path_edit();
        assert_eq!(e.path_buffer(), Some("mi-escena.tlxscene"));
        // Se edita el nombre y se aplica: la ruta destino cambia y cierra.
        e.path_commit(); // sin tocar: reafirma el mismo nombre
        assert!(!e.path_active());
        assert_eq!(e.save_path(), Some(Path::new("mi-escena.tlxscene")));
    }

    #[test]
    fn path_edit_accepts_printable_chars_and_rejects_controls() {
        let mut e = editor(1);
        e.begin_path_edit();
        // vaciar el prefill con retrocesos y escribir una ruta nueva
        while e.path_backspace() {}
        assert_eq!(e.path_buffer(), Some(""));
        for ch in "sub/dir mi nivel.tlxscene".chars() {
            assert!(e.path_input(ch), "imprimibles (espacio, /, .) entran");
        }
        assert!(!e.path_input('\n'), "controles rechazados");
        assert_eq!(e.path_buffer(), Some("sub/dir mi nivel.tlxscene"));
        e.path_backspace();
        assert_eq!(e.path_buffer(), Some("sub/dir mi nivel.tlxscen"));
    }

    #[test]
    fn path_commit_trims_applies_and_rejects_empty() {
        let mut e = editor(1);
        e.set_save_path(PathBuf::from("orig.tlxscene"));
        e.begin_path_edit();
        while e.path_backspace() {}
        for ch in "  destino.tlxscene  ".chars() {
            e.path_input(ch);
        }
        // Espacios de sobra recortados; la sesión se cierra y el destino cambia.
        assert_eq!(e.path_commit(), Some(PathBuf::from("destino.tlxscene")));
        assert!(!e.path_active());
        assert_eq!(e.save_path(), Some(Path::new("destino.tlxscene")));
        // Vacío: sin cambio y sesión abierta para corregir.
        e.begin_path_edit();
        while e.path_backspace() {}
        for ch in "   ".chars() {
            e.path_input(ch);
        }
        assert_eq!(e.path_commit(), None, "todo espacios = sin ruta");
        assert!(e.path_active(), "la sesión sigue abierta");
        assert_eq!(
            e.save_path(),
            Some(Path::new("destino.tlxscene")),
            "destino intacto"
        );
    }

    #[test]
    fn path_edit_cancels_without_touching_the_save_path() {
        let mut e = editor(1);
        e.set_save_path(PathBuf::from("guardado.tlxscene"));
        e.begin_path_edit();
        for ch in "basura".chars() {
            e.path_input(ch);
        }
        e.path_cancel();
        assert!(!e.path_active());
        assert_eq!(e.save_path(), Some(Path::new("guardado.tlxscene")));
    }

    #[test]
    fn opening_path_edit_closes_any_numeric_session() {
        let mut e = editor(1);
        e.select(Some(0));
        e.begin_numeric();
        assert!(e.numeric_field().is_some());
        e.begin_path_edit();
        assert!(e.numeric_field().is_none(), "los dos modales no conviven");
        assert!(e.path_active());
    }

    #[test]
    fn import_modal_is_a_source_never_a_save_destination() {
        let mut e = editor(1);
        e.set_save_path(PathBuf::from("destino.tlxscene"));
        e.begin_import_edit();
        // Búfer vacío: una fuente no se prellena con el destino de guardado.
        assert_eq!(e.path_buffer(), Some(""));
        assert!(e.path_is_import());
        // Enter sin ruta: la sesión sigue abierta para corregir.
        assert_eq!(e.path_take(), None);
        assert!(e.path_active());
        for ch in "/tmp/pez.obj".chars() {
            assert!(e.path_input(ch));
        }
        assert_eq!(e.path_take().as_deref(), Some("/tmp/pez.obj"));
        assert!(!e.path_active());
        assert_eq!(e.save_path(), Some(Path::new("destino.tlxscene")));
        assert!(!e.path_is_import());
    }

    #[test]
    fn save_and_import_modals_do_not_impersonate_each_other() {
        let mut e = editor(1);
        e.begin_path_edit();
        assert!(!e.path_is_import(), "m abre un destino");
        e.begin_import_edit();
        assert!(e.path_is_import(), "I reabre como fuente");
        e.path_cancel();
        assert!(!e.path_active());
        // Sin sesión no hay propósito que consultar.
        assert!(!e.path_is_import());
        e.begin_path_edit();
        e.path_commit().expect("ruta por defecto aplicada");
        assert!(!e.path_is_import());
    }

    #[test]
    fn import_respects_the_object_limit() {
        let mut e = editor(0);
        for _ in 0..MAX_SCENE_OBJECTS {
            e.add_brush([0.0, 0.0, 0.0]);
        }
        let err = e.add_mesh(tiny_cube(), [0.0, 0.0, 0.0]).unwrap_err();
        assert!(err.to_string().contains("límite"), "{err}");
        assert_eq!(
            e.doc().meshes.len(),
            0,
            "nada entra al pool si no hay sitio"
        );
    }

    #[test]
    fn add_light_fills_the_selection_and_asks_for_a_rebake() {
        let mut e = editor(2);
        e.take_dirty();
        let idx = e.add_light([0.0, 1.6, 6.0]).expect("primera luz");
        assert_eq!(idx, 2, "la luz se añade al final");
        assert_eq!(e.selected(), &[idx]);
        assert!(e.take_dirty(), "una luz nueva hay que rehornearla");
        let lights = e.doc().lights();
        assert_eq!(lights.len(), 1);
        assert_eq!(lights[0].position, [0.0, 1.6, 6.0]);
        assert_eq!(lights[0].range, DEFAULT_LIGHT_RANGE);
    }

    #[test]
    fn the_fifth_light_is_refused_without_touching_history() {
        let mut e = editor(0);
        for i in 0..MAX_SCENE_LIGHTS {
            e.add_light([i as f32, 1.6, 6.0]).expect("dentro del techo");
        }
        let depth = e.undo_depth();
        let err = e.add_light([9.0, 1.6, 6.0]).unwrap_err();
        assert!(err.to_string().contains("luces"), "{err}");
        assert_eq!(e.undo_depth(), depth, "un rechazo no ensucia el undo");
        assert_eq!(e.doc().lights().len(), MAX_SCENE_LIGHTS);
        assert_eq!(
            e.doc().objects.len(),
            MAX_SCENE_LIGHTS,
            "el documento candidato no se coló en el real"
        );
    }

    #[test]
    fn one_undo_removes_the_light_and_reveals_it_again() {
        let mut e = editor(1);
        let idx = e.add_light([0.0, 1.6, 6.0]).expect("luz");
        e.select(Some(idx));
        e.take_dirty();
        assert!(e.delete_selected());
        assert!(e.doc().lights().is_empty(), "borrada también del uniform");
        assert!(e.take_dirty(), "la eliminación hay que rehornearla");
        assert!(e.undo());
        assert_eq!(e.doc().lights().len(), 1);
    }

    #[test]
    fn scaling_a_light_moves_its_reach_not_its_marker() {
        let mut e = editor(0);
        let idx = e.add_light([0.0, 1.6, 6.0]).expect("luz");
        // El modo se fija antes de la foto base: lo único que debe cambiar con
        // el arrastre es el alcance, no la geometría del puntero.
        e.set_mode(GizmoMode::Scale);
        let (base_v, base_i, base_casters) = e.bake_preview().expect("escena con luz horneable");
        e.select(Some(idx));
        e.begin_stroke();
        for _ in 0..10 {
            // Escalar mira el eje Y del ratón: hacia arriba agranda.
            e.stroke(0.0, -12.0, 0.0);
        }
        e.end_stroke();
        let reach = e.doc().lights()[0].range;
        assert!(
            (reach - DEFAULT_LIGHT_RANGE).abs() > 0.01,
            "el arrastre debió mover el alcance (sigue en {reach})"
        );
        // El marcador pinchable tiene arista fija y el gizmo se ancla a la
        // posición: cambiar el alcance no mueve ni un vértice de la malla.
        let (v, i, casters) = e.bake_preview().expect("re-horneado");
        assert_eq!(v, base_v, "el marcador no depende del alcance");
        assert_eq!(i, base_i);
        assert_eq!(
            casters, base_casters,
            "el rango de proyectadores tampoco depende del alcance"
        );
    }

    #[test]
    fn numeric_material_fields_apply_to_selection() {
        let mut e = editor(2);
        e.toggle_selected(0);
        e.toggle_selected(1);
        // Avanza a Metallic
        for _ in 0..6 {
            e.begin_numeric();
        }
        assert_eq!(e.begin_numeric(), Some(NumField::Metallic));
        e.numeric_input('1');
        assert!(e.numeric_commit());
        // Roughness
        for _ in 0..7 {
            e.begin_numeric();
        }
        assert_eq!(e.begin_numeric(), Some(NumField::Roughness));
        for c in "0.2".chars() {
            e.numeric_input(c);
        }
        assert!(e.numeric_commit());
        // Emissive
        for _ in 0..8 {
            e.begin_numeric();
        }
        assert_eq!(e.begin_numeric(), Some(NumField::Emissive));
        e.numeric_input('3');
        assert!(e.numeric_commit());
        // AO
        for _ in 0..9 {
            e.begin_numeric();
        }
        assert_eq!(e.begin_numeric(), Some(NumField::Ao));
        for c in "0.5".chars() {
            e.numeric_input(c);
        }
        assert!(e.numeric_commit());
        for obj in &e.doc().objects {
            assert!((obj.material[0] - 1.0).abs() < 1e-6);
            assert!((obj.material[1] - 0.2).abs() < 1e-6);
            assert!((obj.material[2] - 3.0).abs() < 1e-6);
            assert!((obj.material[3] - 0.5).abs() < 1e-6);
        }
    }
}
