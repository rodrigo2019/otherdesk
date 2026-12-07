"""Draws every Otherdesk logo file from one definition of the mark.

The mark is two identical L-shaped pieces, the second turned 180 degrees, fitted
together with a Z-shaped gap: one screen and the other one.

    python assets/brand/generate.py --font path/to/Inter-SemiBold.ttf

Needs Pillow, and fontTools for the wordmark. Inter (SIL Open Font License) is
the font Rune draws the app with; its outlines are baked into the SVGs, so
nothing that shows the logo needs the font.
"""

import argparse
import math
from pathlib import Path

from PIL import Image, ImageDraw

HERE = Path(__file__).resolve().parent

PURPLE = "#6449DB"     # this computer
PERIWINKLE = "#8B9CF8"  # the other one
INK = "#16151C"
PAPER = "#F1F0F6"
# The mark on dark backgrounds: the same two colours, a little lighter.
PURPLE_ON_DARK = "#7E68E8"
PERIWINKLE_ON_DARK = "#A3B0FA"

X, Y = 100, 64  # the whole mark


def piece(g=6.0, arm=28.0, h=50.0, tl=16.0, tr=10.0, bl=10.0):
    """One L-shaped piece as path commands: ("M"|"L", x, y) or ("A", r, x, y).

    g: the gap between the pieces. arm: width of the arm that interlocks.
    h: height of one piece. tl, tr, bl: radii of its outer corners. The corners
    along the gap stay sharp, so the two pieces read as one shape cut in two.
    """
    a = (Y - g) / 2       # where the arm ends
    w = (X - g + arm) / 2  # width of one piece
    n = w - arm           # where the notch starts
    return [
        ("M", tl, 0), ("L", w - tr, 0), ("A", tr, w, tr),
        ("L", w, a), ("L", n, a), ("L", n, h),
        ("L", bl, h), ("A", bl, 0, h - bl),
        ("L", 0, tl), ("A", tl, tl, 0),
    ]


# Large sizes keep the drawn gap; at tray sizes it is widened so it survives.
REGULAR = piece()
OPEN = piece(g=11, arm=30)


def turned(cmds):
    """The other piece: the same shape turned 180 degrees about the mark's centre."""
    out = []
    for c in cmds:
        if c[0] == "A":
            out.append(("A", c[1], X - c[2], Y - c[3]))
        else:
            out.append((c[0], X - c[1], Y - c[2]))
    return out


def fmt(v):
    return f"{v:.2f}".rstrip("0").rstrip(".")


def svg_path(cmds, dx=0.0, dy=0.0, s=1.0):
    d = []
    for c in cmds:
        if c[0] == "A":
            r = c[1] * s
            d.append(f"A{fmt(r)} {fmt(r)} 0 0 1 {fmt(dx + c[2] * s)} {fmt(dy + c[3] * s)}")
        else:
            d.append(f"{c[0]}{fmt(dx + c[1] * s)} {fmt(dy + c[2] * s)}")
    return "".join(d) + "Z"


def polygon(cmds, scale, dx, dy, steps=24):
    """The path as points, each arc sampled (all arcs here are clockwise quarter turns)."""
    pts, cur = [], None
    for c in cmds:
        if c[0] == "A":
            r, x1, y1 = c[1], c[2], c[3]
            x0, y0 = cur
            # The centre lies where a clockwise quarter turn from (x0, y0) to (x1, y1) puts it.
            cands = [(x0, y1), (x1, y0)]
            cx, cy = max(cands, key=lambda p: (x0 - p[0]) * (y1 - p[1]) - (y0 - p[1]) * (x1 - p[0]))
            a0 = math.atan2(y0 - cy, x0 - cx)
            a1 = math.atan2(y1 - cy, x1 - cx)
            if a1 < a0:
                a1 += 2 * math.pi
            for i in range(1, steps + 1):
                t = a0 + (a1 - a0) * i / steps
                pts.append((cx + r * math.cos(t), cy + r * math.sin(t)))
            cur = (x1, y1)
        else:
            cur = (c[1], c[2])
            pts.append(cur)
    return [(dx + x * scale, dy + y * scale) for x, y in pts]


def render(size, a=PURPLE, b=PERIWINKLE, shape=None, pad=0.0, ss=16):
    """The mark centred in a transparent size×size square, `pad` of the side left free."""
    shape = shape or (OPEN if size <= 32 else REGULAR)
    big = size * ss
    scale = big * (1 - 2 * pad) / X
    dx = big * pad
    dy = (big - Y * scale) / 2
    img = Image.new("RGBA", (big, big), (0, 0, 0, 0))
    draw = ImageDraw.Draw(img)
    draw.polygon(polygon(shape, scale, dx, dy), fill=a)
    draw.polygon(polygon(turned(shape), scale, dx, dy), fill=b)
    return img.resize((size, size), Image.Resampling.BOX)


