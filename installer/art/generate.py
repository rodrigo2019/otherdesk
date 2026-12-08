"""Draw the installer's wizard images from Otherdesk's own mark.

    python installer/art/generate.py

Writes, next to this file, the bitmaps installer/Otherdesk.iss names:

- side-<scale>.bmp: the panel on the welcome and finish pages (164 x 314 at
  100 %): the window's dark colour, the mark lit by the accent, the name;
- small-<scale>.bmp: the mark in the top right of every other page (55 x 55
  at 100 %), 32-bit with straight alpha (WizardImageAlphaFormat=defined) so
  it sits on the light and the dark wizard alike;

at 100, 150, 200 and 250 %; setup picks the one closest to the screen's
scale.

The drawing is HTML rendered by Microsoft Edge in headless mode (present on
every Windows 11) and turned into BMP with Pillow. The bitmaps are committed:
building the installer needs neither.
"""

from __future__ import annotations

import subprocess
import sys
import tempfile
from pathlib import Path

from PIL import Image

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
MARK = ROOT / "assets" / "brand" / "otherdesk-mark-dark.svg"
EDGE_CANDIDATES = [
    Path(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"),
    Path(r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"),
]
SCALES = {"100": 1.0, "150": 1.5, "200": 2.0, "250": 2.5}
SIDE = (164, 314)
SMALL = (55, 55)

FONT = "'Segoe UI Variable Display', 'Segoe UI Variable Text', 'Segoe UI', sans-serif"


def side_html() -> str:
    mark = MARK.as_uri()
    # Two screens side by side under the name: this computer and the other
    # one, the second in the colour DESIGN.md gives another computer.
    return f"""<!doctype html><html><head><meta charset="utf-8"><style>
html, body {{ margin: 0; width: {SIDE[0]}px; height: {SIDE[1]}px; overflow: hidden; }}
body {{
  font-family: {FONT};
  color: #F2F1F5;
  background:
    radial-gradient(130px 120px at 50% 34%, rgba(123, 104, 238, 0.34), transparent 72%),
    radial-gradient(160px 90px at 50% 100%, rgba(154, 168, 250, 0.12), transparent 70%),
    linear-gradient(180deg, #232227 0%, #1B1A1E 55%, #141317 100%);
  position: relative;
}}
.mark {{
  position: absolute; left: 50%; top: 74px; transform: translateX(-50%);
  width: 100px; filter: drop-shadow(0 8px 16px rgba(0, 0, 0, 0.5));
}}
.name {{
  position: absolute; left: 0; right: 0; top: 168px; text-align: center;
  font-size: 24px; font-weight: 650; letter-spacing: -0.4px; line-height: 1;
}}
.line {{
  position: absolute; left: 14px; right: 14px; top: 200px; text-align: center;
  font-size: 11px; line-height: 1.35; color: #B9B6C4;
}}
.screens {{
  position: absolute; left: 0; right: 0; bottom: 30px;
  display: flex; justify-content: center; gap: 8px;
}}
.screen {{
  width: 50px; height: 32px; border-radius: 4px; position: relative;
  background: #2A292F; border: 1px solid #3A3940;
}}
.screen.other {{
  background: linear-gradient(180deg, rgba(154, 168, 250, 0.30), rgba(154, 168, 250, 0.12));
  border-color: rgba(154, 168, 250, 0.5);
}}
.screen::after {{
  content: ""; position: absolute; left: 0; right: 0; bottom: 0; height: 4px;
  border-radius: 0 0 3px 3px; background: rgba(255, 255, 255, 0.07);
}}
.screen.here {{ outline: 1.5px solid #7B68EE; outline-offset: 2px; }}
</style></head><body>
<img class="mark" src="{mark}">
<div class="name">Otherdesk</div>
<div class="line">Another computer,<br>one desktop away</div>
<div class="screens"><div class="screen"></div><div class="screen other here"></div></div>
</body></html>"""


def small_html() -> str:
    mark = MARK.as_uri()
    return f"""<!doctype html><html><head><meta charset="utf-8"><style>
html, body {{ margin: 0; width: {SMALL[0]}px; height: {SMALL[1]}px; overflow: hidden;
  background: transparent; }}
body {{ display: flex; align-items: center; justify-content: center; }}
img {{ display: block; width: 47px; }}
</style></head><body><img src="{mark}"></body></html>"""


def edge() -> Path:
    for candidate in EDGE_CANDIDATES:
        if candidate.is_file():
            return candidate
    sys.exit("Microsoft Edge was not found; it renders the images.")


def render(html: str, size: tuple[int, int], scale: float, png: Path, transparent: bool) -> None:
    page = png.with_suffix(".html")
    page.write_text(html, encoding="utf-8")
    arguments = [
        str(edge()),
        "--headless=new",
        "--disable-gpu",
        "--hide-scrollbars",
        "--allow-file-access-from-files",
        f"--force-device-scale-factor={scale}",
        f"--window-size={size[0]},{size[1]}",
        f"--screenshot={png}",
    ]
    if transparent:
        arguments.append("--default-background-color=00000000")
    arguments.append(page.as_uri())
    subprocess.run(arguments, check=True, capture_output=True)


def main() -> None:
    with tempfile.TemporaryDirectory() as scratch:
        scratch_dir = Path(scratch)
        for label, scale in SCALES.items():
            want = lambda size: (round(size[0] * scale), round(size[1] * scale))  # noqa: E731

            png = scratch_dir / f"side-{label}.png"
            render(side_html(), SIDE, scale, png, transparent=False)
            side = Image.open(png).convert("RGB").resize(want(SIDE), Image.LANCZOS)
            side.save(HERE / f"side-{label}.bmp")

            png = scratch_dir / f"small-{label}.png"
            render(small_html(), SMALL, scale, png, transparent=True)
            small = Image.open(png).convert("RGBA").resize(want(SMALL), Image.LANCZOS)
            small.save(HERE / f"small-{label}.bmp")
            print(f"{label}%: side {side.size}, small {small.size}")


if __name__ == "__main__":
    main()
