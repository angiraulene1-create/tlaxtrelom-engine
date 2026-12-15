# SPDX-License-Identifier: MIT
# Copyright (c) 2026 angiraulene1-create
"""Pruebas del espejo Python del formato TLXSC.

El valor `GOLDEN_DIGEST` es el mismo que afirma
`scene::tests::golden_fixture_digest_matches_python_tool` en Rust: si un
cambio mueve el hash en un lado, la prueba del otro lo detecta.
"""

import struct
import tempfile
import unittest
from pathlib import Path

from tlaxtrelom_tools.scene import (
    GOLDEN_DIGEST,
    GOLDEN_IMPORT_DIGEST,
    GOLDEN_LIGHT_DIGEST,
    KIND_CODES,
    MAX_SCENE_LIGHTS,
    MAX_SCENE_OBJECTS,
    ImportedMesh,
    SceneDocument,
    SceneError,
    SceneObject,
    f32,
    fnv1a64,
    golden_scene,
    import_fixture_scene,
    light_fixture_scene,
    load,
    starter_scene,
)


def _reseal(blob: bytearray) -> bytes:
    """Vuelve a cerrar el pie FNV-1a tras alterar el cuerpo a mano."""
    body = bytes(blob[: len(blob) - 8])
    return body + struct.pack("<Q", fnv1a64(body))


def triangle_mesh() -> ImportedMesh:
    return ImportedMesh(
        vertices=[
            ((-1.0, 0.0, 0.0), (0.0, 0.0, 1.0), (1.0, 1.0, 1.0), (0.0,0.55,0.0,1.0)),
            ((1.0, 0.0, 0.0), (0.0, 0.0, 1.0), (1.0, 1.0, 1.0), (0.0,0.55,0.0,1.0)),
            ((0.0, 1.0, 0.0), (0.0, 0.0, 1.0), (1.0, 1.0, 1.0), (0.0,0.55,0.0,1.0)),
        ],
        indices=[0, 1, 2],
    )


class TestFnv(unittest.TestCase):
    def test_golden_vectors(self):
        # Mismos vectores canónicos que `hash64_matches_fnv1a_golden_vectors`.
        self.assertEqual(fnv1a64(b""), 0xCBF2_9CE4_8422_2325)
        self.assertEqual(fnv1a64(b"a"), 0xAF63_DC4C_8601_EC8C)
        self.assertEqual(fnv1a64(b"foobar"), 0x8594_4171_F739_67E8)


