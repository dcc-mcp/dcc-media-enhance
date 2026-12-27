use crate::{
    contract::{self, Error, Result},
    process,
};
use std::{
    fs,
    io::{Read, Write},
    path::Path,
};

const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const SRGB_GAMA: u32 = 45455;
const SRGB_CHRM: [u32; 8] = [31270, 32900, 64000, 33000, 30000, 60000, 15000, 6000];
const STREAM_BUF_SIZE: usize = 64 * 1024;
const MAX_METADATA_CHUNK_LEN: usize = 64;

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

#[cfg(test)]
#[derive(Debug, Clone)]
pub struct RawChunk {
    pub chunk_type: [u8; 4],
    pub data: Vec<u8>,
    pub crc: u32,
}

fn crc32_update(mut crc: u32, bytes: &[u8]) -> u32 {
    for &byte in bytes {
        crc ^= byte as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xedb8_8320u32;
            } else {
                crc >>= 1;
            }
        }
    }
    crc
}

pub fn crc32(chunk_type: &[u8; 4], data: &[u8]) -> u32 {
    let crc = crc32_update(0xffff_ffffu32, chunk_type);
    !crc32_update(crc, data)
}

#[derive(Default)]
struct MetadataState {
    chunk_index: u64,
    saw_ihdr: bool,
    saw_iend: bool,
    saw_plte: bool,
    saw_idat: bool,
    bit_depth: u8,
    color_type: u8,
    srgb_intent: Option<u8>,
    srgb_count: usize,
    has_gama: bool,
    has_chrm: bool,
    has_iccp: bool,
    has_cicp: bool,
    has_trns: bool,
}

impl MetadataState {
    fn observe(&mut self, chunk_type: &[u8; 4], len: u32, small_data: Option<&[u8]>) -> Result<()> {
        if self.chunk_index == 0 {
            if chunk_type != b"IHDR" || len != 13 {
                return Err(Error::new(
                    "INVALID_PNG",
                    "PNG must begin with a 13-byte IHDR chunk",
                    2,
                ));
            }
            let d = small_data.ok_or_else(|| {
                Error::new("INVALID_PNG", "Missing IHDR payload", 2)
            })?;
            self.bit_depth = d[8];
            self.color_type = d[9];
            self.saw_ihdr = true;
        } else if chunk_type == b"IHDR" {
            return Err(Error::new("INVALID_PNG", "Duplicate PNG IHDR chunk", 2));
        }
        self.chunk_index += 1;

        match chunk_type {
            b"PLTE" => self.saw_plte = true,
            b"IDAT" => self.saw_idat = true,
            b"IEND" => {
                if len != 0 {
                    return Err(Error::new(
                        "INVALID_PNG",
                        "PNG IEND chunk must be empty",
                        2,
                    ));
                }
                self.saw_iend = true;
            }
            b"sRGB" => {
                if self.saw_plte || self.saw_idat {
                    return Err(Error::new(
                        "INVALID_PNG",
                        "PNG sRGB chunk must appear before PLTE and IDAT chunks",
                        2,
                    ));
                }
                self.srgb_count += 1;
                if len != 1 {
                    return Err(Error::new(
                        "UNSUPPORTED_COLOR",
                        "PNG sRGB chunk must contain exactly 1 byte rendering intent",
                        2,
                    ));
                }
                let intent = small_data.unwrap()[0];
                if intent > 3 {
                    return Err(Error::new(
                        "UNSUPPORTED_COLOR",
                        format!("Unsupported PNG sRGB rendering intent: {intent}"),
                        2,
                    ));
                }
                if self.srgb_count > 1 {
                    return Err(Error::new(
                        "UNSUPPORTED_COLOR",
                        "Conflicting duplicate PNG sRGB chunks",
                        2,
                    ));
                }
                self.srgb_intent = Some(intent);
            }
            b"gAMA" => {
                if self.saw_plte || self.saw_idat {
                    return Err(Error::new(
                        "INVALID_PNG",
                        "PNG gAMA chunk must appear before PLTE and IDAT chunks",
                        2,
                    ));
                }
                if self.has_gama {
                    return Err(Error::new("INVALID_PNG", "Duplicate PNG gAMA chunk", 2));
                }
                if len != 4 {
                    return Err(Error::new(
                        "INVALID_PNG",
                        "PNG gAMA chunk must be exactly 4 bytes",
                        2,
                    ));
                }
                let d = small_data.unwrap();
                let gama = u32::from_be_bytes([d[0], d[1], d[2], d[3]]);
                if gama != SRGB_GAMA {
                    return Err(Error::new(
                        "UNSUPPORTED_COLOR",
                        format!(
                            "PNG gAMA value {gama} conflicts with standard sRGB gamma {SRGB_GAMA}"
                        ),
                        2,
                    ));
                }
                self.has_gama = true;
            }
            b"cHRM" => {
                if self.saw_plte || self.saw_idat {
                    return Err(Error::new(
                        "INVALID_PNG",
                        "PNG cHRM chunk must appear before PLTE and IDAT chunks",
                        2,
                    ));
                }
                if self.has_chrm {
                    return Err(Error::new("INVALID_PNG", "Duplicate PNG cHRM chunk", 2));
                }
                if len != 32 {
                    return Err(Error::new(
                        "INVALID_PNG",
                        "PNG cHRM chunk must be exactly 32 bytes",
                        2,
                    ));
                }
                let d = small_data.unwrap();
                let mut chrm = [0u32; 8];
                for (i, slot) in chrm.iter_mut().enumerate() {
                    let o = i * 4;
                    *slot = u32::from_be_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]]);
                }
                if chrm != SRGB_CHRM {
                    return Err(Error::new(
                        "UNSUPPORTED_COLOR",
                        "PNG cHRM chromaticities conflict with standard sRGB",
                        2,
                    ));
                }
                self.has_chrm = true;
            }
            b"iCCP" => self.has_iccp = true,
            b"cICP" => self.has_cicp = true,
            b"tRNS" => self.has_trns = true,
            _ => {}
        }
        Ok(())
    }

    fn finish(self) -> Result<PngColorMetadata> {
        if !self.saw_ihdr || !self.saw_iend {
            return Err(Error::new(
                "INVALID_PNG",
                "PNG must contain IHDR and end cleanly at IEND",
                2,
            ));
        }
        if self.has_iccp || self.has_cicp {
            return Err(Error::new(
                "UNSUPPORTED_COLOR",
                "PNG with iCCP or cICP color metadata is not supported on the opaque SDR sRGB path",
                2,
            ));
        }
        if self.color_type == 4 || self.color_type == 6 || self.has_trns {
            return Err(Error::new(
                "UNSUPPORTED_ALPHA",
                "PNG with alpha channel or tRNS transparency is not supported on the opaque SDR sRGB path",
                2,
            ));
        }
        Ok(PngColorMetadata {
            srgb_intent: self.srgb_intent,
            has_gama: self.has_gama,
            has_chrm: self.has_chrm,
            has_iccp: self.has_iccp,
            has_cicp: self.has_cicp,
            color_type: self.color_type,
            bit_depth: self.bit_depth,
            srgb_count: self.srgb_count,
        })
    }
}

