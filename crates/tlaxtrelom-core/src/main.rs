// SPDX-License-Identifier: MIT
// Copyright (c) 2026 angiraulene1-create
//! # Tlaxtrelom Engine — host de referencia
//!
//! Este binario es el *host* del motor: posee el bucle principal, el device
//! gráfico (`wgpu` ⇒ Vulkan/DX12/Metal), la sesión XR/estéreo y el hilo de
//! tiempo real del canal FullDive.
//!
//! El diseño busca que **ningún subsistema de otro lenguaje esté en el camino
//! caliente por objeto**:
//!
//! - C++ hace streaming de geometría por lotes (una vez por frame).
//! - C11 aporta la HAL de plataforma (capacidades, RT, hash).
//! - Python/Lua/TypeScript viven en herramientas, editor y CI.
//!
//! Modos:
//!
//! ```text
//! tlaxtrelom                 ventana mono a 120 Hz
//! tlaxtrelom --stereo        preview estéreo side-by-side
//! tlaxtrelom --headless      selftest determinista sin GPU
//! tlaxtrelom --probe         enumera adaptadores wgpu
//! tlaxtrelom --screenshot c.png  dibuja un frame, guarda el PNG y termina
//! ```
//!
//! Recuperación: `SurfaceError::Lost/Outdated` reconfigura y continúa;
//! `Timeout` se reintenta; `OutOfMemory` aborta limpio. La simulación nunca
//! avanza más de `max_sim_steps` por frame (sin espiral de la muerte).

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tlaxtrelom_core::config::HELP;
use tlaxtrelom_core::editor::{Editor, GizmoMode};
use tlaxtrelom_core::fulldive::{flags, FullDiveHandle};
use tlaxtrelom_core::gate::IntentGate;
use tlaxtrelom_core::geometry::{GeometryBridge, PageRequest, ReadyPage, View};
use tlaxtrelom_core::metrics::{FrameMetrics, FramePacer, FrameSample};
use tlaxtrelom_core::obj::read_obj;
use tlaxtrelom_core::renderer::{self, Gpu, Renderer};
use tlaxtrelom_core::scene::SceneDocument;
use tlaxtrelom_core::world::World;
use tlaxtrelom_core::xr::XrSession;
use tlaxtrelom_core::{selftest, Config, RunMode, VERSION};
use winit::application::ApplicationHandler;
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, NamedKey};
use winit::window::{Fullscreen, Window, WindowId};

#[derive(Debug, Default)]
struct InputState {
    forward: bool,
    backward: bool,
    left: bool,
    right: bool,
    turn_left: bool,
    turn_right: bool,
    sprint: bool,
    action: bool,
    mouse_yaw_delta: f32,
    mouse_down: bool,
    /// Botón derecho: en modo editor, seleccionar y gizmo; no mirar.
    right_down: bool,
    /// Shift pulsado (winit lo entrega aparte, en `ModifiersChanged`): en el
    /// editor añade/quita objetos de la selección con el botón derecho.
    shift_down: bool,
    last_cursor: Option<(f64, f64)>,
    seq: u32,
}

struct Engine {
    cfg: Config,
    window: Arc<Window>,
    gpu: Gpu,
    renderer: Renderer,
    world: World,
    fulldive: FullDiveHandle,
    gate: IntentGate,
    xr: XrSession,
    geometry: GeometryBridge,
    pacer: Option<FramePacer>,
    metrics: FrameMetrics,
    input: InputState,
    editor: Option<Editor>,
    last_frame: Instant,
    sim_accum: Duration,
    elapsed: Duration,
    frame_id: u64,
    consecutive_errors: u32,
    paused: bool,
    fullscreen: bool,
}

