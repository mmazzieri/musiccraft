#!/usr/bin/env python3
"""Writes every size of the MusicCraft icon that the packages need.

The artwork is `assets/app-icon/musiccraft-source.png` (1024 x 1024, a rounded tile with transparent
corners): an engraved nightingale singing, on a blue tile, made for MusicCraft by Mauro Mazzieri with Google Gemini and released under
MIT OR Apache-2.0 like the code (see ATTRIBUTION.md). This script only scales it. Outputs, committed:

  assets/app-icon/hicolor/<n>x<n>/apps/it.mauromazzieri.musiccraft.png
  assets/app-icon/musiccraft-1024.png        source of the macOS .icns (Apple's grid: a transparent margin)
  assets/app-icon/musiccraft.ico             Windows (16-256)
  assets/app-icon/window-64.rgba        raw RGBA for the window icon (include_bytes!)

Run from the repository root: python3 tools/icons.py
"""
from pathlib import Path
from PIL import Image

ROOT = Path(__file__).resolve().parent.parent
OUT = ROOT / "assets" / "app-icon"
APP_ID = "it.mauromazzieri.musiccraft"
SOURCE = OUT / "musiccraft-source.png"
S = 1024


def draw(size_px: int, margin: float = 0.0) -> Image.Image:
    """The icon at `size_px`; `margin` is a transparent border as a fraction of the side."""
    src = Image.open(SOURCE).convert("RGBA")
    inner = max(1, round(size_px * (1 - 2 * margin)))
    tile = src.resize((inner, inner), Image.LANCZOS)
    img = Image.new("RGBA", (size_px, size_px), (0, 0, 0, 0))
    off = (size_px - inner) // 2
    img.paste(tile, (off, off))
    return img


def main() -> None:
    for n in (16, 24, 32, 48, 64, 128, 256, 512):
        d = OUT / "hicolor" / f"{n}x{n}" / "apps"
        d.mkdir(parents=True, exist_ok=True)
        draw(n).save(d / f"{APP_ID}.png", optimize=True)
    draw(S, margin=100 / 1024).save(OUT / "musiccraft-1024.png", optimize=True)
    draw(256).save(OUT / "musiccraft.ico", sizes=[(n, n) for n in (16, 20, 24, 32, 40, 48, 64, 128, 256)])
    (OUT / "window-64.rgba").write_bytes(draw(64).tobytes())


if __name__ == "__main__":
    main()
