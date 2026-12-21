"""Drive the published Slint MCP against a real, isolated Wayland window."""
from base64 import b64decode
from contextlib import contextmanager
import hashlib
import json
from importlib.util import module_from_spec, spec_from_file_location
import os
from pathlib import Path
import re
import shutil
import signal
import socket
import struct
import subprocess
from threading import Event, Thread
from time import monotonic, sleep
from urllib.error import URLError

from fixture import Failure, check, stop
from playback import Peer


DESKTOP = (1910, 1537)  # Cage's 35px client decoration leaves 1910×1502 content.
WIDE = (1280, 720)
COMPACT = (640, 640)
MINIMUM = (480, 640)
ULTRAWIDE = (2560, 720)
DOCK_TITLE = r"Open album for Synthetic Tone \d{3}"
OPEN_NOW_PLAYING = "Open Now Playing"
TRACK = "Synthetic Tone 001"
PLAYLIST = "Synthetic Manual Duplicates"
OFFLINE_SWITCH = r"Work offline|Go online|Stay offline"
OLD_NAV = r"Liked|Like|Unlike|Home|Search|Albums|Artists|Downloads"
CUSTOMIZATION = "Customization"
SAVED = "Saved offline"
ESCAPE, CONTROL, ALT, LEFT, DOWN, RETURN = "\x1b", "\x11", "\x12", "\uf702", "\uf701", "\n"
END, TAB, SHIFT, F10 = "\uf72b", "\t", "\x10", "\uf70d"


def mcp_class():
    # Reuse the repository's upstream Slint MCP transport, not an app mock.
    helper = Path(__file__).resolve().parents[1] / "inspect-native.py"
    spec = spec_from_file_location("inspect_native", helper)
    module = module_from_spec(spec)
    spec.loader.exec_module(module)
    return module.Mcp


def wait(label, fn, timeout=10):
    end = monotonic() + timeout
    while monotonic() < end:
        result = fn()
        if result:
            return result
        sleep(0.15)
    raise Failure(f"timed out waiting for {label}")