class TestScene(unittest.TestCase):
    def test_digest_matches_rust_fixture(self):
        self.assertEqual(golden_scene().digest(), GOLDEN_DIGEST)

    def test_round_trip_is_byte_canonical(self):
        doc = starter_scene()
        blob = doc.to_bytes()
        back = load(blob)
        self.assertEqual(len(back.objects), len(doc.objects))
        self.assertEqual(back.to_bytes(), blob)
        self.assertEqual(back.digest(), doc.digest())

    def test_file_round_trip(self):
        doc = starter_scene()
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "escena.tlxscene"
            doc.save_file(path)
            from tlaxtrelom_tools.scene import load_file

            self.assertEqual(path.read_bytes(), doc.to_bytes())
            self.assertEqual(load_file(path).to_bytes(), doc.to_bytes())

    def test_rejects_bad_magic(self):
        blob = bytearray(starter_scene().to_bytes())
        blob[0] ^= 0xFF
        with self.assertRaisesRegex(SceneError, "magic"):
            load(bytes(blob))

    def test_rejects_truncation_and_flips(self):
        good = golden_scene().to_bytes()
        with self.assertRaises(SceneError):
            load(good[:-1])
        flipped = bytearray(good)
        flipped[20] ^= 0x01
        with self.assertRaisesRegex(SceneError, "digest"):
            load(bytes(flipped))

    def test_rejects_out_of_range(self):
        obj = SceneObject(kind=0, position=(0.0, 0.0, 0.0), scale=(5000.0, 1.0, 1.0))
        with self.assertRaisesRegex(SceneError, "escala"):
            SceneDocument([obj]).to_bytes()

    def test_rejects_non_finite_payload(self):
        doc = golden_scene()
        blob = bytearray(doc.to_bytes())
        # primer f32 de scale: offset 8 + 4 + 24
        blob[36:40] = struct.pack("<f", float("nan"))
        body = blob[: len(blob) - 8]
        blob[len(blob) - 8:] = struct.pack("<Q", fnv1a64(bytes(body)))
        with self.assertRaisesRegex(SceneError, "no finito"):
            load(bytes(blob))

    def test_object_budget(self):
        with self.assertRaisesRegex(SceneError, "demasiados objetos"):
            SceneDocument(
                [SceneObject(kind=0, position=(0.0, 0.0, 0.0))] * (MAX_SCENE_OBJECTS + 1)
            ).to_bytes()

    def test_import_fixture_matches_rust(self):
        # Mismo digest y mismo archivo que afirma
        # `scene::tests::golden_import_fixture_matches_python_tool`.
        doc = import_fixture_scene()
        self.assertEqual(doc.digest(), GOLDEN_IMPORT_DIGEST)
        self.assertEqual(len(doc.to_bytes()), 252)
        self.assertEqual(load(doc.to_bytes()).to_bytes(), doc.to_bytes())

    def test_mesh_table_round_trip(self):
        doc = SceneDocument(
            objects=[
                SceneObject(kind=0, position=(0.0, 1.0, 2.0)),
                SceneObject(
                    kind=KIND_CODES["mesh"],
                    position=(3.0, 0.0, 0.0),
                    mesh_index=0,
                ),
            ],
            meshes=[triangle_mesh()],
        )
        blob = doc.to_bytes()
        back = load(blob)
        self.assertEqual(back.to_bytes(), blob)
        self.assertEqual(len(back.meshes), 1)
        self.assertEqual(back.meshes[0].indices, [0, 1, 2])
        # El radio es derivable: no viaja en el archivo.
        self.assertAlmostEqual(back.meshes[0].radius, 1.0, places=6)

    def test_instance_writes_zero_mesh_index_for_primitives(self):
        # Un `cube` con mesh_index sucio no puede colarse en el archivo.
        doc = SceneDocument([SceneObject(kind=0, position=(0.0, 0.0, 0.0), mesh_index=7)])
        blob = doc.to_bytes()
        self.assertEqual(blob[9:11], b"\x00\x00")
        self.assertEqual(load(blob).objects[0].mesh_index, 0)

    def test_rejects_mesh_without_pool(self):
        doc = SceneDocument([SceneObject(kind=KIND_CODES["mesh"], position=(0.0, 0.0, 0.0))])
        with self.assertRaisesRegex(SceneError, "fuera del pool"):
            doc.to_bytes()

    def test_rejects_empty_or_unindexed_mesh(self):
        with self.assertRaisesRegex(SceneError, "vacía"):
            ImportedMesh(vertices=[], indices=[]).validate()
        bad = ImportedMesh(vertices=triangle_mesh().vertices, indices=[0, 1])
        with self.assertRaisesRegex(SceneError, "triángulos"):
            bad.validate()
        out_of_range = ImportedMesh(vertices=triangle_mesh().vertices, indices=[0, 1, 9])
        with self.assertRaisesRegex(SceneError, "índice fuera de rango"):
            out_of_range.validate()

    def test_rejects_mesh_index_on_procedural_primitive(self):
        blob = bytearray(starter_scene().to_bytes())
        blob[9:11] = struct.pack("<H", 3)  # cube con mesh_index 3
        with self.assertRaisesRegex(SceneError, "no importada"):
            load(_reseal(blob))

    def test_rejects_non_zero_reserved_byte(self):
        blob = bytearray(starter_scene().to_bytes())
        blob[8 + 3] = 0x01
        with self.assertRaisesRegex(SceneError, "reservado"):
            load(_reseal(blob))

    def test_rejects_truncated_or_padded_mesh_table(self):
        doc = SceneDocument(
            objects=[SceneObject(kind=KIND_CODES["mesh"], position=(0.0, 0.0, 0.0))],
            meshes=[triangle_mesh()],
        )
        blob = doc.to_bytes()
        body, footer = blob[:-8], blob[-8:]
        with self.assertRaisesRegex(SceneError, "truncado"):
            load(_reseal(bytearray(body[:-4] + footer)))
        with self.assertRaisesRegex(SceneError, "sin consumir"):
            load(_reseal(bytearray(body + b"\x00\x00\x00\x00" + footer)))

    def test_rejects_version_one(self):
        blob = bytearray(starter_scene().to_bytes())
        blob[4:6] = struct.pack("<H", 1)
        with self.assertRaisesRegex(SceneError, "versión"):
            load(bytes(blob))

    def test_light_fixture_matches_rust(self):
        doc = light_fixture_scene()
        self.assertEqual(doc.digest(), GOLDEN_LIGHT_DIGEST)
        blob = doc.to_bytes()
        back = load(blob)
        self.assertEqual(back.to_bytes(), blob)
        self.assertEqual(back.objects[0].kind, KIND_CODES["light"])
        # La escala del objeto es el alcance que verá el shader.
        self.assertEqual(
            back.lights(),
            [
                {
                    "position": (0.0, 1.5, 6.0),
                    "color": (f32(1.3), f32(1.18), f32(0.98)),
                    "range": 6.0,
                }
            ],
        )

    def test_light_cap_is_the_shader_slot_count(self):
        lights = [
            SceneObject(
                kind=KIND_CODES["light"],
                position=(float(i), 1.5, 6.0),
                scale=(6.0, 6.0, 6.0),
                color=(1.0, 0.9, 0.8),
            )
            for i in range(MAX_SCENE_LIGHTS + 1)
        ]
        with self.assertRaisesRegex(SceneError, "demasiadas luces"):
            SceneDocument(lights).to_bytes()
        # Con el techo justo, `lights()` devuelve todas, en orden.
        ok = SceneDocument(lights[:MAX_SCENE_LIGHTS])
        self.assertEqual(len(ok.lights()), MAX_SCENE_LIGHTS)
        self.assertEqual([l["position"][0] for l in ok.lights()], list(range(4)))

    def test_rejects_black_light(self):
        obj = SceneObject(
            kind=KIND_CODES["light"],
            position=(0.0, 1.5, 6.0),
            color=(0.0, 0.0, 0.0),
        )
        with self.assertRaisesRegex(SceneError, "radiancia"):
            SceneDocument([obj]).to_bytes()

    def test_kind_past_light_is_still_invalid(self):
        # Añadir el kind 8 no afloja la frontera: el 9 sigue siendo error duro.
        obj = SceneObject(kind=9, position=(0.0, 0.0, 0.0))
        with self.assertRaisesRegex(SceneError, "primitiva inválida"):
            SceneDocument([obj]).to_bytes()


if __name__ == "__main__":
    unittest.main()
