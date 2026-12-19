#!/usr/bin/env python3
"""Run native playback layout and focus checks without sign-in or audio (requires Pillow).

Build with SLINT_EMIT_DEBUG_INFO=1 cargo build --locked --features slint/mcp
    --example playback_acceptance
Run with python3 scripts/acceptance/playback_polish.py target/debug/examples/playback_acceptance
"""
import argparse
from base64 import b64decode
from io import BytesIO
from pathlib import Path
import shutil
import sys
from tempfile import TemporaryDirectory

from PIL import Image, ImageChops

sys.dont_write_bytecode = True
from fixture import Failure, check, private_env
from native import (COMPACT, DESKTOP, ESCAPE, MINIMUM, RETURN, SHIFT, ULTRAWIDE, WIDE,
                    assert_dock_layout, assert_queue_columns, assert_transport, bounds,
                    contains, desktop, dock_identity, element_id, element_type, named, player_bar, queue_tabs, wait)


TAB = "\t"
# Base and fixed-dark default keyboard indicators. Sample an edge, not text or selection.
FOCUS_INK = {(145, 191, 255), (223, 189, 120)}


def frame(window):
    parts = window.mcp.call("take_screenshot", {"windowHandle": window.handle})["content"]
    data = next(part["data"] for part in parts if part["type"] == "image")
    with Image.open(BytesIO(b64decode(data, validate=True))) as image:
        check(image.size == tuple(map(round, window.dimensions())), "expected a scale-1 fixture window")
        return image.convert("RGB")


def move_off(window):
    window.mcp.call("move_pointer", {"windowHandle": window.handle, "position": {"x": 5, "y": 5}})


def button(window, label, *, within=None):
    return window.find(label, roles=("Button",), within=within)


def rect_pixels(image, element):
    x, y, right, bottom = map(round, bounds(element))
    return [(px, py, image.getpixel((px, py))) for py in range(max(0, y), min(image.height, bottom))
            for px in range(max(0, x), min(image.width, right))]


def has_ring(image, control):
    left, top, right, _ = map(round, bounds(control))
    return sum(image.getpixel((x, y)) in FOCUS_INK for x in range(left + 9, right - 9)
               for y in range(top, top + 3)) >= 6


def ring(window, label, visible, *, within=None):
    control = button(window, label, within=within)
    image = frame(window)
    check(has_ring(image, control) == visible,
          f"{label}: expected {'a visible keyboard ring' if visible else 'no pointer ring'}")
    if label in ("Play", "Pause") and not visible:
        # The fixed-dark theme's inner separator is dark, not gold. It too
        # must be absent when the primary action was only clicked.
        left, top, right, _ = bounds(control)
        cx, y = round((left + right) / 2), round(top)
        check(image.getpixel((cx, y + 3)) == image.getpixel((cx, y + 7)),
              f"{label}: focus separator remained without a keyboard ring")


def focus_checks(window):
    window.click("Play queue")
    move_off(window)
    ring(window, "Close play queue", False)
    window.key(TAB)
    pane = element_id(window.elements(), "queue-pane")
    title = button(window, "Open album for Queue recording 1", within=pane)
    image = frame(window)
    check(has_ring(image, title), "Tab from Close did not show focus on the pinned current title")
    check(not has_ring(image, button(window, "Close play queue")), "old queue ring remained after Tab")
    for label in ("Close play queue", "Repeat", "Shuffle"):
        window.shortcut(SHIFT, TAB)
        ring(window, label, True, within=pane)

    window.key(ESCAPE)
    window.absent("Close play queue", roles=("Button",))
    ring(window, "Play queue", True)
    window.key(RETURN)
    ring(window, "Close play queue", True)
    window.click("Close play queue")
    move_off(window)
    window.absent("Close play queue", roles=("Button",))
    ring(window, "Play queue", False)
    window.key(TAB)
    ring(window, "Playback devices", True)
    ring(window, "Play queue", False)
    print("PASS pointer queue open/close is quiet; Tab and keyboard open/Escape move visible focus", flush=True)


def painted_transport(window, transport, surface):
    assert_transport(window, transport, surface)
    elements = window.subtree(transport)
    glyphs = [e for e in elements if element_type([e], "Glyph")]
    picture = frame(window)
    centers = []
    for pattern in ("Shuffle", "Previous track", "Play|Pause", "Next track", "Repeat"):
        button = named(window, elements, pattern)
        glyph = next(e for e in glyphs if contains(button, e))
        points = [(x, y) for x, y, rgb in rect_pixels(picture, glyph)
                  if (max(rgb) < 95 if pattern == "Play|Pause" else min(rgb) > 180)]
        check(len(points) > 10, f"{surface} {pattern} glyph isn't visible in its target")
        xs, ys = zip(*points)
        actual_x, actual_y = (min(xs) + max(xs) + 1) / 2, (min(ys) + max(ys) + 1) / 2
        x, y, right, bottom = bounds(button)
        check(abs(actual_x - (x + right) / 2) <= 2.5 and abs(actual_y - (y + bottom) / 2) <= 1,
              f"{surface} {pattern} painted glyph is off center: {(actual_x, actual_y)} in {bounds(button)}")
        centers.append(actual_y)
    check(max(centers) - min(centers) <= 1, f"{surface} painted glyph centers differ: {centers}")
    print(f"PASS {surface}: all five painted pictograms share a centerline", flush=True)


