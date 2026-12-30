#!/usr/bin/env python3
"""Summarize run-113 camera frames for the full Kepler pattern sweep."""
import argparse
import colorsys
import math
import re
from datetime import datetime
from pathlib import Path

import numpy as np
from PIL import Image

PAL = [("W", (255, 255, 255)), ("Y", (255, 255, 0)),
       ("C", (0, 255, 255)), ("G", (0, 255, 0)),
       ("M", (255, 0, 255)), ("R", (255, 0, 0)),
       ("B", (0, 0, 255)), ("K", (0, 0, 0))]
EXPECTED_BARS = "WYC GMRBK".replace(" ", "")
# run-113 phase names -> fb_tiled_paint pattern names understood by analyze()
PHASE_PATTERN = {
    "ch32": "checker", "ch16": "checker16",
    "xs04": "xstripe4", "xs08": "xstripe8", "xs16": "xstripe16",
    "ys04": "ystripe4", "ys08": "ystripe8", "ys16": "ystripe16",
    "ys32": "ystripe32", "ys64": "ystripe64",
}


def parse_log(path, prefix="cam113"):
    phases = {}
    order = []
    frames = {}
    for line in Path(path).read_text(errors="replace").splitlines():
        m = re.match(r"phase (\S+) painted (\S+) landed=(.*)$", line)
        if m:
            name = m.group(1)
            if name not in phases:
                order.append(name)
            phases[name] = {"painted": datetime.fromisoformat(m.group(2)),
                            "landed": m.group(3), "frames": []}
            continue
        m = re.match(prefix + r"-(\S+)-(\d+) (\S+) (\S+)", line)
        if m:
            name, idx = m.group(1), int(m.group(2))
            frames.setdefault(name, []).append((idx, datetime.fromisoformat(m.group(3)), int(m.group(4))))
            continue
        m = re.match(r"phase (\S+) end (\S+)", line)
        if m and m.group(1) in phases:
            phases[m.group(1)]["end"] = datetime.fromisoformat(m.group(2))
    for name in order:
        phases[name]["frames"] = sorted(frames.get(name, []))
    return order, phases


def load_ppm(path):
    with Image.open(path) as im:
        return np.asarray(im.convert("RGB")).astype(np.float32)


