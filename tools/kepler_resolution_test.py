#!/usr/bin/python3
"""Switch between the panel's advertised modes through Mutter DisplayConfig.

Verifies the virtual fallback connector is reported as the internal eDP panel,
applies a different advertised mode, checks the current mode, optionally
captures it through kepler_capture.py, and restores the original mode.
"""
import os
import subprocess
import sys
import time

import gi

gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib

STATE_SIG = "(ua((ssss)a(siiddada{sv})a{sv})a(iiduba(ssss)a{sv})a{sv})"
CAPTURE = "/tmp/kepler_capture.py"

bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)


def call(meth, sig=None, val=None, ret="(ua((ssss)a(siiddada{sv})a{sv})a(iiduba(ssss)a{sv})a{sv})"):
    return bus.call_sync(
        "org.gnome.Mutter.DisplayConfig",
        "/org/gnome/Mutter/DisplayConfig",
        "org.gnome.Mutter.DisplayConfig",
        meth,
        GLib.Variant(sig, val) if sig else None,
        GLib.VariantType.new(ret),
        Gio.DBusCallFlags.NONE,
        15000,
        None,
    ).unpack()


def current_mode(monitors, conn):
    for m in monitors:
        if m[0][0] != conn:
            continue
        for mode in m[1]:
            if mode[6].get("is-current"):
                return mode[0]
    return None


def main():
    out_prefix = sys.argv[1] if len(sys.argv) > 1 else "/tmp/kepler-res"
    state = call("GetCurrentState", ret=STATE_SIG)
    monitors = state[1]
    if not monitors:
        print("RESULT fail no-monitor")
        return 2
    conn = monitors[0][0][0]
    props = monitors[0][2]
    print("MONITOR conn=%s props=%r" % (conn, props))
    builtin = bool(props.get("is-builtin"))
    print("BUILTIN=%s" % builtin)
    orig = current_mode(monitors, conn)
    print("MODE_ORIG=%s" % orig)
    target = None
    want = "2880x1800" if orig and orig.startswith("1440x900") else "1440x900"
    for mode in monitors[0][1]:
        if mode[0].startswith(want):
            target = mode
            break
    if target is None:
        for mode in monitors[0][1]:
            if mode[0] != orig:
                target = mode
                break
    if target is None:
        print("RESULT fail no-alternate-mode")
        return 3
    print("MODE_TARGET=%s" % target[0])
    orig_logical = state[2]

    def apply(mode_id, method):
        st = call("GetCurrentState", ret=STATE_SIG)
        serial = st[0]
        lm = [(0, 0, 1.0, 0, True, [(conn, mode_id, {})])]
        call(
            "ApplyMonitorsConfig",
            "(uua(iiduba(ssa{sv}))a{sv})",
            (serial, method, lm, {}),
            "()",
        )
        time.sleep(1.5)
        st2 = call("GetCurrentState", ret=STATE_SIG)
        return current_mode(st2[1], conn), st2

    cur, _ = apply(target[0], 1)
    print("MODE_APPLIED=%s MATCH=%s" % (cur, cur == target[0]))
    png = out_prefix + "-target.png"
    if os.path.exists(CAPTURE):
        p = subprocess.run(
            [sys.executable, CAPTURE, png, conn, "1", "0"],
            capture_output=True,
            text=True,
            timeout=25,
        )
        print("TARGET_CAPTURE rc=%d %s" % (p.returncode, p.stdout.strip()))
    # Restore the original mode on the same connector.
    cur2, st3 = apply(orig, 1)
    print("MODE_RESTORED=%s MATCH=%s" % (cur2, cur2 == orig))
    return 0 if builtin and cur == target[0] and cur2 == orig else 1


if __name__ == "__main__":
    sys.exit(main())
