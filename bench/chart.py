#!/usr/bin/env python3
"""Draws the native vs web chart. Numbers: means of two runs each, from compare.py on 2026-12-28.
GPU: screen locked, both off screen. CPU and memory: second run, without nvidia-smi polling."""
import sys
import matplotlib
matplotlib.use("Agg")
import matplotlib.pyplot as plt
from matplotlib.patches import FancyBboxPatch

BG, INK, DIM, NATIVE, WEB = "#191919", "#efefef", "#9c9c9c", "#e76624", "#338ced"
PANELS = [("GPU work", "load x clock speed", 27.8, 78.5, "{:.0f}"),
          ("CPU", "share of one core", 5.6, 72.7, "{:.0f}%"),
          ("Memory", "RAM", 42, 612, "{:.0f} MB")]
plt.rcParams["font.family"] = "DejaVu Sans"
fig, axes = plt.subplots(1, 3, figsize=(12, 6.4), facecolor=BG)
fig.subplots_adjust(left=.05, right=.95, top=.70, bottom=.17, wspace=.25)
fig.text(.05, .925, "The native wallpaper is lighter than the web page", color=INK, fontsize=20, weight="bold")
fig.text(.05, .875, "Same fire, 2560x1440 at 30 fps. Lower is better.", color=DIM, fontsize=13)
for ax, (name, unit, a, b, f) in zip(axes, PANELS):
    top = max(a, b)
    ax.set(facecolor=BG, xlim=(-.6, 1.6), ylim=(0, top * 1.12), yticks=[])
    for s in ("top", "left", "right"):
        ax.spines[s].set_visible(False)
    ax.spines["bottom"].set_color("#4a4a4a")
    for x, v, c in ((0, a, NATIVE), (1, b, WEB)):
        ax.bar(x, v, width=.5, color=c)
        ax.text(x, v + top * .025, f.format(v), color=INK, ha="center", fontsize=15, weight="bold")
    ax.set_xticks([0, 1], ["Native", "Web"], color=INK, fontsize=13)
    ax.tick_params(length=0, pad=8)
    ax.set_title(f"{b / a:.0f}x less" if b / a >= 3.5 else f"{b / a:.1f}x less", color=INK, fontsize=17, loc="left", pad=34, weight="bold")
    ax.text(0, 1.05, f"{name}, {unit}", transform=ax.transAxes, color=DIM, fontsize=12)
fig.text(.05, .045, "Mean of two runs each. Web = the Basalt page's drawing code in headless Chrome. GPU was measured with the screen\n"
         "locked, so the cost of showing the picture on the monitor is not included.", color=DIM, fontsize=10.5, linespacing=1.5)
fig.savefig(sys.argv[1], dpi=130, facecolor=BG)
