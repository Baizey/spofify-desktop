#!/usr/bin/env python3
"""Exercise credit navigation on the real Desktop, with a private Wayland display and v3 fixture.

SLINT_EMIT_DEBUG_INFO=1 cargo build --locked --features slint/mcp --bin spofify-desktop
python3 -B scripts/acceptance/track_credit_interactions.py target/debug/spofify-desktop /new/capture/dir
Requires Cage, wlr-randr and ImageMagick. No Go server, real credentials or audio is used.
"""

import argparse
from base64 import b64decode
from contextlib import contextmanager
import http.server
from pathlib import Path
import re
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory
from time import time
from types import SimpleNamespace
from unittest.mock import patch
from urllib.parse import parse_qs, urlsplit

sys.dont_write_bytecode = True
from catalog_continuity import query
from fixture import Failure, check, private_env
from native import ALT, LEFT, bounds, desktop, element_id, element_type, wait
from settings import resize
import wire_ui as base

NAME = "Écho & + Quartet?"
LITERAL = "uNkNoWn Artist"
ARTISTS = [base.catalog_item("artist", ident, name) for ident, name in (
    ("manual:fixture", "Manual Duo"), ("provider:fixture", "Provider Trio"),
    ("homonym-a", NAME), ("homonym-b", NAME), ("literal", LITERAL))]
CREDITS = [dict(id="", name=NAME)] + [dict(id=a["id"], name=a["name"]) for a in ARTISTS[:2]] + [
    dict(id="", name=LITERAL), dict(id="", name="")]
SOCKET_CREDITS = [credit if credit["id"] else {"name": credit["name"]} for credit in CREDITS]
ALBUM = dict(base.ALBUM, artists=CREDITS)
TRACK = dict(base.TRACK, artists=CREDITS)
SUMMARY = dict(base.SUMMARY, trackCount=1, availableCount=1)
LONG_NAME = "É" * 140 + " Ensemble"  # Over 256 UTF-8 bytes but a valid Search query.
LONG_TRACKS = [dict(TRACK, id=f"long-credit-{i}", name=f"Long-credit recording {i:02}",
                    artists=[dict(id="", name=LONG_NAME)]) for i in range(20)]
LONG_ARTISTS = [base.catalog_item("artist", f"long-artist-{i}", f"Long-credit artist {i:02}") for i in range(20)]
MINT, GREY = (102, 227, 180), (180, 189, 203)


