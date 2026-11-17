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
    MAX_SCENE_OBJECTS,
    SceneDocument,
    SceneError,
    SceneObject,
    f32,
    fnv1a64,
    golden_scene,
    load,
    starter_scene,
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


if __name__ == "__main__":
    unittest.main()
