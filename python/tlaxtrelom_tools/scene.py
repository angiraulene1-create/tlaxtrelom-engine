# SPDX-License-Identifier: MIT
# Copyright (c) 2026 angiraulene1-create
"""Formato TLXSC (`.tlxscene`) en Python puro.

Espejo exacto de `crates/tlaxtrelom-core/src/scene.rs`: cabecera de 8 bytes
(magic `TLXS`, versión, recuento), registros de 52 bytes y pie FNV-1a. Un
escenario de herramientas —generación por lotes, verificación en CI— puede
producir y validar archivos sin compilar Rust, y el fixture dorado compartido
(cubo en `[1.0, 2.5, -3.0]`, escala `[2.0, 2.0, 0.5]`) garantiza que ambos
parsers ven los mismos bytes.
"""

from __future__ import annotations

import struct
from dataclasses import dataclass, field
from pathlib import Path

TLXSC_MAGIC = 0x5358_4C54  # "TLXS" en little-endian
TLXSC_VERSION = 1
MAX_SCENE_OBJECTS = 4096

_HEADER = struct.Struct("<IHH")
_RECORD = struct.Struct("<BBBB12f")  # kind + 3 pad + position/rotation/scale/color
_FOOTER = struct.Struct("<Q")

KIND_NAMES = ("cube", "quad", "disc", "pyramid")
KIND_CODES = {name: i for i, name in enumerate(KIND_NAMES)}


class SceneError(ValueError):
    """Documento inválido: magic, versión, longitud, rangos o digest."""


def fnv1a64(data: bytes) -> int:
    """FNV-1a de 64 bits, el mismo offset basis y primerio que la HAL."""
    h = 0xCBF2_9CE4_8422_2325
    for byte in data:
        h = ((h ^ byte) * 0x100_0000_01B3) & 0xFFFF_FFFF_FFFF_FFFF
    return h


@dataclass
class SceneObject:
    kind: int
    position: tuple[float, float, float]
    rotation: tuple[float, float, float] = (0.0, 0.0, 0.0)
    scale: tuple[float, float, float] = (1.0, 1.0, 1.0)
    color: tuple[float, float, float] = (0.5, 0.5, 0.5)

    def validate(self) -> None:
        if not 0 <= self.kind < len(KIND_NAMES):
            raise SceneError(f"primitiva inválida {self.kind}")
        for name, triple in (
            ("position", self.position),
            ("rotation", self.rotation),
            ("scale", self.scale),
            ("color", self.color),
        ):
            if len(triple) != 3 or not all(isinstance(x, float) for x in triple):
                raise SceneError(f"{name} debe ser tres f32")
            if any(x != x or x in (float("inf"), float("-inf")) for x in triple):
                raise SceneError(f"{name} no es finito")
        if any(abs(x) > 1e5 for x in self.position):
            raise SceneError("posición fuera de ±100 km")
        if not all(0.001 <= s <= 1000.0 for s in self.scale):
            raise SceneError("escala fuera de [0.001, 1000]")
        if not all(0.0 <= c <= 4.0 for c in self.color):
            raise SceneError("color fuera de [0, 4]")


@dataclass
class SceneDocument:
    objects: list[SceneObject] = field(default_factory=list)

    def validate(self) -> None:
        if len(self.objects) > MAX_SCENE_OBJECTS:
            raise SceneError(f"demasiados objetos: {len(self.objects)}")
        for i, obj in enumerate(self.objects):
            try:
                obj.validate()
            except SceneError as exc:
                raise SceneError(f"objeto {i}: {exc}") from exc

    def _body(self) -> bytes:
        """Bytes canónicos previos al pie: cabecera + registros."""
        self.validate()
        out = bytearray(_HEADER.pack(TLXSC_MAGIC, TLXSC_VERSION, len(self.objects)))
        for obj in self.objects:
            floats = [
                *obj.position,
                *obj.rotation,
                *obj.scale,
                *obj.color,
            ]
            out += struct.pack("<BBBB12f", obj.kind, 0, 0, 0, *[f32(x) for x in floats])
        return bytes(out)

    def to_bytes(self) -> bytes:
        """Archivo completo: cuerpo canónico + pie FNV-1a."""
        body = self._body()
        return body + _FOOTER.pack(fnv1a64(body))

    def digest(self) -> int:
        """Hash del archivo completo (cuerpo + pie), igual que Rust."""
        return fnv1a64(self.to_bytes())

    def save_file(self, path: str | Path) -> None:
        Path(path).write_bytes(self.to_bytes())


