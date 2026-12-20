#!/usr/bin/env python3
"""Drive the account-free Settings example on a private native Wayland display.

SLINT_EMIT_DEBUG_INFO=1 cargo build --locked --features slint/mcp --bin spofify-desktop --example settings_acceptance
version=$(target/debug/spofify-desktop --version)
python3 scripts/acceptance/settings.py --shell target/debug/examples/settings_acceptance \
    --expected-version "${version#Spofify Desktop }" --capture-dir /path/to/new-directory
Requires Cage, wlr-randr, ImageMagick, and access to the owned Slint MCP localhost port.
"""
import argparse
from base64 import b64decode
from contextlib import suppress
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
from tempfile import TemporaryDirectory

sys.dont_write_bytecode = True
from fixture import Failure, check, private_env
from native import (CUSTOMIZATION, ESCAPE, OFFLINE_SWITCH, RETURN, SAVED, bounds,
                    desktop, element_id, element_type, verify, wait)


TYPICAL, WIDE, MINIMUM = (1280, 800), (1740, 920), (480, 440)
TABS = (CUSTOMIZATION, "Account", SAVED)
STORAGE = r"12 downloads · 164\.7 MiB"
STYLES = ("Plain", "Capsule bars", "Ribbon", "Threaded ribbon", "Intensity", "Sparse peaks")
RETIRED_COPY = (r"Density|Compact|Standard|Large|Appearance on this device|Theme|Dark|Light|Reset display defaults|"
                r".*\b(?:palette|colors)\b.*|Up to 5 seconds · This device")
FOCUS_GOLD = bytes.fromhex("dfbd78")
PRIMARY_MINT = bytes.fromhex("66e3b4")
CROSSFADE_ERROR = r"Couldn’t save Crossfade on this desktop\. The setting hasn’t changed\."


def resize(window, size):
    width, height = size
    if window.dimensions() != size:
        # Probe above the app minimum to measure the Wayland decoration height.
        trial = height + 64
        measured = window.resize((width, trial))["height"]
        if measured != height:
            window.resize((width, trial + height - measured))
    check(window.dimensions() == size, f"expected exact client {size}; got {window.dimensions()}")


def contained(outer, inner):
    x, y, r, b = outer
    a, c, d, e = inner
    return x - 1 <= a < d <= r + 1 and y - 1 <= c < e <= b + 1