class Window:
    def __init__(self, mcp, handle, output, resize_output=None):
        self.mcp, self.handle, self.output = mcp, handle, output
        self.resize_output = resize_output
        self.properties = self.window_properties()
        self.pictures = set()

    def window_properties(self):
        return self.mcp.value("get_window_properties", {"windowHandle": self.handle})

    def resize(self, mode):
        before = self.window_properties()["size"]
        self.resize_output(mode)
        def resized():
            size = self.window_properties()["size"]
            return size if size["width"] == mode[0] and size != before else None
        return wait(f"same window resized to {mode[0]} physical px (was {before})", resized)

    def elements(self):
        tree = self.mcp.value("get_element_tree", {
            "elementHandle": self.properties["rootElementHandle"], "maxElements": 1000})
        check(not tree.get("debugInfoMissing"), "desktop requires SLINT_EMIT_DEBUG_INFO=1 at build time")
        elements = tree["elements"]
        # The catalog and queue can consume the tree budget before or halfway
        # through the dock. A returned player root doesn't prove the transport
        # was returned, so replace any partial dock with its complete subtree.
        if tree["truncated"]:
            lookup = self.mcp.value("find_elements_by_id", {
                "windowHandle": self.handle, "elementsId": "AppWindow::player"})
            # Slint's protobuf JSON omits the repeated field when there are no matches.
            check(isinstance(lookup, dict) and (not lookup or "elementHandles" in lookup),
                  "invalid playback dock lookup response")
            handles = lookup.get("elementHandles", [])
            check(isinstance(handles, list) and len(handles) <= 1, "invalid or duplicate playback dock handles")
            for handle in handles:
                dock = self.subtree({"handle": handle})
                def handle_key(element):
                    h = element["handle"]
                    return h["index"], h["generation"]
                dock_keys = {handle_key(e) for e in dock}
                elements = [e for e in elements if handle_key(e) not in dock_keys] + dock
        return elements

    def subtree(self, element, *, max_elements=256):
        tree = self.mcp.value("get_element_tree", {"elementHandle": element["handle"], "maxElements": max_elements})
        check(not tree["truncated"], "truncated native subtree inspection")
        return tree["elements"]

    @staticmethod
    def matches(element, pattern):
        return re.fullmatch(pattern, element.get("accessibleLabel") or "", re.IGNORECASE) is not None

    def find(self, pattern, timeout=10, roles=None, *, within=None):
        def matches():
            elements = self.elements() if within is None else self.subtree(within, max_elements=1000)
            return next((element for element in elements if self.matches(element, pattern)
                         and (roles is None or element.get("accessibleRole") in roles)), None)
        return wait(pattern, matches, timeout)

    def absent(self, pattern, roles=None):
        check(not any(self.matches(e, pattern) and (roles is None or e.get("accessibleRole") in roles)
                      for e in self.elements()), f"unexpected native element: {pattern}")

    def back_control(self, *, enabled):
        return wait(f"{'enabled' if enabled else 'disabled'} toolbar Back", lambda: next(
            (e for e in self.elements() if self.matches(e, "Back")
             and e.get("accessibleRole") == "Button" and e.get("accessibleEnabled", False) == enabled), None))

    def open_section(self, label):
        # The History heading only swaps the chart and its four shortcuts.
        self.click("Recent history|Recent" if label == "History" else label)
        self.section(label)

    def section(self, label):
        def current():
            elements = self.elements()
            button = named(self, elements, label)
            if button and (button.get("accessibleDescription") or "").split(",")[0] == "Current section":
                return button
            # History exposes the current leaf rather than checking the heading.
            if label == "History" and button and any(
                    self.matches(e, "Recent|Top|Year|Month") and e.get("accessibleChecked") for e in elements):
                return button
        return wait(f"current section {label}", current)

    def search_filter(self, selected=None):
        def current():
            header = element_type(self.elements(), "SpotlightHeader")
            if not header:
                return None
            children = self.subtree(header)
            filters = {label: named(self, children, label) for label in ("Tracks", "Albums", "Artists")}
            if not named(self, children, "All") and all(
                    button and button.get("accessibleCheckable") and contains(header, button)
                    and button.get("accessibleChecked", False) == (label == selected)
                    for label, button in filters.items()):
                return header if selected is None else filters[selected]
        return wait(f"Search filters with {selected or 'nothing'} selected", current)

    def reveal_credit(self, line, label, role="Button", *, reverse=False):
        # Spotlight credits pan horizontally. Do not click a clipped link or
        # accidentally use a duplicate in a different row or the playback dock.
        x, y, right, bottom = bounds(line)
        def visible():
            target = named(self, self.subtree(line), re.escape(label), role)
            if target and contains(line, target):
                return target
            delta = 60 if reverse else -60
            if target:
                left, _, end, _ = bounds(target)
                delta = x - left if left < x else right - end
            self.mcp.call("dispatch_pointer_scroll", {"windowHandle": self.handle,
                "position": {"x": (x + right) / 2, "y": (y + bottom) / 2}, "deltaX": delta, "deltaY": 0})
        return wait(f"credit in view: {label}", visible)

    def rail_playlist(self, title):
        # A collection with the same title can also be in Saved offline.
        viewport = self.find("Playlists", roles=("List",))
        scan_from_top = True

        def visible():
            nonlocal scan_from_top
            button = named(self, self.subtree(viewport, max_elements=1000), re.escape(title))
            if button and contains(viewport, button):
                return button if button.get("accessibleEnabled") else None
            # Fully clipped rows aren't in the MCP tree. Scan the sidebar's
            # own viewport, without scrolling the active catalog or History.
            _, top, _, bottom = bounds(viewport)
            if button:
                delta = top - bounds(button)[1]
            else:
                delta = 10000 if scan_from_top else -0.75 * (bottom - top)
                scan_from_top = False
            self.scroll_catalog(delta, within=viewport)
        return wait(f"visible playlist in sidebar: {title}", visible)

    def open_playlist(self, title):
        self.click_element(self.rail_playlist(title))
        self.title(title)
        self.back_control(enabled=False)

    def playlist_menu(self, title):
        button = self.rail_playlist(title)
        self.mcp.call("click_element", {"elementHandle": button["handle"], "action": "SingleClick", "button": "Right"})

    def playlist_actions(self, *, keyboard=False):
        # The sidebar menu has contextual labels, and the wide Queue has its
        # own Edit order. Resolve detail commands only inside this popup.
        if keyboard:
            self.key(RETURN)
        else:
            self.click("Playlist actions")
        return self.find("Playlist actions", roles=("List",))

    def settings_tab(self, label):
        self.section("Settings")
        viewport = wait("Settings viewport", lambda: element_id(self.elements(), "catalog-scroll"))
        # The previous visit may have scrolled down into the saved collection list.
        self.scroll_catalog(100000, within=viewport)

        def selected():
            tab = named(self, self.elements(), label)
            return tab and tab.get("accessibleChecked") and contains(viewport, tab)
        wait(f"selected Settings tab: {label}", selected)
        return viewport

    def saved_tab(self):
        self.settings_tab(SAVED)

    def open_saved(self):
        self.click("Settings")
        self.settings_tab(CUSTOMIZATION)
        self.click(SAVED)
        self.saved_tab()

    def reveal_saved_button(self, label):
        viewport = self.settings_tab(SAVED)
        _, top, _, bottom = bounds(viewport)

        def visible():
            for button in self.elements():
                if (button.get("accessibleRole") == "Button" and self.matches(button, label)
                        and contains(viewport, button)):
                    return button
            # Fully clipped controls aren't in the tree. Don't jump over the
            # connection row or first download on a short, populated page.
            self.scroll_catalog((top - bottom) / 2, within=viewport)
        return wait(f"visible Saved offline button: {label}", visible)

    def reveal_connection(self):
        self.section("Settings")
        self.click(SAVED)
        self.reveal_saved_button(OFFLINE_SWITCH)

    def dimensions(self):
        props = self.window_properties()
        return tuple(props["size"][key] / props["scaleFactor"] for key in ("width", "height"))

    def click_element(self, element, *, double=False):
        # MCP synthesizes left presses/releases at the item's center in this
        # window, including popup offsets. Never invoke accessible default.
        x, y, x2, y2 = bounds(element)
        check(x2 > x and y2 > y, f"empty pointer target: {element.get('accessibleLabel')}")
        self.mcp.call("click_element", {"elementHandle": element["handle"],
                                        "action": "DoubleClick" if double else "SingleClick"})

    def click(self, pattern, *, within=None):
        element = self.find(pattern, roles=("Button", "Checkbox"), within=within)
        check(element.get("accessibleEnabled", True), f"native control disabled: {pattern}")
        self.click_element(element)

    def pointer_position_for_click(self, label, *, element=None, double=False):
        # Record the actual client-window press, even for popup-local bounds
        # or a non-accessible item such as a playlist icon or subtitle.
        self.mcp.call("start_event_recording", {})
        try:
            if element is None:
                check(not double, "double-click requires a specific pointer target")
                self.click(label)
            else:
                self.click_element(element, double=double)
        finally:
            events = self.mcp.value("stop_event_recording", {})
        check(not events.get("droppedCount") and not events.get("unknownEventCount"),
              "incomplete native pointer event recording")
        presses = [item["event"]["pointerPressed"]["position"] for item in events["events"]
                   if "pointerPressed" in item["event"] and item["windowHandle"] == self.handle]
        check(len(presses) == (2 if double else 1) and all(p == presses[0] for p in presses),
              f"unexpected native pointer presses for {label}: {presses}")
        return presses[0]["x"], presses[0]["y"]

    def key(self, text, event="PressAndRelease"):
        self.mcp.call("dispatch_key_event", {"windowHandle": self.handle, "text": text, "eventType": event})

    def shortcut(self, modifier, key):
        self.key(modifier, "Press")
        try:
            self.key(key)
        finally:
            self.key(modifier, "Release")

    def fill(self, pattern, value):
        self.click_element(self.find(pattern, roles=("TextInput",)))
        # Type through the real input rather than assigning a model property.
        self.key(value)

    def title(self, name, timeout=10):
        return self.find(re.escape(name), timeout=timeout, roles=("Text",))

    def scroll_catalog(self, delta, *, within=None):
        if within is None:
            x, y = self.dimensions()[0] / 2, 350
        else:
            left, top, right, bottom = bounds(within)
            x, y = (left + right) / 2, (top + bottom) / 2
        self.mcp.call("dispatch_pointer_scroll", {"windowHandle": self.handle,
            "position": {"x": x, "y": y}, "deltaX": 0, "deltaY": delta})

    def drag_slider(self, fraction, *, within=None):
        region = player_bar(self) if within is None else within
        slider = self.find("Playback position", roles=("Slider",), within=region)
        check(slider.get("accessibleEnabled"), "playback slider is disabled")
        # Drag the visible rail in the same surface, not the other player's rail.
        rail = element_type(self.subtree(region, max_elements=1000), "SeekBar")
        check(rail and contains(rail, slider), "playback slider is outside its rendered seek rail")
        x, y, right, bottom = bounds(rail)
        check(right - x >= 32 and bottom > y, f"rendered seek rail has no usable pointer target: {bounds(rail)}")
        self.mcp.call("drag_element", {"elementHandle": rail["handle"],
            "target": {"x": x + (right - x) * fraction, "y": (y + bottom) / 2}})

    def pixels(self, name, expected_width=None):
        for element in self.elements():
            check(not (self.matches(element, "Username|Password") and element.get("accessibleValue")),
                  "refusing to capture populated login fields")
        image = next((part for part in self.mcp.call("take_screenshot", {
            "windowHandle": self.handle})["content"] if part["type"] == "image"), None)
        check(image and image["mimeType"] == "image/png", "native screenshot did not return a PNG")
        data = b64decode(image["data"], validate=True)
        check(data[:8] == b"\x89PNG\r\n\x1a\n" and data[12:16] == b"IHDR" and len(data) > 4096,
              "native screenshot was empty or malformed")
        width, height = struct.unpack("!II", data[16:24])
        check(width >= 480 and height >= 440, "unexpected native window pixel dimensions")
        size = self.window_properties()["size"]
        check((width, height) == (size["width"], size["height"]), "PNG and native window dimensions differ")
        if expected_width is not None:
            check(width == expected_width, f"{name}: expected {expected_width} px, got {width} px")
        digest = hashlib.sha256(data).hexdigest()
        check(digest not in self.pictures, f"native frame unchanged at {name}")
        self.pictures.add(digest)
        if self.output:
            with (self.output / (name + ".png")).open("xb") as file:
                file.write(data)
        print(f"PASS native pixels {name}: {width}x{height}", flush=True)


