#!/usr/bin/env python3
"""Deterministically render Hallmark icons without external image libraries.

Produces RGBA PNGs (matching packaging/icons/hallmark.svg), a Windows .ico and a
macOS .iconset directory. Pure Python stdlib so release builds are reproducible
and need no Cairo/ImageMagick/font installation.

Usage:
    python3 scripts/build_icons.py --png-dir out/icons --ico out/hallmark.ico \
        --iconset out/hallmark.iconset
"""

import argparse
import math
import struct
import zlib
from pathlib import Path

BG = (0x1B, 0x1C, 0x23)
CARD = (0x26, 0x27, 0x33)
GOLD = (0xE4, 0xB6, 0x57)

PNG_SIZES = (16, 32, 48, 64, 128, 256, 512)
ICONSET = (
    (16, "icon_16x16.png"),
    (32, "icon_16x16@2x.png"),
    (32, "icon_32x32.png"),
    (64, "icon_32x32@2x.png"),
    (128, "icon_128x128.png"),
    (256, "icon_128x128@2x.png"),
    (256, "icon_256x256.png"),
    (512, "icon_256x256@2x.png"),
    (512, "icon_512x512.png"),
    (1024, "icon_512x512@2x.png"),
)


def rounded_rect_sdf(x: float, y: float, half: float, radius: float) -> float:
    qx = abs(x - 0.5) - (half - radius)
    qy = abs(y - 0.5) - (half - radius)
    return math.hypot(max(qx, 0.0), max(qy, 0.0)) + min(max(qx, qy), 0.0) - radius


def segment_distance(px: float, py: float, ax: float, ay: float, bx: float, by: float) -> float:
    dx, dy = bx - ax, by - ay
    t = max(0.0, min(1.0, ((px - ax) * dx + (py - ay) * dy) / (dx * dx + dy * dy)))
    return math.hypot(px - (ax + t * dx), py - (ay + t * dy))


def blend(dst: tuple[int, int, int, int], src: tuple[int, int, int], alpha: float) -> tuple[int, int, int, int]:
    a = max(0.0, min(1.0, alpha))
    if a == 0.0:
        return dst
    da = dst[3] / 255.0
    out_a = a + da * (1.0 - a)
    if out_a == 0.0:
        return (0, 0, 0, 0)
    rgb = tuple(
        round((src[i] * a + dst[i] * da * (1.0 - a)) / out_a)
        for i in range(3)
    )
    return (*rgb, round(out_a * 255))


def sample(x: float, y: float) -> tuple[int, int, int, int]:
    """Evaluate the icon at normalised (x, y) in [0, 1]."""
    px, py = x * 256.0, y * 256.0
    color = (0, 0, 0, 0)

    # Rounded-square base.
    edge = rounded_rect_sdf(x, y, 0.5, 48.0 / 256.0)
    base_alpha = max(0.0, min(1.0, 0.5 - edge * 256.0))
    color = blend(color, BG, base_alpha)
    if base_alpha == 0.0:
        return color

    r = math.hypot(px - 128.0, py - 128.0)
    # Inner medallion.
    card_alpha = max(0.0, min(1.0, (64.0 - r) + 0.5))
    color = blend(color, CARD, card_alpha)
    inner_stroke = max(0.0, min(1.0, 3.0 - abs(r - 64.0)))
    color = blend(color, GOLD, inner_stroke)
    # Outer golden ring.
    outer_stroke = max(0.0, min(1.0, 8.0 - abs(r - 88.0)))
    color = blend(color, GOLD, outer_stroke)
    # Stamp checkmark with round caps and joins.
    d = min(
        segment_distance(px, py, 92.0, 130.0, 118.0, 156.0),
        segment_distance(px, py, 118.0, 156.0, 166.0, 102.0),
    )
    color = blend(color, GOLD, max(0.0, min(1.0, 8.0 - d)))
    return color


def render(size: int) -> bytes:
    """Return unfiltered RGBA pixel bytes for a size x size icon."""
    rows = bytearray()
    ss = 3 if size < 64 else 2
    for y in range(size):
        for x in range(size):
            acc = [0, 0, 0, 0]
            for sy in range(ss):
                for sx in range(ss):
                    c = sample((x + (sx + 0.5) / ss) / size, (y + (sy + 0.5) / ss) / size)
                    for i in range(4):
                        acc[i] += c[i]
            n = ss * ss
            rows.extend(round(v / n) for v in acc)
    return bytes(rows)


def png_chunk(kind: bytes, data: bytes) -> bytes:
    return (
        struct.pack(">I", len(data))
        + kind
        + data
        + struct.pack(">I", zlib.crc32(kind + data) & 0xFFFFFFFF)
    )


def encode_png(size: int | tuple[int, int], rgba: bytes) -> bytes:
    width, height = size if isinstance(size, tuple) else (size, size)
    ihdr = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
    stride = width * 4
    filtered = bytearray()
    for y in range(height):
        filtered.append(0)  # PNG filter: None
        filtered.extend(rgba[y * stride : (y + 1) * stride])
    return (
        b"\x89PNG\r\n\x1a\n"
        + png_chunk(b"IHDR", ihdr)
        + png_chunk(b"IDAT", zlib.compress(bytes(filtered), level=9))
        + png_chunk(b"IEND", b"")
    )