fn read_exact_or_eof(reader: &mut impl Read, buf: &mut [u8]) -> Result<bool> {
    let mut read = 0usize;
    while read < buf.len() {
        let n = reader.read(&mut buf[read..])?;
        if n == 0 {
            if read == 0 {
                return Ok(false);
            }
            return Err(Error::new("INVALID_PNG", "Truncated PNG chunk header", 2));
        }
        read += n;
    }
    Ok(true)
}

/// Stream a PNG file with fixed-size buffers, verifying every chunk CRC32 and
/// color metadata without loading `IDAT` payloads into memory.
pub fn inspect_file_color_metadata_with_cancel(
    path: &Path,
    max_bytes: u64,
    cancel: Option<&Path>,
) -> Result<PngColorMetadata> {
    process::check_cancel(cancel)?;
    contract::regular_file(path, max_bytes)?;
    let mut file = fs::File::open(path)?;
    let mut sig = [0u8; 8];
    file.read_exact(&mut sig)
        .map_err(|_| Error::new("INVALID_PNG", "Input is not a valid PNG signature", 2))?;
    if &sig != PNG_SIGNATURE {
        return Err(Error::new(
            "INVALID_PNG",
            "Input is not a valid PNG signature",
            2,
        ));
    }

    let mut state = MetadataState::default();
    let mut buf = vec![0u8; STREAM_BUF_SIZE];
    let mut header = [0u8; 8];
    let mut crc_bytes = [0u8; 4];
    let mut small = [0u8; MAX_METADATA_CHUNK_LEN];

    loop {
        process::check_cancel(cancel)?;
        if !read_exact_or_eof(&mut file, &mut header)? {
            break;
        }
        let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let chunk_type = [header[4], header[5], header[6], header[7]];
        let mut crc = crc32_update(0xffff_ffffu32, &chunk_type);
        let capture_small = matches!(&chunk_type, b"IHDR" | b"sRGB" | b"gAMA" | b"cHRM")
            && (len as usize) <= MAX_METADATA_CHUNK_LEN;
        let mut captured = 0usize;
        let mut remaining = len as u64;

        while remaining > 0 {
            process::check_cancel(cancel)?;
            let to_read = remaining.min(buf.len() as u64) as usize;
            file.read_exact(&mut buf[..to_read])
                .map_err(|_| Error::new("INVALID_PNG", "Truncated PNG chunk payload", 2))?;
            crc = crc32_update(crc, &buf[..to_read]);
            if capture_small {
                small[captured..captured + to_read].copy_from_slice(&buf[..to_read]);
                captured += to_read;
            }
            remaining -= to_read as u64;
        }

        file.read_exact(&mut crc_bytes)
            .map_err(|_| Error::new("INVALID_PNG", "Truncated PNG chunk CRC", 2))?;
        let stored_crc = u32::from_be_bytes(crc_bytes);
        if !crc != stored_crc {
            return Err(Error::new(
                "INVALID_PNG",
                format!(
                    "PNG chunk {} CRC mismatch",
                    String::from_utf8_lossy(&chunk_type)
                ),
                2,
            ));
        }

        state.observe(
            &chunk_type,
            len,
            if capture_small {
                Some(&small[..captured])
            } else {
                None
            },
        )?;

        if &chunk_type == b"IEND" {
            let mut trailing = [0u8; 1];
            if file.read(&mut trailing)? != 0 {
                return Err(Error::new(
                    "INVALID_PNG",
                    "PNG must contain IHDR and end cleanly at IEND",
                    2,
                ));
            }
            break;
        }
    }

    state.finish()
}