def element_type(elements, name):
    return next((e for e in elements if any(t.get("typeName") == name for t in e.get("typeNamesAndIds", []))), None)


def element_id(elements, name):
    return next((e for e in elements if any(t.get("id", "").split("::")[-1] == name
                for t in e.get("typeNamesAndIds", []))), None)


def bounds(element):
    pos, size = element.get("absolutePosition", {}), element.get("size", {})
    x, y = pos.get("x", 0), pos.get("y", 0)
    return x, y, x + size.get("width", 0), y + size.get("height", 0)


@contextmanager
def verify(failures, label):
    """Continue independent evidence collection; every failed assertion still fails the run."""
    try:
        yield
    except (Failure, TimeoutError) as error:
        failures.append(f"{label}: {error}")
        print(f"FAIL {failures[-1]}", flush=True)


def contains(parent, child, slack=1):
    x, y, right, bottom = bounds(child)
    px, py, pright, pbottom = bounds(parent)
    return px - slack <= x < right <= pright + slack and py - slack <= y < bottom <= pbottom + slack


def visible_playlist_lines(elements, viewport):
    # Mounted rows can be inside the scroll viewport but under the sticky toolbar.
    tools = element_id(elements, "tools")
    if not tools:
        return []  # Detail can still be mounting after Back.
    top = bounds(tools)[3]
    return [e for e in elements if element_type([e], "MediaLine") and contains(viewport, e)
            and bounds(e)[1] >= top - 1]


def assert_playlist_spacing(boxes):
    # Compare the old page boundary with its neighbors, not a fixed row pitch.
    gaps = [b[1] - a[3] for a, b in zip(boxes, boxes[1:])]
    check(all(abs(box[0] - boxes[0][0]) <= 1 for box in boxes) and min(gaps) >= 0 and max(gaps) - min(gaps) <= 1,
          f"playlist boundary is not one continuous list: {boxes}")


def assert_disjoint(controls):
    for i, (label, control) in enumerate(controls):
        x, y, right, bottom = bounds(control)
        for other_label, other in controls[:i]:
            ox, oy, oright, obottom = bounds(other)
            check(right <= ox or oright <= x or bottom <= oy or obottom <= y,
                  f"{label} {bounds(control)} and {other_label} {bounds(other)} overlap")


def assert_transport(window, transport, surface):
    check(transport, f"missing {surface} transport")
    children = window.subtree(transport)
    glyphs = [e for e in children if element_type([e], "Glyph")]
    left, top, _, bottom = bounds(transport)
    previous_right = left - 1
    center = None
    for label in ("Shuffle", "Previous track", "Play|Pause", "Next track", "Repeat"):
        control = next((e for e in children if window.matches(e, label) and e.get("accessibleRole") == "Button"), None)
        check(control and contains(transport, control), f"{surface} transport is missing or clipping {label}")
        x, y, right, end = bounds(control)
        check(abs(end - y - 42) <= 1 and abs(y + end - top - bottom) <= 2,
              f"{surface} {label} is not a vertically centered 42px target: {bounds(control)} in {bounds(transport)}")
        check(center is None or abs(y + end - center) <= 2,
              f"{surface} {label} does not share the other buttons' vertical center")
        if center is None:
            center = y + end
        glyph = next((e for e in glyphs if contains(control, e)), None)
        check(glyph and abs(sum(bounds(glyph)[1::2]) - y - end) <= 2,
              f"{surface} {label} glyph is missing or vertically off-center")
        check(previous_right <= x, f"{surface} transport buttons overlap or are out of order at {label}")
        previous_right = right


def assert_usable(control, label, min_width, min_height):
    check(control, f"missing {label}")
    x, y, right, bottom = bounds(control)
    check(right - x >= min_width and bottom - y >= min_height,
          f"{label} has no usable pointer target: {bounds(control)}")


def named(window, elements, pattern, role="Button"):
    return next((e for e in elements if window.matches(e, pattern) and e.get("accessibleRole") == role), None)


def player_bar(window, elements=None):
    elements = window.elements() if elements is None else elements
    docks = [e for e in elements if element_type([e], "PlayerBar")]
    check(len(docks) == 1, f"expected exactly one signed-in dock, found {len(docks)}")
    check(not element_type(elements, "PlaybackTools") and not element_id(elements, "playback-tools"),
          "removed playback toolbar is still present")
    return docks[0]