class View:
    def __init__(self, window, magick, expected_version):
        self.window, self.magick = window, magick
        self.expected_version = expected_version

    def root(self):
        return element_type(self.window.elements(), "Settings")

    def elements(self):
        root = self.root()
        return self.window.subtree(root, max_elements=1000) if root else []

    def find(self, name, role="Button", elements=None):
        elements = self.elements() if elements is None else elements
        matches = [e for e in elements if e.get("accessibleRole") == role and self.window.matches(e, name)]
        check(len(matches) <= 1, f"duplicate Settings {role}: {name}")
        return matches[0] if matches else None

    def viewport(self):
        scroll = element_id(self.window.elements(), "catalog-scroll")
        check(scroll, "missing Settings scroll viewport")
        return bounds(scroll)

    def scroll(self, delta):
        x, y, r, b = self.viewport()
        self.window.mcp.call("dispatch_pointer_scroll", {"windowHandle": self.window.handle,
            "position": {"x": (x + r) / 2, "y": (y + b) / 2}, "deltaX": 0, "deltaY": delta})

    def scan(self):
        # Slint omits fully clipped controls from inspection. Visit the page in
        # half-viewport increments, independent of the keyboard assertions.
        self.scroll(1600)
        _, y, _, b = self.viewport()
        previous_y = None
        for _ in range(20):
            elements = self.elements()
            check(elements, "Settings is not open")
            page_y = bounds(elements[0])[1]
            yield elements, page_y
            if page_y == previous_y:
                return
            previous_y = page_y
            self.scroll(-(b - y) / 2)

    def locate(self, name, role="Button"):
        match = self.find(name, role)
        if match:
            return match
        offsets = []
        for elements, page_y in self.scan():
            offsets.append(round(page_y))
            match = self.find(name, role, elements)
            if match:
                return match
        raise Failure(f"missing Settings {role}: {name} (page y during scroll: {offsets})")

    def fully_visible(self, name, role="Button"):
        match = self.find(name, role)
        return match if match and contained(self.viewport(), bounds(match)) else None

    def visible(self, name, role="Button"):
        return wait(f"fully revealed Settings {role}: {name}", lambda: self.fully_visible(name, role), timeout=2)

    def reveal(self, name, role="Button"):
        _, y, _, b = bounds(self.locate(name, role))
        _, top, _, bottom = self.viewport()
        if y < top or b > bottom:
            self.scroll((top + bottom - y - b) / 2)

    def click(self, name):
        self.reveal(name)
        element = self.visible(name)
        check(element.get("accessibleEnabled"), f"Settings control disabled: {name}")
        self.window.click_element(element)

    def state(self, name, *, checked=False):
        element = self.locate(name)
        actual = tuple(bool(element.get(key)) for key in ("accessibleEnabled", "accessibleCheckable", "accessibleChecked"))
        check(actual == (True, True, checked), f"wrong enabled/checkable/checked state for {name}: {actual}")

    def geometry(self, *, saved=False, empty=False):
        panel = "This device" if saved else "Seekbar style"
        controls = ("Work offline",) if saved else (*STYLES, "Crossfade")
        actions = (*TABS, *controls)
        roles = {panel: "Groupbox"} | {name: "Button" for name in actions}
        if saved:
            storage = "0 downloads · 0 B" if empty else STORAGE
            roles[storage] = "Text"
        boxes, unexpected = {}, set()
        for elements, page_y in self.scan():
            unexpected.update(e.get("accessibleLabel") or "<unnamed>" for e in elements
                              if self.window.matches(e, RETIRED_COPY) or
                              (e.get("accessibleRole") in ("Button", "Groupbox") and
                               not any(self.window.matches(e, name) for name in roles)))
            for name, role in roles.items():
                match = self.find(name, role, elements)
                if match:
                    x, y, r, b = bounds(match)
                    box = x, y - page_y, r, b - page_y
                    check(name not in boxes or all(abs(a - b) <= 1 for a, b in zip(boxes[name], box)),
                          f"duplicate or moving Settings element: {name}")
                    boxes[name] = box
        self.scroll(1600)
        check(not unexpected, f"unexpected Settings controls or copy: {sorted(unexpected)}")
        check(len(boxes) == len(roles), f"missing Settings groups or controls: {sorted(roles.keys() - boxes.keys())}")
        group = boxes[panel]
        width = group[2] - group[0]
        check(group[1] > boxes[SAVED][3], f"{panel} overlaps the Settings tabs")
        for name in controls:
            check(contained(group, boxes[name]), f"{name} is outside the {panel} panel")
        if saved:
            check(contained(group, boxes[storage]) and boxes[storage][1] > boxes["Work offline"][3],
                  "Music storage must follow Connection in This device")
        else:
            columns = len({round(boxes[name][0]) for name in STYLES})
            check(columns == (3 if width >= 600 else 2 if width >= 396 else 1),
                  f"unexpected number of style columns: {columns}")
        left, _, right, _ = self.viewport()
        previous = []
        for name in actions:
            x, y, r, b = boxes[name]
            check(left <= x < r <= right and r - x >= 40 and b - y >= 32, f"clipped or undersized control: {name}")
            for other, (a, c, d, e) in previous:
                check(r <= a + 1 or d <= x + 1 or b <= c + 1 or e <= y + 1, f"controls overlap: {other} and {name}")
            previous.append((name, boxes[name]))
        return width

    def version(self):
        self.scroll(1600)
        label = f"Version {self.expected_version}"
        value = self.visible(re.escape(label), "Text")
        check(value["accessibleLabel"] == label, "Version differs from the CLI build version")
        x, y, _, _ = bounds(value)
        _, _, right, bottom = bounds(self.visible(SAVED))
        check(x >= right or y >= bottom, "Version overlaps the Settings tabs")

    def crop_rgb(self, x, y, width, height):
        parts = self.window.mcp.call("take_screenshot", {"windowHandle": self.window.handle})["content"]
        png = b64decode(next(p["data"] for p in parts if p["type"] == "image"), validate=True)
        rgb = subprocess.run([self.magick, "png:-", "-crop", f"{width}x{height}+{x}+{y}",
                             "+repage", "-alpha", "off", "-depth", "8", "rgb:-"], input=png,
                             capture_output=True, check=True, timeout=5).stdout
        check(len(rgb) == width * height * 3, "screenshot crop differs from requested bounds")
        return rgb

    def focused(self, name):
        # Slint MCP does not expose the focused item. Read the gold outline:
        # two matching straight edges, excluding corners.
        match = self.fully_visible(name)
        if not match:
            return False
        x, y, r, b = map(round, bounds(match))
        width, height = (r - x) // 2, b - y
        rgb = self.crop_rgb(x + (r - x) // 4, y, width, height)
        stride = width * 3
        def edge(row):
            start = row * stride
            return sum(rgb[i:i + 3] == FOCUS_GOLD for i in range(start, start + stride, 3)) >= width * .8
        return any(edge(row) for row in (0, 1)) and any(edge(row) for row in (height - 1, height - 2))

    def selected_mint(self, name):
        x, y, r, b = map(round, bounds(self.visible(name)))
        rgb = self.crop_rgb(x + 2, y + 2, r - x - 4, b - y - 4)
        check(sum(rgb[i:i + 3] == PRIMARY_MINT for i in range(0, len(rgb), 3)) >= 8,
              f"selected {name} lacks a visible mint accent")

    def tab(self, name, *, backwards=False):
        if backwards:
            self.window.shortcut("\x10", "\t")  # Slint Shift+Tab
        else:
            self.window.key("\t")
        self.visible(name)
        check(self.focused(name), f"{'Shift+Tab' if backwards else 'Tab'} did not visibly focus {name}")


def layouts(view):
    resize(view.window, TYPICAL)
    view.state(CUSTOMIZATION, checked=True)
    view.state("Account")
    view.state(SAVED)
    view.state("Capsule bars", checked=True)
    view.state("Crossfade")
    typical_width = None
    for name, size in (("01-typical", TYPICAL), ("02-wide", WIDE), ("03-minimum", MINIMUM)):
        resize(view.window, size)
        view.scroll(1600)
        view.window.pixels(name, size[0])
        if size == MINIMUM:
            check(not view.fully_visible("Crossfade"), "expected Crossfade below the fold")
        measured = view.geometry()
        if size == TYPICAL:
            typical_width = measured
        elif size == WIDE:
            check(measured > typical_width + 30, "wider window did not give Settings more room")
        view.version()
        view.click("Account")
        view.state("Account", checked=True)
        view.locate("SyntheticSettingsUserWithLongUnbrokenName", "Text")
        view.click("Playlist sync")
        view.locate("Revoke “Playlist sync”")
        view.click("Home dashboard")
        view.locate("Revoke “Home dashboard”")
        check(not any(view.find("Revoke “Playlist sync”", elements=elements) for elements, _ in view.scan()),
              "two tokens expanded together")
        view.scroll(1600)
        view.window.pixels(name + "-account", size[0])
        view.window.absent(OFFLINE_SWITCH, roles=("Button",))
        view.click(SAVED)
        view.window.saved_tab()
        view.window.back_control(enabled=True)
        view.state(SAVED, checked=True)
        view.state("Account")
        view.state(CUSTOMIZATION)
        view.selected_mint(SAVED)
        view.geometry(saved=True)
        view.window.pixels(name + "-saved", size[0])
        if size == MINIMUM:
            view.window.reveal_connection()
            view.visible("Work offline")
            view.click("Work offline")
            view.visible("Go online")
            view.reveal(STORAGE, "Text")
            view.window.pixels(name + "-device", size[0])
            view.click("Go online")
            view.visible("Work offline")
        row = view.window.reveal_saved_button("Open Synthetic Mix")
        if size == MINIMUM:
            view.window.pixels(name + "-listing", size[0])
        view.window.click_element(row)
        view.window.title("Synthetic Mix")
        check(not view.root(), "Settings stayed mounted on a saved collection")
        view.window.key(ESCAPE)
        view.window.saved_tab()
        view.window.click_element(view.window.back_control(enabled=True))
        view.window.settings_tab(CUSTOMIZATION)
        view.window.back_control(enabled=False)
        view.state("Capsule bars", checked=True)
    print("PASS Settings hierarchy and adaptive geometry at all widths", flush=True)


def keyboard(view):
    window = view.window
    window.click("Settings")
    view.scroll(1600)
    for _ in range(16):
        window.key("\t")
        if view.focused(CUSTOMIZATION):
            break
    else:
        raise Failure("Tab never visibly focused Customization from the Settings rail")
    view.tab("Account")
    view.tab(SAVED)
    window.key(RETURN)
    view.state(SAVED, checked=True)
    check(view.focused(SAVED), "Saved offline activation lost keyboard focus")
    before = bounds(view.root())[1]
    view.tab("Work offline")
    check(bounds(view.root())[1] < before, "Tab to Work offline did not scroll Settings")
    window.pixels("04-minimum-connection-focus", MINIMUM[0])
    view.tab(SAVED, backwards=True)
    view.tab("Account", backwards=True)
    window.key(RETURN)
    view.state("Account", checked=True)
    check(view.focused("Account"), "switching from Saved offline to Account lost keyboard focus")
    view.tab(CUSTOMIZATION, backwards=True)
    window.key(RETURN)
    view.tab("Account")
    view.tab(SAVED)
    view.tab("Plain")
    window.key(RETURN)
    view.state("Plain", checked=True)
    check(view.focused("Plain"), "seekbar selection lost visible keyboard focus")
    view.selected_mint("Plain")
    window.pixels("04-minimum-style-focus", MINIMUM[0])
    before = bounds(view.root())[1]
    for name in (*STYLES[1:], "Crossfade"):
        view.tab(name)
    window.key(" ")
    view.state("Crossfade", checked=True)
    window.key(" ")
    view.state("Crossfade")
    check(bounds(view.root())[1] < before, "Tab to Crossfade did not scroll Settings")
    window.pixels("05-minimum-crossfade-focus", MINIMUM[0])
    for name in (*reversed(STYLES), SAVED, "Account"):
        view.tab(name, backwards=True)
    window.key(RETURN)
    view.state("Account", checked=True)
    view.tab(SAVED)
    view.tab("Sign out")
    view.tab("New token")
    window.key(RETURN)
    view.locate("Token name", "TextInput")
    window.click("Play queue")
    window.find("Close play queue", roles=("Button",))
    window.click("Settings")
    window.absent("Close play queue", roles=("Button",))
    view.locate("Token name", "TextInput")
    window.key(ESCAPE)
    view.state("Account", checked=True)
    view.click(CUSTOMIZATION)
    print("PASS forward/backward Tab, offscreen reveal, visible focus and seekbar selection", flush=True)


def wheel(view):
    view.scroll(1600)
    top = bounds(view.root())[1]
    view.click("Plain")
    check(view.focused("Plain"), "could not establish visible Plain focus before wheel test")
    for name in (*STYLES[1:], "Crossfade"):
        view.tab(name)
    before = bounds(view.root())[1]
    view.scroll(1600)
    after = bounds(view.root())[1]
    view.window.pixels("06-minimum-wheel-top", MINIMUM[0])
    check(before < after and abs(after - top) <= 1 and view.find(CUSTOMIZATION) and
          not view.fully_visible("Crossfade"),
          f"large wheel did not reach the tabs from focused Crossfade (Settings y: {before:g} → {after:g}, top {top:g})")
    print(f"PASS compact wheel +1600 from focused Crossfade (Settings y: {before:g} → {after:g})", flush=True)


def controls(view):
    window = view.window
    # Compact keyboard reveal is checked separately; keep pointer callback
    # assertions independent of wheel scrolling between the control groups.
    resize(window, TYPICAL)
    view.scroll(1600)
    view.click("Crossfade")
    view.state("Crossfade", checked=True)
    for style in STYLES:
        view.click(style)
        for name in STYLES:
            view.state(name, checked=name == style)
    view.click(SAVED)
    window.section("Settings")
    window.absent("Downloads|Manage downloads", roles=("Button",))
    view.state(SAVED, checked=True)
    view.visible(STORAGE, "Text")
    window.back_control(enabled=True)
    window.key(ESCAPE)
    view.state(CUSTOMIZATION, checked=True)
    window.back_control(enabled=False)
    view.version()
    window.reveal_connection()
    view.click("Work offline")
    view.state(SAVED, checked=True)
    view.locate("Offline", "Text")
    view.click("Account")
    check(not view.locate("New token").get("accessibleEnabled"), "MCP token creation available offline")
    check(not view.find("Home dashboard"), "offline tab retained an account token")
    view.click(SAVED)
    view.scroll(1600)
    window.pixels("07-typical-offline", TYPICAL[0])
    view.click("Go online")
    view.state(SAVED, checked=True)
    view.locate("Online", "Text")
    view.click(CUSTOMIZATION)
    window.back_control(enabled=False)
    view.state("Crossfade", checked=True)
    view.state("Sparse peaks", checked=True)
    view.click("Account")
    view.click("Sign out")
    window.find("Sign in", roles=("Button",))
    check(not view.root(), "Settings remained after sign-out")
    print("PASS synthetic Settings callbacks for seekbar styles, Crossfade, downloads, offline and sign-out", flush=True)


def recovery(view, *, unavailable=False):
    resize(view.window, TYPICAL)
    view.click(SAVED)
    status = "Offline" if unavailable else "Reconnecting…"
    view.locate(status, "Text")
    view.locate("Downloaded music only", "Text")
    check(not view.find("Go online"), "automatic offline shows a manual-only action")
    view.geometry(saved=True, empty=unavailable)
    if unavailable:
        view.window.title("Nothing saved yet")
    name = "10-typical-offline-unavailable" if unavailable else "09-typical-reconnecting"
    view.window.pixels(name, TYPICAL[0])
    if not unavailable:
        view.click("Work offline")
        view.locate("Offline", "Text")
        view.click("Go online")
        view.locate("Reconnecting…", "Text")
        check(not view.find("Go online"), "leaving manual offline exposed a retry action")
    print(f"PASS automatic offline shows {status} and no retry action", flush=True)


def errors(view):
    resize(view.window, MINIMUM)
    view.state("Crossfade")
    view.click("Crossfade")
    view.reveal(CROSSFADE_ERROR, "Text")
    view.visible(CROSSFADE_ERROR, "Text")
    view.state("Crossfade")
    view.window.pixels("08-minimum-error-crossfade", MINIMUM[0])
    print("PASS Crossfade save error is visible at minimum size and leaves the switch unchanged", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--shell", type=Path, required=True, help="trusted built settings_acceptance example, not the product app")
    parser.add_argument("--expected-version", required=True, help="build version reported by the product binary's --version")
    parser.add_argument("--capture-dir", type=Path, required=True, help="new directory for PNG evidence")
    parser.add_argument("--scratch-dir", type=Path, help="existing base for disposable Wayland/profile state")
    args = parser.parse_args()
    binary = args.shell.resolve(strict=True)
    magick = shutil.which("magick") or shutil.which("convert")
    check(magick, "ImageMagick is required for focus checks")
    output = args.capture_dir.resolve()
    output.mkdir(mode=0o700, exist_ok=False)
    print(f"Settings evidence: {output}", flush=True)
    failures = []
    try:
        for scenario in ("default", "errors", "reconnecting", "unavailable"):
            with TemporaryDirectory(prefix="spofify-settings-", dir=args.scratch_dir) as name:
                root = Path(name)
                env = private_env(root)
                env.update(DBUS_SESSION_BUS_ADDRESS=f"unix:path={root}/no-session-bus",
                           DBUS_SYSTEM_BUS_ADDRESS=f"unix:path={root}/no-system-bus")
                if scenario != "default":
                    env[f"SETTINGS_FIXTURE_{scenario.upper()}"] = "1"
                with desktop(binary, root, env, output, multisize=True) as window:
                    view = View(window, magick, args.expected_version)
                    window.section("Settings")
                    if scenario == "errors":
                        with verify(failures, "error state"):
                            errors(view)
                    elif scenario in ("reconnecting", "unavailable"):
                        with verify(failures, scenario):
                            recovery(view, unavailable=scenario == "unavailable")
                    else:
                        layouts(view)
                        with verify(failures, "keyboard"):
                            keyboard(view)
                        if failures:
                            window.pixels("98-keyboard-failure", MINIMUM[0])
                        else:
                            with verify(failures, "wheel"):
                                wheel(view)
                        before_controls = len(failures)
                        with verify(failures, "controls"):
                            controls(view)
                        if len(failures) > before_controls and view.root():
                            with suppress(Failure):
                                window.pixels("99-controls-failure", int(window.dimensions()[0]))
        check(not failures, "; ".join(failures))
    finally:
        with suppress(OSError):
            output.rmdir()  # Only remove an empty evidence directory.


def interrupt(_signum, _frame):
    raise KeyboardInterrupt


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, interrupt)
    try:
        main()
    except (RuntimeError, OSError, ValueError, subprocess.SubprocessError, KeyboardInterrupt) as error:
        sys.exit(f"FAIL Settings: {error or type(error).__name__}")
