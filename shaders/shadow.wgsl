// SPDX-License-Identifier: MIT
// Copyright (c) 2026 angiraulene1-create
//
// Pase de sombras: la escena vista desde la key light.
//
// Solo escribe profundidad, así que no hay fragment ni target de color. La
// trampa del diseño está en `view_proj`: en este pase el uniform lleva la
// matriz del volumen de luz (módulo `shadows` del Rust) en lugar de la de la
// cámara, que es justo lo que permite reutilizar los mismos búferes de vértices
// y la misma disposición de unión que el shader de escena.

struct SceneUniforms {
    view_proj: mat4x4<f32>,
};

@group(0) @binding(0) var<uniform> scene: SceneUniforms;

@vertex
fn vs_main(@location(0) position: vec3<f32>) -> @builtin(position) vec4<f32> {
    return scene.view_proj * vec4<f32>(position, 1.0);
}
