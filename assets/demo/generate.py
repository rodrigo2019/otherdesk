"""Draw the README's animation: switching to another computer's desktop and back.

    python assets/demo/generate.py

Writes assets/demo.gif. It is an illustration, not a screen recording: two
made-up desktops (this computer and a paired "Workstation"), Ctrl+Win+Right
sliding to the other computer's screen, the pointer working there, and
Ctrl+Win+Left sliding back, the way Windows 11 moves between virtual
desktops. Nothing on it comes from a real screen.

Frames are drawn with Pillow at twice the size and scaled down, then turned
into a GIF with one shared palette by ffmpeg (on PATH).
"""

from __future__ import annotations

import math
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from PIL import Image, ImageDraw, ImageFilter, ImageFont

HERE = Path(__file__).resolve().parent
OUT = HERE.parent / "demo.gif"

W, H = 800, 500  # size of the GIF
S = 2  # drawn at S times that, then scaled down
FPS = 20
FONTS = Path(r"C:\Windows\Fonts")

ACCENT = (123, 104, 238)  # DESIGN.md accent (dark)
PEER = (154, 168, 250)  # DESIGN.md peer (dark)


def font(name: str, size: float) -> ImageFont.FreeTypeFont:
    return ImageFont.truetype(str(FONTS / name), int(size * S))


UI = lambda size: font("segoeui.ttf", size)  # noqa: E731
UI_SB = lambda size: font("seguisb.ttf", size)  # noqa: E731
MONO = lambda size: font("CascadiaMono.ttf", size)  # noqa: E731


def s(*v: float) -> tuple[int, ...]:
    return tuple(int(round(x * S)) for x in v)


def ease(t: float) -> float:
    t = min(max(t, 0.0), 1.0)
    return 0.5 - 0.5 * math.cos(math.pi * t)


def lerp(a: float, b: float, t: float) -> float:
    return a + (b - a) * t


# ---------------------------------------------------------------- drawing


def gradient(size: tuple[int, int], top: tuple, bottom: tuple) -> Image.Image:
    w, h = size
    col = Image.new("RGB", (1, h))
    for y in range(h):
        t = y / (h - 1)
        col.putpixel((0, y), tuple(int(lerp(top[i], bottom[i], t)) for i in range(3)))
    return col.resize((w, h))


def glow(img: Image.Image, center, radius, color, strength=0.55) -> None:
    layer = Image.new("RGBA", img.size, (0, 0, 0, 0))
    d = ImageDraw.Draw(layer)
    cx, cy = s(*center)
    r = radius * S
    d.ellipse((cx - r, cy - r, cx + r, cy + r), fill=color + (int(255 * strength),))
    layer = layer.filter(ImageFilter.GaussianBlur(r * 0.45))
    img.alpha_composite(layer)


def shadow(img: Image.Image, box, radius=10, blur=14, alpha=90, dy=6) -> None:
    layer = Image.new("RGBA", img.size, (0, 0, 0, 0))
    x0, y0, x1, y1 = box
    ImageDraw.Draw(layer).rounded_rectangle(
        s(x0, y0 + dy, x1, y1 + dy), radius=radius * S, fill=(0, 0, 0, alpha)
    )
    img.alpha_composite(layer.filter(ImageFilter.GaussianBlur(blur * S / 2)))


def window(img, box, title, dark=False):
    """A plain window with a title bar; returns its content box."""
    shadow(img, box)
    d = ImageDraw.Draw(img)
    x0, y0, x1, y1 = box
    body = (32, 32, 36) if dark else (249, 249, 248)
    bar = (44, 44, 50) if dark else (238, 237, 235)
    fg = (220, 220, 225) if dark else (40, 40, 45)
    d.rounded_rectangle(s(x0, y0, x1, y1), radius=8 * S, fill=body)
    d.rounded_rectangle(s(x0, y0, x1, y0 + 26), radius=8 * S, fill=bar)
    d.rectangle(s(x0, y0 + 18, x1, y0 + 26), fill=bar)
    d.text(s(x0 + 12, y0 + 13), title, font=UI(10.5), fill=fg, anchor="lm")
    cy, w = y0 + 13, max(1, S)
    cx = x1 - 18  # close
    d.line(s(cx - 4, cy - 4, cx + 4, cy + 4), fill=fg, width=w)
    d.line(s(cx - 4, cy + 4, cx + 4, cy - 4), fill=fg, width=w)
    cx -= 26  # maximize
    d.rectangle(s(cx - 4, cy - 4, cx + 4, cy + 4), outline=fg, width=w)
    cx -= 26  # minimize
    d.line(s(cx - 4, cy, cx + 4, cy), fill=fg, width=w)
    return (x0, y0 + 26, x1, y1)


