#!/usr/bin/env python3
"""Write crates/moorust-desk/assets/glyphs.bin: the characters the desktop font
(the noto-sans-mono-bitmap crate) does not have, drawn at the same size.

The crate only covers Latin; this adds Greek, Cyrillic, more Latin (Vietnamese,
Romanian), punctuation, currency, arrows, maths, shapes and symbols. Glyphs come
from Noto Sans Mono (the crate's own font) and, where it has none, DejaVu Sans
Mono. Both are free fonts (SIL OFL / Bitstream Vera licence).

It also writes crates/moorust-desk/src/compose_table.rs: letter + combining mark
pairs that Unicode composes into one character (e + U+0301 = é), so text in
decomposed form (macOS file names, some web pages) shows with the accents on.

Needs Python 3 with Pillow and the two fonts (Ubuntu: fonts-noto-core,
fonts-dejavu-core). Format, all little-endian:
    u16 count, count x u32 code points (ascending), count x 56 bytes of glyph:
    16 rows of 7 pixels, 4 bits of coverage each, high nibble first.
"""
import os
import struct
import sys
import unicodedata

from PIL import Image, ImageDraw, ImageFont

W, H = 7, 16
# Size and offset that reproduce the crate's own rasters (found by comparing
# rendered 'A', 'g', 'H', '|', 'W', 'm', '0', '@' with the crate's pixels).
FONTS = [
    ("/usr/share/fonts/truetype/noto/NotoSansMono-Regular.ttf", 11, 0, -1),
    ("/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf", 10.5, 0, 1),
]
RANGES = [
    (0x0180, 0x024F),  # Latin Extended-B (Romanian, African languages)
    (0x02C6, 0x02DD),  # spacing accents
    (0x0370, 0x03FF),  # Greek
    (0x0400, 0x04FF),  # Cyrillic
    (0x1E00, 0x1EFF),  # Latin Extended Additional (Vietnamese)
    (0x2010, 0x205E),  # general punctuation
    (0x2070, 0x209C),  # superscripts and subscripts
    (0x20A0, 0x20C0),  # currency
    (0x2100, 0x214F),  # letterlike symbols
    (0x2150, 0x218B),  # number forms
    (0x2190, 0x21FF),  # arrows
    (0x2200, 0x22FF),  # mathematical operators
    (0x2300, 0x23FF),  # miscellaneous technical
    (0x2500, 0x259F),  # box drawing and blocks (lines are also drawn by hand)
    (0x25A0, 0x25FF),  # geometric shapes
    (0x2600, 0x26FF),  # miscellaneous symbols
    (0x2700, 0x27BF),  # dingbats
    (0x27E8, 0x27EB),  # angle brackets
    (0xFB00, 0xFB06),  # ligatures
]
# Already in the crate with the features moorust-desk enables.
CRATE = [(0x20, 0x7E), (0xA0, 0xFF), (0x100, 0x17F), (0xFFFC, 0xFFFD)]


def wide(cp):
    return unicodedata.east_asian_width(chr(cp)) in ("W", "F")


def render(font, cp, dx, dy):
    im = Image.new("L", (W, H), 0)
    ImageDraw.Draw(im).text((dx, dy), chr(cp), font=font, fill=255)
    return im


def missing(font, cp):
    """True when the font has no glyph: it draws the same as an unassigned code point."""
    large = font.font_variant(size=48)

    def big(c):
        im = Image.new("L", (64, 64), 0)
        ImageDraw.Draw(im).text((4, 4), chr(c), font=large, fill=255)
        return im.tobytes()

    return big(cp) == big(0x10FFFD) or not any(big(cp))


def main():
    loaded = []
    for path, size, dx, dy in FONTS:
        if not os.path.exists(path):
            sys.exit(f"missing font {path}")
        loaded.append((ImageFont.truetype(path, size=size), dx, dy))
    glyphs = []
    for a, b in RANGES:
        for cp in range(a, b + 1):
            if any(x <= cp <= y for x, y in CRATE) or wide(cp):
                continue
            cat = unicodedata.category(chr(cp))
            if cat in ("Cn", "Mn", "Me", "Cf", "Zs", "Zl", "Zp", "Cc"):
                continue
            for font, dx, dy in loaded:
                if not missing(font, cp):
                    im = render(font, cp, dx, dy)
                    if any(im.tobytes()):
                        glyphs.append((cp, im))
                    break
    out = bytearray(struct.pack("<H", len(glyphs)))
    for cp, _ in glyphs:
        out += struct.pack("<I", cp)
    for _, im in glyphs:
        px = [min(15, (v + 8) // 17) for v in im.tobytes()]
        for i in range(0, len(px), 2):
            hi = px[i]
            lo = px[i + 1] if i + 1 < len(px) else 0
            out.append(hi << 4 | lo)
    here = os.path.dirname(os.path.abspath(__file__))
    dest = os.path.join(here, "..", "crates", "moorust-desk", "assets", "glyphs.bin")
    with open(dest, "wb") as f:
        f.write(out)
    print(f"{len(glyphs)} glyphs, {len(out)} bytes -> {dest}", file=sys.stderr)

    # Compositions whose letter and result are both narrow and below U+2000
    # (Latin, Greek, Cyrillic, Vietnamese stacking one mark at a time).
    pairs = []
    for base in range(0x20, 0x2000):
        if unicodedata.category(chr(base))[0] not in "LS" and base > 0x7F:
            continue
        for mark in range(0x300, 0x370):
            c = unicodedata.normalize("NFC", chr(base) + chr(mark))
            if len(c) == 1 and ord(c) < 0x2000:
                pairs.append((base, mark, ord(c)))
    pairs.sort()
    dest = os.path.join(here, "..", "crates", "moorust-desk", "src", "compose_table.rs")
    with open(dest, "w") as f:
        f.write(f"// Generated by scripts/gen-glyphs.py from Unicode {unicodedata.unidata_version}. Do not edit.\n\n")
        f.write("/// (letter, combining mark, the two composed), sorted.\n")
        f.write("pub(crate) const COMPOSE: &[(u16, u16, u16)] = &[\n")
        for i in range(0, len(pairs), 6):
            f.write("    " + ", ".join(f"(0x{a:x}, 0x{b:x}, 0x{c:x})" for a, b, c in pairs[i:i + 6]) + ",\n")
        f.write("];\n")
    print(f"{len(pairs)} compositions -> {dest}", file=sys.stderr)


main()
