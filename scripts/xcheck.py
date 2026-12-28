#!/usr/bin/env python3
"""Checks that hexfire draws the root background: prints `ok` or the reasons it does not.

ok means: _XROOTPMAP_ID differs from ESETROOT_PMAP_ID, _XROOTPMAP_ID changes between two reads 100 ms apart,
and no window is named hexfire. Needs python-xlib. Exit 0 on ok, 1 otherwise.
"""
import sys
import time

from Xlib import X, display

NAME = "hexfire"


def pmap(root, dpy, name):
    atom = dpy.intern_atom(name)
    prop = root.get_full_property(atom, X.AnyPropertyType)
    if prop is None or prop.format != 32 or not prop.value:
        return None
    return int(prop.value[0])


def named_windows(dpy, win, found):
    try:
        names = [win.get_wm_name(), win.get_full_property(dpy.intern_atom("_NET_WM_NAME"), X.AnyPropertyType)]
    except Exception:
        names = []
    for n in names:
        if isinstance(n, bytes):
            n = n.decode("utf-8", "replace")
        if isinstance(n, str) and n == NAME:
            found.append(win.id)
        elif n is not None and not isinstance(n, str) and hasattr(n, "value") and n.value:
            v = n.value
            if isinstance(v, bytes):
                v = v.decode("utf-8", "replace")
            if NAME in str(v).split("\x00"):
                found.append(win.id)
    try:
        children = win.query_tree().children
    except Exception:
        children = []
    for c in children:
        named_windows(dpy, c, found)


def main():
    dpy = display.Display()
    root = dpy.screen().root
    first = pmap(root, dpy, "_XROOTPMAP_ID")
    esetroot = pmap(root, dpy, "ESETROOT_PMAP_ID")
    time.sleep(0.1)
    second = pmap(root, dpy, "_XROOTPMAP_ID")
    found = []
    named_windows(dpy, root, found)

    problems = []
    if first is None:
        problems.append("_XROOTPMAP_ID is not a pixmap")
    elif first == esetroot:
        problems.append(f"_XROOTPMAP_ID equals ESETROOT_PMAP_ID (0x{first:x})")
    if first is not None and first == second:
        problems.append(f"_XROOTPMAP_ID did not change in 100 ms (0x{first:x})")
    if found:
        problems.append("windows named hexfire: " + ", ".join(hex(w) for w in found))

    if problems:
        for p in problems:
            print(p)
        sys.exit(1)
    print("ok")


if __name__ == "__main__":
    main()
