#!/usr/bin/env python3
"""Writes the app icon, assets/icons/app/net.dunevent.Ripples.svg."""

import math
import pathlib
import sys

OUT = pathlib.Path(__file__).resolve().parent.parent / "assets/icons/app/net.dunevent.Ripples.svg"

BASE, CREST, TROUGH, FRONT = "#2a8ac4", "#99c1f1", "#124f7a", "#1a5f8f"
ARROW, ARROW_UNDER = "#8ff0a4", "#17663f"
ARROW_ROTATION = 23

L, R, T, B, RADIUS, DEPTH = 12, 116, 12, 104, 16, 12
ORIGINS = ((L + 4, T + 2), (R - 4, B + 2))
WAVELENGTH, SPREAD = 15.5, 0.35
EDGE_LIFT = 3.2
GRADIENT_RADIUS = 170


def phase(d):
    # Wavelength grows by SPREAD per pixel travelled.
    return 2 * math.pi / SPREAD * math.log((WAVELENGTH + SPREAD * d) / WAVELENGTH)


def amplitude(d):
    # Three crests, then calm water.
    p = phase(d)
    if p <= 5 * math.pi:
        window = 1.0
    elif p >= 6 * math.pi:
        window = 0.0
    else:
        window = 0.5 + 0.5 * math.cos(p - 5 * math.pi)
    return math.exp(-d / 48) * window


def height(d):
    return -amplitude(d) * math.cos(phase(d))


def shade(h):
    # Clipping the strongest values would flatten the first ripples into hard bands.
    x = h * 1.3
    a = abs(x)
    if a >= 0.6:
        a = 0.6 + (a - 0.6) * 0.35
    return math.copysign(a, x)


def lift(x, y):
    total = 0.0
    for ox, oy in ORIGINS:
        d = math.hypot(x - ox, y - oy)
        total += EDGE_LIFT * (1 - math.exp(-d / 10)) * height(d)
    return total


def perimeter(n=400):
    pts = []

    def line(a, b):
        steps = max(2, int(math.hypot(b[0] - a[0], b[1] - a[1]) * n / 400))
        pts.extend((a[0] + (b[0] - a[0]) * i / steps, a[1] + (b[1] - a[1]) * i / steps) for i in range(steps))

    def arc(cx, cy, a0, a1):
        steps = 16 * n // 400
        for i in range(steps):
            a = math.radians(a0 + (a1 - a0) * i / steps)
            pts.append((cx + RADIUS * math.cos(a), cy + RADIUS * math.sin(a)))

    line((L + RADIUS, T), (R - RADIUS, T))
    arc(R - RADIUS, T + RADIUS, -90, 0)
    line((R, T + RADIUS), (R, B - RADIUS))
    arc(R - RADIUS, B - RADIUS, 0, 90)
    line((R - RADIUS, B), (L + RADIUS, B))
    arc(L + RADIUS, B - RADIUS, 90, 180)
    line((L, B - RADIUS), (L, T + RADIUS))
    arc(L + RADIUS, T + RADIUS, 180, 270)
    return pts


def surface_path():
    p = [(x, y - lift(x, y)) for x, y in perimeter()][::2]
    n = len(p)
    d = f"M{p[0][0]:.2f} {p[0][1]:.2f}"
    for j in range(n):
        p0, p1, p2, p3 = p[j - 1], p[j], p[(j + 1) % n], p[(j + 2) % n]
        c1 = (p1[0] + (p2[0] - p0[0]) / 6, p1[1] + (p2[1] - p0[1]) / 6)
        c2 = (p2[0] - (p3[0] - p1[0]) / 6, p2[1] - (p3[1] - p1[1]) / 6)
        d += f"C{c1[0]:.2f} {c1[1]:.2f} {c2[0]:.2f} {c2[1]:.2f} {p2[0]:.2f} {p2[1]:.2f}"
    return d + "Z"


def ripple_gradient(i, ox, oy):
    # Tight near the origin, so the stops are densest there.
    ds = list(range(0, 30)) + list(range(30, 60, 2)) + list(range(60, GRADIENT_RADIUS, 3)) + [GRADIENT_RADIUS]
    stops = ""
    for d in ds:
        v = shade(height(d))
        if abs(v) < 0.005 and d > 100:
            continue
        color, opacity = (CREST, v) if v >= 0 else (TROUGH, -v)
        stops += f'<stop offset="{d / GRADIENT_RADIUS:.4f}" stop-color="{color}" stop-opacity="{opacity:.3f}"/>'
    return f'<radialGradient id="r{i}" gradientUnits="userSpaceOnUse" cx="{ox}" cy="{oy}" r="{GRADIENT_RADIUS}">{stops}</radialGradient>'


def arrow(cx, cy, r, a0, a1, width, color):
    def at(a):
        return cx + r * math.cos(math.radians(a)), cy + r * math.sin(math.radians(a))

    x0, y0 = at(a0)
    x1, y1 = at(a1)
    large = 1 if (a1 - a0) % 360 > 180 else 0
    body = f'<path d="M{x0:.1f} {y0:.1f} A{r} {r} 0 {large} 1 {x1:.1f} {y1:.1f}" fill="none" stroke="{color}" stroke-width="{width}"/>'
    t = math.radians(a1)
    tx, ty = -math.sin(t), math.cos(t)
    nx, ny = math.cos(t), math.sin(t)
    length, half = width * 1.5, width * 1.15
    tip = (x1 + tx * length, y1 + ty * length)
    b1 = (x1 + nx * half, y1 + ny * half)
    b2 = (x1 - nx * half, y1 - ny * half)
    head = f'<path d="M{tip[0]:.1f} {tip[1]:.1f} L{b1[0]:.1f} {b1[1]:.1f} L{b2[0]:.1f} {b2[1]:.1f} Z" fill="{color}"/>'
    return body + head


def sync_symbol(cx=(L + R) / 2, cy=(T + B) / 2, r=20, width=8):
    out = ""
    # The underside stays straight below so the light still comes from above.
    for dy, color in ((3, ARROW_UNDER), (0, ARROW)):
        for a0, a1 in ((200, 330), (20, 150)):
            out += arrow(cx, cy + dy, r, a0 + ARROW_ROTATION, a1 + ARROW_ROTATION, width, color)
    return out


def icon():
    surface = surface_path()
    gradients = "".join(ripple_gradient(i, *o) for i, o in enumerate(ORIGINS))
    return (
        f'<svg xmlns="http://www.w3.org/2000/svg" width="128" height="128" viewBox="0 0 128 128">'
        f'<defs>{gradients}<clipPath id="w"><path d="{surface}"/></clipPath></defs>'
        f'<rect x="{L}" y="{B - 2 * RADIUS}" width="{R - L}" height="{2 * RADIUS + DEPTH}" rx="{RADIUS}" fill="{FRONT}"/>'
        f'<path d="{surface}" fill="{BASE}"/>'
        f'<g clip-path="url(#w)"><rect width="128" height="128" fill="url(#r0)"/><rect width="128" height="128" fill="url(#r1)"/></g>'
        f"{sync_symbol()}</svg>\n"
    )


if __name__ == "__main__":
    out = pathlib.Path(sys.argv[1]) if len(sys.argv) > 1 else OUT
    out.write_text(icon())
    print(out)