impl Engine {
    fn new(window: Arc<Window>, cfg: Config) -> Result<Self> {
        let gpu = pollster::block_on(Gpu::new(window.clone(), &cfg))?;
        let mut renderer = Renderer::new(
            &gpu.device,
            gpu.config.format,
            gpu.hdr_format,
            &gpu.hdr_view,
            gpu.samples,
            gpu.depth_format,
        );
        renderer.set_shadows(cfg.shadows);

        // FullDive: mock en desarrollo, replay en tests, hardware en producción.
        let fulldive = FullDiveHandle::spawn(cfg.fulldive.clone())
            .context("no se pudo iniciar el subsistema FullDive")?;
        let gate = IntentGate::new(cfg.gate.clone());
        let mut xr_cfg = cfg.xr.clone();
        xr_cfg.dimension = cfg.dimension.mode;
        xr_cfg.perspective_blend = cfg.dimension.blend;
        let xr = XrSession::new(xr_cfg).context("configuración XR inválida")?;
        let mut geometry =
            GeometryBridge::new().context("no se pudo cargar tlaxtrelom-geometry (C++)")?;

        // Intentar registrar asset de geometría virtual si existe (CWD o, en un
        // paquete instalado, junto al ejecutable / ruta FHS).
        for asset_path in tlaxtrelom_core::headless::demo_cluster_candidates() {
            if !asset_path.exists() {
                continue;
            }
            let Some(text) = asset_path.to_str() else {
                continue;
            };
            let Ok(c_path) = std::ffi::CString::new(text) else {
                continue;
            };
            if let Err(e) = geometry.register_asset(1, &c_path) {
                eprintln!("[tlaxtrelom] aviso: no se pudo registrar {text}: {e}");
            } else {
                eprintln!("[tlaxtrelom] asset de geometría virtual registrado: {text}");
                break;
            }
        }

        let now = Instant::now();
        let pacer = (cfg.target_fps > 0).then(|| FramePacer::new(cfg.target_fps, now));

        // ── Escena del autor: .tlxscene y/o editor ───────────────────────────
        // Cargar y hornear antes de entrar al frame loop: un TLXSC roto aborta
        // el arranque con contexto, no parpadea una escena a medias.
        let editor = if cfg.scene.is_some() || cfg.edit {
            let doc = match &cfg.scene {
                Some(path) if path.exists() => SceneDocument::load_file(path)?,
                Some(path) if cfg.edit => {
                    eprintln!(
                        "[tlaxtrelom] {} aún no existe: el editor arranca vacío y guardará ahí con «o»",
                        path.display()
                    );
                    SceneDocument::starter()
                }
                // Fuera del editor, un path inexistente sigue siendo error duro.
                Some(path) => SceneDocument::load_file(path)?,
                None => SceneDocument::starter(),
            };
            let (vertices, indices) = doc
                .bake(&[])
                .context("la escena no se pudo hornear en la malla de escena")?;
            renderer.replace_scene_mesh(&gpu.device, &vertices, &indices, indices.len());
            // Las luces del archivo también entran: sin esto una escena
            // guardada con `L` se vería a oscuras hasta la primera edición.
            renderer.set_lights(&doc.lights());
            let casters =
                doc.caster_spheres([0.0, 1.7, 0.0], tlaxtrelom_core::shadows::OMNI_MAX_CASTERS);
            renderer.update_omni_shadows(&gpu.device, &gpu.queue, &doc.lights(), &casters);
            eprintln!(
                "[tlaxtrelom] escena cargada: {} objetos, digest {:016x}{}",
                doc.objects.len(),
                doc.digest(),
                if cfg.edit { " (editable)" } else { "" }
            );
            let mut editor = cfg.edit.then(|| Editor::new(doc));
            if let Some(editor) = &mut editor {
                // `--scene` fija el destino inicial de `o`; sin él queda `None`
                // y «guardar como» (`m`) permite elegir nombre.
                if let Some(path) = cfg.scene.clone() {
                    editor.set_save_path(path);
                }
                // `--import`: traer geometría externa antes del primer frame.
                if let Some(obj) = cfg.import.clone() {
                    match read_obj(&obj) {
                        Ok(mesh) => match editor.add_mesh(mesh, [0.0, 0.5, 8.0]) {
                            Ok(idx) => {
                                let (v, i) = editor
                                    .doc()
                                    .bake(&[])
                                    .context("la malla importada no se pudo hornear")?;
                                renderer.replace_scene_mesh(&gpu.device, &v, &i, i.len());
                                eprintln!(
                                    "[tlaxtrelom] importado {} como objeto {idx}",
                                    obj.display()
                                );
                            }
                            Err(e) => eprintln!("[tlaxtrelom] importación rechazada: {e}"),
                        },
                        Err(e) => {
                            eprintln!("[tlaxtrelom] no se pudo importar {}: {e}", obj.display())
                        }
                    }
                }
            }
            editor
        } else {
            None
        };

        Ok(Self {
            cfg,
            window,
            gpu,
            renderer,
            world: World::demo(),
            fulldive,
            gate,
            xr,
            geometry,
            pacer,
            metrics: FrameMetrics::new(),
            input: InputState::default(),
            editor,
            last_frame: now,
            sim_accum: Duration::ZERO,
            elapsed: Duration::ZERO,
            frame_id: 0,
            consecutive_errors: 0,
            paused: false,
            fullscreen: false,
        })
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.pacer.as_ref().map(FramePacer::next_deadline)
    }

