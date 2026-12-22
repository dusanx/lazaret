# A firewall question as a GTK 4 window. lazaret runs it with python3 -I -c and these
# arguments: machine, host, hours, seconds, and the logo PNG on stdin (run as a file from a
# terminal, it reads logo.png next to it instead). It prints the answer key (a A r d D R; r+ or R+
# with the checkbox) and exits 0, or exits 1 when closed without an answer. lazaret ends it when the question is settled
# elsewhere.
import sys

import gi

gi.require_version("Gtk", "4.0")
gi.require_version("Gdk", "4.0")
from gi.repository import Gdk, Gio, GLib, Gtk  # noqa: E402

machine, host, hours, seconds = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
logo = None if sys.stdin.isatty() else sys.stdin.buffer.read()
if not logo and "__file__" in globals():
    try:
        import pathlib
        logo = (pathlib.Path(__file__).parent / "logo.png").read_bytes()
    except OSError:
        pass
# Clicks and keys count only after this, so typing elsewhere can't answer by accident.
READY_MS = 1000
# One row: deny, a gap, allow; the answers that last at the outer ends.
GROUPS = [
    [("Deny always", "D"), (f"Deny {hours}h", "d"), ("Deny this run", "R")],
    [("Allow this run", "r"), (f"Allow {hours}h", "a"), ("Allow always", "A")],
]
CSS = """
.host { font-size: 150%; font-weight: bold; }
.dim { opacity: 0.7; }
/* Some themes colour labels themselves, black in an unfocused window (Breeze). */
label { color: inherit; }
/* Red to green, strongest at the ends: the answers that last. Solid, so every theme shows
   the same; question.rs has the same colours. */
button.D { background: #c01c28; }
button.d { background: #80272b; }
button.R { background: #582c2e; }
button.r { background: #315544; }
button.a { background: #2c694d; }
button.A { background: #1a7f4b; }
button.answer { color: white; text-shadow: none; border: none; box-shadow: none;
                outline: none; }
button:hover { filter: brightness(1.1); }
/* Off while the checkbox is ticked; before the first second all are, so not there. */
button.off { opacity: 0.3; }
.key { font-family: monospace; font-weight: bold; padding: 0 6px; border-radius: 4px;
       background: alpha(currentColor, 0.15); }
"""

app = Gtk.Application(application_id="org.lazaret.Question",
                      flags=Gio.ApplicationFlags.NON_UNIQUE)
state = {"code": 1, "ready": False, "left": seconds, "all": False}
# The answers the checkbox works with.
RUN_KEYS = "rR"


def answer(key):
    if state["ready"] and (key in RUN_KEYS or not state["all"]):
        print(key + ("+" if state["all"] else ""), flush=True)
        state["code"] = 0
        app.quit()


def activate(app):
    css = Gtk.CssProvider()
    if hasattr(css, "load_from_string"):
        css.load_from_string(CSS)
    else:
        css.load_from_data(CSS.encode())
    win = Gtk.ApplicationWindow(application=app, title=f"lazaret {machine}",
                                resizable=False)
    # Above the user's own gtk.css too: in this window the colours carry meaning.
    Gtk.StyleContext.add_provider_for_display(win.get_display(), css,
                                              Gtk.STYLE_PROVIDER_PRIORITY_USER + 1)
    # Centred, so a window made taller than this (by the window manager) stays balanced.
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8, margin_top=18,
                  margin_bottom=20, margin_start=18, margin_end=18,
                  valign=Gtk.Align.CENTER, halign=Gtk.Align.CENTER)
    who = Gtk.Label()
    who.set_markup(f"Lazaret machine <b>{GLib.markup_escape_text(machine)}</b> wants to reach")
    name = Gtk.Label(label=host, use_markup=False, selectable=False)
    name.add_css_class("host")
    note = Gtk.Label(use_markup=False)
    note.add_css_class("dim")
    text = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=6, hexpand=True,
                   valign=Gtk.Align.CENTER)
    # The note and the checkbox share a row, centred, so their texts line up.
    every = Gtk.CheckButton(label="Same answer for every new domain until the machine stops",
                            sensitive=False, valign=Gtk.Align.CENTER)
    every.set_focusable(False)
    note.set_hexpand(True)
    note.set_valign(Gtk.Align.CENTER)
    last = Gtk.Box(spacing=16)
    last.append(note)
    last.append(every)
    for w in (who, name, note):
        w.set_xalign(0)
    for w in (who, name, last):
        text.append(w)
    head = Gtk.Box(spacing=16)
    if logo:
        try:
            texture = Gdk.Texture.new_from_bytes(GLib.Bytes.new(logo))
            image = Gtk.Image.new_from_paintable(texture)
            image.set_pixel_size(76)
            head.append(image)
        except GLib.Error:
            pass
    head.append(text)
    box.append(head)
    buttons = []
    row = Gtk.Box(spacing=24, margin_top=6, halign=Gtk.Align.CENTER)
    for group in GROUPS:
        line = Gtk.Box(spacing=6, homogeneous=True)
        for label, key in group:
            # The key that answers the same, as a keycap before the text.
            cap = Gtk.Label(label=key, use_markup=False)
            cap.add_css_class("key")
            text = Gtk.Label(label=label, use_markup=False)
            inside = Gtk.Box(spacing=8, halign=Gtk.Align.CENTER)
            inside.append(cap)
            inside.append(text)
            b = Gtk.Button(child=inside, sensitive=False)
            # Never focused, so Enter and Space can't press one.
            b.set_focusable(False)
            b.connect("clicked", lambda _b, k=key: answer(k))
            b.add_css_class("answer")
            b.add_css_class(key)
            line.append(b)
            buttons.append((b, key))
        row.append(line)
    box.append(row)

    def toggled(check):
        state["all"] = check.get_active()
        for b, key in buttons:
            on = key in RUN_KEYS or not state["all"]
            b.set_sensitive(on)
            (b.remove_css_class if on else b.add_css_class)("off")

    every.connect("toggled", toggled)

    keys = Gtk.EventControllerKey()

    def pressed(_c, keyval, _code, _mods):
        if keyval == Gdk.KEY_Escape:
            app.quit()
            return True
        ch = chr(Gdk.keyval_to_unicode(keyval))
        if ch and ch in "aArdDR":
            answer(ch)
            return True
        return False

    keys.connect("key-pressed", pressed)
    win.add_controller(keys)

    def show_note():
        wait = "" if state["ready"] else "  (wait...)"
        note.set_label(f"No answer in {state['left']}s denies it for 5 minutes{wait}")

    def ready():
        state["ready"] = True
        for b, _key in buttons:
            b.set_sensitive(True)
        every.set_sensitive(True)
        show_note()
        return False

    def tick():
        state["left"] -= 1
        if state["left"] <= 0:
            app.quit()
            return False
        show_note()
        return True

    show_note()
    GLib.timeout_add(READY_MS, ready)
    GLib.timeout_add(1000, tick)
    win.set_child(box)
    win.present()


app.connect("activate", activate)
app.run([])
sys.exit(state["code"])