def queue_pixels(window):
    assert_queue_columns(window)
    pane = element_id(window.elements(), "queue-pane")
    columns = {}

    def metadata(image, row, number):
        content = window.subtree(row)
        label = f"Queue recording {number}"
        check(named(window, content, "Open album for " + label), f"missing album link for {label}")
        lines = [element_type(content, "TrackTitle"), element_type(content, "CreditLine")]
        check(all(lines) and not element_type(content, "AlbumLink"),
              f"expected only title and artist in a visible queue row: {bounds(row)}")
        starts = []
        for line in lines:
            ink = [x for x, _, color in rect_pixels(image, line) if max(color) >= 170]
            check(ink, f"no legible queue text at {bounds(line)}")
            starts.append(min(ink))
        check(max(starts) - min(starts) <= 1, f"queue title and artist paint misaligned: {starts}")
        columns[number] = starts
        return content

    for tab, number in (("Up next", 2), ("Played", 0)):
        if tab == "Played":
            window.click(tab, within=pane)
        move_off(window)
        elements = window.subtree(pane, max_elements=1000)
        check(queue_tabs(window, elements, tab) == {"Up next": 1, "Played": 1}, "incorrect queue tab counts")
        image = frame(window)
        card = element_type(elements, "CurrentCard")
        cover = element_type(metadata(image, card, 1), "Cover")
        check(cover and any(rgb == (75, 53, 94) for _, _, rgb in rect_pixels(image, cover)),
              "fixture's pinned current track did not paint artwork")
        scroll = element_id(elements, "queue-scroll")
        rows = [e for e in window.subtree(scroll) if element_type([e], "MediaLine") and contains(scroll, e)]
        check(len(rows) == 1, f"{tab} must show only its own occurrence")
        row = metadata(image, rows[0], number)
        check(not named(window, elements, "Edit order"), "single upcoming track exposes Edit order")
        if tab == "Up next":
            button(window, "Clear upcoming", within=pane)
            play = named(window, row, "Play Queue recording 2")
            check(play and named(window, row, "1", "Text"), "missing numbered queue Play slot")
            window.mcp.call("hover_element", {"elementHandle": play["handle"]})
            hovered = frame(window)
            check(sum(min(rgb) > 220 for _, _, rgb in rect_pixels(hovered, play)) > 10
                  and not any(min(rgb) > 220 for _, _, rgb in rect_pixels(image, play)),
                  "hover did not replace the number with a Play glyph")
        else:
            check(not named(window, elements, "Clear upcoming") and not named(window, row, "Play.*"),
                  "Played exposes upcoming actions")
    window.click("Up next", within=pane)
    move_off(window)
    check(abs(columns[0][0] - columns[2][0]) <= 1 and columns[1][0] > columns[2][0],
          f"expected a shared list text edge, with only current artwork inset: {columns}")
    print(f"PASS queue painted title and artist starts: {columns} at {window.dimensions()[0]:g}px", flush=True)


def live_sliders(window):
    dock = player_bar(window)
    window.find("Elapsed 0:46", roles=("Text",), within=dock)
    window.drag_slider(0.72)
    window.find(r"Elapsed [12]:\d{2}", roles=("Text",), within=dock)
    button(window, "Unmute desktop playback")
    slider = window.find("Desktop volume", roles=("Slider",))
    x, y, right, bottom = bounds(slider)
    window.mcp.call("drag_element", {"elementHandle": slider["handle"],
                                    "target": {"x": x + (right - x) * 0.24, "y": (y + bottom) / 2}})
    button(window, "Mute desktop playback")
    print("PASS seek and volume drags reach their UI callbacks", flush=True)


def wide_now_transport(window):
    # WIDE is a compositor mode; compensate for decorations to hit the
    # exact 720px client height.
    _, height = window.dimensions()
    if height != WIDE[1]:
        window.resize((WIDE[0], round(2 * WIDE[1] - height)))
    check(window.dimensions() == WIDE, f"expected the exact {WIDE} Now Playing client")
    check(element_id(window.elements(), "queue-pane"), "wide fixture must start with Queue open")
    dock = player_bar(window)
    window.click("Open Now Playing", within=dock)
    page = wait("wide Now Playing", lambda: element_type(window.elements(), "NowPlaying"))
    elements = window.subtree(page, max_elements=1000)
    check(not element_type(elements, "Transport") and not element_type(elements, "SeekBar"),
          "1280×720 Now Playing duplicates the dock's playback controls")
    check(element_id(window.elements(), "queue-pane"), "entering wide Now Playing closed the default Queue")
    transport = element_type(window.subtree(dock, max_elements=1000), "Transport")
    check(transport and contains(dock, transport, slack=0), "Now Playing clips the dock transport")
    move_off(window)
    painted_transport(window, transport, "1280×720 dock with Now Playing and Queue open")
    window.click("Back")
    window.section("History")