def decode_png(data: bytes) -> tuple[int, int, bytes]:
    """Decode the uncompressed RGBA scanlines of a filter-0 RGBA PNG."""
    if data[:8] != b"\x89PNG\r\n\x1a\n":
        raise ValueError("not a PNG")
    offset = 8
    width = height = 0
    idat = bytearray()
    while offset < len(data):
        length = struct.unpack(">I", data[offset : offset + 4])[0]
        kind = data[offset + 4 : offset + 8]
        payload = data[offset + 8 : offset + 8 + length]
        if kind == b"IHDR":
            width, height, depth, color = struct.unpack(">IIBB", payload[:10])
            if (depth, color) != (8, 6):
                raise ValueError("expected 8-bit RGBA PNG")
        elif kind == b"IDAT":
            idat.extend(payload)
        elif kind == b"IEND":
            break
        offset += 12 + length
    raw = zlib.decompress(bytes(idat))
    stride = width * 4
    if len(raw) != height * (stride + 1):
        raise ValueError("unexpected PNG scanline size")
    rows = bytearray()
    for y in range(height):
        row_start = y * (stride + 1)
        if raw[row_start] != 0:
            raise ValueError("expected filter-0 PNG scanlines")
        rows.extend(raw[row_start + 1 : row_start + 1 + stride])
    return width, height, bytes(rows)


def decode_ico(data: bytes) -> list[tuple[int, bytes]]:
    reserved, kind, count = struct.unpack("<HHH", data[:6])
    if (reserved, kind) != (0, 1):
        raise ValueError("not an ICO")
    entries = []
    for i in range(count):
        width, height, _, _, _, _, size, offset = struct.unpack(
            "<BBBBHHII", data[6 + 16 * i : 22 + 16 * i]
        )
        entries.append((width or 256, data[offset : offset + size]))
    return entries


def encode_ico(pngs: list[tuple[int, bytes]]) -> bytes:
    """Windows ICO container with PNG-compressed RGBA entries."""
    header = struct.pack("<HHH", 0, 1, len(pngs))
    offset = 6 + 16 * len(pngs)
    entries = bytearray()
    payload = bytearray()
    for size, data in pngs:
        entries.extend(struct.pack("<BBBBHHII", size % 256, size % 256, 0, 0, 1, 32, len(data), offset))
        payload.extend(data)
        offset += len(data)
    return header + bytes(entries) + bytes(payload)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--png-dir", type=Path, help="write hallmark-<size>.png for each size")
    parser.add_argument("--ico", type=Path, help="write a Windows hallmark.ico")
    parser.add_argument("--iconset", type=Path, help="write a macOS hallmark.iconset directory")
    parser.add_argument("--msix-assets", type=Path, help="write MSIX logo PNG assets")
    parser.add_argument("--check", action="store_true", help="verify committed PNG/ICO icons match generated bytes")
    args = parser.parse_args()
    if not any((args.png_dir, args.ico, args.iconset, args.msix_assets, args.check)):
        parser.error("specify at least one output option")

    cache: dict[int, bytes] = {}

    def png(size: int) -> bytes:
        if size not in cache:
            cache[size] = encode_png(size, render(size))
        return cache[size]

    if args.check:
        # Compare decoded RGBA pixels rather than compressed bytes: zlib output
        # may vary across Python/zlib versions while pixel content is identical.
        icons = Path(__file__).resolve().parent.parent / "packaging" / "icons"
        for size in PNG_SIZES:
            width, height, pixels = decode_png((icons / f"hallmark-{size}.png").read_bytes())
            if (width, height, pixels) != (size, size, render(size)):
                raise SystemExit(f"ERROR: packaging/icons/hallmark-{size}.png is not reproducible")
        ico_entries = decode_ico((icons / "hallmark.ico").read_bytes())
        ico_sizes = (16, 32, 48, 64, 128, 256)
        if len(ico_entries) != len(ico_sizes):
            raise SystemExit("ERROR: packaging/icons/hallmark.ico has unexpected entry count")
        for (entry_size, payload), size in zip(ico_entries, ico_sizes):
            width, height, pixels = decode_png(payload)
            if (entry_size, width, height, pixels) != (size, size, size, render(size)):
                raise SystemExit("ERROR: packaging/icons/hallmark.ico is not reproducible")
        print("OK: committed PNG and ICO icons match deterministic generator")
        return 0

    if args.png_dir:
        args.png_dir.mkdir(parents=True, exist_ok=True)
        for size in PNG_SIZES:
            (args.png_dir / f"hallmark-{size}.png").write_bytes(png(size))
    if args.ico:
        args.ico.parent.mkdir(parents=True, exist_ok=True)
        args.ico.write_bytes(encode_ico([(s, png(s)) for s in (16, 32, 48, 64, 128, 256)]))
    if args.iconset:
        args.iconset.mkdir(parents=True, exist_ok=True)
        for size, name in ICONSET:
            (args.iconset / name).write_bytes(png(size))
    if args.msix_assets:
        args.msix_assets.mkdir(parents=True, exist_ok=True)
        (args.msix_assets / "Square44x44Logo.png").write_bytes(png(44))
        (args.msix_assets / "Square150x150Logo.png").write_bytes(png(150))
        (args.msix_assets / "StoreLogo.png").write_bytes(png(50))
        # Wide 310x150 tile: 150x150 icon centred on the dark base.
        _, _, icon150 = decode_png(png(150))
        wide = bytearray()
        for y in range(150):
            for x in range(310):
                ix = x - 80
                if 0 <= ix < 150:
                    off = (y * 150 + ix) * 4
                    wide.extend(icon150[off : off + 4])
                else:
                    wide.extend((*BG, 255))
        (args.msix_assets / "Wide310x150Logo.png").write_bytes(encode_png((310, 150), bytes(wide)))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
