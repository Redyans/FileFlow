"""Build FileFlow's PNG and nine-layer Windows ICO from assets/FileFlow.svg.

Requires Python 3.10+ and Pillow. The deliberately small SVG vocabulary keeps the
editable master and every size on the same geometry without another renderer.
"""
from pathlib import Path
import struct
import xml.etree.ElementTree as ET
from PIL import Image, ImageColor, ImageDraw

ROOT = Path(__file__).resolve().parent.parent
ASSETS = ROOT / "assets"
SIZES = (16, 20, 24, 32, 40, 48, 64, 128, 256)
NS = {"s": "http://www.w3.org/2000/svg"}


def render(size):
    root = ET.parse(ASSETS / "FileFlow.svg").getroot()
    view = tuple(map(float, root.attrib["viewBox"].split()))
    assert view == (0, 0, 64, 64), "The master must retain its 64-unit viewBox"
    # Render each icon size independently to preserve the small-size outlines.
    scale = size * 8 / 64
    full = size * 8
    stops = root.findall("s:defs/s:linearGradient/s:stop", NS)
    first, last = (ImageColor.getrgb(stop.attrib["stop-color"]) for stop in stops)
    image = Image.new("RGBA", (full, full))
    draw = ImageDraw.Draw(image)
    for y in range(full):
        t = y / max(1, full - 1)
        draw.line((0, y, full, y), fill=tuple(round(a + (b - a) * t) for a, b in zip(first, last)) + (255,))
    rect = root.find("s:rect", NS)
    mask = Image.new("L", image.size)
    ImageDraw.Draw(mask).rounded_rectangle(
        (0, 0, full - 1, full - 1), radius=float(rect.attrib["rx"]) * scale, fill=255
    )
    image.putalpha(mask)
    for group in root.findall("s:g", NS):
        color = ImageColor.getrgb(group.attrib["fill"]) + (255,)
        for shape in group:
            assert shape.tag.endswith("polygon"), "Unsupported SVG shape"
            points = [tuple(float(c) * scale for c in p.split(",")) for p in shape.attrib["points"].split()]
            draw.polygon(points, fill=color)
    image = image.resize((size, size), Image.Resampling.LANCZOS)
    # Keep fully transparent corners despite the resampling filter tail.
    image.putalpha(image.getchannel("A").point(lambda a: 0 if a <= 8 else 255 if a >= 253 else a))
    return image


def dib(image):
    size = image.width
    rgba = image.tobytes()
    bgra = bytearray()
    mask_stride = ((size + 31) // 32) * 4
    mask = bytearray(mask_stride * size)
    for row in range(size - 1, -1, -1):
        for col in range(size):
            offset = (row * size + col) * 4
            r, g, b, a = rgba[offset:offset + 4]
            bgra.extend((b, g, r, a))
            if a == 0:
                out_row = size - 1 - row
                mask[out_row * mask_stride + col // 8] |= 0x80 >> (col % 8)
    header = struct.pack("<IIIHHIIIIII", 40, size, size * 2, 1, 32, 0, len(bgra), 0, 0, 0, 0)
    return header + bgra + mask


def main():
    images = [render(size) for size in SIZES]
    images[-1].save(ASSETS / "FileFlow.png", optimize=True)
    layers = [dib(image) for image in images]
    offset = 6 + 16 * len(SIZES)
    directory = bytearray(struct.pack("<HHH", 0, 1, len(SIZES)))
    for size, layer in zip(SIZES, layers):
        directory.extend(struct.pack("<BBBBHHII", size % 256, size % 256, 0, 0, 1, 32, len(layer), offset))
        offset += len(layer)
    (ASSETS / "FileFlow.ico").write_bytes(directory + b"".join(layers))
    # A contact sheet makes the smallest sizes easy to inspect at native scale.
    preview = Image.new("RGBA", (452, 402), "#1B1E24")
    at = 12
    draw = ImageDraw.Draw(preview)
    for size, image in zip(SIZES[:7], images[:7]):
        preview.alpha_composite(image, (at, 24))
        draw.text((at, 6), str(size), fill="#E2E7EF")
        at += size + 12
    preview.alpha_composite(images[-2], (12, 120))
    preview.alpha_composite(images[-1], (172, 120))
    draw.text((12, 102), "128", fill="#E2E7EF")
    draw.text((172, 102), "256", fill="#E2E7EF")
    preview.save(ASSETS / "FileFlow-preview.png")
    print("Generated", ASSETS / "FileFlow.ico")
    print("Sizes", ", ".join(map(str, SIZES)))


if __name__ == "__main__":
    main()