class Wire:
    def __init__(self):
        self.searches = []
        self.details = []
        self.commands = []
        self.media = []

    @contextmanager
    def serve(self):
        wire = self

        class Account(base.AccountWire):
            def serve(self):
                hello = self.message()
                check(hello["type"] == "hello" and self.consume_ticket(hello["ticket"]), "invalid synthetic hello")
                device = hello["deviceId"]
                recent = dict(id="credit-play", playedAt=base.DATE, track=TRACK)
                now = lambda: int(time() * 1000)

                def snapshot():
                    row = dict(id=TRACK["id"], name=TRACK["name"], artists=SOCKET_CREDITS, albumId=ALBUM["id"],
                               albumName=ALBUM["name"], duration=1, key=1, order=1, intent="low")
                    cursor = dict(key=1, occurrence="credit-occurrence", positionMs=0, desiredPlaying=False)
                    self.send(dict(type="snapshot", sessionId="credit-room", connectionId="credit-connection",
                                   revision=1, owner=dict(generation=1, deviceId=device), serverTimeMs=now(),
                                   devices=[dict(deviceId=device, name=hello["name"], canPlay=hello["canPlay"])],
                                   player=dict(queue=[row], cursor=cursor, repeat="one", shuffle=True)))
                    self.personal(snapshot=dict(playlists=[SUMMARY], recent=[recent]))

                snapshot()
                while True:
                    msg = self.message()
                    kind = msg["type"]
                    if kind == "ping":
                        self.send(dict(type="pong", clientTimeMs=msg["clientTimeMs"], serverTimeMs=now()))
                    elif kind == "sync":
                        snapshot()
                    elif kind == "personal" and msg["command"]["type"] == "syncPlaylist":
                        self.playlist(msg["command"])
                    elif kind not in ("refresh", "report", "ack", "presence", "clock"):
                        wire.commands.append(kind)

        class Server(http.server.ThreadingHTTPServer):
            def __init__(self, address, handler):
                class Handler(handler):
                    def do_GET(self):
                        route = urlsplit(self.path)
                        path = route.path
                        args = parse_qs(route.query)
                        if path == "/search":
                            if not self.trusted() or not self.owned():
                                return
                            wire.searches.append(args)
                            name = args.get("query", [None])[0]
                            if name == TRACK["name"] and "kind" not in args:
                                rows = [TRACK]
                            elif name in (NAME, LITERAL) and args.get("kind") == ["artist"]:
                                rows = [a for a in ARTISTS if a["name"] == name]
                            elif name == LONG_NAME:
                                rows = LONG_ARTISTS if args.get("kind") == ["artist"] else LONG_TRACKS
                            else:
                                return self.error(400)
                            return self.reply(dict(items=rows, resultCount=len(rows), expiresAt="2099-01-01T00:00:00Z"))
                        for artist in ARTISTS:
                            if path == f"/api/library/artists/{artist['id']}":
                                if self.trusted() and self.owned():
                                    wire.details.append(artist["id"])
                                    return self.reply(dict(item=artist, revision=base.REVISION))
                        if args.get("artistId") in [[artist["id"]] for artist in ARTISTS]:
                            if self.trusted() and self.owned():
                                return self.reply(dict(items=[dict(ALBUM, relation="release")], total=1,
                                                       offset=0, limit=int(args["limit"][0]), revision=base.REVISION))
                        if path.endswith("/audio"):
                            wire.media.append(path)
                            return self.error(404)
                        return super().do_GET()

                super().__init__(address, Handler)

        http_facade = SimpleNamespace(server=SimpleNamespace(BaseHTTPRequestHandler=http.server.BaseHTTPRequestHandler,
                                                            ThreadingHTTPServer=Server))
        playlists = {SUMMARY["id"]: (SUMMARY, [dict(base.ENTRIES[0], track=TRACK)], None)}
        with (patch.object(base, "http", http_facade), patch.object(base, "AccountWire", Account),
              patch.object(base, "PLAYLISTS", playlists), patch.object(base, "ALBUM", ALBUM),
              patch.object(base, "TRACK", TRACK), patch.dict(base.DETAILS, {f"/api/library/albums/{ALBUM['id']}": ALBUM}),
              base.wire_fixture() as ready):
            yield ready


def button(window, name, within):
    return window.find(re.escape(name), roles=("Button",), within=within, timeout=5)


def subtree(window, ident):
    return wait(ident, lambda: element_id(window.elements(), ident), 5)


def hover(window, element):
    x, y, right, bottom = bounds(element)
    window.mcp.call("move_pointer", {"windowHandle": window.handle,
                                     "position": {"x": (x + right) / 2, "y": (y + bottom) / 2}})


def move_off(window):
    window.mcp.call("move_pointer", {"windowHandle": window.handle, "position": {"x": 4, "y": 5}})


class Image:
    def __init__(self, window, file):
        data = window.mcp.call("take_screenshot", {"windowHandle": window.handle})["content"]
        png = b64decode(next(part["data"] for part in data if part["type"] == "image"), validate=True)
        file.write_bytes(png)
        self.width, self.height = map(round, window.dimensions())
        magick = shutil.which("magick") or shutil.which("convert")
        check(magick, "ImageMagick is required for image checks")
        self.rgb = subprocess.check_output([magick, str(file), "-alpha", "off", "-depth", "8", "rgb:-"])
        check(len(self.rgb) == 3 * self.width * self.height, "expected a scale-one fixture window")

    def pixel(self, x, y):
        start = (y * self.width + x) * 3
        return self.rgb[start:start + 3]


def includes(image, node, ink):
    x, y, right, bottom = map(round, bounds(node))
    color = bytes(ink)
    return any(image.pixel(px, py) == color for py in range(max(0, y), min(image.height, bottom))
               for px in range(max(0, x), min(image.width, right)))


