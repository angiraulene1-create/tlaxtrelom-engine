# SPDX-License-Identifier: MIT
# Copyright (c) 2026 angiraulene1-create
"""Formato TLXSC (`.tlxscene`) en Python puro.

Espejo exacto de `crates/tlaxtrelom-core/src/scene.rs`: cabecera de 8 bytes
(magic `TLXS`, versión, recuento), registros de 52 bytes (kind + `mesh_index` +
reservado + 12 `f32`), tabla de mallas importadas y pie FNV-1a. Un escenario de
herramientas —generación por lotes, verificación en CI— puede producir y validar
archivos sin compilar Rust, y el fixture dorado compartido (cubo en
`[1.0, 2.5, -3.0]`, escala `[2.0, 2.0, 0.5]`) garantiza que ambos parsers ven
los mismos bytes.

La v2 añade geometría externa: los objetos `mesh` instanician una malla del
pool por índice. El radio de cada malla es derivable, así que no se escribe: se
recalcula al cargar, igual que en Rust.

Las luces editables tampoco suben la versión: `light` ocupa el `kind` 8 dentro
del mismo registro, con el color como radiancia y la escala como alcance. El
techo de `MAX_SCENE_LIGHTS` es el del bloque de uniforms del shader.
"""

from __future__ import annotations

import math
import struct
from dataclasses import dataclass, field
from pathlib import Path

TLXSC_MAGIC = 0x5358_4C54  # "TLXS" en little-endian
TLXSC_VERSION = 2
MAX_SCENE_OBJECTS = 4096
# Techo del índice de pool y del recuento de vértices/índices: `u16`.
MAX_U16 = 0xFFFF

_HEADER = struct.Struct("<IHH")
_RECORD = struct.Struct("<BHB12f")  # kind + mesh_index + reservado + 12 f32
_MESH_COUNT = struct.Struct("<H")  # mallas del pool
_MESH_HEADER = struct.Struct("<HH")  # recuento de vértices + de índices
_MESH_VERTEX = struct.Struct("<9f")  # posición + normal + color base
_FOOTER = struct.Struct("<Q")

KIND_NAMES = (
    "cube",
    "quad",
    "disc",
    "pyramid",
    "sphere",
    "cylinder",
    "cone",
    "mesh",
    "light",
)
KIND_CODES = {name: i for i, name in enumerate(KIND_NAMES)}
MESH_KIND = KIND_CODES["mesh"]
LIGHT_KIND = KIND_CODES["light"]
#: Techo del bloque de uniforms del shader: más luces no caben en la GPU.
MAX_SCENE_LIGHTS = 4


class SceneError(ValueError):
    """Documento inválido: magic, versión, longitud, rangos o digest."""


def fnv1a64(data: bytes) -> int:
    """FNV-1a de 64 bits, el mismo offset basis y primerio que la HAL."""
    h = 0xCBF2_9CE4_8422_2325
    for byte in data:
        h = ((h ^ byte) * 0x100_0000_01B3) & 0xFFFF_FFFF_FFFF_FFFF
    return h


def f32(value: float) -> float:
    """Corta a la precisión del `f32` del motor: el archivo guarda bits
    IEEE-754 simple, no doble."""
    return struct.unpack("<f", struct.pack("<f", value))[0]


def _finite(*values: float) -> bool:
    return all(v == v and v not in (float("inf"), float("-inf")) for v in values)


@dataclass
class SceneObject:
    kind: int
    position: tuple[float, float, float]
    rotation: tuple[float, float, float] = (0.0, 0.0, 0.0)
    scale: tuple[float, float, float] = (1.0, 1.0, 1.0)
    color: tuple[float, float, float] = (0.5, 0.5, 0.5)
    #: Índice en el pool de mallas del documento. Solo significa algo para
    #: `mesh`; las primitivas procedurales lo llevan a cero.
    mesh_index: int = 0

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
            if not _finite(*triple):
                raise SceneError(f"{name} no es finito")
        if any(abs(x) > 1e5 for x in self.position):
            raise SceneError("posición fuera de ±100 km")
        if not all(0.001 <= s <= 1000.0 for s in self.scale):
            raise SceneError("escala fuera de [0.001, 1000]")
        if not all(0.0 <= c <= 4.0 for c in self.color):
            raise SceneError("color fuera de [0, 4]")
        if not 0 <= self.mesh_index <= MAX_U16:
            raise SceneError(f"mesh_index inválido {self.mesh_index}")
        if self.kind == LIGHT_KIND and not any(c > 0.0 for c in self.color):
            raise SceneError("luz sin radiancia: el color debe tener algún canal positivo")