    fn tick(&mut self) -> Result<()> {
        let now = Instant::now();
        if self.paused {
            self.last_frame = now;
            return Ok(());
        }

        let raw_dt = now.saturating_duration_since(self.last_frame);
        self.last_frame = now;
        // Con una captura pendiente el reloj virtual avanza un paso fijo en vez
        // del tiempo real: `elapsed` alimenta el `time` del tonemap y la
        // animación dimensional, así que dos ejecuciones del mismo frame tienen
        // que dar los mismos píxeles o el PNG no sirve para comparar versiones.
        let dt = if self.cfg.screenshot.is_some() {
            Duration::from_nanos(1_000_000_000 / self.cfg.target_fps.max(1) as u64)
        } else {
            raw_dt.min(self.cfg.max_frame_dt)
        };
        self.elapsed += dt;
        let frame_started = Instant::now();

        // ── 1. Input: teclado / ratón + lectura wait-free del último intent BCI ────
        let mut intent = self.fulldive.snapshot(now);
        while let Some(ev) = self.fulldive.next_event() {
            self.world.on_neural_event(ev);
        }

        // Procesar controles interactivos de teclado y ratón
        let speed_mult = if self.input.sprint { 2.0 } else { 1.0 };
        let mut kb_strafe = 0.0f32;
        let mut kb_fwd = 0.0f32;
        let mut kb_turn = 0.0f32;

        if self.input.forward {
            kb_fwd += 1.0;
        }
        if self.input.backward {
            kb_fwd -= 1.0;
        }
        if self.input.right {
            kb_strafe += 1.0;
        }
        if self.input.left {
            kb_strafe -= 1.0;
        }
        if self.input.turn_right {
            kb_turn += 1.0;
        }
        if self.input.turn_left {
            kb_turn -= 1.0;
        }

        kb_turn += self.input.mouse_yaw_delta;
        self.input.mouse_yaw_delta = 0.0;

        let has_interactive =
            kb_fwd != 0.0 || kb_strafe != 0.0 || kb_turn != 0.0 || self.input.action;

        if has_interactive {
            self.input.seq = self.input.seq.wrapping_add(1);

            // Orientar movimiento relativo a la orientación actual de la cámara (yaw)
            let (sin_yaw, cos_yaw) = self.world.player.yaw.sin_cos();
            let move_x = (kb_strafe * cos_yaw + kb_fwd * sin_yaw) * speed_mult;
            let move_z = (-kb_strafe * sin_yaw + kb_fwd * cos_yaw) * speed_mult;

            if !intent.is_valid() {
                intent.seq = self.input.seq;
                intent.t_ns = self.elapsed.as_nanos().min(u64::MAX as u128) as u64;
                intent.flags = flags::VALID;
                intent.confidence = 1.0;
                intent.axes[0] = move_x.clamp(-1.0, 1.0);
                intent.axes[1] = move_z.clamp(-1.0, 1.0);
                intent.axes[2] = kb_turn.clamp(-1.0, 1.0);
                if self.input.action {
                    intent.actions = 1;
                }
            } else {
                intent.axes[0] = (intent.axes[0] + move_x).clamp(-1.0, 1.0);
                intent.axes[1] = (intent.axes[1] + move_z).clamp(-1.0, 1.0);
                intent.axes[2] = (intent.axes[2] + kb_turn).clamp(-1.0, 1.0);
                if self.input.action {
                    intent.actions |= 1;
                }
            }
        }

        // Predicción: compensa la latencia fisiológica del decoder. El horizonte
        // (75 ms) es configurable por juego; se marca `PREDICTED` para que el
        // gameplay pueda desactivarla en acciones críticas.
        if intent.is_valid() {
            let horizon = 0.075;
            for i in 0..4 {
                intent.axes[i] = (intent.axes[i] + intent.axes[i + 4] * horizon).clamp(-1.0, 1.0);
            }
            intent.flags |= flags::PREDICTED;
        }

        // El gate es la última línea de seguridad antes del gameplay.
        intent = self.gate.apply(intent, now);

        // ── 2. Simulación a paso fijo ────────────────────────────────────────
        let step = Duration::from_secs_f64(1.0 / self.cfg.sim_hz);
        self.sim_accum += dt;
        let mut steps = 0u32;
        while self.sim_accum >= step && steps < self.cfg.max_sim_steps {
            self.world.fixed_update(step.as_secs_f32(), &intent);
            self.sim_accum -= step;
            steps += 1;
        }
        let sim_overrun = steps == self.cfg.max_sim_steps && self.sim_accum >= step;
        if sim_overrun {
            // Se descarta el tiempo restante: mejor un frame "lento" que una
            // espiral de muerte. El scheduler lo registra como `sim_overrun`.
            self.sim_accum = Duration::ZERO;
        }
        let alpha = (self.sim_accum.as_secs_f32() / step.as_secs_f32()).clamp(0.0, 1.0);
        self.world.interpolate(alpha);

        // ── 3. Editor: reenviar la malla si algo cambió desde el último tick ──
        self.sync_editor_mesh();

        // ── 4. Frame XR/estéreo ──────────────────────────────────────────────
        let (width, height) = (self.gpu.config.width, self.gpu.config.height);
        let aspect = width as f32 / height.max(1) as f32;
        let stereo = self
            .xr
            .begin_frame(self.world.head_pose(), aspect, now)
            .context("begin_frame XR falló")?;

        // ── 5. Streaming de geometría (C++), una vez por frame ───────────────
        let view = View::from_frame(&stereo, width, height, &self.world.origin);
        self.geometry
            .begin_frame(&view, self.frame_id)
            .context("begin_frame de geometría falló")?;

        let mut requests = [PageRequest::ZERO; 128];
        let _requested = self.geometry.collect(&mut requests);

        // Las páginas listas se suben a GPU en Rust (wgpu manda); C++ nunca
        // toca objetos de wgpu. `drain_ready` devuelve punteros válidos hasta
        // `ack_upload`.
        let mut ready = [ReadyPage::ZERO; 64];
        let count = self.geometry.drain_ready(&mut ready);
        for page in &ready[..count] {
            // SAFETY: el puntero es válido hasta `ack_upload`, que se llama
            // inmediatamente después de consumir el slice.
            let bytes = unsafe { page.as_slice() };
            self.renderer.upload_page(&self.gpu.queue, bytes);
            self.geometry
                .ack_upload(page.page_id)
                .context("ack_upload de geometría falló")?;
        }

        // ── 6. Render ────────────────────────────────────────────────────────
        let dimension = self.cfg.dimension.animated(self.elapsed.as_secs_f32());
        self.renderer.update(
            &self.gpu.queue,
            [width, height],
            self.elapsed.as_secs_f32(),
            &stereo,
            dimension,
            tlaxtrelom_core::renderer::PresentSettings {
                exposure: self.cfg.exposure,
                bloom: self.cfg.bloom,
            },
        );
        let surface_recovered = self.render(stereo.stereo)?;

        // ── 7. Telemetría y pacing ───────────────────────────────────────────
        let frame_us = frame_started.elapsed().as_micros().min(u32::MAX as u128) as u32;
        self.metrics.record(FrameSample {
            frame_us,
            sim_steps: steps.min(u8::MAX as u32) as u8,
            sim_overrun,
            surface_recovered,
        });
        let on_time = self.xr.end_frame(frame_us);
        if !on_time {
            // La sesión XR ya aplica control adaptativo; aquí solo se deja
            // constancia en la telemetría agregada.
        }

        if let Some(pacer) = &mut self.pacer {
            pacer.on_frame(now);
        }

        if self.cfg.telemetry_every > 0
            && self.frame_id % self.cfg.telemetry_every == 0
            && self.frame_id > 0
        {
            self.emit_telemetry();
        }

        self.frame_id = self.frame_id.saturating_add(1);
        Ok(())
    }

