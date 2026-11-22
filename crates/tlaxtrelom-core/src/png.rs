// SPDX-License-Identifier: MIT
// Copyright (c) 2026 angiraulene1-create
//! Codificador PNG mínimo, sin dependencias externas.
//!
//! Existe solo para las capturas de pantalla (`--screenshot`, `F2`): el motor
//! ya sabe leer píxeles de la GPU, lo que le faltaba era escribirlos en un
//! formato que cualquier visor abra. Es un PNG de 8 bits por canal y tipo de
//! color 6 (RGBA), con filtros de fila a cero y bloques Deflate *stored* —los
//! bloques sin comprimir del anexo E de la RFC 1951—, así que no hay que
//! implementar Huffmann ni la ventana deslizante y el archivo sigue siendo PNG
//! válido para cualquier decodificador. Con filtros a cero y RGBA la salida es
//! además **determinista**: misma ventana, mismos bytes, y por tanto un
//! digest de captura puede servir de test de regresión visual sin GPU.
//!
//! El coste es obvio: un captura 1920×1080 ocupa ~8 MiB. Para mirar una imagen
//! y comparar frames sobra; si algún día molesta, el filtro `Sub` y los bloques
//! dinámicos son los siguientes ~150 bytes de código.

use anyhow::{bail, Result};

const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
/// Bytes por píxel del único modo que se emite: RGBA sin alfa premultiplicar.
const BYTES_PER_PIXEL: usize = 4;
/// Cabeza de zlib sin compresión (CM=8, CINFO=7, FLEVEL=0): el FDCHK hace que
/// el byte bajo sea 0x01.
const ZLIB_HEADER: [u8; 2] = [0x78, 0x01];
/// Máximo de un bloque Deflate stored: campo de longitud de 16 bits.
const MAX_STORED_BLOCK: usize = 0xFFFF;
/// Filtrado por.scanline: 0 = None, sin predicción sobre la fila anterior.
const FILTER_NONE: u8 = 0;

/// CRC-32/PNG (poly 0xEDB88320, valor inicial y final invertidos).
const CRC_POLY: u32 = 0xEDB8_8320;

fn crc32(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (i, entry) in table.iter_mut().enumerate() {
        let mut c = i as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ CRC_POLY
            } else {
                c >> 1
            };
        }
        *entry = c;
    }
    let mut crc = 0xFFFF_FFFFu32;
    for byte in data {
        crc = table[usize::from(crc as u8 ^ *byte)] ^ (crc >> 8);
    }
    crc ^ 0xFFFF_FFFF
}

/// Suma de verificación interna de zlib (RFC 1950): dos acumuladores
/// modulares, el segundo sobre las sumas parciales del primero.
fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65_521;
    let (mut a, mut b) = (1u32, 0u32);
    for byte in data {
        a = (a + u32::from(*byte)) % MOD;
        b = (b + a) % MOD;
    }
    (b << 16) | a
}

/// Un chunk PNG: longitud, tipo, datos, CRC sobre tipo + datos.
fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc_input = Vec::with_capacity(4 + data.len());
    crc_input.extend_from_slice(kind);
    crc_input.extend_from_slice(data);
    out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
}

/// Envuelve `raw` en un flujo zlib de bloques stored.
fn deflate_stored(raw: &[u8]) -> Vec<u8> {
    let mut out = ZLIB_HEADER.to_vec();
    if raw.is_empty() {
        // Cero filas: un bloque stored vacío sigue siendo un flujo legal.
        out.extend_from_slice(&[1, 0, 0, 0xFF, 0xFF]);
    } else {
        let mut pos = 0;
        while pos < raw.len() {
            let take = (raw.len() - pos).min(MAX_STORED_BLOCK);
            let last = pos + take == raw.len();
            out.push(u8::from(last));
            out.extend_from_slice(&(take as u16).to_le_bytes());
            out.extend_from_slice(&(!(take as u16)).to_le_bytes());
            out.extend_from_slice(&raw[pos..pos + take]);
            pos += take;
        }
    }
    out.extend_from_slice(&adler32(raw).to_be_bytes());
    out
}

