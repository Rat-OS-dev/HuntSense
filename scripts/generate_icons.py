#!/usr/bin/env python3
"""Generate the icon set required by Tauri for Windows + Linux builds."""
from pathlib import Path

from PIL import Image, ImageDraw


def main() -> None:
    icons_dir = Path("desktop/src-tauri/icons")
    icons_dir.mkdir(parents=True, exist_ok=True)

    im = Image.new("RGBA", (512, 512), (15, 23, 42, 255))
    draw = ImageDraw.Draw(im)
    draw.rounded_rectangle((64, 64, 448, 448), radius=88, fill=(30, 64, 175, 255))
    draw.line(
        (150, 350, 250, 150, 360, 350),
        fill=(255, 255, 255, 255),
        width=48,
        joint="curve",
    )

    im.save(icons_dir / "icon.png")
    im.save(
        icons_dir / "icon.ico",
        format="ICO",
        sizes=[(256, 256), (128, 128), (64, 64), (48, 48), (32, 32), (16, 16)],
    )

    for size in (32, 128, 256, 512):
        im.resize((size, size), Image.LANCZOS).save(icons_dir / f"{size}x{size}.png")

    # 128x128@2x is 256x256
    im.resize((256, 256), Image.LANCZOS).save(icons_dir / "128x128@2x.png")

    print(f"Icons written to {icons_dir.resolve()}")


if __name__ == "__main__":
    main()