def assert_dock_anchor(window, elements=None):
    elements = window.elements() if elements is None else elements
    dock = player_bar(window, elements)
    work = element_id(elements, "work")
    check(work, "missing workspace above the dock")
    left, top, right, bottom = bounds(dock)
    width, height = window.dimensions()
    check(abs(bounds(work)[3] - top) <= 1, "workspace and dock do not meet without overlap")
    max_height = 150 if width < 820 else 100
    check(left == 0 and abs(right - width) <= 1 and abs(bottom - height) <= 1 and 48 < bottom - top <= max_height,
          f"dock not anchored to client bottom or unexpected height: {bounds(dock)}")
    return dock


def dock_identity(window, elements=None):
    dock = assert_dock_anchor(window, elements)
    return dock["handle"], bounds(dock)


def assert_dock_center(dock, primary, seek, clocks=()):
    def midpoint(item):
        left, _, right, _ = bounds(item)
        return (left + right) / 2

    row_left, _, row_right, _ = bounds(seek)
    if clocks:
        elapsed, duration = clocks
        row_left, _, elapsed_right, _ = bounds(elapsed)
        duration_left, _, row_right, _ = bounds(duration)
        check(elapsed_right <= bounds(seek)[0] and bounds(seek)[2] <= duration_left,
              "elapsed, seek and duration must be disjoint and in order")
    dock_cx = midpoint(dock)
    for label, cx in (("Play/Pause", midpoint(primary)), ("seek", midpoint(seek)),
                      ("timeline", (row_left + row_right) / 2)):
        check(abs(cx - dock_cx) <= 1, f"dock {label} center {cx:g} misses dock midpoint {dock_cx:g}")
    # Approximate user-facing width budget, including the clocks when visible.
    check(row_right - row_left <= 656, f"dock timeline exceeds the ~640px cap: {row_right - row_left:g}px")


def assert_empty_dock(window):
    dock = assert_dock_anchor(window)
    elements = window.subtree(dock, max_elements=1000)
    check(not any(element_type(elements, kind) for kind in ("Cover", "CreditLine", "AlbumLink", "Clock"))
          and not any(window.matches(e, r"Open Now Playing|Open album for .+|No song selected|(?:\d+:)?\d+:\d{2}") for e in elements),
          "empty dock exposes track metadata, artwork, or clocks")
    transport = element_type(elements, "Transport")
    assert_transport(window, transport, "empty dock")
    transport_controls = window.subtree(transport)
    for label in ("Previous track", "Play|Pause", "Next track"):
        check(not named(window, transport_controls, label).get("accessibleEnabled"), f"empty dock enables {label}")
    seek = named(window, elements, "Playback position", "Slider")
    assert_usable(seek, "disabled empty dock seek slider", 80, 20)
    check(contains(dock, seek) and not seek.get("accessibleEnabled"), "empty dock seek is clipped or enabled")
    assert_dock_center(dock, named(window, transport_controls, "Play|Pause"), seek)
    controls = [("Transport", transport), ("Seek", seek)]
    for label, role in (("Play queue", "Button"), ("Playback devices", "Button"),
                        ("(Unmute|Mute) desktop playback", "Button"), ("Desktop volume", "Slider")):
        control = named(window, elements, label, role)
        check(control and contains(dock, control) and control.get("accessibleEnabled"),
              f"empty dock clips or disables {label}")
        controls.append((label, control))
    assert_disjoint(controls)
    lyrics = named(window, elements, "Lyrics")
    check(not lyrics or not lyrics.get("accessibleEnabled"), "empty dock enables Lyrics without a track")
    return dock["handle"], bounds(dock)


def assert_dock_layout(window, title=DOCK_TITLE):
    elements = window.elements()
    dock = assert_dock_anchor(window, elements)
    left, top, right, bottom = bounds(dock)
    width, height = window.dimensions()
    catalog = element_id(elements, "catalog-scroll")
    check(catalog and abs(bounds(catalog)[3] - top) <= 1, "catalog viewport and dock do not meet without overlap")
    check(bottom - top <= (150 if width < 820 else 100), "populated dock exceeds the height budget")
    dock_controls = window.subtree(dock, max_elements=1000)
    transport = element_type(dock_controls, "Transport")
    assert_transport(window, transport, "dock")
    rail = element_type(dock_controls, "SeekBar")
    seek = named(window, dock_controls, "Playback position", "Slider")
    track_info = element_id(dock_controls, "track-info")
    title_target = named(window, dock_controls, title)
    volume = named(window, dock_controls, "Desktop volume", "Slider")
    assert_usable(title_target, title, 48, 16)
    now_target = named(window, dock_controls, OPEN_NOW_PLAYING)
    assert_usable(now_target, OPEN_NOW_PLAYING, 32, 32)
    check(track_info and contains(track_info, now_target), "Now Playing target escapes the track information area")
    assert_disjoint((("track title", title_target), (OPEN_NOW_PLAYING, now_target)))
    assert_usable(volume, "desktop volume", 48, 22)
    assert_usable(seek, "dock seek slider", 80, 20)
    check(track_info and contains(track_info, title_target), "dock title escapes the track information area")
    check(rail and contains(rail, seek) and bounds(transport)[3] <= bounds(rail)[1],
          "dock seek slider leaves its rail or is not below transport")
    right_controls = [(label, named(window, dock_controls, label)) for label in
                      ("Lyrics", "Play queue", "Playback devices", "(Unmute|Mute) desktop playback")]
    right_controls.append(("Desktop volume", volume))
    clocks = [(label, named(window, dock_controls, rf"{label} [\d:]+", "Text"))
              for label in ("Elapsed", "Duration")]
    controls = [("Transport", transport), ("Seek rail", rail), ("Track information", track_info),
                *clocks, *right_controls]
    for label, control in controls:
        check(control, f"missing dock control {label}")
        check(contains(dock, control), f"dock control {label} is clipped: {bounds(control)}")
    assert_disjoint(controls)
    assert_dock_center(dock, named(window, dock_controls, "Play|Pause"), rail, [e for _, e in clocks])
    # The centered lane must not pull metadata or output tools away from the window edges.
    check(bounds(track_info)[0] - left <= 36 and right - max(bounds(e)[2] for _, e in right_controls) <= 36,
          f"dock content is inset instead of using both window edges at {width:g}px")
    check(right_controls[0][1].get("accessibleEnabled"), "dock Lyrics is disabled with a track")
    print(f"PASS dock geometry: {width:g}×{height:g} logical, height {bottom - top:g}, controls disjoint", flush=True)