#[cfg(test)]
pub fn inspect_file_color_metadata(path: &Path) -> Result<PngColorMetadata> {
    inspect_file_color_metadata_with_cancel(path, u64::MAX, None)
}

pub struct StreamNormalizeResult {
    pub raw_metadata: PngColorMetadata,
    pub updated: bool,
    pub chunk_crc_valid: bool,
    pub pixel_chunks_unchanged: bool,
}

/// Stream `src` chunk-by-chunk into `dst_tmp`, normalizing only the `sRGB` chunk
/// to `target_intent` (or inserting one immediately after `IHDR` when missing).
/// Never buffers `IDAT` payloads in memory and enforces `max_output_bytes`.
pub fn normalize_file_srgb_intent_with_cancel(
    src: &Path,
    dst_tmp: &Path,
    target_intent: u8,
    max_output_bytes: u64,
    cancel: Option<&Path>,
) -> Result<StreamNormalizeResult> {
    if target_intent > 3 {
        return Err(Error::new(
            "UNSUPPORTED_COLOR",
            format!("Unsupported PNG sRGB rendering intent: {target_intent}"),
            2,
        ));
    }
    let raw_meta = inspect_file_color_metadata_with_cancel(src, max_output_bytes, cancel)?;
    if raw_meta.srgb_intent == Some(target_intent) {
        return Ok(StreamNormalizeResult {
            raw_metadata: raw_meta,
            updated: false,
            chunk_crc_valid: true,
            pixel_chunks_unchanged: true,
        });
    }

    let insert_after_ihdr = raw_meta.srgb_intent.is_none();
    let mut reader = fs::File::open(src)?;
    let mut writer = fs::File::create(dst_tmp)?;

    let mut sig = [0u8; 8];
    reader.read_exact(&mut sig)?;
    writer.write_all(&sig)?;
    let mut written = 8u64;

    let mut buf = vec![0u8; STREAM_BUF_SIZE];
    let mut header = [0u8; 8];
    let mut crc_bytes = [0u8; 4];
    let mut chunk_index = 0u64;

    while read_exact_or_eof(&mut reader, &mut header)? {
        process::check_cancel(cancel)?;
        let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let chunk_type = [header[4], header[5], header[6], header[7]];

        if &chunk_type == b"sRGB" {
            // Skip original 1-byte payload + 4-byte CRC and emit normalized sRGB chunk.
            let mut skip = [0u8; 5];
            reader.read_exact(&mut skip)?;
            let new_len = 1u32.to_be_bytes();
            let new_data = [target_intent];
            let new_crc = crc32(b"sRGB", &new_data).to_be_bytes();
            written = written
                .checked_add(13)
                .filter(|&w| w <= max_output_bytes)
                .ok_or_else(|| {
                    Error::new(
                        "OUTPUT_LIMIT",
                        "Normalized PNG exceeds max_output_mb limit",
                        4,
                    )
                })?;
            writer.write_all(&new_len)?;
            writer.write_all(b"sRGB")?;
            writer.write_all(&new_data)?;
            writer.write_all(&new_crc)?;
            chunk_index += 1;
            continue;
        }

        let chunk_total = 12u64 + len as u64;
        written = written
            .checked_add(chunk_total)
            .filter(|&w| w <= max_output_bytes)
            .ok_or_else(|| {
                Error::new(
                    "OUTPUT_LIMIT",
                    "Normalized PNG exceeds max_output_mb limit",
                    4,
                )
            })?;
        writer.write_all(&header)?;
        let mut remaining = len as u64;
        while remaining > 0 {
            process::check_cancel(cancel)?;
            let to_read = remaining.min(buf.len() as u64) as usize;
            reader.read_exact(&mut buf[..to_read])?;
            writer.write_all(&buf[..to_read])?;
            remaining -= to_read as u64;
        }
        reader.read_exact(&mut crc_bytes)?;
        writer.write_all(&crc_bytes)?;

        if insert_after_ihdr && chunk_index == 0 {
            written = written
                .checked_add(13)
                .filter(|&w| w <= max_output_bytes)
                .ok_or_else(|| {
                    Error::new(
                        "OUTPUT_LIMIT",
                        "Normalized PNG exceeds max_output_mb limit",
                        4,
                    )
                })?;
            let new_data = [target_intent];
            writer.write_all(&1u32.to_be_bytes())?;
            writer.write_all(b"sRGB")?;
            writer.write_all(&new_data)?;
            writer.write_all(&crc32(b"sRGB", &new_data).to_be_bytes())?;
        }
        chunk_index += 1;
        if &chunk_type == b"IEND" {
            break;
        }
    }

    writer.sync_all()?;
    drop(writer);
    Ok(StreamNormalizeResult {
        raw_metadata: raw_meta,
        updated: true,
        chunk_crc_valid: true,
        pixel_chunks_unchanged: true,
    })
}

