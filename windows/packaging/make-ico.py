#!/usr/bin/env python3
"""Generate deterministic multi-size Windows .ico (16/24/32/48/64/256 px PNG-in-ICO)
from mac/assets/logo-1024.png.

Uses Pillow (Lanczos) when available, with a pure-stdlib PNG decoder/box-downscaler/encoder
fallback so it runs with zero external dependencies anywhere Python 3 is installed.

Usage:
    python3 windows/packaging/make-ico.py [--src path/to/logo.png] [--out path/to/Darpan.ico]
"""

from __future__ import annotations

import argparse
import struct
import zlib
from pathlib import Path

SIZES = (16, 24, 32, 48, 64, 256)
PNG_SIG = b"\x89PNG\r\n\x1a\n"


def _png_chunk(tag: bytes, payload: bytes) -> bytes:
    crc = zlib.crc32(tag + payload) & 0xFFFFFFFF
    return struct.pack(">I", len(payload)) + tag + payload + struct.pack(">I", crc)


def _encode_png_rgba(w: int, h: int, rgba: bytes) -> bytes:
    stride = w * 4
    raw = bytearray((stride + 1) * h)
    for y in range(h):
        dst = y * (stride + 1)
        raw[dst] = 0  # filter type None (deterministic)
        src = y * stride
        raw[dst + 1 : dst + 1 + stride] = rgba[src : src + stride]
    ihdr = struct.pack(">IIBBBBB", w, h, 8, 6, 0, 0, 0)
    idat = zlib.compress(bytes(raw), level=9)
    return PNG_SIG + _png_chunk(b"IHDR", ihdr) + _png_chunk(b"IDAT", idat) + _png_chunk(b"IEND", b"")


def _paeth(a: int, b: int, c: int) -> int:
    p = a + b - c
    pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
    if pa <= pb and pa <= pc:
        return a
    return b if pb <= pc else c


def _decode_png_rgba_stdlib(data: bytes) -> tuple[int, int, bytes]:
    if not data.startswith(PNG_SIG):
        raise ValueError("source is not a valid PNG")
    pos = 8
    w = h = bit_depth = color_type = 0
    idat_parts: list[bytes] = []
    while pos + 8 <= len(data):
        length, tag = struct.unpack(">I4s", data[pos : pos + 8])
        payload = data[pos + 8 : pos + 8 + length]
        pos += 12 + length
        if tag == b"IHDR":
            w, h, bit_depth, color_type, comp, flt, interlace = struct.unpack(">IIBBBBB", payload)
            if bit_depth != 8 or comp != 0 or flt != 0 or interlace != 0 or color_type not in (2, 6):
                raise ValueError(f"unsupported PNG format (depth={bit_depth}, color={color_type}, interlace={interlace})")
        elif tag == b"IDAT":
            idat_parts.append(payload)
        elif tag == b"IEND":
            break

    bpp = 4 if color_type == 6 else 3
    stride = w * bpp
    raw = zlib.decompress(b"".join(idat_parts))
    recon = bytearray(h * stride)
    src = 0
    for y in range(h):
        ftype = raw[src]
        src += 1
        row_off = y * stride
        for x in range(stride):
            val = raw[src + x]
            a = recon[row_off + x - bpp] if x >= bpp else 0
            b = recon[row_off - stride + x] if y > 0 else 0
            c = recon[row_off - stride + x - bpp] if (x >= bpp and y > 0) else 0
            if ftype == 0:
                out = val
            elif ftype == 1:
                out = (val + a) & 0xFF
            elif ftype == 2:
                out = (val + b) & 0xFF
            elif ftype == 3:
                out = (val + ((a + b) >> 1)) & 0xFF
            elif ftype == 4:
                out = (val + _paeth(a, b, c)) & 0xFF
            else:
                raise ValueError(f"unknown PNG filter {ftype}")
            recon[row_off + x] = out
        src += stride

    if bpp == 4:
        return w, h, bytes(recon)

    rgba = bytearray(w * h * 4)
    for i in range(w * h):
        rgba[i * 4 : i * 4 + 3] = recon[i * 3 : i * 3 + 3]
        rgba[i * 4 + 3] = 255
    return w, h, bytes(rgba)