def bars(d, x, y, widths, color, gap=14, h=6):
    for i, w in enumerate(widths):
        d.rounded_rectangle(s(x, y + i * gap, x + w, y + i * gap + h), radius=3 * S, fill=color)


def taskbar(img, dark_icons: list[tuple], clock: str) -> None:
    layer = Image.new("RGBA", img.size, (0, 0, 0, 0))
    d = ImageDraw.Draw(layer)
    d.rectangle(s(0, H - 34, W, H), fill=(22, 22, 28, 200))
    img.alpha_composite(layer)
    d = ImageDraw.Draw(img)
    n = len(dark_icons)
    x = W / 2 - (n * 30) / 2 + 5
    for i, c in enumerate(dark_icons):
        d.rounded_rectangle(s(x + i * 30, H - 27, x + i * 30 + 20, H - 7), radius=5 * S, fill=c)
    d.text(s(W - 18, H - 17), clock, font=UI(10), fill=(235, 235, 240), anchor="rm")


def chip(img, xy, text, color) -> None:
    d = ImageDraw.Draw(img)
    f = UI_SB(11)
    tw = d.textlength(text, font=f) / S
    x, y = xy
    layer = Image.new("RGBA", img.size, (0, 0, 0, 0))
    ImageDraw.Draw(layer).rounded_rectangle(
        s(x, y, x + tw + 30, y + 24), radius=12 * S, fill=(18, 18, 24, 190)
    )
    img.alpha_composite(layer)
    d.ellipse(s(x + 10, y + 8.5, x + 17, y + 15.5), fill=color)
    d.text(s(x + 22, y + 12), text, font=f, fill=(245, 245, 250), anchor="lm")


def desktop_local() -> Image.Image:
    img = gradient(s(W, H), (24, 52, 112), (98, 150, 226)).convert("RGBA")
    glow(img, (600, 420), 260, (150, 200, 255), 0.5)
    glow(img, (150, 80), 200, (60, 90, 200), 0.4)

    c = window(img, (60, 70, 430, 330), "Notes")
    d = ImageDraw.Draw(img)
    d.text(s(c[0] + 18, c[1] + 22), "Monday", font=UI_SB(14), fill=(30, 30, 35), anchor="lm")
    bars(d, c[0] + 18, c[1] + 44, [250, 300, 210, 280, 160, 240, 120], (205, 205, 210))

    c = window(img, (380, 150, 730, 410), "Photos")
    d = ImageDraw.Draw(img)
    x0, y0, x1, y1 = c
    pic = gradient(s(x1 - x0 - 24, y1 - y0 - 24), (250, 196, 120), (236, 120, 96)).convert("RGBA")
    pd = ImageDraw.Draw(pic)
    pw, ph = pic.size
    pd.ellipse((pw * 0.68, ph * 0.16, pw * 0.82, ph * 0.38), fill=(255, 240, 200))
    pd.polygon([(0, ph), (pw * 0.3, ph * 0.45), (pw * 0.55, ph), ], fill=(92, 60, 110))
    pd.polygon([(pw * 0.3, ph), (pw * 0.62, ph * 0.38), (pw, ph * 0.85), (pw, ph)], fill=(64, 44, 92))
    img.alpha_composite(pic, s(x0 + 12, y0 + 12))

    taskbar(img, [(98, 160, 255), (255, 196, 70), (123, 104, 238), (90, 200, 160), (230, 230, 235)], "10:42")
    chip(img, (16, 16), "This computer", ACCENT)
    return img


TERMINAL = [
    ("$ ", "cargo build --release"),
    ("", "   Compiling renderer v1.4.0"),
    ("", "   Compiling studio v1.4.0"),
    ("", "    Finished release in 41.2s"),
]


def desktop_remote() -> Image.Image:
    img = gradient(s(W, H), (30, 18, 60), (196, 96, 92)).convert("RGBA")
    glow(img, (220, 440), 280, (250, 150, 90), 0.45)
    glow(img, (700, 60), 200, (110, 70, 190), 0.45)

    c = window(img, (440, 56, 760, 300), "Dashboard")
    d = ImageDraw.Draw(img)
    x0, y0, x1, y1 = c
    d.text(s(x0 + 16, y0 + 20), "Renders this week", font=UI_SB(12), fill=(30, 30, 35), anchor="lm")
    heights = [60, 92, 74, 130, 110, 150, 124]
    bw = 26
    for i, h in enumerate(heights):
        bx = x0 + 22 + i * (bw + 14)
        d.rounded_rectangle(s(bx, y1 - 22 - h, bx + bw, y1 - 22), radius=4 * S, fill=PEER if i != 5 else ACCENT)

    window(img, TERMINAL_BOX, "Terminal", dark=True)

    taskbar(img, [(98, 160, 255), (60, 60, 70), (250, 140, 90), (154, 168, 250), (230, 230, 235)], "10:42")
    chip(img, (16, 16), "Workstation · through Otherdesk", PEER)
    return img