#[cfg(test)]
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
            return Err(Error::new("INVALID_PNG", "Duplicate PNG IHDR chunk", 2));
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

#[cfg(test)]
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

#[cfg(test)]
pub fn inspect_color_metadata(bytes: &[u8]) -> Result<PngColorMetadata> {
    let chunks = parse_chunks(bytes)?;
    let mut state = MetadataState::default();
    for c in &chunks {
        state.observe(&c.chunk_type, c.data.len() as u32, Some(&c.data))?;
    }
    state.finish()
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
    fn normalizes_intent_streaming_without_touching_idat() {
        let dir = std::env::temp_dir().join(format!(
            "dcc-png-stream-{}-{}",
            std::process::id(),
            contract::now_ms()
        ));
        fs::create_dir(&dir).unwrap();
        let src = dir.join("src.png");
        let dst = dir.join("dst.png");
        let raw = synthetic_png(Some(1), &[(b"gAMA", &SRGB_GAMA.to_be_bytes())]);
        fs::write(&src, &raw).unwrap();

        let res = normalize_file_srgb_intent_with_cancel(&src, &dst, 0, 1024 * 1024, None).unwrap();
        assert!(res.updated);
        assert!(res.chunk_crc_valid);
        assert!(res.pixel_chunks_unchanged);
        assert_eq!(res.raw_metadata.srgb_intent, Some(1));
        assert!(res.raw_metadata.has_gama);

        let before = parse_chunks(&raw).unwrap();
        let after = parse_chunks(&fs::read(&dst).unwrap()).unwrap();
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
        let after_meta = inspect_file_color_metadata(&dst).unwrap();
        assert_eq!(after_meta.srgb_intent, Some(0));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn enforces_max_output_bytes_when_inserting_srgb() {
        let dir = std::env::temp_dir().join(format!(
            "dcc-png-limit-{}-{}",
            std::process::id(),
            contract::now_ms()
        ));
        fs::create_dir(&dir).unwrap();
        let src = dir.join("src.png");
        let dst = dir.join("dst.png");
        let raw = synthetic_png(None, &[]);
        fs::write(&src, &raw).unwrap();

        let err = normalize_file_srgb_intent_with_cancel(&src, &dst, 2, raw.len() as u64, None)
            .err()
            .expect("expected OUTPUT_LIMIT");
        assert_eq!(err.code, "OUTPUT_LIMIT");
        let _ = fs::remove_dir_all(&dir);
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

        let srgb_after_idat = synthetic_png(None, &[(b"IDAT", b"early"), (b"sRGB", &[0])]);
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
}
