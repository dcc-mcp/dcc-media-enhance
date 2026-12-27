use crate::contract::{Error, Result};
use std::{fs, path::Path};

const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const SRGB_GAMA: u32 = 45455;
const SRGB_CHRM: [u32; 8] = [31270, 32900, 64000, 33000, 30000, 60000, 15000, 6000];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PngColorMetadata {
    pub srgb_intent: Option<u8>,
    pub has_gama: bool,
    pub has_chrm: bool,
    pub has_iccp: bool,
    pub has_cicp: bool,
    pub color_type: u8,
    pub bit_depth: u8,
    pub srgb_count: usize,
}

#[derive(Debug, Clone)]
pub struct RawChunk {
    pub chunk_type: [u8; 4],
    pub data: Vec<u8>,
    pub crc: u32,
}

pub fn crc32(chunk_type: &[u8; 4], data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in chunk_type.iter().chain(data.iter()) {
        crc ^= byte as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xedb8_8320u32;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

pub fn parse_chunks(bytes: &[u8]) -> Result<Vec<RawChunk>> {
    if bytes.len() < 8 || &bytes[..8] != PNG_SIGNATURE {
        return Err(Error::new(
            "INVALID_PNG",
            "Input is not a valid PNG signature",
            2,
        ));
    }
    let mut pos = 8usize;
    let mut chunks = Vec::new();
    let mut saw_ihdr = false;
    let mut saw_iend = false;

    while pos < bytes.len() {
        if pos + 12 > bytes.len() {
            return Err(Error::new("INVALID_PNG", "Truncated PNG chunk header", 2));
        }
        let len = u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
            as usize;
        let chunk_type = [
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ];
        pos += 8;
        let data_end = pos
            .checked_add(len)
            .ok_or_else(|| Error::new("INVALID_PNG", "PNG chunk length overflow", 2))?;
        let crc_end = data_end
            .checked_add(4)
            .ok_or_else(|| Error::new("INVALID_PNG", "PNG chunk CRC overflow", 2))?;
        if crc_end > bytes.len() {
            return Err(Error::new("INVALID_PNG", "Truncated PNG chunk payload", 2));
        }
        let data = bytes[pos..data_end].to_vec();
        let stored_crc = u32::from_be_bytes([
            bytes[data_end],
            bytes[data_end + 1],
            bytes[data_end + 2],
            bytes[data_end + 3],
        ]);
        let computed = crc32(&chunk_type, &data);
        if stored_crc != computed {
            return Err(Error::new(
                "INVALID_PNG",
                format!(
                    "PNG chunk {} CRC mismatch",
                    String::from_utf8_lossy(&chunk_type)
                ),
                2,
            ));
        }
        if chunks.is_empty() {
            if &chunk_type != b"IHDR" || data.len() != 13 {
                return Err(Error::new(
                    "INVALID_PNG",
                    "PNG must begin with a 13-byte IHDR chunk",
                    2,
                ));
            }
            saw_ihdr = true;
        } else if &chunk_type == b"IHDR" {
            return Err(Error::new(
                "INVALID_PNG",
                "Duplicate PNG IHDR chunk",
                2,
            ));
        }
        if &chunk_type == b"IEND" {
            if !data.is_empty() {
                return Err(Error::new(
                    "INVALID_PNG",
                    "PNG IEND chunk must be empty",
                    2,
                ));
            }
            saw_iend = true;
            chunks.push(RawChunk {
                chunk_type,
                data,
                crc: stored_crc,
            });
            pos = crc_end;
            break;
        }
        chunks.push(RawChunk {
            chunk_type,
            data,
            crc: stored_crc,
        });
        pos = crc_end;
    }

    if !saw_ihdr || !saw_iend || pos != bytes.len() {
        return Err(Error::new(
            "INVALID_PNG",
            "PNG must contain IHDR and end cleanly at IEND",
            2,
        ));
    }
    Ok(chunks)
}

pub fn encode_chunks(chunks: &[RawChunk]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(PNG_SIGNATURE);
    for c in chunks {
        let len = c.data.len() as u32;
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&c.chunk_type);
        out.extend_from_slice(&c.data);
        let crc = crc32(&c.chunk_type, &c.data);
        out.extend_from_slice(&crc.to_be_bytes());
    }
    out
}

pub fn inspect_color_metadata(bytes: &[u8]) -> Result<PngColorMetadata> {
    let chunks = parse_chunks(bytes)?;
    let ihdr = &chunks[0];
    let bit_depth = ihdr.data[8];
    let color_type = ihdr.data[9];

    let mut srgb_intent = None;
    let mut srgb_count = 0usize;
    let mut has_gama = false;
    let mut has_chrm = false;
    let mut has_iccp = false;
    let mut has_cicp = false;
    let mut has_trns = false;
    let mut saw_plte = false;
    let mut saw_idat = false;

    for c in &chunks {
        match &c.chunk_type {
            b"PLTE" => saw_plte = true,
            b"IDAT" => saw_idat = true,
            b"sRGB" => {
                if saw_plte || saw_idat {
                    return Err(Error::new(
                        "INVALID_PNG",
                        "PNG sRGB chunk must appear before PLTE and IDAT chunks",
                        2,
                    ));
                }
                srgb_count += 1;
                if c.data.len() != 1 {
                    return Err(Error::new(
                        "UNSUPPORTED_COLOR",
                        "PNG sRGB chunk must contain exactly 1 byte rendering intent",
                        2,
                    ));
                }
                let intent = c.data[0];
                if intent > 3 {
                    return Err(Error::new(
                        "UNSUPPORTED_COLOR",
                        format!("Unsupported PNG sRGB rendering intent: {intent}"),
                        2,
                    ));
                }
                if srgb_count > 1 {
                    return Err(Error::new(
                        "UNSUPPORTED_COLOR",
                        "Conflicting duplicate PNG sRGB chunks",
                        2,
                    ));
                }
                srgb_intent = Some(intent);
            }
            b"gAMA" => {
                if c.data.len() != 4 {
                    return Err(Error::new(
                        "INVALID_PNG",
                        "PNG gAMA chunk must be exactly 4 bytes",
                        2,
                    ));
                }
                let gama = u32::from_be_bytes([c.data[0], c.data[1], c.data[2], c.data[3]]);
                if gama != SRGB_GAMA {
                    return Err(Error::new(
                        "UNSUPPORTED_COLOR",
                        format!(
                            "PNG gAMA value {gama} conflicts with standard sRGB gamma {SRGB_GAMA}"
                        ),
                        2,
                    ));
                }
                has_gama = true;
            }
            b"cHRM" => {
                if c.data.len() != 32 {
                    return Err(Error::new(
                        "INVALID_PNG",
                        "PNG cHRM chunk must be exactly 32 bytes",
                        2,
                    ));
                }
                let mut chrm = [0u32; 8];
                for (i, slot) in chrm.iter_mut().enumerate() {
                    let o = i * 4;
                    *slot = u32::from_be_bytes([
                        c.data[o],
                        c.data[o + 1],
                        c.data[o + 2],
                        c.data[o + 3],
                    ]);
                }
                if chrm != SRGB_CHRM {
                    return Err(Error::new(
                        "UNSUPPORTED_COLOR",
                        "PNG cHRM chromaticities conflict with standard sRGB",
                        2,
                    ));
                }
                has_chrm = true;
            }
            b"iCCP" => has_iccp = true,
            b"cICP" => has_cicp = true,
            b"tRNS" => has_trns = true,
            _ => {}
        }
    }

    if has_iccp || has_cicp {
        return Err(Error::new(
            "UNSUPPORTED_COLOR",
            "PNG with iCCP or cICP color metadata is not supported on the opaque SDR sRGB path",
            2,
        ));
    }

    if color_type == 4 || color_type == 6 || has_trns {
        return Err(Error::new(
            "UNSUPPORTED_ALPHA",
            "PNG with alpha channel or tRNS transparency is not supported on the opaque SDR sRGB path",
            2,
        ));
    }

    Ok(PngColorMetadata {
        srgb_intent,
        has_gama,
        has_chrm,
        has_iccp,
        has_cicp,
        color_type,
        bit_depth,
        srgb_count,
    })
}

pub fn inspect_file_color_metadata(path: &Path) -> Result<PngColorMetadata> {
    let bytes = fs::read(path)?;
    inspect_color_metadata(&bytes)
}

/// Normalize only the `sRGB` chunk rendering intent in a PNG file, preserving
/// chunk order and leaving every `IDAT` and non-`sRGB` chunk byte-for-byte identical.
/// Returns `(normalized_bytes, raw_metadata, updated)`.
pub fn normalize_srgb_intent(
    bytes: &[u8],
    target_intent: u8,
) -> Result<(Vec<u8>, PngColorMetadata, bool)> {
    if target_intent > 3 {
        return Err(Error::new(
            "UNSUPPORTED_COLOR",
            format!("Unsupported PNG sRGB rendering intent: {target_intent}"),
            2,
        ));
    }
    let meta = inspect_color_metadata(bytes)?;
    let mut chunks = parse_chunks(bytes)?;

    if let Some(intent) = meta.srgb_intent {
        if intent == target_intent {
            return Ok((bytes.to_vec(), meta, false));
        }
        for c in &mut chunks {
            if &c.chunk_type == b"sRGB" {
                c.data = vec![target_intent];
                c.crc = crc32(&c.chunk_type, &c.data);
            }
        }
        return Ok((encode_chunks(&chunks), meta, true));
    }

    // No sRGB chunk present in raw backend output: insert immediately after IHDR.
    let srgb_chunk = RawChunk {
        chunk_type: *b"sRGB",
        data: vec![target_intent],
        crc: crc32(b"sRGB", &[target_intent]),
    };
    chunks.insert(1, srgb_chunk);
    Ok((encode_chunks(&chunks), meta, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_png(srgb_intent: Option<u8>, extra_chunks: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let mut ihdr = vec![0u8; 13];
        ihdr[0..4].copy_from_slice(&2u32.to_be_bytes());
        ihdr[4..8].copy_from_slice(&2u32.to_be_bytes());
        ihdr[8] = 8; // bit depth
        ihdr[9] = 2; // RGB opaque

        let mut chunks = vec![RawChunk {
            chunk_type: *b"IHDR",
            crc: crc32(b"IHDR", &ihdr),
            data: ihdr,
        }];
        if let Some(intent) = srgb_intent {
            chunks.push(RawChunk {
                chunk_type: *b"sRGB",
                data: vec![intent],
                crc: crc32(b"sRGB", &[intent]),
            });
        }
        for &(t, d) in extra_chunks {
            chunks.push(RawChunk {
                chunk_type: *t,
                data: d.to_vec(),
                crc: crc32(t, d),
            });
        }
        let idat_data = b"fake-idat-payload".to_vec();
        chunks.push(RawChunk {
            chunk_type: *b"IDAT",
            crc: crc32(b"IDAT", &idat_data),
            data: idat_data,
        });
        chunks.push(RawChunk {
            chunk_type: *b"IEND",
            data: vec![],
            crc: crc32(b"IEND", &[]),
        });
        encode_chunks(&chunks)
    }

    #[test]
    fn normalizes_intent_without_touching_idat_and_recomputes_crc() {
        let raw = synthetic_png(Some(1), &[(b"gAMA", &45455u32.to_be_bytes())]);
        let (normalized, meta, updated) = normalize_srgb_intent(&raw, 0).unwrap();
        assert!(updated);
        assert_eq!(meta.srgb_intent, Some(1));
        assert!(meta.has_gama);

        let before = parse_chunks(&raw).unwrap();
        let after = parse_chunks(&normalized).unwrap();
        assert_eq!(before.len(), after.len());
        for (b, a) in before.iter().zip(after.iter()) {
            assert_eq!(b.chunk_type, a.chunk_type);
            if &b.chunk_type == b"sRGB" {
                assert_eq!(a.data, vec![0]);
            } else {
                assert_eq!(b.data, a.data);
                assert_eq!(b.crc, a.crc);
            }
        }
        let after_meta = inspect_color_metadata(&normalized).unwrap();
        assert_eq!(after_meta.srgb_intent, Some(0));
    }

    #[test]
    fn rejects_unknown_intent_and_conflicting_metadata() {
        let bad_intent = synthetic_png(Some(9), &[]);
        assert!(matches!(
            inspect_color_metadata(&bad_intent),
            Err(e) if e.code == "UNSUPPORTED_COLOR"
        ));

        let dup_srgb = synthetic_png(Some(0), &[(b"sRGB", &[1])]);
        assert!(matches!(
            inspect_color_metadata(&dup_srgb),
            Err(e) if e.code == "UNSUPPORTED_COLOR"
        ));

        let with_iccp = synthetic_png(Some(0), &[(b"iCCP", b"profile")]);
        assert!(matches!(
            inspect_color_metadata(&with_iccp),
            Err(e) if e.code == "UNSUPPORTED_COLOR"
        ));

        let with_cicp = synthetic_png(Some(0), &[(b"cICP", &[1, 13, 0, 1])]);
        assert!(matches!(
            inspect_color_metadata(&with_cicp),
            Err(e) if e.code == "UNSUPPORTED_COLOR"
        ));
    }

    #[test]
    fn rejects_bad_crc() {
        let mut raw = synthetic_png(Some(0), &[]);
        let last = raw.len() - 1;
        raw[last] ^= 0xff;
        assert!(matches!(
            parse_chunks(&raw),
            Err(e) if e.code == "INVALID_PNG"
        ));
    }

    #[test]
    fn rejects_duplicate_ihdr_and_misplaced_srgb() {
        let ihdr = vec![0u8; 13];
        let dup_ihdr = synthetic_png(None, &[(b"IHDR", &ihdr)]);
        assert!(matches!(
            parse_chunks(&dup_ihdr),
            Err(e) if e.code == "INVALID_PNG"
        ));

        let srgb_after_plte = synthetic_png(None, &[(b"PLTE", &[0, 0, 0]), (b"sRGB", &[0])]);
        assert!(matches!(
            inspect_color_metadata(&srgb_after_plte),
            Err(e) if e.code == "INVALID_PNG"
        ));

        let srgb_after_idat = synthetic_png(
            None,
            &[(b"IDAT", b"early"), (b"sRGB", &[0])],
        );
        assert!(matches!(
            inspect_color_metadata(&srgb_after_idat),
            Err(e) if e.code == "INVALID_PNG"
        ));
    }

    #[test]
    fn validates_gama_chrm_and_rejects_trns() {
        let bad_gama_len = synthetic_png(Some(0), &[(b"gAMA", &[0, 1])]);
        assert!(matches!(
            inspect_color_metadata(&bad_gama_len),
            Err(e) if e.code == "INVALID_PNG"
        ));

        let bad_gama_val = synthetic_png(Some(0), &[(b"gAMA", &100000u32.to_be_bytes())]);
        assert!(matches!(
            inspect_color_metadata(&bad_gama_val),
            Err(e) if e.code == "UNSUPPORTED_COLOR"
        ));

        let bad_chrm_len = synthetic_png(Some(0), &[(b"cHRM", &[0u8; 16])]);
        assert!(matches!(
            inspect_color_metadata(&bad_chrm_len),
            Err(e) if e.code == "INVALID_PNG"
        ));

        let mut bad_chrm = Vec::new();
        for v in SRGB_CHRM {
            bad_chrm.extend_from_slice(&(v + 1).to_be_bytes());
        }
        let bad_chrm_val = synthetic_png(Some(0), &[(b"cHRM", &bad_chrm)]);
        assert!(matches!(
            inspect_color_metadata(&bad_chrm_val),
            Err(e) if e.code == "UNSUPPORTED_COLOR"
        ));

        let mut good_chrm = Vec::new();
        for v in SRGB_CHRM {
            good_chrm.extend_from_slice(&v.to_be_bytes());
        }
        let good = synthetic_png(
            Some(0),
            &[(b"gAMA", &SRGB_GAMA.to_be_bytes()), (b"cHRM", &good_chrm)],
        );
        let meta = inspect_color_metadata(&good).unwrap();
        assert!(meta.has_gama && meta.has_chrm);

        let with_trns = synthetic_png(Some(0), &[(b"tRNS", &[0, 0, 0, 0, 0, 0])]);
        assert!(matches!(
            inspect_color_metadata(&with_trns),
            Err(e) if e.code == "UNSUPPORTED_ALPHA"
        ));
    }

    #[test]
    fn inserts_missing_srgb_and_skips_matching_intent() {
        let missing = synthetic_png(None, &[]);
        let (inserted, meta, updated) = normalize_srgb_intent(&missing, 2).unwrap();
        assert!(updated);
        assert_eq!(meta.srgb_intent, None);
        let chunks = parse_chunks(&inserted).unwrap();
        assert_eq!(&chunks[0].chunk_type, b"IHDR");
        assert_eq!(&chunks[1].chunk_type, b"sRGB");
        assert_eq!(chunks[1].data, vec![2]);

        let (noop, meta2, updated2) = normalize_srgb_intent(&inserted, 2).unwrap();
        assert!(!updated2);
        assert_eq!(meta2.srgb_intent, Some(2));
        assert_eq!(noop, inserted);
    }
}
