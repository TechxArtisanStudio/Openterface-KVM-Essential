#!/usr/bin/env python3
"""Capture keyboard input on the target's GNOME session for KVM layout checks.

Usage: capture.py <xkb_layout> [xkb_variant]

- Switches the GNOME desktop keyboard source with gsettings (needs the user
  D-Bus session, e.g. DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus).
- Opens a GTK3 window in the active GNOME session and records key events.
- Composes dead keys / compose sequences through GtkIMContextSimple.
- Prints "READY <layout> <variant>" once focused, then "EVENT {...}" lines,
  and finally a single "RESULT {...}" line when F12 is pressed (or after the
  safety timeout).
"""

import ctypes
import json
import subprocess
import sys
import time

import gi

gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
from gi.repository import Gdk, GLib, Gtk  # noqa: E402

TIMEOUT_SECONDS = 30


def keysym_to_unicode(keysym):
    """Convert legacy XKB keysyms (e.g. XK_permille) to Unicode via xkbcommon."""
    try:
        xkb = ctypes.CDLL("libxkbcommon.so.0")
    except OSError:
        return 0
    xkb.xkb_keysym_to_utf32.argtypes = [ctypes.c_uint32]
    xkb.xkb_keysym_to_utf32.restype = ctypes.c_uint32
    return int(xkb.xkb_keysym_to_utf32(keysym))


def apply_gnome_layout(layout, variant):
    source = f"{layout}+{variant}" if variant else layout
    subprocess.run(
        [
            "gsettings",
            "set",
            "org.gnome.desktop.input-sources",
            "sources",
            f"[('xkb', '{source}')]",
        ],
        check=True,
    )
    # Give gnome-shell a moment to rebuild and broadcast the keymap.
    time.sleep(0.5)


def main():
    layout = sys.argv[1] if len(sys.argv) > 1 else "us"
    variant = sys.argv[2] if len(sys.argv) > 2 else ""

    apply_gnome_layout(layout, variant)

    events = []
    commits = []
    state = {"done": False}

    win = Gtk.Window()
    win.set_default_size(1024, 768)
    win.set_title("kvm-layout-capture")
    win.move(0, 0)

    im = Gtk.IMContextSimple()

    def on_commit(_ctx, text):
        commits.append(text)
        events.append({"t": "commit", "text": text})
        print("EVENT " + json.dumps({"t": "commit", "text": text}, ensure_ascii=False), flush=True)

    im.connect("commit", on_commit)

    def finish(reason):
        if state["done"]:
            return False
        state["done"] = True
        out = {
            "layout": layout,
            "variant": variant,
            "reason": reason,
            "text": "".join(commits),
            "commits": commits,
            "events": events,
        }
        print("RESULT " + json.dumps(out, ensure_ascii=False), flush=True)
        Gtk.main_quit()
        return False

    def on_key_press(_widget, event):
        kv = event.keyval
        name = Gdk.keyval_name(kv) or ""
        if kv == Gdk.KEY_F12:
            events.append({"t": "press", "keycode": int(event.hardware_keycode), "keyval": int(kv), "name": name, "state": int(event.state), "string": event.string})
            finish("f12")
            return True
        handled = im.filter_keypress(event)
        text = None
        src = None
        if not handled:
            if event.string:
                text = event.string
                src = "event.string"
            else:
                codepoint = Gdk.keyval_to_unicode(kv) or keysym_to_unicode(kv)
                if codepoint and codepoint >= 0x20 and not (0x7F <= codepoint < 0xA0):
                    text = chr(codepoint)
                    src = "keysym_to_unicode"
        rec = {
            "t": "press",
            "keycode": int(event.hardware_keycode),
            "keyval": int(kv),
            "name": name,
            "state": int(event.state),
            "string": event.string,
            "handled": bool(handled),
        }
        events.append(rec)
        print("EVENT " + json.dumps(rec, ensure_ascii=False), flush=True)
        if text:
            commits.append(text)
            events.append({"t": "commit", "text": text, "src": src})
            print(
                "EVENT " + json.dumps({"t": "commit", "text": text, "src": src}, ensure_ascii=False),
                flush=True,
            )
        return True

    def on_key_release(_widget, event):
        kv = event.keyval
        rec = {
            "t": "release",
            "keycode": int(event.hardware_keycode),
            "keyval": int(kv),
            "name": Gdk.keyval_name(kv) or "",
        }
        events.append(rec)
        return True

    def on_focus(_widget, event):
        events.append({"t": "focus", "in": event.in_})
        return False

    win.connect("key-press-event", on_key_press)
    win.connect("key-release-event", on_key_release)
    win.connect("focus-in-event", on_focus)
    win.connect("focus-out-event", on_focus)
    win.connect("destroy", Gtk.main_quit)
    win.show_all()

    gdkwin = win.get_window()
    im.set_client_window(gdkwin)

    def on_ready():
        gdkwin.focus(Gdk.CURRENT_TIME)
        GLib.timeout_add(150, lambda: (print("READY " + layout + " " + variant, flush=True), False)[1])
        return False

    GLib.timeout_add(300, on_ready)
    GLib.timeout_add_seconds(TIMEOUT_SECONDS, lambda: (finish("timeout"), False)[1])
    Gtk.main()


if __name__ == "__main__":
    main()