def run(window):
    for mode in (MINIMUM, COMPACT, (819, 640), (820, 640), WIDE, DESKTOP, ULTRAWIDE):
        window.resize(mode)
        assert_dock_layout(window)
        if mode == WIDE:
            wide_now_transport(window)
        if mode == ULTRAWIDE:
            queue_pixels(window)
            dock = player_bar(window)
            transport = element_type(window.subtree(dock, max_elements=1000), "Transport")
            painted_transport(window, transport, "ultrawide dock (pause)")
        if mode == MINIMUM:
            live_sliders(window)
            window.click("Play queue")
            queue_pixels(window)
            window.click("Close play queue")

    window.resize(COMPACT)
    focus_checks(window)
    dock = player_bar(window)
    before = dock_identity(window)
    dock_transport = element_type(window.subtree(dock, max_elements=1000), "Transport")
    painted_transport(window, dock_transport, "compact dock (pause)")
    window.click("Previous track", within=dock_transport)
    check(not named(window, window.subtree(dock), "Playback position", "Slider"),
          "dock shows a seek control for a track of unknown duration")
    check(dock_identity(window) == before, "unknown duration moved or replaced the dock")
    window.click("Next track", within=dock_transport)
    title = "Open album for Synthetic Tone 002"
    button(window, title, within=dock)
    assert_dock_layout(window)
    window.click("Next track", within=dock_transport)
    long_title = title + " — with a longer title"
    title_box = tuple(map(round, bounds(button(window, long_title, within=dock))))
    move_off(window)
    long_frame = frame(window).crop(title_box)
    window.click("Next track", within=dock_transport)
    button(window, title, within=dock)
    move_off(window)
    difference = ImageChops.difference(long_frame, frame(window).crop(title_box)).getbbox()
    check(difference and difference[2] - difference[0] >= 12, "dock title fixture did not visibly change")
    window.click("Pause", within=dock_transport)
    move_off(window)
    ring(window, "Play", False, within=dock_transport)
    window.key(" ")
    ring(window, "Pause", True, within=dock_transport)
    window.key(" ")
    ring(window, "Play", True, within=dock_transport)
    painted_transport(window, dock_transport, "compact dock (play)")
    check(dock_identity(window) == before, "skip or play/pause moved or replaced the dock")

    window.click("Open Now Playing", within=dock)
    page = wait("Now Playing after pointer activation", lambda: element_type(window.elements(), "NowPlaying"))
    check(dock_identity(window) == before, "entering Now Playing moved or replaced the dock")
    now = named(window, window.subtree(dock), "Open Now Playing")
    check(not now or not now.get("accessibleEnabled"), "dock repeats the active Now Playing route")
    button(window, title, within=dock)
    elements = window.subtree(page, max_elements=1000)
    check(not element_type(elements, "Transport") and not element_type(elements, "SeekBar"),
          "compact Now Playing duplicates the dock's playback controls")
    transport = element_type(window.subtree(dock), "Transport")
    check(transport and transport["handle"] == dock_transport["handle"]
          and bounds(transport) == bounds(dock_transport), "Now Playing moved or replaced the dock transport")
    move_off(window)
    painted_transport(window, dock_transport, "compact dock with Now Playing (play)")
    ring(window, "Play", False, within=dock_transport)
    window.click("Play", within=dock_transport)
    move_off(window)
    ring(window, "Pause", False, within=dock_transport)
    painted_transport(window, dock_transport, "compact dock with Now Playing (pause)")
    window.key(" ")
    ring(window, "Play", True, within=dock_transport)
    window.key(TAB)
    ring(window, "Play", False, within=dock_transport)
    ring(window, "Next track", True, within=dock_transport)
    check(dock_identity(window) == before, "playback in Now Playing moved or replaced the dock")

    window.click("Lyrics", within=dock)
    heading = window.find("Lyrics", roles=("Text",), within=page)
    check(contains(page, heading), "dock Lyrics did not reveal the reader inside the active compact player")
    window.key(ESCAPE)
    window.section("History")
    button(window, title, within=dock)
    lyrics = button(window, "Lyrics", within=dock)
    wait("visible dock Lyrics focus after asynchronous Back", lambda: has_ring(frame(window), lyrics))
    check(dock_identity(window) == before, "Back from Now Playing moved or replaced the dock")
    print("PASS one bottom dock survives track, transport, Now Playing and Back; keyboard focus stays on the active surface",
          flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("example_binary", type=Path, help="prebuilt disposable playback_acceptance example")
    args = parser.parse_args()
    with TemporaryDirectory(prefix="spofify-playback-polish-") as name:
        root = Path(name)
        binary = root / "playback-acceptance"
        shutil.copy2(args.example_binary.resolve(strict=True), binary)
        with desktop(binary, root, private_env(root), multisize=True) as window:
            run(window)


if __name__ == "__main__":
    try:
        main()
    except (Failure, OSError, ValueError) as error:
        sys.exit(f"FAIL: {error}")