def filtered(window, wire, name, count):
    window.find(f"{count} artist" + ("s" if count != 1 else ""), roles=("Text",), timeout=5)
    field = window.find("Search.*", roles=("TextInput",))
    check(field.get("accessibleValue") == name, "filtered Search changed displayed query")
    check(dict(query=[name], kind=["artist"], limit=["20"]) in wire.searches,
          f"the exact displayed name must be passed through kind=artist: {wire.searches}")


def exercise(window, wire, output):
    def capture(name):
        return Image(window, output / (name + ".png"))

    def back():
        window.shortcut(ALT, LEFT)

    catalog = lambda: subtree(window, "catalog-scroll")
    credit = "Search artists: " + NAME
    move_off(window)
    fallback = button(window, credit, catalog())
    image = capture("01-history-resting")
    check(includes(image, fallback, GREY) and not includes(image, fallback, MINT), "credit must rest in muted grey")
    hover(window, fallback)
    check(includes(capture("02-history-hover"), fallback, MINT), "artist hover did not tint the text teal")
    window.click_element(fallback)
    filtered(window, wire, NAME, 2)
    check(not wire.details, "fallback opened a homonym directly")
    back()
    button(window, "Open artist: Manual Duo", catalog())
    window.click_element(button(window, "Open artist: Manual Duo", catalog()))
    wait("manual ID artist detail", lambda: "manual:fixture" in wire.details, 5)
    window.title("Manual Duo")
    back()

    window.click("Playlists")
    window.click("Open " + re.escape(base.PLAYLIST))
    window.click_element(button(window, "Open artist: Provider Trio", catalog()))
    wait("provider ID via same artist detail endpoint", lambda: "provider:fixture" in wire.details, 5)
    window.title("Provider Trio")
    back()
    window.click_element(button(window, credit, catalog()))
    filtered(window, wire, NAME, 2)
    back()
    button(window, credit, catalog())

    query(window, TRACK["name"])
    fallback = button(window, credit, catalog())
    window.click_element(fallback)
    filtered(window, wire, NAME, 2)
    back()
    try:
        fallback = button(window, credit, catalog())
    except Failure as err:
        capture("search-back-failure")
        raise Failure(f"{err}: Search requests {wire.searches}") from err
    move_off(window)
    image = capture("03-search-back-focus")
    check(includes(image, fallback, MINT) and includes(image, fallback, (223, 189, 120)),
          "Back did not restore an outlined artist credit")
    window.key(" ")
    filtered(window, wire, NAME, 2)
    back()
    window.click_element(button(window, "Search artists: " + LITERAL, catalog()))
    filtered(window, wire, LITERAL, 1)
    back()
    window.find("Unknown artist", roles=("Text",), within=catalog())
    check(not any(n.get("accessibleRole") == "Button" and n.get("accessibleLabel", "").endswith(": Unknown artist")
                  for n in window.subtree(catalog(), max_elements=1000)), "a generated placeholder is actionable")
    window.click_element(button(window, "Open album for " + TRACK["name"], catalog()))
    window.title(ALBUM["name"])
    button(window, credit, catalog())
    back()

    window.click("Play queue")
    queue = subtree(window, "queue-pane")
    dock = element_type(window.elements(), "PlayerBar")
    move_off(window)
    image = capture("04-selected-transport")
    for pane in (queue, dock):
        for label in ("Shuffle", "Repeat"):
            mode = button(window, label, pane)
            glyph = element_type(window.subtree(mode), "Glyph")
            check(glyph is not None and includes(image, glyph, MINT), "selected mode glyph is not teal")
            x, y, r, b = map(round, bounds(mode))
            check(image.pixel(x + 5, (y + b) // 2) == image.pixel(x - 1, (y + b) // 2),
                  f"{label}: selected mode painted background fill")
    x, _, _, _ = bounds(button(window, credit, queue))
    queue_credit = button(window, "Open artist: Manual Duo", queue)
    _, y, _, bottom = bounds(queue_credit)
    window.mcp.call("drag_element", {"elementHandle": queue_credit["handle"],
                                    "target": {"x": x + 3, "y": (y + bottom) / 2}})
    wait("horizontal credit pan", lambda: any(
        n.get("accessibleLabel") == "Open artist: Provider Trio" and bounds(n)[2] <= bounds(queue)[2]
        for n in window.subtree(queue, max_elements=1000)), 4)
    check(window.find("Search.*", roles=("TextInput",)).get("accessibleValue") == TRACK["name"],
          "dragging the credit strip navigated")
    queue_credit = button(window, "Open artist: Provider Trio", queue)
    window.click_element(queue_credit)
    window.title("Provider Trio")
    window.click_element(button(window, credit, dock))
    filtered(window, wire, NAME, 2)

    window.click("Open Now Playing")
    now = element_type(window.elements(), "NowPlaying")
    album = button(window, "Open album: " + ALBUM["name"], now)
    move_off(window)
    check(includes(capture("05-now-playing"), album, GREY), "full player album is not muted grey")
    hover(window, album)
    check(includes(capture("06-now-playing-hover"), album, MINT), "full player album is not teal on hover")
    window.click_element(album)
    window.title(ALBUM["name"])
    back()
    resize(window, (640, 570))
    now = element_type(window.elements(), "NowPlaying")
    capture("07-now-playing-compact")
    window.click_element(button(window, credit, now))
    filtered(window, wire, NAME, 2)

    # Prime filtered Search so no empty loading page can accidentally clamp
    # a leaked offset. Both result sets can retain a deep scroll position.
    query(window, LONG_NAME)
    window.click_element(button(window, "Search artists: " + LONG_NAME, catalog()))
    filtered(window, wire, LONG_NAME, 20)
    back()
    button(window, "Open album for Long-credit recording 00", catalog())
    requests = len(wire.searches)
    window.scroll_catalog(-610, within=catalog())
    pane = catalog()
    top, bottom = bounds(pane)[1::2]
    elements = window.subtree(pane, max_elements=1000)
    check(not any(n.get("accessibleLabel") == "Open album for Long-credit recording 00"
                  and bounds(n)[3] > top for n in elements), "same-text test did not scroll the source")
    target = next((n for n in elements if n.get("accessibleLabel") == "Search artists: " + LONG_NAME
                   and top + 25 < bounds(n)[1] < bottom - 25), None)
    check(target, "same-text source did not expose a visible long credit")
    window.click_element(target)
    filtered(window, wire, LONG_NAME, 20)
    check(len(wire.searches) == requests, "expected the same-text filtered page to come from cache")
    first_artist = button(window, "Open Long-credit artist 00", catalog())
    check(bounds(catalog())[1] < bounds(first_artist)[1] < bounds(catalog())[1] + 230,
          "the artist-only filter inherited the same-text query's scroll offset")
    capture("08-same-query-artist-filter-at-top")
    check(not wire.commands, f"metadata sent a playback or mutation command: {wire.commands}")
    # The paused snapshot can cause a background read of the current track;
    # the fixture serves a 404 and never exposes audio.
    check(all(path == f"/api/library/tracks/{TRACK['id']}/audio" for path in wire.media),
          f"unexpected media request: {wire.media}")
    print("PASS rendered History, playlist, Search, Album, dock, queue and Now Playing credit/navigation checks")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("desktop", type=Path)
    parser.add_argument("capture_dir", type=Path)
    args = parser.parse_args()
    output = args.capture_dir.resolve()
    output.mkdir(mode=0o700, parents=True)
    wire = Wire()
    # Wayland uses a pathname Unix socket with a 108-byte limit.
    with TemporaryDirectory(prefix="credit-wayland-") as temp:
        root = Path(temp)
        env = private_env(root)
        no_bus = "unix:path=" + env["XDG_RUNTIME_DIR"] + "/no-bus"
        env.update(DBUS_SESSION_BUS_ADDRESS=no_bus, DBUS_SYSTEM_BUS_ADDRESS=no_bus)
        with wire.serve() as ready, desktop(args.desktop.resolve(strict=True), root, env, multisize=True) as window:
            resize(window, (1280, 840))
            window.fill("Server( origin| URL| address)?", ready["origin"])
            window.fill("Username", ready["username"])
            window.fill("Password", ready["password"])
            window.click("Sign in")
            window.section("History")
            window.click("Close play queue")
            exercise(window, wire, output)


if __name__ == "__main__":
    try:
        main()
    except (Failure, OSError, ValueError) as error:
        sys.exit(f"FAIL: {error}")