    fn render(&mut self, stereo: bool) -> Result<bool> {
        let frame = match self.gpu.surface.get_current_texture() {
            Ok(frame) => frame,
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                self.gpu.recover();
                return Ok(true);
            }
            Err(wgpu::SurfaceError::Timeout) => return Ok(false),
            Err(wgpu::SurfaceError::OutOfMemory) => {
                anyhow::bail!("GPU sin memoria: no se puede continuar")
            }
            Err(err) => anyhow::bail!("error de superficie: {err:?}"),
        };

        let surface_view = frame.texture.create_view(&Default::default());
        let hdr = self.gpu.hdr_frame();
        let swap = self.gpu.swap_frame(&surface_view);
        let mut encoder = self
            .gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("tlaxtrelom.frame"),
            });
        self.renderer.draw(
            &mut encoder,
            &hdr,
            &swap,
            stereo,
            self.cfg.dimension.mode.is_flat(),
        );
        self.gpu.queue.submit(Some(encoder.finish()));
        frame.present();
        Ok(false)
    }

    /// Captura la ventana como PNG. El target HDR del último frame sobrevive a
    /// `present()`, así que basta con repetir el tonemap sobre una textura
    /// legible: la imagen es exactamente lo que se ve, estéreo incluido.
    fn save_screenshot(&mut self, path: &std::path::Path) -> Result<()> {
        let shot = self.gpu.capture(&self.renderer)?;
        std::fs::write(path, &shot.png)
            .with_context(|| format!("no se pudo escribir la captura en {path:?}"))?;
        eprintln!(
            "[tlaxtrelom] captura {}x{} -> {path:?} ({} KiB)",
            shot.width,
            shot.height,
            shot.png.len() / 1024
        );
        Ok(())
    }

    fn emit_telemetry(&self) {
        let metrics = self.metrics.snapshot();
        let bci = self.fulldive.health();
        let xr = self.xr.stats();
        let geo = self.geometry.stats();
        eprintln!(
            "[tlaxtrelom] {metrics} | xr late={} scale={:.2} | \
             bci frames={} gaps={} artifacts={} last={}us max={}us rt={} pinned={} locked={} | \
             geo pages={} io={}B queue={}",
            xr.late_frames,
            self.xr.render_scale(),
            bci.frames,
            bci.gaps,
            bci.artifacts,
            bci.last_us,
            bci.max_us,
            bci.rt_scheduler,
            bci.pinned,
            bci.locked_memory,
            geo.pages_resident,
            geo.io_bytes,
            geo.io_queue_depth,
        );
    }

    fn resize(&mut self, width: u32, height: u32) {
        if self.gpu.resize(width, height) {
            self.xr.reset();
            if let Some(pacer) = &mut self.pacer {
                pacer.reset(Instant::now());
            }
        }
    }

    fn reset(&mut self) {
        self.world.reset();
        self.gate.reset();
        self.xr.reset();
        self.sim_accum = Duration::ZERO;
        self.last_frame = Instant::now();
    }

    fn set_paused(&mut self, paused: bool) {
        if self.paused == paused {
            return;
        }
        self.paused = paused;
        self.gate.reset();
        let now = Instant::now();
        self.last_frame = now;
        if let Some(pacer) = &mut self.pacer {
            pacer.reset(now);
        }
    }

    fn on_focus_lost(&mut self) {
        // Nunca dejar una intención ni teclas pegadas al perder foco
        self.input = InputState::default();
        self.gate.reset();
    }

    fn toggle_fullscreen(&mut self) {
        self.fullscreen = !self.fullscreen;
        if self.fullscreen {
            self.window
                .set_fullscreen(Some(Fullscreen::Borderless(None)));
        } else {
            self.window.set_fullscreen(None);
        }
    }

    // ── Editor de escenas ─────────────────────────────────────────────────────
    // La lógica vive en `tlaxtrelom_core::editor` (pura, testeable headless);
    // aquí solo se traducen eventos y se reenvía la malla horneada.

    fn sync_editor_mesh(&mut self) {
        let Some(editor) = &mut self.editor else {
            return;
        };
        if !editor.take_dirty() {
            return;
        }
        match editor.bake_preview() {
            Ok((vertices, indices, casters)) => {
                self.renderer
                    .replace_scene_mesh(&self.gpu.device, &vertices, &indices, casters);
                // Las luces no viajan en la malla: son uniforms, así que se
                // reenvían en cada rehornado (crear/borrar/mover/escalar).
                let lights = editor.doc().lights();
                self.renderer.set_lights(&lights);
                let cam = self.world.player.position;
                let casters = editor
                    .doc()
                    .caster_spheres(cam, tlaxtrelom_core::shadows::OMNI_MAX_CASTERS);
                self.renderer.update_omni_shadows(
                    &self.gpu.device,
                    &self.gpu.queue,
                    &lights,
                    &casters,
                );
            }
            Err(err) => eprintln!("[tlaxtrelom] aviso: edición no horneable: {err}"),
        }
    }

    /// Rayo de selección horizontal desde la cámara (sin pitch: los gizmos
    /// trabajan en el plano del suelo).
    fn camera_ray(&self) -> ([f32; 3], [f32; 3]) {
        let p = self.world.player.position;
        let (s, c) = self.world.player.yaw.sin_cos();
        ([p[0], p[1], p[2]], [s, 0.0, c])
    }

    fn editor_key(&mut self, key: &str) {
        if self.editor.is_none() {
            return;
        }
        // Captura de ruta primero: con la sesión de «guardar como» (`m`)
        // abierta, todo carácter imprimible va al nombre del archivo.
        if self.path_active() {
            if let Some(editor) = &mut self.editor {
                for ch in key.chars() {
                    editor.path_input(ch);
                }
            }
            self.refresh_title();
            return;
        }
        // Captura numérica: con una sesión abierta (`t`), los dígitos, el punto
        // y el signo van al búfer en vez de a las herramientas.
        if self.numeric_active() {
            if let Some(editor) = &mut self.editor {
                for ch in key.chars() {
                    editor.numeric_input(ch);
                }
            }
            self.refresh_title();
            return;
        }
        match key {
            // `g` de grupo, no `a`: esa la consume la locomoción WASD.
            "1" | "2" | "3" | "b" | "n" | "x" | "z" | "y" | "g" | "c" | "v" | "t" | "m" | "i"
            | "l" => {
                if let Some(editor) = &mut self.editor {
                    match key {
                        "1" => editor.set_mode(GizmoMode::Move),
                        "2" => editor.set_mode(GizmoMode::Rotate),
                        "3" => editor.set_mode(GizmoMode::Scale),
                        "b" => editor.cycle_brush(),
                        "n" => {
                            let p = self.world.player.position;
                            let (sin_yaw, cos_yaw) = self.world.player.yaw.sin_cos();
                            // Las primitivas planas se posan en el suelo; los
                            // sólidos, a la altura del pecho del jugador.
                            let y = match editor.brush() {
                                tlaxtrelom_core::scene::PrimitiveKind::Quad
                                | tlaxtrelom_core::scene::PrimitiveKind::Disc => 0.02,
                                _ => p[1].max(1.0),
                            };
                            editor.add_brush([p[0] + sin_yaw * 3.0, y, p[2] + cos_yaw * 3.0]);
                        }
                        "x" => {
                            editor.delete_selected();
                        }
                        "z" => {
                            editor.undo();
                        }
                        "y" => {
                            editor.redo();
                        }
                        "g" => {
                            editor.select_all();
                        }
                        "c" => {
                            let n = editor.copy_selection();
                            eprintln!("[tlaxtrelom] copiados {n} objeto(s) al portapapeles");
                        }
                        "v" => {
                            let n = editor.paste();
                            eprintln!("[tlaxtrelom] pegados {n} objeto(s)");
                        }
                        // `t` abre/avanza la entrada numérica sobre la selección.
                        "t" => match editor.begin_numeric() {
                            Some(_) => {}
                            None => {
                                eprintln!("[tlaxtrelom] selecciona algo antes de editar valores")
                            }
                        },
                        // `m` abre «guardar como»: se escribe la ruta y Enter salva.
                        "m" => editor.begin_path_edit(),
                        // `I` abre el mismo modal, pero la ruta es una fuente `.obj`.
                        "i" => editor.begin_import_edit(),
                        // `L` planta una luz frente al jugador, por encima del
                        // suelo y dentro del techo de `MAX_SCENE_LIGHTS`.
                        "l" => {
                            let p = self.world.player.position;
                            let (sin_yaw, cos_yaw) = self.world.player.yaw.sin_cos();
                            let at = [p[0] + sin_yaw * 3.0, p[1].max(1.6), p[2] + cos_yaw * 3.0];
                            if let Err(err) = editor.add_light(at) {
                                eprintln!("[tlaxtrelom] aviso: {err}");
                            }
                        }
                        _ => {}
                    }
                }
                self.sync_editor_mesh();
                self.refresh_title();
            }
            "o" => self.editor_save(),
            _ => {}
        }
    }

    fn numeric_active(&self) -> bool {
        self.editor
            .as_ref()
            .is_some_and(|editor| editor.numeric_field().is_some())
    }

    fn path_active(&self) -> bool {
        self.editor
            .as_ref()
            .is_some_and(|editor| editor.path_active())
    }

    /// Algún modal de texto abierto (numérico `t` o de ruta `m`): silencia la
    /// locomoción para que las tecleadas vayan al búfer.
    fn editor_modal_active(&self) -> bool {
        self.editor
            .as_ref()
            .is_some_and(|editor| editor.numeric_field().is_some() || editor.path_active())
    }

    /// Enter en cualquier modal: la ruta se aplica y salva (`m`) o importa (`i`);
    /// el número se aplica a la selección (`t`).
    fn editor_modal_enter(&mut self) {
        if self.path_active() {
            self.editor_path_enter();
        } else {
            self.editor_numeric_commit();
        }
    }

    /// Retroceso en cualquier modal.
    fn editor_modal_backspace(&mut self) {
        if self.path_active() {
            if let Some(editor) = &mut self.editor {
                if editor.path_backspace() {
                    self.refresh_title();
                }
            }
        } else {
            self.editor_numeric_backspace();
        }
    }

    /// Esc cancela el modal abierto sin salir; devuelve `true` si lo consumió.
    fn editor_modal_cancel(&mut self) -> bool {
        if !self.editor_modal_active() {
            return false;
        }
        if let Some(editor) = &mut self.editor {
            if editor.path_active() {
                editor.path_cancel();
            } else {
                editor.numeric_cancel();
            }
        }
        self.refresh_title();
        true
    }

    /// Enter sobre el modal de ruta: si lo abrió `I` se importa la fuente, si
    /// no la ruta es el destino de `o` y se salva en el acto.
    fn editor_path_enter(&mut self) {
        let importing = self
            .editor
            .as_ref()
            .is_some_and(|editor| editor.path_is_import());
        if importing {
            self.editor_path_import();
        } else {
            self.editor_path_commit_and_save();
        }
    }

    /// Enter con el modal de importación: la ruta tecleada es un `.obj` a leer.
    fn editor_path_import(&mut self) {
        let path = match &mut self.editor {
            Some(editor) => match editor.path_take() {
                Some(path) => path,
                None => {
                    eprintln!("[tlaxtrelom] ruta vacía: escribe un .obj o Esc cancela");
                    self.refresh_title();
                    return;
                }
            },
            None => return,
        };
        self.import_obj_at(std::path::Path::new(&path));
        self.refresh_title();
    }

    /// Aplica la ruta tecleada como nuevo destino de `o` y salva ahí en el acto.
    fn editor_path_commit_and_save(&mut self) {
        let path = match &mut self.editor {
            Some(editor) => match editor.path_commit() {
                Some(path) => path,
                None => {
                    eprintln!("[tlaxtrelom] ruta vacía: escribe un nombre o Esc cancela");
                    self.refresh_title();
                    return;
                }
            },
            None => return,
        };
        self.save_doc_to(&path);
        self.refresh_title();
    }

    /// Lee `path` como Wavefront y lo añade al documento frente al jugador. Un
    /// OBJ roto o no horneable es un aviso: la escena y el undo quedan intactos.
    fn import_obj_at(&mut self, path: &std::path::Path) {
        let p = self.world.player.position;
        let (sin_yaw, cos_yaw) = self.world.player.yaw.sin_cos();
        let placement = [p[0] + sin_yaw * 3.0, p[1].max(1.0), p[2] + cos_yaw * 3.0];
        let result = match &mut self.editor {
            Some(editor) => read_obj(path).and_then(|mesh| editor.add_mesh(mesh, placement)),
            None => return,
        };
        match result {
            Ok(idx) => eprintln!(
                "[tlaxtrelom] importado {} como objeto {idx}",
                path.display()
            ),
            Err(err) => eprintln!("[tlaxtrelom] importación rechazada: {err:#}"),
        }
        self.sync_editor_mesh();
    }

    /// Enter con sesión numérica abierta: aplica el valor y rehornear.
    fn editor_numeric_commit(&mut self) -> bool {
        let applied = self
            .editor
            .as_mut()
            .is_some_and(|editor| editor.numeric_commit());
        if applied {
            self.sync_editor_mesh();
        } else if self.numeric_active() {
            let rejected = self
                .editor
                .as_ref()
                .and_then(|editor| editor.numeric_buffer())
                .is_some_and(|buf| !buf.is_empty());
            if rejected {
                eprintln!("[tlaxtrelom] valor fuera de rango, se descarta (Esc cancela)");
            }
        }
        self.refresh_title();
        applied
    }

    /// Retroceso con sesión numérica abierta: quita el último dígito.
    fn editor_numeric_backspace(&mut self) {
        if let Some(editor) = &mut self.editor {
            if editor.numeric_backspace() {
                self.refresh_title();
            }
        }
    }

    /// Esc con sesión numérica abierta: cancela sin tocar la escena. Devuelve
    /// `true` si la cancelación fue consumida por el editor (no hay que salir).
    /// Título dinámico: revela el modal abierto y su búfer, ya que el motor no
    /// tiene HUD de texto. Base estática en modo edición + sufijo de la sesión.
    fn refresh_title(&self) {
        if !self.cfg.edit {
            return;
        }
        let base = "Tlaxtrelom Engine — editor de escenas";
        let title = match &self.editor {
            Some(editor) => match editor.numeric_field() {
                Some(field) => {
                    let buf = editor.numeric_buffer().unwrap_or("");
                    format!(
                        "{base} · {label}: {buf}▏  (Enter aplica · Esc cancela)",
                        label = field.label()
                    )
                }
                None => match editor.path_buffer() {
                    Some(buf) if editor.path_is_import() => {
                        format!("{base} · importar .obj: {buf}▏  (Enter importa · Esc cancela)")
                    }
                    Some(buf) => {
                        format!("{base} · guardar como: {buf}▏  (Enter salva · Esc cancela)")
                    }
                    None => base.to_string(),
                },
            },
            None => base.to_string(),
        };
        self.window.set_title(&title);
    }

    /// Escribe el documento en `path` e informa. Usado por `o` y por «guardar
    /// como» (`m`).
    fn save_doc_to(&self, path: &std::path::Path) {
        let Some(editor) = &self.editor else {
            return;
        };
        match editor.doc().save_file(path) {
            Ok(()) => eprintln!(
                "[tlaxtrelom] escena guardada en {} (digest {:016x})",
                path.display(),
                editor.doc().digest()
            ),
            Err(err) => eprintln!("[tlaxtrelom] no se pudo guardar: {err:#}"),
        }
    }

    fn editor_save(&mut self) {
        let Some(editor) = &self.editor else {
            return;
        };
        let path = editor.effective_save_path();
        self.save_doc_to(&path);
    }

    fn editor_right_press(&mut self, additive: bool) {
        let (origin, dir) = self.camera_ray();
        if let Some(editor) = &mut self.editor {
            let hit = editor.pick(origin, dir);
            if editor.press_select(hit, additive) {
                editor.begin_stroke();
            }
            self.sync_editor_mesh();
        }
    }

    fn editor_right_release(&mut self) {
        if let Some(editor) = &mut self.editor {
            editor.end_stroke();
        }
    }

    fn editor_stroke(&mut self, dx: f32, dy: f32) {
        if self.editor.is_none() {
            return;
        }
        let yaw = self.world.player.yaw;
        if let Some(editor) = &mut self.editor {
            editor.stroke(dx, dy, yaw);
        }
        self.sync_editor_mesh();
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Integración con winit 0.30
// ─────────────────────────────────────────────────────────────────────────────

struct App {
    cfg: Config,
    engine: Option<Engine>,
}

impl App {
    fn new(cfg: Config) -> Self {
        Self { cfg, engine: None }
    }

    fn window_title(&self) -> &'static str {
        if self.cfg.edit {
            return "Tlaxtrelom Engine — editor de escenas";
        }
        match self.cfg.mode {
            RunMode::Windowed => "Tlaxtrelom Engine — runtime VR/FullDive",
            RunMode::StereoPreview => "Tlaxtrelom Engine — preview estéreo",
            RunMode::Headless => "Tlaxtrelom Engine — headless",
        }
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.engine.is_some() {
            return;
        }

        let attrs = Window::default_attributes()
            .with_title(self.window_title())
            .with_inner_size(winit::dpi::LogicalSize::new(1280.0, 720.0))
            .with_min_inner_size(winit::dpi::LogicalSize::new(320.0, 240.0));

        let window = match event_loop.create_window(attrs) {
            Ok(window) => Arc::new(window),
            Err(err) => {
                eprintln!("[tlaxtrelom] no se pudo crear la ventana: {err}");
                event_loop.exit();
                return;
            }
        };

        match Engine::new(window, self.cfg.clone()) {
            Ok(engine) => {
                eprintln!(
                    "[tlaxtrelom] inicio modo={:?} xr={:?} fps={} sim={}Hz",
                    self.cfg.mode,
                    engine.xr.config().mode,
                    self.cfg.target_fps,
                    self.cfg.sim_hz
                );
                self.engine = Some(engine);
            }
            Err(err) => {
                eprintln!("[tlaxtrelom] init falló: {err:#}");
                event_loop.exit();
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                if let Some(engine) = &mut self.engine {
                    engine.resize(size.width, size.height);
                }
            }
            WindowEvent::Focused(false) => {
                if let Some(engine) = &mut self.engine {
                    engine.on_focus_lost();
                }
            }
            WindowEvent::Occluded(occluded) => {
                if let Some(engine) = &mut self.engine {
                    engine.set_paused(occluded);
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let pressed = event.state == ElementState::Pressed;
                if pressed {
                    match &event.logical_key {
                        Key::Named(NamedKey::Escape) => {
                            let cancelled = match &mut self.engine {
                                Some(engine) => engine.editor_modal_cancel(),
                                None => false,
                            };
                            if !cancelled {
                                event_loop.exit();
                            }
                        }
                        Key::Named(NamedKey::Enter) => {
                            if let Some(engine) = &mut self.engine {
                                engine.editor_modal_enter();
                            }
                        }
                        Key::Named(NamedKey::Backspace) => {
                            if let Some(engine) = &mut self.engine {
                                engine.editor_modal_backspace();
                            }
                        }
                        Key::Named(NamedKey::F2) => {
                            if let Some(engine) = &mut self.engine {
                                let frame = engine.frame_id;
                                let path =
                                    std::path::PathBuf::from(format!("captura-{frame:06}.png"));
                                if let Err(err) = engine.save_screenshot(&path) {
                                    eprintln!("[tlaxtrelom] aviso: {err:#}");
                                }
                            }
                        }
                        Key::Named(NamedKey::Tab) => {
                            if let Some(engine) = &mut self.engine {
                                if let Some(editor) = &mut engine.editor {
                                    editor.select_next();
                                }
                                engine.sync_editor_mesh();
                            }
                        }
                        Key::Character(text) => match text.as_str() {
                            "p" | "P" => {
                                if let Some(engine) = &mut self.engine {
                                    let paused = !engine.paused;
                                    engine.set_paused(paused);
                                }
                            }
                            "r" | "R" => {
                                if let Some(engine) = &mut self.engine {
                                    engine.reset();
                                }
                            }
                            "f" | "F" => {
                                if let Some(engine) = &mut self.engine {
                                    engine.toggle_fullscreen();
                                }
                            }
                            _ => {
                                // Teclas del editor (1/2/3/n/b/x/z/o); no-op
                                // fuera de --edit.
                                if let Some(engine) = &mut self.engine {
                                    engine.editor_key(&text.to_lowercase());
                                }
                            }
                        },
                        _ => {}
                    }
                }

                // Control interactivo de navegación WASD / Flechas / Espacio /
                // Shift. Se silencia con un modal del editor abierto (entrada
                // numérica `t` o de ruta `m`): las letras van al búfer, no a la
                // locomoción.
                if let Some(engine) = &mut self.engine {
                    if !engine.editor_modal_active() {
                        match &event.logical_key {
                            Key::Character(text) => match text.to_lowercase().as_str() {
                                "w" => engine.input.forward = pressed,
                                "s" => engine.input.backward = pressed,
                                "a" => engine.input.left = pressed,
                                "d" => engine.input.right = pressed,
                                "q" => engine.input.turn_left = pressed,
                                "e" => engine.input.turn_right = pressed,
                                _ => {}
                            },
                            Key::Named(NamedKey::ArrowUp) => engine.input.forward = pressed,
                            Key::Named(NamedKey::ArrowDown) => engine.input.backward = pressed,
                            Key::Named(NamedKey::ArrowLeft) => engine.input.turn_left = pressed,
                            Key::Named(NamedKey::ArrowRight) => engine.input.turn_right = pressed,
                            Key::Named(NamedKey::Shift) => engine.input.sprint = pressed,
                            Key::Named(NamedKey::Space) => engine.input.action = pressed,
                            _ => {}
                        }
                    }
                }
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                if let Some(engine) = &mut self.engine {
                    engine.input.shift_down = modifiers.state().shift_key();
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if let Some(engine) = &mut self.engine {
                    let pressed = state == ElementState::Pressed;
                    if button == MouseButton::Left {
                        engine.input.mouse_down = pressed;
                    } else if button == MouseButton::Right {
                        engine.input.right_down = pressed;
                        if pressed {
                            let additive = engine.input.shift_down;
                            engine.editor_right_press(additive);
                        } else {
                            engine.editor_right_release();
                        }
                    }
                    if !engine.input.mouse_down && !engine.input.right_down {
                        engine.input.last_cursor = None;
                    }
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                if let Some(engine) = &mut self.engine {
                    if engine.input.mouse_down || engine.input.right_down {
                        if let Some((last_x, last_y)) = engine.input.last_cursor {
                            let dx = (position.x - last_x) as f32;
                            if engine.input.mouse_down {
                                // Giro horizontal relativo al arrastrar con el
                                // botón izquierdo.
                                engine.input.mouse_yaw_delta += dx * 0.003;
                            }
                            if engine.input.right_down {
                                // Gizmo del editor: arrastre vertical también.
                                let dy = (position.y - last_y) as f32;
                                engine.editor_stroke(dx, dy);
                            }
                        }
                        engine.input.last_cursor = Some((position.x, position.y));
                    }
                }
            }
            WindowEvent::RedrawRequested => {
                let Some(engine) = &mut self.engine else {
                    return;
                };
                match engine.tick() {
                    Ok(()) => engine.consecutive_errors = 0,
                    Err(err) => {
                        engine.metrics.record_error();
                        engine.consecutive_errors = engine.consecutive_errors.saturating_add(1);
                        eprintln!(
                            "[tlaxtrelom] tick falló ({}/{}): {err:#}",
                            engine.consecutive_errors, engine.cfg.max_consecutive_errors
                        );
                        if engine.consecutive_errors >= engine.cfg.max_consecutive_errors {
                            event_loop.exit();
                        }
                    }
                }

                // `--screenshot`: deja estabilizar dos frames (la escena y, con
                // `--edit`, el horneado del editor) y se apaga tras escribir.
                if let Some(path) = engine.cfg.screenshot.clone() {
                    if engine.frame_id >= 2 {
                        engine.cfg.screenshot = None;
                        if let Err(err) = engine.save_screenshot(&path) {
                            eprintln!("[tlaxtrelom] error: {err:#}");
                        }
                        event_loop.exit();
                    }
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let Some(engine) = &self.engine else {
            event_loop.exit();
            return;
        };
        engine.window.request_redraw();
        match engine.next_deadline() {
            Some(deadline) if !engine.paused => {
                event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
            }
            _ => event_loop.set_control_flow(ControlFlow::Poll),
        }
    }
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();

    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{HELP}");
        return Ok(());
    }
    if args.iter().any(|a| a == "-V" || a == "--version") {
        println!(
            "tlaxtrelom {VERSION} — Tlaxtrelom Engine ({})",
            std::env::consts::OS
        );
        return Ok(());
    }
    if args.iter().any(|a| a == "--probe") {
        for line in renderer::probe()? {
            println!("{line}");
        }
        return Ok(());
    }

    let mut cfg = Config::parse(args.into_iter().skip(1))?;
    cfg.apply_xr_to_fps();
    cfg.validate()?;

    if cfg.mode.is_headless() {
        let report = selftest(&cfg)?;
        if cfg.json {
            print!("{}", report.to_json());
        } else {
            println!("{report}");
        }
        if !report.is_ok() {
            std::process::exit(2);
        }
        return Ok(());
    }

    let event_loop =
        EventLoop::new().map_err(|e| anyhow::anyhow!("no se pudo crear el event loop: {e}"))?;
    event_loop.set_control_flow(ControlFlow::Poll);
    let mut app = App::new(cfg);
    event_loop
        .run_app(&mut app)
        .map_err(|e| anyhow::anyhow!("event loop terminó con error: {e}"))?;
    Ok(())
}