def detect_bbox(image):
    lum = image.mean(2)
    mask = lum > 70.0
    rows = mask.mean(1)
    cols = mask.mean(0)
    ry = np.nonzero(rows > 0.30)[0]
    cx = np.nonzero(cols > 0.30)[0]
    if len(ry) < 20 or len(cx) < 20:
        raise RuntimeError("cannot detect panel bbox from white frame")
    y0, y1 = int(ry.min()), int(ry.max()) + 1
    x0, x1 = int(cx.min()), int(cx.max()) + 1
    mx = max(1, (x1 - x0) // 100)
    my = max(1, (y1 - y0) // 100)
    return x0 + mx, x1 - mx, y0 + my, y1 - my


def nearest(rgb):
    r, g, b = [float(v) for v in rgb]
    mx = max(r, g, b)
    if mx < 35:
        return "K", 0.0
    v = np.array([r, g, b]) / mx
    best, bd = None, 1e18
    for name, col in PAL:
        pv = np.array(col, dtype=np.float64) / max(max(col), 1)
        d = float(np.sum((v - pv) ** 2))
        if d < bd:
            best, bd = name, d
    return best, math.sqrt(bd)


def strips(arr, count):
    h, w = arr.shape[:2]
    out = []
    for i in range(count):
        x0, x1 = i * w // count, (i + 1) * w // count
        pad = (x1 - x0) * 15 // 100
        out.append(arr[:, x0 + pad:x1 - pad].mean((0, 1)))
    return np.asarray(out)


def fit_r2(y, x):
    x = np.asarray(x, dtype=np.float64)
    y = np.asarray(y, dtype=np.float64).reshape(-1)
    n = min(x.size, y.size, 20000)
    if n < 3:
        return 0.0
    step = max(1, y.size // n)
    x = x[::step][:n]
    y = y[::step][:n]
    a = np.vstack([x, np.ones_like(x)]).T
    coef, *_ = np.linalg.lstsq(a, y, rcond=None)
    pred = a @ coef
    ss_res = float(np.sum((y - pred) ** 2))
    ss_tot = float(np.sum((y - y.mean()) ** 2)) + 1e-9
    return 1.0 - ss_res / ss_tot


def dominant_period(profile):
    p = profile - profile.mean()
    if float(np.sqrt(np.mean(p * p))) < 1.0:
        return 0.0
    # Remove the linear trend (panel vignette / brightness ramp) first, or the
    # FFT locks onto the full-frame gradient instead of the stripe period.
    x = np.arange(len(p), dtype=np.float64)
    p = p - np.polyval(np.polyfit(x, p, 1), x)
    spec = np.abs(np.fft.rfft(p))
    if spec.size <= 2:
        return 0.0
    k = int(np.argmax(spec[1:])) + 1
    return len(profile) / k if k else 0.0


def analyze(name, arr):
    h, w = arr.shape[:2]
    r, g, b = arr[..., 0], arr[..., 1], arr[..., 2]
    lum = 0.299 * r + 0.587 * g + 0.114 * b
    sat = np.where(arr.max(2) > 0,
                   (arr.max(2) - arr.min(2)) * 255.0 / np.maximum(arr.max(2), 1),
                   0)
    result = {
        "rgb": tuple(float(x) for x in arr.reshape(-1, 3).mean(0)),
        "lum": float(lum.mean()), "std": float(lum.std()),
        "sat": float(sat.mean()),
    }
    eight = strips(arr, 8)
    got = "".join(nearest(x)[0] for x in eight)
    result["strips8"] = got
    if name in ("bars", "barsfin"):
        result["score"] = sum(a == b for a, b in zip(got, EXPECTED_BARS))
    elif name == "bw":
        result["score"] = sum(a == b for a, b in zip(got, "WKWKWKWK"))
    elif name == "rainbow":
        expected = []
        for i in range(8):
            x = (i + 0.5) / 8
            rgb = colorsys.hsv_to_rgb(x, 1.0, 1.0)
            expected.append(tuple(int(v * 255 + 0.5) for v in rgb))
        result["rainbow_expected"] = expected
        result["rainbow_measured"] = [tuple(int(v) for v in x) for x in eight]
    elif name == "grayscale":
        xs = np.arange(w, dtype=np.float32)
        result["r_x_r2"] = fit_r2(lum.mean(0), xs)
        result["channel_spread"] = float(np.mean(arr.max(2) - arr.min(2)))
    elif name == "gradient":
        yy, xx = np.mgrid[0:h, 0:w]
        result["r_x_r2"] = fit_r2(r, xx.reshape(-1))
        result["g_y_r2"] = fit_r2(g, yy.reshape(-1))
        result["b_mean"] = float(b.mean())
    elif name in ("checker", "checker16"):
        cell = 32 if name == "checker" else 16
        # The 1440px framebuffer is displayed on a ~1357px camera crop; scale
        # the painted cell size so the checker is measured at its optical size.
        scale = w / 1440.0
        cell = max(2, int(round(cell * scale)))
        gh, gw = h // cell, w // cell
        grid = lum[:gh * cell, :gw * cell].reshape(gh, cell, gw, cell).mean((1, 3))
        dh = np.abs(np.diff(grid, axis=1)).mean() if gw > 1 else 0.0
        dv = np.abs(np.diff(grid, axis=0)).mean() if gh > 1 else 0.0
        result["checker_cell"] = cell
        result["checker_adjacent_diff"] = (float(dh), float(dv))
        result["checker_std"] = float(grid.std())
    elif name.startswith("xstripe"):
        n = int(name[7:])
        col = lum.mean(0)
        result["xstripe_px"] = n
        result["x_period_px"] = dominant_period(col)
        result["x_expected_period_px"] = 2 * n * w / 1440.0
        result["x_profile_std"] = float(col.std())
    elif name.startswith("ystripe"):
        n = int(name[7:])
        row = lum.mean(1)
        result["ystripe_px"] = n
        result["y_period_px"] = dominant_period(row)
        result["y_expected_period_px"] = 2 * n * h / 900.0
        result["y_profile_std"] = float(row.std())
    elif name == "ruler":
        yy, xx = np.mgrid[0:h, 0:w]
        result["r_x_r2"] = fit_r2(r, xx.reshape(-1))
        result["g_y_r2"] = fit_r2(g, yy.reshape(-1))
        result["b_mean"] = float(b.mean())
        quant = (arr // 32).astype(np.int32)
        result["color_bins"] = len({tuple(x) for x in quant.reshape(-1, 3)[::37]})
    elif name == "bottom":
        result["top_gray"] = tuple(float(x) for x in arr[:int(h * 0.8)].reshape(-1, 3).mean(0))
        result["bottom_magenta"] = tuple(float(x) for x in arr[int(h * 0.985):].reshape(-1, 3).mean(0))
    elif name in ("bottomrows", "gobrows", "padmagenta"):
        result["bottom_rows"] = [tuple(float(x) for x in row.reshape(-1, 3).mean(0))
                                 for row in arr[int(h * 0.985):]]
        result["bottom_rgb_std"] = tuple(float(x) for x in arr[int(h * 0.985):].reshape(-1, 3).std(0))
    return result


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("runner_out", type=Path)
    ap.add_argument("image_dir", type=Path)
    ap.add_argument("--prefix", default="cam113")
    args = ap.parse_args()
    order, phases = parse_log(args.runner_out, args.prefix)
    first_white = args.image_dir / f"{args.prefix}-white-1.ppm"
    bbox = detect_bbox(load_ppm(first_white))
    print("bbox", bbox)
    for name in order:
        info = phases[name]
        print(f"\n{name}: painted={info['painted'].isoformat()} landed={info['landed']} end={info.get('end')}")
        for idx, ts, size in info["frames"]:
            path = args.image_dir / f"{args.prefix}-{name}-{idx}.ppm"
            if not path.exists():
                print(f"  frame {idx}: MISSING")
                continue
            full = load_ppm(path)
            x0, x1, y0, y1 = bbox
            result = analyze(PHASE_PATTERN.get(name, name), full[y0:y1, x0:x1])
            print(f"  frame {idx} size={size} " + " ".join(f"{k}={v}" for k, v in result.items()))


if __name__ == "__main__":
    main()