def queue_layout_elements(window, pane):
    # On tall displays the rich rows can push the footer past MCP's tree limit.
    # The header, card, tabs and viewport precede the rows in the pane tree.
    tree = window.mcp.value("get_element_tree", {"elementHandle": pane["handle"], "maxElements": 1000})
    elements = tree["elements"]
    if tree["truncated"]:
        seen = [e["handle"] for e in elements]
        for kind in ("MediaLine", "Action"):
            matches = window.mcp.value("query_element_descendants", {
                "elementHandle": pane["handle"], "findAll": True,
                "queryStack": [{"matchElementTypeNameOrBase": kind}],
            })
            for handle in matches.get("elementHandles", []):
                if handle not in seen:
                    props = window.mcp.value("get_element_properties", {"elementHandle": handle})
                    elements.append(dict(props, handle=handle))
    return elements


def queue_tabs(window, elements, selected="Up next"):
    counts = {}
    for label in ("Up next", "Played"):
        tab = named(window, elements, label)
        check(tab and tab.get("accessibleEnabled"), f"missing or disabled {label} queue tab")
        check(tab.get("accessibleCheckable") and tab.get("accessibleChecked", False) == (label == selected),
              f"expected {selected} selected, got {label}: {tab}")
        count = re.search(r"\b\d+\b", tab.get("accessibleDescription", ""))
        check(count, f"{label} tab does not announce a count")
        counts[label] = int(count.group())
    return counts


def assert_queue_columns(window):
    pane = element_id(window.elements(), "queue-pane")
    check(pane, "missing populated queue pane")
    # Stay in the queue subtree: the same track titles and the same row
    # components can also be present in the adjacent playlist.
    elements = queue_layout_elements(window, pane)
    scroll = element_id(elements, "queue-scroll")
    check(scroll, "missing queue viewport")
    counts = queue_tabs(window, elements)
    tabs = named(window, elements, "Up next")
    check(bounds(tabs)[3] <= bounds(scroll)[1], "queue list overlaps the tabs")
    card = element_type(elements, "CurrentCard")
    check(card and contains(pane, card) and bounds(card)[3] <= bounds(tabs)[1], "current card not pinned above tabs")
    content = window.subtree(card)
    title = element_type(content, "TrackTitle")
    assert_usable(title, "pinned current track title", 72, 16)
    cover = element_type(content, "Cover")
    check(cover and contains(card, cover) and bounds(cover)[2] < bounds(title)[0],
          "Queue artwork must sit left of the current title")
    starts = []
    for row in elements:
        if not element_type([row], "MediaLine") or not contains(scroll, row):
            continue
        content = window.subtree(row)
        title = element_type(content, "TrackTitle")
        check(title and contains(row, title) and bounds(title)[2] - bounds(title)[0] >= 72,
              f"visible queue row has no usable metadata column: {bounds(row)}")
        check(not element_type(content, "Cover"), "numbered queue rows should not reserve artwork")
        starts.append(bounds(title)[0])
    check(len(starts) >= min(2, counts["Up next"]), f"missing upcoming queue rows: {starts}, {counts}")
    if starts:
        check(max(starts) - min(starts) <= 1, f"misaligned queue metadata after the number column: {starts}")
    print("PASS Queue columns: pinned current track and aligned numbered rows", flush=True)


def full_player(window, name, width, failures):
    before = dock_identity(window)
    before_seek = window.find("Playback position", roles=("Slider",), within=player_bar(window))
    window.click(OPEN_NOW_PLAYING, within=player_bar(window))  # Strict pointer activation, no fallback.
    try:
        page = wait("full-player page", lambda: element_type(window.elements(), "NowPlaying"), timeout=3)
    except Failure:
        window.pixels(name + "-pointer-failed", width)
        raise
    print(f"PASS {width}px dock identity opens full player by pointer", flush=True)
    check(dock_identity(window) == before, "opening Now Playing replaced or moved the dock")
    dock = player_bar(window)
    for label in ("Play queue", "Playback devices", "Lyrics"):
        control = window.find(label, roles=("Button",), within=dock)
        check(control.get("accessibleEnabled"), f"dock {label} is disabled in Now Playing")
    window.find(r"Synthetic Tone \d{3}", roles=("Text",), within=page)
    window.pixels(name, width)
    with verify(failures, name + " sole dock playback geometry"):
        elements = window.subtree(page, max_elements=1000)
        check(not any(element_type(elements, kind) for kind in ("SeekBar", "Transport", "Clock"))
              and not named(window, elements, "Playback position", "Slider"),
              "Now Playing duplicates dock playback controls or clocks")
        check(not any(window.matches(e, r"Up next.*") for e in elements),
              "Now Playing duplicates Queue's upcoming tracks")
        controls = window.subtree(dock, max_elements=1000)
        slider = named(window, controls, "Playback position", "Slider")
        assert_usable(slider, "sole playback position slider", 80, 20)
        check(slider["handle"] == before_seek["handle"] and bounds(slider) == bounds(before_seek),
              "opening Now Playing replaced or moved the dock seek slider")
        rail = element_type(controls, "SeekBar")
        transport = element_type(controls, "Transport")
        check(rail and contains(rail, slider), "dock seek slider escapes its rail")
        assert_transport(window, transport, "dock in Now Playing")
        assert_disjoint((("dock seek rail", rail), ("dock transport", transport)))
    if not named(window, window.subtree(page, max_elements=1000), "Lyrics", "Text"):
        window.scroll_catalog(-360, within=page)
        window.find("Lyrics", roles=("Text",), within=page, timeout=3)
        window.pixels(name + "-details", width)
        window.scroll_catalog(360, within=page)


