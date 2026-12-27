#!/usr/bin/env python3
"""End-to-end test for explicit sRGB PNG rendering intent preservation."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import struct
import subprocess
import tempfile
import zlib

PNG_SIG = b"\x89PNG\r\n\x1a\n"


def png_chunk(chunk_type, data):
    crc = zlib.crc32(chunk_type + data) & 0xFFFFFFFF
    return struct.pack(">I", len(data)) + chunk_type + data + struct.pack(">I", crc)


def make_rgb_png(width, height, srgb_intent=None):
    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    raw = bytearray()
    for y in range(height):
        raw.append(0)  # filter type None
        for x in range(width):
            raw.append((x * 7 + y * 3) % 256)
            raw.append((x * 5 + y * 11 + 40) % 256)
            raw.append((x * 13 + y * 2 + 80) % 256)
    parts = [PNG_SIG, png_chunk(b"IHDR", ihdr)]
    if srgb_intent is not None:
        parts.append(png_chunk(b"sRGB", bytes([srgb_intent])))
    parts.append(png_chunk(b"IDAT", zlib.compress(bytes(raw), 6)))
    parts.append(png_chunk(b"IEND", b""))
    return b"".join(parts)


def parse_png_chunks(data):
    assert data[:8] == PNG_SIG
    pos = 8
    chunks = []
    while pos < len(data):
        length = struct.unpack(">I", data[pos:pos + 4])[0]
        ctype = data[pos + 4:pos + 8]
        payload = data[pos + 8:pos + 8 + length]
        stored_crc = struct.unpack(">I", data[pos + 8 + length:pos + 12 + length])[0]
        computed_crc = zlib.crc32(ctype + payload) & 0xFFFFFFFF
        assert stored_crc == computed_crc, (ctype, stored_crc, computed_crc)
        chunks.append((ctype, payload))
        pos += 12 + length
    assert pos == len(data)
    return chunks


def decode_rgb24(path):
    p = subprocess.run(
        [
            "ffmpeg", "-hide_banner", "-loglevel", "error", "-nostdin",
            "-i", str(path), "-f", "rawvideo", "-pix_fmt", "rgb24", "-"
        ],
        capture_output=True,
        timeout=30,
        check=True,
    )
    return p.stdout


def sha256(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def call(binary, *argv, code=0):
    p = subprocess.run(
        [str(binary), *map(str, argv)],
        capture_output=True,
        text=True,
        encoding="utf-8",
        timeout=120,
    )
    assert p.returncode == code, (p.returncode, p.stdout, p.stderr)
    return json.loads(p.stdout)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", required=True, type=Path)
    args = parser.parse_args()
    binary = args.binary.resolve()
    cache_supported = os.name != "nt" and __import__("sys").platform.startswith("linux")

    with tempfile.TemporaryDirectory(prefix="dcc-media-png-srgb-") as td:
        work = Path(td)
        limits = dict(
            threads=1, memory_mb=128, timeout_secs=30, max_pixels=262144,
            max_input_mb=8, max_output_mb=8, min_free_disk_mb=200,
        )

        # 1. Explicit sRGB rendering intent (saturation = 2)
        src = work / "source_srgb.png"
        src.write_bytes(make_rgb_png(32, 24, srgb_intent=2))
        src_hash = sha256(src)
        job = dict(
            schema_version=1, operation="denoise", media="image", content="photo",
            input=src.name, output="out_srgb.png", backend="ffmpeg-nlmeans",
            colorspace="srgb", alpha="opaque", limits=limits,
        )
        job_path = work / "job_srgb.json"
        job_path.write_text(json.dumps(job))

        plan = call(binary, "plan", job_path)
        assert plan["backend"] == "ffmpeg-nlmeans"
        assert plan["source_png_srgb_intent"] == 2
        assert not (work / "out_srgb.png").exists()

        result = call(binary, "run", job_path)
        assert result["status"] == "completed"
        assert result["source_unchanged"] is True
        assert sha256(src) == src_hash

        cm = result["verification"]["color_metadata"]
        assert cm["source_srgb_intent"] == 2
        assert cm["output_srgb_intent"] == 2
        assert cm["pixel_chunks_unchanged"] is True
        assert cm["chunk_crc_valid"] is True
        assert len(cm["raw_backend_sha256"]) == 64

        out = work / "out_srgb.png"
        chunks = parse_png_chunks(out.read_bytes())
        assert chunks[0][0] == b"IHDR"
        srgb_chunks = [p for t, p in chunks if t == b"sRGB"]
        assert srgb_chunks == [b"\x02"]
        assert chunks[-1][0] == b"IEND"

        if cm["normalized"]:
            assert cm["status"] == "normalized"
            assert cm["raw_backend_artifact"] == "raw-backend-result.png"
            # Find raw backup inside staging directory created by run
            raw_candidates = list(work.glob(".dcc-media-*/raw-backend-result.png"))
            assert len(raw_candidates) == 1, raw_candidates
            assert sha256(raw_candidates[0]) == cm["raw_backend_sha256"]
            assert decode_rgb24(raw_candidates[0]) == decode_rgb24(out)
        else:
            assert cm["status"] == "preserved"

        # No-clobber check
        if cache_supported:
            assert call(binary, "run", job_path)["cache_hit"] is True
        else:
            assert call(binary, "run", job_path, code=2)["error"]["code"] == "OUTPUT_EXISTS"

        # 2. Unspecified sRGB rendering intent
        src_plain = work / "source_plain.png"
        src_plain.write_bytes(make_rgb_png(32, 24, srgb_intent=None))
        job_plain = dict(job, input=src_plain.name, output="out_plain.png")
        job_plain_path = work / "job_plain.json"
        job_plain_path.write_text(json.dumps(job_plain))

        res_plain = call(binary, "run", job_plain_path)
        cm_plain = res_plain["verification"]["color_metadata"]
        assert cm_plain["status"] == "unspecified"
        assert cm_plain["source_srgb_intent"] is None
        assert cm_plain["normalized"] is False
        assert cm_plain["pixel_chunks_unchanged"] is None
        assert cm_plain["raw_backend_artifact"] is None

        # 3. Unsupported sRGB rendering intent is rejected by CLI plan
        src_bad = work / "source_bad_intent.png"
        src_bad.write_bytes(make_rgb_png(32, 24, srgb_intent=9))
        job_bad = dict(job, input=src_bad.name, output="out_bad.png")
        job_bad_path = work / "job_bad.json"
        job_bad_path.write_text(json.dumps(job_bad))
        err_bad = call(binary, "plan", job_bad_path, code=2)
        assert err_bad["error"]["code"] == "UNSUPPORTED_COLOR"

        print(json.dumps({
            "success": True,
            "tests": ["explicit_srgb_e2e", "unspecified_srgb_e2e", "unsupported_intent_rejected"],
        }))


if __name__ == "__main__":
    main()