TERMINAL_BOX = (60, 120, 500, 380)


def terminal_text(img, typed: int, lines: int) -> None:
    d = ImageDraw.Draw(img)
    x0, y0 = TERMINAL_BOX[0] + 16, TERMINAL_BOX[1] + 26 + 20
    f = MONO(12)
    prompt, cmd = TERMINAL[0]
    d.text(s(x0, y0), prompt, font=f, fill=(140, 220, 160), anchor="lm")
    px = x0 + d.textlength(prompt, font=f) / S
    d.text(s(px, y0), cmd[:typed], font=f, fill=(235, 235, 240), anchor="lm")
    if lines == 0:
        cx = px + d.textlength(cmd[:typed], font=f) / S
        d.rectangle(s(cx + 1, y0 - 7, cx + 8, y0 + 7), fill=(235, 235, 240))
    for i in range(1, min(lines, len(TERMINAL) - 1) + 1):
        color = (140, 220, 160) if "Finished" in TERMINAL[i][1] else (170, 170, 180)
        d.text(s(x0, y0 + i * 22), TERMINAL[i][1], font=f, fill=color, anchor="lm")
    if lines >= len(TERMINAL) - 1:
        y = y0 + len(TERMINAL) * 22
        d.text(s(x0, y), prompt, font=f, fill=(140, 220, 160), anchor="lm")
        d.rectangle(s(px + 1, y - 7, px + 8, y + 7), fill=(235, 235, 240))


def notch(img, alpha: float) -> None:
    """Otherdesk's tab at the top middle of the other computer's screen."""
    if alpha <= 0:
        return
    layer = Image.new("RGBA", img.size, (0, 0, 0, 0))
    d = ImageDraw.Draw(layer)
    d.rounded_rectangle(s(W / 2 - 42, -12, W / 2 + 42, 12), radius=10 * S, fill=(20, 20, 26, int(200 * alpha)))
    for i in range(3):
        x = W / 2 - 18 + i * 13
        d.rounded_rectangle(s(x, 2, x + 10, 8), radius=1.5 * S, outline=(230, 230, 240, int(230 * alpha)), width=S)
    img.alpha_composite(layer)


def pointer(img, xy, pressed=False) -> None:
    x, y = xy
    pts = [(0, 0), (0, 17), (4.2, 13.2), (7.2, 19.6), (9.8, 18.4), (6.9, 12.3), (12.2, 12.3)]
    poly = [s(x + px, y + py) for px, py in pts]
    d = ImageDraw.Draw(img)
    if pressed:
        r = 9
        d.ellipse(s(x - r, y - r, x + r, y + r), outline=(255, 255, 255), width=2 * S)
    d.polygon(poly, fill=(255, 255, 255), outline=(0, 0, 0), width=max(1, S))


def keycaps(img, keys: list[str], alpha: float) -> None:
    if alpha <= 0:
        return
    layer = Image.new("RGBA", img.size, (0, 0, 0, 0))
    d = ImageDraw.Draw(layer)
    f = UI_SB(15)
    widths = [max(44, d.textlength(k, font=f) / S + 26) for k in keys]
    plus = 22
    total = sum(widths) + plus * (len(keys) - 1)
    x = W / 2 - total / 2
    y = H - 110
    a = int(255 * alpha)
    for i, (k, w) in enumerate(zip(keys, widths)):
        d.rounded_rectangle(s(x, y + 4, x + w, y + 44), radius=8 * S, fill=(0, 0, 0, int(a * 0.35)))
        d.rounded_rectangle(s(x, y, x + w, y + 40), radius=8 * S, fill=(250, 250, 252, a))
        d.text(s(x + w / 2, y + 20), k, font=f, fill=(30, 30, 36, a), anchor="mm")
        x += w
        if i < len(keys) - 1:
            d.text(s(x + plus / 2, y + 20), "+", font=UI_SB(16), fill=(255, 255, 255, a), anchor="mm")
            x += plus
    img.alpha_composite(layer)


def flyout(img, text: str, alpha: float) -> None:
    """The desktop's name, shown in the middle while Windows switches."""
    if alpha <= 0:
        return
    layer = Image.new("RGBA", img.size, (0, 0, 0, 0))
    d = ImageDraw.Draw(layer)
    f = UI_SB(18)
    tw = d.textlength(text, font=f) / S
    a = int(255 * alpha)
    d.rounded_rectangle(
        s(W / 2 - tw / 2 - 28, H / 2 - 28, W / 2 + tw / 2 + 28, H / 2 + 28), radius=12 * S, fill=(28, 28, 34, int(a * 0.88))
    )
    d.text(s(W / 2, H / 2), text, font=f, fill=(245, 245, 250, a), anchor="mm")
    img.alpha_composite(layer)