def f32(value: float) -> float:
    """Corta a la precisión del `f32` del motor: el archivo guarda bits
    IEEE-754 simple, no doble."""
    return struct.unpack("<f", struct.pack("<f", value))[0]


def load(data: bytes) -> SceneDocument:
    """Valida contenedor y pie, y devuelve el documento."""
    if len(data) < _HEADER.size + _FOOTER.size:
        raise SceneError("archivo TLXSC demasiado corto")
    magic, version, count = _HEADER.unpack_from(data, 0)
    if magic != TLXSC_MAGIC:
        raise SceneError(f"magic inválido 0x{magic:08x} (se esperaba TLXSC)")
    if version != TLXSC_VERSION:
        raise SceneError(f"versión no soportada: {version}")
    if count > MAX_SCENE_OBJECTS:
        raise SceneError(f"recuento imposible: {count}")
    expected = _HEADER.size + count * _RECORD.size + _FOOTER.size
    if len(data) != expected:
        raise SceneError(f"longitud incoherente: {len(data)} B, se esperaban {expected}")
    body = data[: len(data) - _FOOTER.size]
    (stored,) = _FOOTER.unpack_from(data, len(data) - _FOOTER.size)
    if stored != fnv1a64(body):
        raise SceneError("digest TLXSC no coincide: archivo truncado o alterado")

    objects = []
    for i in range(count):
        rec = _RECORD.unpack_from(body, _HEADER.size + i * _RECORD.size)
        kind, pad0, pad1, pad2 = rec[:4]
        if (pad0, pad1, pad2) != (0, 0, 0):
            raise SceneError(f"objeto {i}: bytes reservados distintos de cero")
        values = list(rec[4:])
        if any(v != v or v in (float("inf"), float("-inf")) for v in values):
            raise SceneError(f"objeto {i}: valor no finito")
        obj = SceneObject(
            kind=kind,
            position=tuple(values[0:3]),
            rotation=tuple(values[3:6]),
            scale=tuple(values[6:9]),
            color=tuple(values[9:12]),
        )
        try:
            obj.validate()
        except SceneError as exc:
            raise SceneError(f"objeto {i} fuera de rango: {exc}") from exc
        objects.append(obj)
    return SceneDocument(objects)


def load_file(path: str | Path) -> SceneDocument:
    return load(Path(path).read_bytes())


# ── Fixture dorado compartido con Rust (scene::tests::golden_fixture_digest) ──

GOLDEN_DIGEST = 0xB9D5_7523_B875_DA53


def golden_scene() -> SceneDocument:
    return SceneDocument(
        [
            SceneObject(
                kind=KIND_CODES["cube"],
                position=(1.0, 2.5, -3.0),
                rotation=(0.0, 0.0, 0.0),
                scale=(2.0, 2.0, 0.5),
                color=(0.25, 0.5, 0.75),
            )
        ]
    )


def starter_scene() -> SceneDocument:
    """Espejo de `SceneDocument::starter()` del motor."""
    half = f32(1.5707963267948966)  # π/2
    return SceneDocument(
        [
            SceneObject(
                kind=KIND_CODES["quad"],
                position=(0.0, 0.0, 8.0),
                rotation=(-half, 0.0, 0.0),
                scale=(24.0, 24.0, 1.0),
                color=(0.05, 0.09, 0.14),
            ),
            SceneObject(
                kind=KIND_CODES["cube"],
                position=(0.0, 1.0, 8.0),
                scale=(2.0, 2.0, 2.0),
                color=(0.08, 0.65, 0.85),
            ),
            SceneObject(
                kind=KIND_CODES["disc"],
                position=(-3.0, 0.02, 10.0),
                rotation=(-half, 0.0, 0.0),
                scale=(2.4, 2.4, 1.0),
                color=(0.95, 0.45, 0.12),
            ),
            SceneObject(
                kind=KIND_CODES["pyramid"],
                position=(3.0, 0.0, 11.0),
                scale=(2.0, 2.0, 2.0),
                color=(0.15, 0.85, 0.40),
            ),
        ]
    )


def summary(doc: SceneDocument) -> dict[str, object]:
    """Resumen para las tools de CI: recuento, primitivas y digest."""
    return {
        "objects": len(doc.objects),
        "kinds": [KIND_NAMES[o.kind] for o in doc.objects],
        "digest": f"{doc.digest():016x}",
    }