/// Escribe `rgba` (RGBA8, `width`×`height`) como PNG.
///
/// Rechaza dimensiones imposibles y longitudes que no cuadren con el recuento
/// de píxeles: una captura truncada debe dar error, no una imagen corrupta.
pub fn encode_rgba8(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    if width == 0 || height == 0 {
        bail!("PNG de {width}×{height}: las dimensiones deben ser positivas");
    }
    let (Some(w), Some(h)) = (usize::try_from(width).ok(), usize::try_from(height).ok()) else {
        bail!("PNG de {width}×{height}: las dimensiones desbordan esta plataforma");
    };
    let Some(pixels) = w.checked_mul(h) else {
        bail!("PNG de {width}×{height}: el recuento de píxeles desborda");
    };
    let Some(expected) = pixels.checked_mul(BYTES_PER_PIXEL) else {
        bail!("PNG de {width}×{height}: el búfer de píxeles desborda");
    };
    if rgba.len() != expected {
        bail!(
            "PNG de {width}×{height} pide {expected} B RGBA y tiene {} B",
            rgba.len()
        );
    }
    let Some(row_bytes) = w.checked_mul(BYTES_PER_PIXEL) else {
        bail!("PNG de {width}×{height}: una fila desborda");
    };
    // Con filtro None cada fila gana exactamente un byte.
    let Some(raw_len) = row_bytes.checked_add(1).and_then(|r| r.checked_mul(h)) else {
        bail!("PNG de {width}×{height}: el cuerpo sin comprimir desborda");
    };
    let mut out = Vec::with_capacity(SIGNATURE.len() + 12 + 45 + raw_len + 45);
    out.extend_from_slice(&SIGNATURE);

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // profundidad, RGBA, stored, sin filtro, sin entrelazado
    chunk(&mut out, b"IHDR", &ihdr);

    let mut raw = Vec::with_capacity(raw_len);
    for y in 0..h {
        raw.push(FILTER_NONE);
        let start = y * row_bytes;
        raw.extend_from_slice(&rgba[start..start + row_bytes]);
    }
    chunk(&mut out, b"IDAT", &deflate_stored(&raw));
    chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Infla bloques stored escritos por `deflate_stored`, para poder comprobar
    /// el round-trip sin traer un zlib de terceros a las pruebas.
    fn stored_raw(zlib: &[u8]) -> Vec<u8> {
        assert_eq!(&zlib[..2], &ZLIB_HEADER, "cabecera zlib inesperada");
        let mut pos = 2;
        let mut raw = Vec::new();
        loop {
            let header = zlib[pos];
            let len = u16::from_le_bytes([zlib[pos + 1], zlib[pos + 2]]) as usize;
            let nlen = u16::from_le_bytes([zlib[pos + 3], zlib[pos + 4]]) as usize;
            assert_eq!(
                nlen,
                (!len as u16) as usize,
                "bloque stored sin complemento coherente"
            );
            pos += 5;
            raw.extend_from_slice(&zlib[pos..pos + len]);
            pos += len;
            if header & 1 != 0 {
                break;
            }
        }
        // Los cuatro últimos bytes son el adler32 del cuerpo.
        assert_eq!(pos + 4, zlib.len(), "el flujo stored no acaba donde debía");
        assert_eq!(
            u32::from_be_bytes([zlib[pos], zlib[pos + 1], zlib[pos + 2], zlib[pos + 3]]),
            adler32(&raw),
            "adler32 del cuerpo no coincide"
        );
        raw
    }

    fn chunk_of(png: &[u8], want: &[u8; 4]) -> Vec<u8> {
        let mut pos = SIGNATURE.len();
        while pos + 12 <= png.len() {
            let len =
                u32::from_be_bytes([png[pos], png[pos + 1], png[pos + 2], png[pos + 3]]) as usize;
            let kind = &png[pos + 4..pos + 8];
            let data = &png[pos + 8..pos + 8 + len];
            if kind == want {
                return data.to_vec();
            }
            pos += 8 + len + 4;
        }
        Vec::new()
    }

    fn solid(w: u32, h: u32, c: [u8; 4]) -> Vec<u8> {
        let mut out = Vec::with_capacity((w as usize) * (h as usize) * 4);
        for _ in 0..(w * h) {
            out.extend_from_slice(&c);
        }
        out
    }

    #[test]
    fn crc32_matches_the_reference_vectors() {
        // Los dos vectores canónicos de la RFC 1951 sobre `crc32`.
        assert_eq!(crc32(b""), 0x0000_0000);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b"IHDR"), 0xa8a1_ae0a);
        assert_eq!(crc32(b"IDAT"), 0x35af_061e);
        assert_eq!(crc32(b"IEND"), 0xae42_6082);
    }

    #[test]
    fn adler32_matches_the_reference_value() {
        assert_eq!(adler32(b""), 1);
        assert_eq!(adler32(b"Wikipedia"), 0x11e6_0398);
    }

    #[test]
    fn encodes_a_signature_and_the_three_chunks_in_order() {
        let png = encode_rgba8(2, 2, &solid(2, 2, [10, 20, 30, 255])).unwrap();
        assert_eq!(&png[..SIGNATURE.len()], &SIGNATURE);
        // Tras la firma van la longitud (4 B) y luego el tipo del chunk.
        assert_eq!(&png[12..16], b"IHDR", "el primer chunk debe ser IHDR");
        let ihdr = chunk_of(&png, b"IHDR");
        assert_eq!(ihdr.len(), 13);
        assert_eq!(&ihdr[0..4], &2u32.to_be_bytes());
        assert_eq!(&ihdr[4..8], &2u32.to_be_bytes());
        assert_eq!(&ihdr[8..13], &[8, 6, 0, 0, 0]);
        assert!(!chunk_of(&png, b"IDAT").is_empty());
        assert!(chunk_of(&png, b"IEND").is_empty());
    }

    #[test]
    fn every_chunk_crc_covers_type_and_data() {
        let png = encode_rgba8(3, 2, &solid(3, 2, [1, 2, 3, 4])).unwrap();
        let mut pos = SIGNATURE.len();
        let mut seen = Vec::new();
        while pos + 12 <= png.len() {
            let len =
                u32::from_be_bytes([png[pos], png[pos + 1], png[pos + 2], png[pos + 3]]) as usize;
            let kind = &png[pos + 4..pos + 8];
            let body = &png[pos + 8..pos + 8 + len];
            let stored = u32::from_be_bytes([
                png[pos + 8 + len],
                png[pos + 9 + len],
                png[pos + 10 + len],
                png[pos + 11 + len],
            ]);
            let mut input = Vec::new();
            input.extend_from_slice(kind);
            input.extend_from_slice(body);
            assert_eq!(
                crc32(&input),
                stored,
                "CRC roto en {}",
                String::from_utf8_lossy(kind)
            );
            seen.push(String::from_utf8_lossy(kind).to_string());
            pos += 8 + len + 4;
        }
        assert_eq!(seen, vec!["IHDR", "IDAT", "IEND"]);
        assert_eq!(pos, png.len(), "sobran bytes tras el IEND");
    }

    #[test]
    fn pixels_survive_a_round_trip_through_the_stored_blocks() {
        let mut rgba = Vec::new();
        for y in 0..5u32 {
            for x in 0..4u32 {
                rgba.extend_from_slice(&[
                    (x * 60) as u8,
                    (y * 50) as u8,
                    128,
                    if (x + y) % 2 == 0 { 255 } else { 12 },
                ]);
            }
        }
        let png = encode_rgba8(4, 5, &rgba).unwrap();
        let raw = stored_raw(&chunk_of(&png, b"IDAT"));
        assert_eq!(
            raw.len(),
            5 * (4 * 4 + 1),
            "una fila debe ganar un byte de filtro"
        );
        for y in 0..5 {
            let row = y * (4 * 4 + 1);
            assert_eq!(raw[row], FILTER_NONE);
            assert_eq!(&raw[row + 1..row + 1 + 16], &rgba[y * 16..y * 16 + 16]);
        }
    }

    #[test]
    fn large_images_span_several_stored_blocks() {
        // 600×4 = 2400 px = 9600 B de píxeles + 600 de filtro: con el cuerpo por
        // debajo de 65 535 esto solo serviría para comprobar un bloque.
        let png = encode_rgba8(600, 4, &solid(600, 4, [7, 7, 7, 255])).unwrap();
        let raw = stored_raw(&chunk_of(&png, b"IDAT"));
        assert_eq!(raw.len(), 4 * (600 * 4 + 1));
        assert!(raw.iter().all(|b| *b == 7 || *b == 255 || *b == 0));
        // Y aquí sí hay que trocear: 300 filas de 300 px = 360 300 B.
        let big = encode_rgba8(300, 300, &solid(300, 300, [3, 4, 5, 255])).unwrap();
        let big_raw = stored_raw(&chunk_of(&big, b"IDAT"));
        assert_eq!(big_raw.len(), 300 * (300 * 4 + 1));
    }

    #[test]
    fn rejects_mismatched_buffers_and_degenerate_sizes() {
        assert!(encode_rgba8(0, 4, &[]).is_err());
        assert!(encode_rgba8(4, 0, &[]).is_err());
        assert!(encode_rgba8(2, 2, &solid(2, 2, [0, 0, 0, 255])[..15]).is_err());
        let mut sobrante = solid(2, 2, [0, 0, 0, 255]);
        sobrante.push(9);
        assert!(encode_rgba8(2, 2, &sobrante).is_err());
        // Dimensiones que desbordarían un usize de 32 bits: se rechazan, no se
        // escriben a medias.
        assert!(encode_rgba8(u32::MAX, u32::MAX, &[]).is_err());
    }

    #[test]
    fn output_is_deterministic_for_the_same_pixels() {
        let a = encode_rgba8(8, 8, &solid(8, 8, [42, 42, 42, 255])).unwrap();
        let b = encode_rgba8(8, 8, &solid(8, 8, [42, 42, 42, 255])).unwrap();
        assert_eq!(a, b, "misma imagen, mismos bytes");
    }
}