def mark_svg(a, b, shape=REGULAR, title="Otherdesk"):
    return (
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {X} {Y}">\n'
        f"  <title>{title}</title>\n"
        f'  <path fill="{a}" d="{svg_path(shape)}"/>\n'
        f'  <path fill="{b}" d="{svg_path(turned(shape))}"/>\n'
        "</svg>\n"
    )


def macos_icon_svg():
    """The rounded-square app icon macOS expects. Windows uses the bare mark."""
    s, pad = 1024, 184
    k = (s - 2 * pad) / X
    dy = (s - Y * k) / 2
    return (
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {s} {s}">\n'
        "  <title>Otherdesk</title>\n"
        f'  <rect width="{s}" height="{s}" rx="{s * 0.225:.0f}" fill="{PURPLE}"/>\n'
        f'  <path fill="#FFFFFF" d="{svg_path(REGULAR, pad, dy, k)}"/>\n'
        f'  <path fill="#C9D0FC" d="{svg_path(turned(REGULAR), pad, dy, k)}"/>\n'
        "</svg>\n"
    )


def wordmark(font_path, text="otherdesk", tracking=-0.02):
    """Outlines of `text` in font units, the font's cap height and the total advance."""
    from fontTools.pens.svgPathPen import SVGPathPen
    from fontTools.pens.transformPen import TransformPen
    from fontTools.ttLib import TTFont

    font = TTFont(font_path)
    glyphs = font.getGlyphSet()
    cmap = font.getBestCmap()
    upm = font["head"].unitsPerEm
    cap = font["OS/2"].sCapHeight
    x, paths = 0.0, []
    for ch in text:
        name = cmap[ord(ch)]
        pen = SVGPathPen(glyphs)
        # Font units are y-up; SVG is y-down, baseline at 0.
        glyphs[name].draw(TransformPen(pen, (1, 0, 0, -1, x, 0)))
        paths.append(pen.getCommands())
        x += glyphs[name].width + tracking * upm
    return " ".join(paths), cap, x - tracking * upm, upm


def logo_svg(word, a, b, text):
    """Mark and name side by side: the name's cap height centred on the mark."""
    d, cap, advance, upm = word
    size = 62.0  # font size, in mark units
    k = size / upm
    gap = 22.0
    baseline = Y / 2 + cap * k / 2
    width = X + gap + advance * k
    return (
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {fmt(width)} {Y}">\n'
        "  <title>Otherdesk</title>\n"
        f'  <path fill="{a}" d="{svg_path(REGULAR)}"/>\n'
        f'  <path fill="{b}" d="{svg_path(turned(REGULAR))}"/>\n'
        f'  <path fill="{text}" transform="translate({fmt(X + gap)} {fmt(baseline)}) scale({k:.5f})" d="{d}"/>\n'
        "</svg>\n"
    )


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--font", required=True, help="Inter-SemiBold.ttf, for the wordmark")
    args = ap.parse_args()

    files = {
        "otherdesk-mark.svg": mark_svg(PURPLE, PERIWINKLE),
        "otherdesk-mark-dark.svg": mark_svg(PURPLE_ON_DARK, PERIWINKLE_ON_DARK),
        "otherdesk-mark-mono.svg": mark_svg("currentColor", "currentColor"),
        "otherdesk-icon-macos.svg": macos_icon_svg(),
    }
    word = wordmark(args.font)
    files["otherdesk-logo.svg"] = logo_svg(word, PURPLE, PERIWINKLE, INK)
    files["otherdesk-logo-dark.svg"] = logo_svg(word, PURPLE_ON_DARK, PERIWINKLE_ON_DARK, PAPER)
    for name, text in files.items():
        (HERE / name).write_text(text, encoding="utf-8", newline="\n")

    png = HERE / "png"
    png.mkdir(exist_ok=True)
    ico_sizes = [16, 20, 24, 32, 40, 48, 64, 96, 128, 256]
    icons = {s: render(s) for s in ico_sizes}
    for s, img in icons.items():
        img.save(png / f"otherdesk-{s}.png")
    render(1024, pad=0.02).save(png / "otherdesk-1024.png")
    # macOS's menu bar asks for 22 px, and 44 px on Retina screens.
    for s in (22, 44):
        render(s).save(png / f"otherdesk-{s}.png")

    # The .exe's icon: bitmaps, so Windows can load every size with LoadImage.
    order = sorted(icons, reverse=True)
    icons[order[0]].save(
        HERE / "otherdesk.ico",
        format="ICO",
        sizes=[(s, s) for s in order],
        append_images=[icons[s] for s in order[1:]],
        bitmap_format="bmp",
    )
    print("wrote", ", ".join([*files, "png/", "otherdesk.ico"]))


if __name__ == "__main__":
    main()
