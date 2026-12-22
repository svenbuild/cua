#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
# Copyright (c) 2026 Cua AI, Inc.
"""A GTK 3 window with a fixed, generated widget tree for bench.py.

    python3 fixture_gtk3.py ROWS [PROCESS_NAME]

With CUA_PERF_EVENTS=FILE it appends one line for each click, menu item, text change and
key press it gets.
Each row holds a label, an entry, a spin button, a check box, two buttons and a combo
box, so the tree has names, values, texts, actions and LABELLED_BY relations. The seed is
fixed: every run publishes the same tree.
"""
import os
import random
import sys

import gi

gi.require_version("Gtk", "3.0")
from gi.repository import Gdk, GLib, Gtk  # noqa: E402

WORDS = ("alpha bravo charlie delta echo foxtrot golf hotel india juliett kilo lima mike "
         "november oscar papa quebec romeo sierra tango").split()


EVENTS = open(os.environ["CUA_PERF_EVENTS"], "a", buffering=1) \
    if "CUA_PERF_EVENTS" in os.environ else None


def note(kind, widget):
    """Report what the application really received."""
    if EVENTS:
        text = widget.get_text() if isinstance(widget, Gtk.Entry) else widget.get_label()
        EVENTS.write(f"{kind} {text}\n")


def main(rows):
    rng = random.Random(42)

    def text(count):
        return " ".join(rng.choice(WORDS) for _ in range(count))

    GLib.set_prgname("cua-perf-fixture")
    window = Gtk.Window(title="Cua perf fixture")
    window.set_default_size(1600, 1000)
    window.connect("destroy", Gtk.main_quit)
    if EVENTS:
        window.connect("key-press-event", lambda _, event: EVENTS.write(
            f"key {Gdk.keyval_name(event.keyval)}\n") and None)
    outer = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
    window.add(outer)

    menubar = Gtk.MenuBar()
    for column in range(5):
        item = Gtk.MenuItem(label=text(1).title())
        menu = Gtk.Menu()
        for row in range(12):
            entry = Gtk.MenuItem(label=text(2).title())
            if (column, row) == (2, 5):
                # The path invoke_menu takes.
                item.set_label("Export")
                entry.set_label("Save all")
                entry.connect("activate", lambda widget: note("menu", widget))
            menu.append(entry)
        item.set_submenu(menu)
        menubar.append(item)
    outer.pack_start(menubar, False, False, 0)

    toolbar = Gtk.Box(spacing=4)
    for _ in range(12):
        button = Gtk.Button(label=text(1).title())
        button.connect("clicked", lambda widget: note("click", widget))
        toolbar.pack_start(button, False, False, 0)
    outer.pack_start(toolbar, False, False, 0)

    scroller = Gtk.ScrolledWindow()
    grid = Gtk.Grid(row_spacing=2, column_spacing=6)
    scroller.add(grid)
    outer.pack_start(scroller, True, True, 0)
    for row in range(rows):
        label = Gtk.Label(label=text(2).title(), xalign=0)
        entry = Gtk.Entry(text=text(3))
        entry.connect("changed", lambda widget: note("text", widget))
        label.set_mnemonic_widget(entry)
        spin = Gtk.SpinButton.new_with_range(0, 1000, 1)
        spin.set_value(rng.randrange(1000))
        check = Gtk.CheckButton(label=text(1))
        check.set_active(rng.random() < 0.5)
        combo = Gtk.ComboBoxText()
        for _ in range(4):
            combo.append_text(text(1))
        combo.set_active(rng.randrange(4))
        first, second = Gtk.Button(label=text(1)), Gtk.Button(label=text(1))
        second.set_sensitive(rng.random() < 0.8)
        for column, widget in enumerate((label, entry, spin, check, combo, first, second)):
            grid.attach(widget, column, row, 1, 1)

    status = Gtk.Label(label=text(4), xalign=0)
    outer.pack_start(status, False, False, 0)
    window.show_all()
    print("ready", flush=True)
    Gtk.main()


if __name__ == "__main__":
    if len(sys.argv) > 2:
        # The driver also finds an application by its process name.
        with open("/proc/self/comm", "w") as comm:
            comm.write(sys.argv[2])
    main(int(sys.argv[1]) if len(sys.argv) > 1 else 40)