@dataclass
class ImportedMesh:
    """Geometría local (espacio del objeto) de un objeto `mesh`.

    `vertices` son ternas `(posición, normal, color)` y `indices` triángulos
    planos sobre ellas.
    """

    vertices: list[tuple[tuple[float, float, float], tuple[float, float, float], tuple[float, float, float]]]
    indices: list[int]

    @property
    def radius(self) -> float:
        """Bounding sphere local: máxima distancia al origen de las posiciones."""
        return max(
            (math.sqrt(x * x + y * y + z * z) for (x, y, z), _, _ in self.vertices),
            default=0.0,
        )

    def validate(self) -> None:
        if not self.vertices:
            raise SceneError("malla importada vacía")
        if len(self.vertices) > MAX_U16:
            raise SceneError(
                f"malla importada de {len(self.vertices)} vértices supera el presupuesto u16"
            )
        if len(self.indices) % 3 != 0:
            raise SceneError(
                f"malla importada con {len(self.indices)} índices: no son triángulos completos"
            )
        if not self.radius > 0.0 or not _finite(self.radius):
            raise SceneError(f"radio de malla inválido: {self.radius}")
        for pos, normal, color in self.vertices:
            if not _finite(*pos, *normal, *color):
                raise SceneError("malla importada con vértice no finito")
        n = len(self.vertices)
        if any(not 0 <= k < n for k in self.indices):
            raise SceneError("malla importada con índice fuera de rango")


@dataclass
class SceneDocument:
    objects: list[SceneObject] = field(default_factory=list)
    meshes: list[ImportedMesh] = field(default_factory=list)

    def validate(self) -> None:
        if len(self.objects) > MAX_SCENE_OBJECTS:
            raise SceneError(f"demasiados objetos: {len(self.objects)}")
        if len(self.meshes) > MAX_U16:
            raise SceneError(f"demasiadas mallas importadas: {len(self.meshes)}")
        lights = sum(1 for o in self.objects if o.kind == LIGHT_KIND)
        if lights > MAX_SCENE_LIGHTS:
            raise SceneError(
                f"demasiadas luces: {lights} (el shader admite {MAX_SCENE_LIGHTS})"
            )
        for i, mesh in enumerate(self.meshes):
            try:
                mesh.validate()
            except SceneError as exc:
                raise SceneError(f"malla importada {i} inválida: {exc}") from exc
        for i, obj in enumerate(self.objects):
            try:
                obj.validate()
            except SceneError as exc:
                raise SceneError(f"objeto {i}: {exc}") from exc
            if obj.kind == MESH_KIND and obj.mesh_index >= len(self.meshes):
                raise SceneError(
                    f"objeto {i}: mesh_index {obj.mesh_index} fuera del pool "
                    f"({len(self.meshes)} mallas)"
                )

    def lights(self) -> list[dict[str, object]]:
        """Las luces del documento, en el orden y con el techo que vería el shader.

        `range` sale de la escala del objeto (`scale_max` en Rust): escalar una
        luz con el gizmo ensancha su alcance, no su marcador.
        """
        out: list[dict[str, object]] = []
        for obj in self.objects:
            if obj.kind != LIGHT_KIND:
                continue
            if len(out) == MAX_SCENE_LIGHTS:
                break
            out.append(
                {
                    "position": tuple(f32(x) for x in obj.position),
                    "color": tuple(f32(x) for x in obj.color),
                    "range": max(f32(x) for x in obj.scale),
                }
            )
        return out

    def _body(self) -> bytes:
        """Bytes canónicos previos al pie: cabecera, registros y tabla de mallas."""
        self.validate()
        out = bytearray(_HEADER.pack(TLXSC_MAGIC, TLXSC_VERSION, len(self.objects)))
        for obj in self.objects:
            # `mesh_index` solo significa algo para `mesh`; lo demás se escribe
            # a cero para que el registro sea canónico.
            idx = obj.mesh_index if obj.kind == MESH_KIND else 0
            floats = [
                *obj.position,
                *obj.rotation,
                *obj.scale,
                *obj.color,
            ]
            out += _RECORD.pack(obj.kind, idx, 0, *[f32(x) for x in floats])
        out += _MESH_COUNT.pack(len(self.meshes))
        for mesh in self.meshes:
            out += _MESH_HEADER.pack(len(mesh.vertices), len(mesh.indices))
            for pos, normal, color in mesh.vertices:
                out += _MESH_VERTEX.pack(*[f32(x) for x in (*pos, *normal, *color)])
            for k in mesh.indices:
                out += struct.pack("<H", k)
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
    body = data[: len(data) - _FOOTER.size]
    if len(body) < _HEADER.size + count * _RECORD.size:
        raise SceneError(
            f"longitud incoherente: {len(data)} B, cuerpo más corto que sus {count} registros"
        )
    (stored,) = _FOOTER.unpack_from(data, len(data) - _FOOTER.size)
    if stored != fnv1a64(body):
        raise SceneError("digest TLXSC no coincide: archivo truncado o alterado")

    objects = []
    for i in range(count):
        rec = _RECORD.unpack_from(body, _HEADER.size + i * _RECORD.size)
        kind, mesh_index, reserved = rec[0], rec[1], rec[2]
        if reserved != 0:
            raise SceneError(f"objeto {i}: byte reservado distinto de cero (no canónico)")
        values = list(rec[3:])
        if not _finite(*values):
            raise SceneError(f"objeto {i}: valor no finito")
        if not 0 <= kind < len(KIND_NAMES):
            raise SceneError(f"objeto {i}: primitiva inválida {kind}")
        obj = SceneObject(
            kind=kind,
            mesh_index=mesh_index,
            position=tuple(values[0:3]),
            rotation=tuple(values[3:6]),
            scale=tuple(values[6:9]),
            color=tuple(values[9:12]),
        )
        try:
            obj.validate()
        except SceneError as exc:
            raise SceneError(f"objeto {i} fuera de rango: {exc}") from exc
        if obj.kind != MESH_KIND and obj.mesh_index != 0:
            raise SceneError(
                f"objeto {i}: mesh_index {obj.mesh_index} en primitiva "
                f"{KIND_NAMES[obj.kind]} no importada"
            )
        objects.append(obj)

    cur = _HEADER.size + count * _RECORD.size
    if cur + _MESH_COUNT.size > len(body):
        raise SceneError("TLXSC truncado: falta la tabla de mallas")
    (mesh_count,) = _MESH_COUNT.unpack_from(body, cur)
    cur += _MESH_COUNT.size
    meshes = []
    for mi in range(mesh_count):
        if cur + _MESH_HEADER.size > len(body):
            raise SceneError(f"TLXSC truncado en la cabecera de la malla {mi}")
        nv, ni = _MESH_HEADER.unpack_from(body, cur)
        cur += _MESH_HEADER.size
        vbytes = nv * _MESH_VERTEX.size
        ibytes = ni * 2
        if cur + vbytes + ibytes > len(body):
            raise SceneError(f"TLXSC truncado en la malla {mi}")
        vertices = []
        for v in range(nv):
            f = _MESH_VERTEX.unpack_from(body, cur + v * _MESH_VERTEX.size)
            vertices.append(
                (
                    (f[0], f[1], f[2]),
                    (f[3], f[4], f[5]),
                    (f[6], f[7], f[8]),
                )
            )
        cur += vbytes
        indices = [k for (k,) in struct.iter_unpack("<H", body[cur : cur + ibytes])]
        cur += ibytes
        mesh = ImportedMesh(vertices=vertices, indices=indices)
        try:
            mesh.validate()
        except SceneError as exc:
            raise SceneError(f"malla importada {mi} inválida: {exc}") from exc
        meshes.append(mesh)
    if cur != len(body):
        raise SceneError(f"longitud incoherente: {len(body) - cur} B de mallas sin consumir")

    doc = SceneDocument(objects, meshes)
    try:
        doc.validate()
    except SceneError as exc:
        raise SceneError(f"referencias de malla inconsistentes: {exc}") from exc
    return doc


