#!/usr/bin/env python3
"""Generate launcher PNG icons at all Android densities (Pillow only)."""
from pathlib import Path
from PIL import Image, ImageDraw

HERE = Path(__file__).resolve().parent
DENSITIES = {
    "mipmap-mdpi": 48,
    "mipmap-hdpi": 72,
    "mipmap-xhdpi": 96,
    "mipmap-xxhdpi": 144,
    "mipmap-xxxhdpi": 192,
}
NAVY = (15, 23, 42, 255)
TEAL = (13, 148, 136, 255)
WHITE = (230, 235, 242, 255)


def make(size: int) -> Image.Image:
    s = size * 4  # supersample for smooth edges
    img = Image.new("RGBA", (s, s), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)
    d.rounded_rectangle([0, 0, s - 1, s - 1], radius=int(s * 0.22), fill=NAVY)
    d.ellipse([s * 0.14, s * 0.14, s * 0.86, s * 0.86], outline=TEAL, width=int(s * 0.055))
    # ascending "pnl" polyline
    pts = [
        (0.24, 0.66), (0.38, 0.55), (0.49, 0.60),
        (0.61, 0.40), (0.72, 0.46), (0.79, 0.30),
    ]
    xy = [(int(x * s), int(y * s)) for x, y in pts]
    d.line(xy, fill=WHITE, width=int(s * 0.065), joint="curve")
    r = int(s * 0.043)
    for x, y in (xy[0], xy[-1]):
        d.ellipse([x - r, y - r, x + r, y + r], fill=TEAL)
    return img.resize((size, size), Image.LANCZOS)


def main() -> None:
    for folder, size in DENSITIES.items():
        out = HERE / "res" / folder
        out.mkdir(parents=True, exist_ok=True)
        make(size).save(out / "ic_launcher.png")
        print(f"{out / 'ic_launcher.png'} ({size}x{size})")


if __name__ == "__main__":
    main()