# ---------------------------------------------------------------- timeline

T_KEYS_R = (1.4, 2.6)  # Ctrl+Win+Right showing
T_SLIDE_R = (2.0, 2.6)
T_FLY_R = (2.2, 3.3)
T_KEYS_L = (7.0, 8.2)
T_SLIDE_L = (7.6, 8.2)
T_FLY_L = (7.8, 8.9)
DURATION = 10.4


def fade(t, span, edge=0.15) -> float:
    a, b = span
    if t < a or t > b:
        return 0.0
    return min(1.0, (t - a) / edge, (b - t) / edge)


def path(points, t):
    """Pointer position along (time, x, y) keyframes, eased between them."""
    if t <= points[0][0]:
        return points[0][1:]
    for (t0, x0, y0), (t1, x1, y1) in zip(points, points[1:]):
        if t <= t1:
            k = ease((t - t0) / (t1 - t0))
            return (lerp(x0, x1, k), lerp(y0, y1, k))
    return points[-1][1:]


LOCAL_POINTER = [(0.0, 300, 250), (1.2, 360, 290), (8.2, 360, 290), (9.6, 300, 250), (DURATION, 300, 250)]
REMOTE_POINTER = [(2.6, 400, 250), (3.6, 230, 240), (6.8, 230, 240), (7.4, 520, 330)]
CLICK = (3.6, 3.8)
TYPE = (3.9, 5.1)
LINES = [5.5, 5.9, 6.5]


def frame(t: float, local: Image.Image, remote: Image.Image) -> Image.Image:
    r = remote.copy()
    typed = int(len(TERMINAL[0][1]) * min(max((t - TYPE[0]) / (TYPE[1] - TYPE[0]), 0), 1))
    lines = sum(1 for lt in LINES if t >= lt)
    terminal_text(r, typed, lines)
    notch(r, 1.0)

    # 0 = local in view, 1 = remote in view
    if t < T_SLIDE_R[0]:
        pos = 0.0
    elif t < T_SLIDE_R[1]:
        pos = ease((t - T_SLIDE_R[0]) / (T_SLIDE_R[1] - T_SLIDE_R[0]))
    elif t < T_SLIDE_L[0]:
        pos = 1.0
    elif t < T_SLIDE_L[1]:
        pos = 1 - ease((t - T_SLIDE_L[0]) / (T_SLIDE_L[1] - T_SLIDE_L[0]))
    else:
        pos = 0.0

    l = local.copy()
    if pos == 0.0:
        pointer(l, path(LOCAL_POINTER, t))
    if pos == 1.0:
        pointer(r, path(REMOTE_POINTER, t), pressed=CLICK[0] <= t <= CLICK[1])

    gap = 24
    out = Image.new("RGBA", s(W, H), (8, 8, 10, 255))
    shift = int(pos * (W + gap) * S)
    out.paste(l, (-shift, 0))
    out.paste(r, ((W + gap) * S - shift, 0))

    keycaps(out, ["Ctrl", "Win", "→"], fade(t, T_KEYS_R))
    keycaps(out, ["Ctrl", "Win", "←"], fade(t, T_KEYS_L))
    flyout(out, "Workstation", fade(t, T_FLY_R, 0.2))
    flyout(out, "Desktop 1", fade(t, T_FLY_L, 0.2))
    return out.convert("RGB").resize((W, H), Image.LANCZOS)


def main() -> int:
    ffmpeg = shutil.which("ffmpeg")
    if not ffmpeg:
        print("ffmpeg isn't on PATH", file=sys.stderr)
        return 1
    local, remote = desktop_local(), desktop_remote()
    with tempfile.TemporaryDirectory() as tmp:
        n = int(DURATION * FPS)
        for i in range(n):
            frame(i / FPS, local, remote).save(Path(tmp) / f"f{i:04d}.png")
        frames = str(Path(tmp) / "f%04d.png")
        palette = str(Path(tmp) / "palette.png")
        subprocess.run(
            [ffmpeg, "-v", "error", "-y", "-framerate", str(FPS), "-i", frames,
             "-vf", "palettegen=max_colors=256:stats_mode=full", palette],
            check=True,
        )
        subprocess.run(
            [ffmpeg, "-v", "error", "-y", "-framerate", str(FPS), "-i", frames, "-i", palette,
             "-lavfi", "paletteuse=dither=bayer:bayer_scale=4:diff_mode=rectangle",
             "-loop", "0", str(OUT)],
            check=True,
        )
    print(f"{OUT} ({OUT.stat().st_size / 1e6:.2f} MB)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