def load_file(path: str | Path) -> SceneDocument:
    return load(Path(path).read_bytes())


# ── Fixture dorado compartido con Rust (scene::tests::golden_fixture_digest) ──

GOLDEN_DIGEST = 0x1B57_C7D6_DC36_201B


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


#: Escena con una malla importada: la tabla de mallas de la v2 también necesita
#: un byte a byte compartido. En Rust es
#: `scene::tests::golden_import_fixture_matches_python_tool`.
GOLDEN_IMPORT_DIGEST = 0x74E3_3E63_9CAB_376D


def import_fixture_scene() -> SceneDocument:
    up = (0.0, 0.0, 1.0)
    white = (1.0, 1.0, 1.0)
    mesh = ImportedMesh(
        vertices=[
            ((-1.0, 0.0, 0.0), up, white),
            ((1.0, 0.0, 0.0), up, white),
            ((0.0, 1.0, 0.0), up, white),
        ],
        indices=[0, 1, 2],
    )
    return SceneDocument(
        objects=[
            SceneObject(
                kind=MESH_KIND,
                position=(0.0, 1.0, 2.0),
                color=(0.5, 0.5, 0.5),
                mesh_index=0,
            )
        ],
        meshes=[mesh],
    )


#: Escena con una sola luz editable: el `kind` 8 comparte registro y semántica
#: (color = radiancia, escala = alcance), así que también necesita un byte a
#: byte compartido. En Rust es
#: `scene::tests::golden_light_fixture_matches_python_tool`.
GOLDEN_LIGHT_DIGEST = 0xED44_6077_76DC_8C88
DEFAULT_LIGHT_RANGE = 6.0


def light_fixture_scene() -> SceneDocument:
    return SceneDocument(
        [
            SceneObject(
                kind=LIGHT_KIND,
                position=(0.0, 1.5, 6.0),
                rotation=(0.0, 0.0, 0.0),
                scale=(DEFAULT_LIGHT_RANGE,) * 3,
                color=(1.3, 1.18, 0.98),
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
    """Resumen para las tools de CI: recuentos, primitivas, mallas y digest."""
    return {
        "objects": len(doc.objects),
        "kinds": [KIND_NAMES[o.kind] for o in doc.objects],
        "meshes": [
            {"vertices": len(m.vertices), "indices": len(m.indices)} for m in doc.meshes
        ],
        "digest": f"{doc.digest():016x}",
    }
