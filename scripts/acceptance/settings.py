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
from native import RETURN, bounds, desktop, element_id, element_type, verify, wait


TYPICAL, WIDE, MINIMUM = (1280, 800), (1740, 920), (480, 440)
PANELS = ("Listening", "Density", "Seekbar style", "Account")
LISTENING = ("Work offline", "Crossfade", "Manage downloads")
DENSITIES = ("Compact", "Standard", "Large")
STYLES = ("Plain", "Capsule bars", "Ribbon", "Threaded ribbon", "Intensity", "Sparse peaks")
ACCOUNT = ("API tokens", "Sign out")
ACTIONS = (*LISTENING, *DENSITIES, *STYLES, *ACCOUNT)
RETIRED_COPY = (r"Appearance on this device|Theme|Dark|Light|Reset display defaults|"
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
        return self.window.subtree(root) if root else []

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

    def geometry(self, *, compact):
        roles = {name: "Groupbox" for name in PANELS} | {name: "Button" for name in ACTIONS}
        boxes, unexpected = {}, set()
        for elements, page_y in self.scan():
            unexpected.update(e.get("accessibleLabel") or "<unnamed>" for e in elements
                              if self.window.matches(e, RETIRED_COPY) or
                              (e.get("accessibleRole") == "Button" and
                               not any(self.window.matches(e, name) for name in ACTIONS)))
            for name, role in roles.items():
                match = self.find(name, role, elements)
                if match:
                    x, y, r, b = bounds(match)
                    boxes[name] = x, y - page_y, r, b - page_y
        self.scroll(1600)
        check(not unexpected, f"unexpected Settings controls or copy: {sorted(unexpected)}")
        check(len(boxes) == len(roles), f"missing Settings groups or controls: {sorted(roles.keys() - boxes.keys())}")
        listening, density, style, account = (boxes[name] for name in PANELS)
        if compact:
            check(abs(listening[0] - density[0]) <= 1 and abs(listening[2] - density[2]) <= 1 and
                  listening[3] <= density[1], "panels did not stack")
        else:
            check(listening[2] <= density[0] and abs(listening[1] - density[1]) <= 1, "panels did not sit side by side")
        check(abs(listening[0] - style[0]) <= 1 and abs(density[2] - style[2]) <= 1 and
              style[1] >= max(listening[3], density[3]), "Seekbar style must span both panels and follow them")
        check(abs(style[0] - account[0]) <= 1 and abs(style[2] - account[2]) <= 1 and
              account[1] >= style[3], "Account must follow Seekbar style")
        for panel, names in zip(PANELS, (LISTENING, DENSITIES, STYLES, ACCOUNT)):
            for name in names:
                check(contained(boxes[panel], boxes[name]), f"{name} is outside the {panel} panel")
        left, _, right, _ = self.viewport()
        previous = []
        for name in ACTIONS:
            x, y, r, b = boxes[name]
            check(left <= x < r <= right and r - x >= 40 and b - y >= 32, f"clipped or undersized control: {name}")
            for other, (a, c, d, e) in previous:
                check(r <= a + 1 or d <= x + 1 or b <= c + 1 or e <= y + 1, f"controls overlap: {other} and {name}")
            previous.append((name, boxes[name]))
        return density[0] - listening[0]

    def version(self):
        self.scroll(-1600)
        account = self.find("Account", "Groupbox")
        check(account, "missing Account above Version")
        account = bounds(account)
        account_value = bounds(self.visible("SyntheticSettingsUserWithLongUnbrokenName", "Text"))
        label = self.visible("Version", "Text")
        value = self.visible(re.escape(self.expected_version), "Text")
        check(value["accessibleLabel"] == self.expected_version, "Version differs from the CLI build version")
        x, y, r, b = bounds(label)
        a, c, d, e = bounds(value)
        check(abs(x - account_value[0]) <= 1 and abs(y - account[3] - 12) <= 1,
              "Version does not follow the Account panel with the shared inset and gap")
        check(abs(a - r - 8) <= 1 and abs(y + b - c - e) <= 2,
              "Version label and value do not align on one line")
        print(f"PASS read-only Version {self.expected_version}: label {(x, y, r, b)}, value {(a, c, d, e)}", flush=True)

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
    view.locate(r"12 downloads · 164\.7 MB on this device", "Text")
    view.locate("SyntheticSettingsUserWithLongUnbrokenName", "Text")
    view.state("Standard", checked=True)
    for name in ("Large", "Compact", "Crossfade"):
        view.state(name)
    gap = None
    for name, size in (("01-typical", TYPICAL), ("02-wide", WIDE), ("03-minimum", MINIMUM)):
        resize(view.window, size)
        view.scroll(1600)
        view.window.pixels(name, size[0])
        if size == MINIMUM:
            check(not view.fully_visible("Sign out"), "expected Sign out below the fold")
            check(not view.fully_visible("Version", "Text"), "expected Version below the fold")
        measured = view.geometry(compact=size == MINIMUM)
        if size == TYPICAL:
            gap = measured
        elif size == WIDE:
            check(measured > gap + 30, "wider window did not give Settings more room")
        view.version()
        if size == MINIMUM:
            view.window.pixels("11-minimum-version", size[0])
    print("PASS Settings hierarchy and adaptive geometry at all widths", flush=True)


def keyboard(view):
    window = view.window
    window.click("Settings")
    view.scroll(1600)
    for _ in range(16):
        window.key("\t")
        if view.focused("Work offline"):
            break
    else:
        raise Failure("Tab never visibly focused Work offline from the Settings rail")
    view.tab("Crossfade")
    window.key(" ")
    view.state("Crossfade", checked=True)
    window.key(" ")
    view.state("Crossfade")
    for name in ("Manage downloads", *DENSITIES):
        view.tab(name)
    window.key(RETURN)
    view.state("Large", checked=True)
    check(view.focused("Large"), "density reflow lost visible keyboard focus")
    view.selected_mint("Large")
    window.pixels("04-minimum-large-focus", MINIMUM[0])
    before = bounds(view.root())[1]
    check(not view.fully_visible("Sign out"), "expected Sign out below the fold before Tab")
    for name in (*STYLES, *ACCOUNT):
        view.tab(name)
    check(bounds(view.root())[1] < before, "Tab to Sign out did not scroll Settings")
    window.pixels("05-minimum-sign-out-focus", MINIMUM[0])
    for name in ("API tokens", *reversed(STYLES), "Large"):
        view.tab(name, backwards=True)
    # Inspect every control at Large only after keyboard evidence: wheel
    # scanning before the next Tab could scroll focus completely out of view.
    view.geometry(compact=True)
    view.version()
    window.pixels("12-minimum-large-version", MINIMUM[0])
    print("PASS forward/backward Tab, offscreen reveal, visible focus, and density reflow", flush=True)


def wheel(view):
    # Begin at the top and re-establish focus on the already-selected
    # density before tabbing to Sign out.
    view.scroll(1600)
    top = bounds(view.root())[1]
    view.click("Large")
    check(view.focused("Large"), "could not establish visible Large focus before wheel test")
    for name in (*STYLES, *ACCOUNT):
        view.tab(name)
    before = bounds(view.root())[1]
    view.scroll(1600)
    after = bounds(view.root())[1]
    view.window.pixels("06-minimum-wheel-top", MINIMUM[0])
    check(before < after and abs(after - top) <= 1 and view.find("Listening", "Groupbox") and
          not view.fully_visible("Sign out"),
          f"large wheel did not reach Listening from focused Sign out (Settings y: {before:g} → {after:g}, top {top:g})")
    print(f"PASS compact Large wheel +1600 from focused Sign out (Settings y: {before:g} → {after:g})", flush=True)


def controls(view):
    window = view.window
    # Compact keyboard reveal is checked separately; keep pointer callback
    # assertions independent of wheel scrolling between the control groups.
    resize(window, TYPICAL)
    view.scroll(1600)
    view.click("Crossfade")
    view.state("Crossfade", checked=True)
    view.click("Compact")
    view.state("Compact", checked=True)
    view.state("Large")
    view.click("Standard")
    view.state("Standard", checked=True)
    view.state("Compact")
    view.state("Crossfade", checked=True)
    view.state("Capsule bars", checked=True)
    for style in STYLES:
        view.click(style)
        for name in STYLES:
            view.state(name, checked=name == style)
    view.click("Manage downloads")
    window.section("Downloads")
    window.click("Settings")
    window.section("Settings")
    view.version()
    view.click("Work offline")
    view.locate("Offline", "Text")
    check(not view.locate("API tokens").get("accessibleEnabled"), "API tokens available offline")
    view.scroll(1600)
    window.pixels("07-typical-offline", TYPICAL[0])
    view.click("Go online")
    view.locate("Online", "Text")
    view.state("Standard", checked=True)
    view.state("Crossfade", checked=True)
    view.state("Sparse peaks", checked=True)
    view.click("Sign out")
    window.find("Sign in", roles=("Button",))
    check(not view.root(), "Settings remained after sign-out")
    print("PASS synthetic Settings callbacks for density, Crossfade, downloads, offline and sign-out", flush=True)


def recovery(view, *, unavailable=False):
    resize(view.window, TYPICAL)
    status = "Offline" if unavailable else "Reconnecting…"
    view.locate(status, "Text")
    view.locate("Downloaded music only", "Text")
    check(not view.find("Go online"), "automatic offline shows a manual-only action")
    view.geometry(compact=False)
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
    view.state("Large", checked=True)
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