def _downscale_box_stdlib(src_w: int, src_h: int, rgba: bytes, dst_size: int) -> bytes:
    """Premultiplied-alpha exact-area box downscale."""
    out = bytearray(dst_size * dst_size * 4)
    sx = src_w / dst_size
    sy = src_h / dst_size
    for dy in range(dst_size):
        y0, y1 = dy * sy, (dy + 1) * sy
        iy0, iy1 = int(y0), min(src_h - 1, int(y1))
        for dx in range(dst_size):
            x0, x1 = dx * sx, (dx + 1) * sx
            ix0, ix1 = int(x0), min(src_w - 1, int(x1))
            r = g = b = a = area = 0.0
            for y in range(iy0, iy1 + 1):
                wy = min(y + 1.0, y1) - max(float(y), y0)
                if wy <= 0:
                    continue
                row = y * src_w * 4
                for x in range(ix0, ix1 + 1):
                    wx = min(x + 1.0, x1) - max(float(x), x0)
                    if wx <= 0:
                        continue
                    wgt = wx * wy
                    idx = row + x * 4
                    alpha = rgba[idx + 3] / 255.0
                    r += rgba[idx] * alpha * wgt
                    g += rgba[idx + 1] * alpha * wgt
                    b += rgba[idx + 2] * alpha * wgt
                    a += alpha * wgt
                    area += wgt
            o = (dy * dst_size + dx) * 4
            if a > 1e-6 and area > 0:
                out[o] = min(255, int(round(r / a)))
                out[o + 1] = min(255, int(round(g / a)))
                out[o + 2] = min(255, int(round(b / a)))
                out[o + 3] = min(255, int(round((a / area) * 255.0)))
    return bytes(out)


def _render_pngs(src_path: Path, sizes: tuple[int, ...]) -> list[tuple[int, bytes]]:
    try:
        from PIL import Image  # type: ignore

        with Image.open(src_path) as im:
            rgba_im = im.convert("RGBA")
            resampling = getattr(Image, "Resampling", Image).LANCZOS
            frames: list[tuple[int, bytes]] = []
            for size in sizes:
                resized = rgba_im.resize((size, size), resampling)
                # Re-encode through our deterministic PNG writer so output is 100% reproducible
                # across Pillow / zlib metadata differences.
                frames.append((size, _encode_png_rgba(size, size, resized.tobytes("raw", "RGBA"))))
            return frames
    except ImportError:
        w, h, rgba = _decode_png_rgba_stdlib(src_path.read_bytes())
        return [(size, _encode_png_rgba(size, size, _downscale_box_stdlib(w, h, rgba, size))) for size in sizes]


def build_ico(frames: list[tuple[int, bytes]]) -> bytes:
    header = struct.pack("<HHH", 0, 1, len(frames))
    offset = 6 + 16 * len(frames)
    entries = bytearray()
    payload = bytearray()
    for size, png in frames:
        dim = 0 if size >= 256 else size
        entries += struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(png), offset)
        payload += png
        offset += len(png)
    return header + bytes(entries) + bytes(payload)


def main() -> None:
    repo = Path(__file__).resolve().parents[2]
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--src", type=Path, default=repo / "mac" / "assets" / "logo-1024.png")
    ap.add_argument("--out", type=Path, default=Path(__file__).resolve().parent / "Darpan.ico")
    args = ap.parse_args()

    frames = _render_pngs(args.src, SIZES)
    ico = build_ico(frames)
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_bytes(ico)
    print(f"wrote {args.out} ({len(ico)} bytes, sizes={','.join(str(s) for s, _ in frames)})")


if __name__ == "__main__":
    main()