@contextmanager
def desktop(binary, root, env, pixels=None, *, multisize=False, mcp_port=0):
    cage = shutil.which("cage")
    check(cage, "native acceptance needs cage (headless Wayland only)")
    randr = shutil.which("wlr-randr") if multisize else None
    check(not multisize or randr, "native multisize acceptance needs wlr-randr")
    # The reserved port is closed just before launch. Only connect to the spawned
    # debug process while it is alive, and run this in a private worker if available.
    with socket.socket() as reserved:
        if mcp_port:
            # A previous case can leave local MCP connections in TIME_WAIT.
            reserved.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        reserved.bind(("127.0.0.1", mcp_port))
        reserved.listen(1)
        port = reserved.getsockname()[1]
    env = dict(env, WLR_BACKENDS="headless", WLR_RENDERER="pixman", WLR_HEADLESS_OUTPUTS="1",
               SLINT_BACKEND="winit-software", SLINT_MCP_PORT=str(port))
    if "ALSA_CONFIG_PATH" not in env:
        alsa = root / "asound-null.conf"
        alsa.write_text('pcm.!default { type null hint { show on description "Disposable acceptance sink" } }\n')
        env["ALSA_CONFIG_PATH"] = str(alsa)
    check("DISPLAY" not in env and "WAYLAND_DISPLAY" not in env and "WAYLAND_SOCKET" not in env,
          "native acceptance requires a private display environment")
    mcp = mcp_class()(port)
    with (root / "desktop.log").open("w+b") as log:
        process = subprocess.Popen([cage, "--", str(binary)], env=env, cwd=root,
                                   stdout=log, stderr=log, start_new_session=True)
        try:
            def discover():
                if process.poll() is not None:
                    log.seek(0)
                    # No login inputs have been entered at this point.
                    tail = log.read(16384).decode(errors="replace").splitlines()[-5:]
                    raise Failure("owned Wayland compositor/desktop exited before readiness: " + " | ".join(tail))
                try:
                    windows = mcp.value("list_windows", {})["windowHandles"]
                except URLError:
                    return None
                check(len(windows) <= 1, "expected only the owned Slint desktop window")
                return windows[0] if windows else None
            handle = wait("Slint MCP on owned Wayland display", discover, 15)

            def resize_output(mode):
                check(process.poll() is None, "owned Cage not running")
                runtime = Path(env["XDG_RUNTIME_DIR"])
                displays = [path for path in runtime.glob("wayland-*") if path.is_socket()]
                check(len(displays) == 1, "expected exactly one owned Wayland socket")
                display_env = dict(env, WAYLAND_DISPLAY=str(displays[0]))
                listing = subprocess.run([randr], env=display_env, cwd=root, capture_output=True,
                                         text=True, timeout=5)
                check(listing.returncode == 0, "cannot read owned Cage output: " + listing.stderr.strip())
                outputs = re.findall(r"^(HEADLESS-\d+)\s", listing.stdout, re.MULTILINE)
                check(len(outputs) == 1, "expected exactly one owned headless output")
                width, height = mode
                changed = subprocess.run([randr, "--output", outputs[0], "--custom-mode", f"{width}x{height}@60Hz"],
                                         env=display_env, cwd=root, capture_output=True, text=True, timeout=5)
                check(changed.returncode == 0, "cannot resize owned Cage output: " + changed.stderr.strip())

            yield Window(mcp, handle, pixels, resize_output if multisize else None)
        finally:
            # Cage and the desktop are in a fresh owned process group. Stop both
            # even if startup failed before an app window could be discovered.
            try:
                os.killpg(process.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                stop(process)
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass


REMEMBER_LOGIN = "Keep me signed in"


def login_options(window, *, required=False):
    controls = [e for e in window.elements() if e.get("accessibleRole") == "Checkbox"]
    check(len(controls) <= 1 and all(window.matches(e, REMEMBER_LOGIN) for e in controls),
          "unexpected sign-in checkbox (HTTP consent is not part of sign-in)")
    check(not required or controls, "missing Keep me signed in checkbox")
    if controls:
        option = controls[0]
        x, y, right, bottom = bounds(option)
        width, height = window.dimensions()
        check(0 <= x < right <= width and 0 <= y < bottom <= height,
              "Keep me signed in checkbox is not inside the native window")
        return option


@contextmanager
def native_observer(api):
    """Historical v1 playback observer, not usable against the v3 socket."""
    # Go pings every five seconds and closes an unresponsive socket. Keep the
    # real read-only peer reading (and replying) while the main thread drives UI.
    with Peer(api) as peer:
        stopping = Event()
        errors = []
        first_replacement = None

        def read_outputs():
            nonlocal first_replacement
            try:
                while not stopping.is_set():
                    frame = peer.wait_frame(lambda _: True, timeout=120)
                    delta = frame.get("player", {})
                    if first_replacement is None and frame["type"] == "player" and delta.get("queue", {}).get("kind") == "replace":
                        first_replacement = delta
            except (Failure, OSError, ValueError) as error:
                if not stopping.is_set():
                    errors.append(error)

        reader = Thread(target=read_outputs, name="native-account-observer")
        reader.start()

        def observe(label, predicate, timeout=10, *, replacement=False):
            def matching_state():
                if errors:
                    raise Failure(f"real Go account observer stopped while waiting for {label}: {errors[0]}")
                state = first_replacement if replacement else peer.snapshot
                return state if state is not None and predicate(state) else None
            return wait(label, matching_state, timeout)

        try:
            yield observe
            check(not errors, f"real Go account observer stopped: {errors[0] if errors else ''}")
        finally:
            stopping.set()
            # Unblock the reader, then let Peer close the owned socket.
            try:
                peer.sock.shutdown(socket.SHUT_RD)
            except OSError:
                pass
            reader.join()


def save_fixture_track(window):
    """Use the real track menu; no selection, playback or audio device required."""
    row_menu = rf"(Add to queue|Add to playlist|Save offline) · {TRACK}"
    window.absent(row_menu, roles=("Button",))
    window.click(f"Show actions for {TRACK}")
    for option in ("Add to queue", "Add to playlist", "Save offline"):
        window.find(f"{option} · {TRACK}", roles=("Button",))
    window.absent(r"(?:Like|Unlike)(?: · .*)?", roles=("Button",))
    window.click(f"Save offline · {TRACK}")
    window.title("Saved on this device.")
    window.absent(row_menu, roles=("Button",))
    window.open_saved()
    window.back_control(enabled=True)
    window.find(f"Play track: {TRACK}", roles=("Button",))
    window.find("Work offline", roles=("Button",))
    print("PASS independently saved fixture track is in the Saved offline listing", flush=True)


def selected_desktop(snapshot):
    return any(device.get("name") == "Spofify Desktop" and device.get("canPlay")
               and device.get("id") == snapshot.get("owner")
               for device in snapshot.get("devices", []))


def native_checks(binary, root, env, ready=None, api=None, pixels=None, pcm=None, *,
                  playlist_actions_only=False, playlist_offline_only=False):
    from workspace_checks import (check_navigation, check_shortcut_back, committed_playlist_edits,
                                  compact_queue, dock_title_routes, empty_devices, manual_actions, open_manual,
                                  pane_layout, playlist_root, playlist_editor_actions, playlist_hit_checks, playlist_row_menu,
                                  queue_state, real_playlist_actions, real_playlist_offline_actions,
                                  root_navigation, rules_editor, synthetic_playlist_actions, track_face,
                                  track_play_and_highlight, typed_catalog, wide_queue_toggle)

    synthetic = ready is not None and api is None
    if synthetic:
        appearance = Path(env["XDG_CONFIG_HOME"]) / "spofify-desktop" / "appearance.json"
        appearance.parent.mkdir()
        legacy = '{"version":1,"theme":"light","scale_percent":120,"seekbar_style":"ribbon"}'
        appearance.write_text(legacy)

    failures = []
    with desktop(binary, root, env, pixels, multisize=ready is not None) as window:
        if ready is not None:
            window.resize(DESKTOP)
        window.find("Sign in")
        check(not element_type(window.elements(), "PlayerBar"), "signed-out window renders a playback dock")
        def enabled_remember_login():
            option = login_options(window, required=True)
            return option if option.get("accessibleEnabled") else None

        option = wait("enabled remember login checkbox", enabled_remember_login)
        check(not option.get("accessibleChecked"), "remember login should be unchecked at startup")
        window.click_element(option)
        check(login_options(window).get("accessibleChecked"), "click did not select remember login")
        window.key(" ")
        check(not login_options(window).get("accessibleChecked"), "Space did not clear remember login")
        window.pixels("01-login-empty")
        if ready is None:
            print("NOT RUN native sign-in/browsing/player (window-only run)", flush=True)
            return
        window.fill("Server( origin| URL| address)?", ready["origin"])
        window.fill("Username", ready["username"])
        window.fill("Password", ready["password"])
        window.click("Sign in")
        window.section("History")
        check_navigation(window)
        if playlist_actions_only or playlist_offline_only:
            check(api is not None and pcm is None, "playlist-only modes require the real Go fixture without PCM")
            if playlist_offline_only:
                print("REAL GO PLAYLIST OFFLINE ONLY — no large seeding or Play", flush=True)
                open_manual(window)
                save_fixture_track(window)
                real_playlist_offline_actions(window, ready, offline_mode=MINIMUM)
            else:
                print("REAL GO PLAYLIST ACTIONS ONLY — checks queue publication, not audio output", flush=True)
                with native_observer(api) as observe:
                    observe("desktop selected as the real Go output", selected_desktop, timeout=20)
                real_playlist_actions(window, api, ready)
            return
        pane_layout(window, wide=True)
        assert_empty_dock(window)
        window.pixels("02-signed-in", DESKTOP[0])

        if synthetic:
            window.click("Settings")
            window.find("Seekbar style", roles=("Groupbox",))
            check(window.find("Ribbon", roles=("Button",)).get("accessibleChecked"),
                  "legacy seekbar style was not preserved")
            check(appearance.read_text() == legacy, "loading appearance rewrote the legacy file")
            window.absent(r"Appearance on this device|Account colors|Theme|Dark|Light|Jade|Ember|Violet")
            window.absent(r"Density|Compact|Standard|Large")
            window.click("Capsule bars")
            check(window.find("Capsule bars", roles=("Button",)).get("accessibleChecked"),
                  "default seekbar style was not selected")
            check(json.loads(appearance.read_text()) == {"version": 1},
                  "restoring the default seekbar style left obsolete settings")
            window.open_section("History")
            print("PASS preserved seekbar style and dropped obsolete appearance settings", flush=True)
            root_navigation(window, wide=True)
            playlist_root(window, wide=True)
            playlist_hit_checks(window)
            from wire_ui import NEGATIVE_PLAYLISTS
            rule_title = NEGATIVE_PLAYLISTS[1][0]["name"]
            playlist_editor_actions(window, rule_title)
            window.resize(MINIMUM)
            check(window.dimensions()[0] == MINIMUM[0], "expected 480 logical px for playlist actions")
            playlist_hit_checks(window)
            playlist_editor_actions(window, rule_title)
            open_manual(window)
            manual_actions(window, capture="03-playlist-actions-480")
            window.back_control(enabled=False)
            window.resize(DESKTOP)
            rules_editor(window, "03-rules-editor")
            typed_catalog(window, DESKTOP[0], capture=True, via_shortcut=True)
            check_shortcut_back(window)
            open_manual(window)
            manual_actions(window, capture="04-playlist-actions-1910")
            playlist_row_menu(window)
            wide_queue_toggle(window, lambda: window.title(PLAYLIST))
            window.resize(COMPACT)
            pane_layout(window, wide=False)
            compact_queue(window, lambda: window.title(PLAYLIST), capture="05-queue-empty-compact")
            manual_actions(window, capture="05-playlist-actions-640")
            typed_catalog(window, COMPACT[0], capture=True, check_compact_targets=True)
            window.click("Settings")
            window.settings_tab(CUSTOMIZATION)
            window.absent(OFFLINE_SWITCH, roles=("Button", "Checkbox"))
            window.find("Capsule bars", roles=("Button",))
            window.pixels("06-settings-compact", COMPACT[0])
            # Give the duplicate-row gestures room to clear the metadata links.
            window.resize(DESKTOP)
            track_play_and_highlight(window, ready["play_requests"])
            dock_title_routes(window, ready["play_requests"])
            synthetic_playlist_actions(window, ready["play_requests"])
            print("PASS workspace interaction against Go-shaped wire data (no playback execution)", flush=True)
            return
        # Join only after the desktop: an observer must not become the initial
        # selected logical output or change how the desktop is admitted.
        with native_observer(api) as observe:
            # The initial output transfer can still be draining while the
            # catalog is already interactive. This case exercises Play on a
            # settled output, not rejection of actions during a handoff.
            observe("desktop selected as the real Go output", selected_desktop, timeout=20)

            def still_history():
                window.section("History")
                window.back_control(enabled=False)

            for mode in (DESKTOP, WIDE, COMPACT):
                if mode != DESKTOP:
                    window.resize(mode)
                    window.open_section("History")
                wide = mode != COMPACT
                root_navigation(window, wide=wide)
                playlist_root(window, wide=wide)
                playlist_hit_checks(window)
                window.open_section("History")
                still_history()
                empty_devices(window, still_history, wide=wide, observer=True,
                              capture="03-devices" if mode == DESKTOP else None)
                if wide:
                    wide_queue_toggle(window, still_history)
                else:
                    compact_queue(window, still_history, capture="05-queue-empty-compact")
            window.resize(DESKTOP)
            open_manual(window)
            manual_actions(window)
            window.pixels("03-manual-playlist", DESKTOP[0])
            manual = next(t for t in ready["targets"] if t["kind"] == "playlist" and t["name"] == PLAYLIST)
            with Peer(api, name="Acceptance occurrence readback") as reader:
                duplicates = [r["id"] for r in reader.playlist(manual["id"])["rows"]
                              if r["track"]["id"] == ready["duplicateTrackId"]]
            check(len(duplicates) >= 2, "fixture lost the duplicate used for track double-click")

            if pcm is not None:
                from audio_smoke import heard_tone
                baseline = pcm.stat().st_size
            # Short fixture clips can already advance by the time the native
            # click returns. Verify the cursor and queue in the original delta.
            before_selection = assert_empty_dock(window)
            track_face(window, occurrence=1, double=True)
            delta = observe("double-click to replace the Go queue", lambda _: True, timeout=20, replacement=True)
            rows, cursor = delta["queue"].get("rows", []), delta.get("cursor", {})
            current = next((row for row in rows if row.get("key") == cursor.get("key")), {})
            check(len(rows) > 1 and cursor.get("desired") and current.get("id") == ready["duplicateTrackId"]
                  and current.get("entryId") == duplicates[1], "Go did not select the second playlist duplicate")
            window.title(PLAYLIST)
            if pcm is not None:
                with verify(failures, "real Go online PCM"):
                    wait("220 Hz Go fixture tone at the private monitor", lambda: heard_tone(pcm, hz=220, start=baseline), 5)
                    print("PASS real Go online track rendered 220 Hz PCM", flush=True)
            window.find(DOCK_TITLE, roles=("Button",), within=player_bar(window))
            check(dock_identity(window) == before_selection, "starting playback moved or replaced the empty dock")
            window.back_control(enabled=False)
            print("PASS native track double-click selects the exact canonical Go occurrence without opening detail", flush=True)
            for mode in (DESKTOP, WIDE):
                if mode != DESKTOP:
                    window.resize(mode)
                window.title(PLAYLIST)
                pane_layout(window, wide=True)
                queue_state(window, populated=True)
                window.pixels(f"04-dock-{mode[0]}", mode[0])
                with verify(failures, f"dock geometry at {mode[0]}"):
                    assert_dock_layout(window)
                with verify(failures, f"queue columns at {mode[0]}"):
                    assert_queue_columns(window)
            for mode in (ULTRAWIDE, MINIMUM):
                window.resize(mode)
                window.find(DOCK_TITLE, roles=("Button",))
                window.pixels(f"04-dock-{mode[0]}", mode[0])
                with verify(failures, f"dock geometry at {mode[0]}"):
                    assert_dock_layout(window)
            window.resize(COMPACT)
            dock = player_bar(window)
            window.find(DOCK_TITLE, roles=("Button",), within=dock)
            before_pause = dock_identity(window)
            pane_layout(window, wide=False)
            window.pixels("05-dock-compact", COMPACT[0])
            with verify(failures, "compact dock geometry"):
                assert_dock_layout(window)
            if named(window, window.subtree(dock), "Pause"):
                window.click("Pause", within=dock)

            def paused_selection(snapshot):
                player = snapshot["player"]
                cursor = player["cursor"]
                return not cursor["desired"] and not cursor["playing"] and any(
                    cursor["key"] == row["key"] for row in player["queue"])

            observe("paused or finished playback retains a canonical queue occurrence", paused_selection)
            window.find("Play", roles=("Button",), within=dock)
            check(dock_identity(window) == before_pause, "pausing moved or replaced the dock")
            pane_layout(window, wide=False)
            assert_dock_layout(window)
            window.pixels("06-dock-paused-compact", COMPACT[0])
            print("PASS canonical paused selection retains the dock and its controls", flush=True)
            compact_queue(window, lambda: window.title(PLAYLIST), populated=True,
                          capture="06-queue-paused-compact")
            full_player(window, "07-player-compact", COMPACT[0], failures)
            window.click("Back")
            window.title(PLAYLIST)
            check(dock_identity(window) == before_pause, "Back from Now Playing moved or replaced the dock")
            window.resize(WIDE)

        album = next(target["name"] for target in ready["targets"] if target["kind"] == "album")
        window.click(DOCK_TITLE, within=player_bar(window))
        window.title(album)
        window.find(f"Play track: {TRACK}", roles=("Button",))
        window.pixels("09-album-detail", WIDE[0])
        print("PASS native album metadata link opens the real Go catalog detail", flush=True)

        save_fixture_track(window)
        window.pixels("10-online-settings")
        window.click("Work offline")
        window.find("Go online", roles=("Button",))
        window.saved_tab()
        pane_layout(window, wide=True, can_go_back=True)
        before_saved_play = assert_empty_dock(window)
        window.find(f"Play {TRACK}", timeout=15, roles=("Button",))
        window.pixels("11-offline-ready")
        if pcm is not None:
            baseline = pcm.stat().st_size
        track_face(window, double=True)
        window.saved_tab()
        window.find("Open album for Synthetic Tone 001", roles=("Button",), within=player_bar(window))
        check(dock_identity(window) == before_saved_play, "offline Play moved or replaced the empty dock")
        window.pixels("12-offline-dock")
        if pcm is not None:
            with verify(failures, "real Go saved/offline PCM"):
                wait("220 Hz saved Go fixture tone at the private monitor", lambda: heard_tone(pcm, hz=220, start=baseline), 5)
                print("PASS saved Go track rendered 220 Hz PCM while offline", flush=True)
        print("PASS native save, manual offline switch and saved-audio dock", flush=True)
        full_player(window, "13-now-playing-wide", WIDE[0], failures)
        window.click("Back")
        window.saved_tab()
        check(dock_identity(window) == before_saved_play, "Back to Saved offline moved or replaced the dock")
        window.click("Go online")
        window.find("Work offline", roles=("Button",))
        window.saved_tab()
        print("PASS Settings returns to online mode without navigating away", flush=True)
        committed_playlist_edits(window, api)
    check(not failures, "; ".join(failures))
