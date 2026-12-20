#!/usr/bin/env python3
"""Exercise exact credit navigation on a private software-rendered Desktop.

SLINT_EMIT_DEBUG_INFO=1 cargo build --locked --features slint/mcp --bin spofify-desktop
python3 -B scripts/acceptance/track_credit_interactions.py target/debug/spofify-desktop /new/capture/dir
Add --fixture-binary and --fixture-revision to run against real Go projection.
Requires Cage, wlr-randr and ImageMagick. No live credentials or audio is used.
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
from urllib.parse import parse_qs, quote, urlsplit

sys.dont_write_bytecode = True
from catalog_continuity import query
from fixture import Api, Failure, check, fixture, private_env
from native import ALT, CONTROL, ESCAPE, LEFT, TAB, bounds, desktop, element_id, element_type, queue_tabs, wait
from settings import resize
import wire_ui as base

NAME = "Écho & + Quartet?"
LITERAL = "uNkNoWn Artist"
ARTISTS = [base.catalog_item("artist", ident, name) for ident, name in (
    ("manual:fixture", "Manual Duo"), ("provider:fixture", "Provider Trio"),
    ("homonym-a", NAME), ("homonym-b", NAME))]
CREDITS = [dict(id="", name=NAME)] + [dict(id=a["id"], name=a["name"]) for a in ARTISTS[:2]] + [
    dict(id="", name=LITERAL), dict(id="", name="")]
SOCKET_CREDITS = [credit if credit["id"] else {"name": credit["name"]} for credit in CREDITS]
ALBUM = dict(base.ALBUM, artists=CREDITS)
DUPLICATE_OWNER = dict(id=ARTISTS[0]["id"], name="Alternate display name for same ID")
TRACK = dict(base.TRACK, artists=CREDITS, albumArtist=DUPLICATE_OWNER)
SUMMARY = dict(base.SUMMARY, trackCount=1, availableCount=1)
MINT, GREY, FOCUS = (102, 227, 180), (180, 189, 203), (223, 189, 120)


class Wire:
    def __init__(self):
        self.searches = []
        self.details = []
        self.commands = []
        self.media = []
        self.waveform_reads = []
        self.lyric_reads = []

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
                    row = dict(id=TRACK["id"], name=TRACK["name"], artists=SOCKET_CREDITS, albumArtist=DUPLICATE_OWNER, albumId=ALBUM["id"],
                               albumName=ALBUM["name"], duration=1, intent="low")
                    # Same recording in all three positions: Back must focus the exact title.
                    queue = [dict(row, key=i, order=i) for i in (1, 2, 3)]
                    cursor = dict(key=2, occurrence="credit-occurrence", positionMs=0, desiredPlaying=False)
                    self.send(dict(type="snapshot", sessionId="credit-room", connectionId="credit-connection",
                                   revision=1, owner=dict(generation=1, deviceId=device), serverTimeMs=now(),
                                   devices=[dict(deviceId=device, name=hello["name"], canPlay=hello["canPlay"])],
                                   player=dict(queue=queue, cursor=cursor, repeat="one", shuffle=True)))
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
                        if path == "/api/me/history/v1/recent":
                            if self.trusted() and self.owned():
                                return self.reply(dict(items=[dict(id="credit-play", playedAt=base.DATE, track=TRACK)]))
                            return
                        if path == "/search":
                            if not self.trusted() or not self.owned():
                                return
                            wire.searches.append(args)
                            name = args.get("query", [None])[0]
                            if name == TRACK["name"] and "kind" not in args:
                                rows = [TRACK]
                            elif name == NAME and "kind" not in args:
                                rows = [TRACK, *ARTISTS[2:]]
                            else:
                                return self.error(400)
                            return self.reply(dict(items=rows, resultCount=len(rows), expiresAt="2099-01-01T00:00:00Z"))
                        for artist in ARTISTS:
                            if path == f"/api/library/artists/{artist['id']}":
                                if self.trusted() and self.owned():
                                    wire.details.append(artist["id"])
                                    return self.reply(dict(item=artist, revision=base.REVISION))
                        if path == "/api/me/history/v1/top" and args.get("artistId") in [[a["id"]] for a in ARTISTS]:
                            if not (self.trusted() and self.owned()):
                                return
                            artist = args["artistId"][0]
                            if args != dict(artistId=[artist], period=["all"], kind=["tracks"], timeZone=["UTC"]):
                                return self.error(400)
                            rank = dict(id=TRACK["id"], name=TRACK["name"], plays=2, item=TRACK)
                            return self.reply(dict(artistId=artist, period="all", kind="tracks", timeZone="UTC",
                                                   asOf=base.DATE, totalPlays=2, items=[rank]))
                        if path == "/api/library" and args.get("artistId") in [[a["id"]] for a in ARTISTS]:
                            if self.trusted() and self.owned():
                                return self.reply(dict(items=[dict(ALBUM, relation="release")], total=1,
                                                       offset=0, limit=int(args["limit"][0]), revision=base.REVISION))
                        if path == f"/api/library/tracks/{TRACK['id']}/waveform":
                            if self.trusted() and self.owned():
                                wire.waveform_reads.append(path)
                                return self.reply(dict(version=1, trackId=TRACK["id"], state="ready",
                                                       sourceGeneration="source", productVersion="product",
                                                       algorithmVersion="energy-u8-v1",
                                                       frames=48000, sampleRate=48000, channels=1,
                                                       durationSeconds=1,
                                                       bins=[64] * 512 + [190] * 512 + [160] * 512 + [45] * 512))
                            return
                        if path.endswith("/lyrics"):
                            wire.lyric_reads.append(path)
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


def button(window, name, within=None):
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


def inert(window, surface, name):
    node = window.find(re.escape(name), roles=("Text",), within=surface, timeout=5)
    check(not any(n.get("accessibleRole") == "Button" and n.get("accessibleLabel") in
                  ("Open artist: " + name, "Search artists: " + name)
                  for n in window.subtree(surface, max_elements=1000)), f"actionable text: {name}")
    return node


def exercise(window, wire, output):
    def capture(name):
        return Image(window, output / (name + ".png"))

    def back():
        window.shortcut(ALT, LEFT)

    def catalog():
        return subtree(window, "catalog-scroll")

    def direct(surface, index, tag, *, paint=False, pointer=True):
        artist = ARTISTS[index]
        label = "Open artist: " + artist["name"]
        node = button(window, label, surface)
        check(not any(window.matches(e, re.escape("Open artist: " + DUPLICATE_OWNER["name"]))
                      for e in window.subtree(surface, max_elements=1000)), "duplicate album artist action")
        before = len(wire.details)
        if paint:
            move_off(window)
            check(includes(capture(tag + "-rest"), node, GREY), "linked credit did not rest in grey")
            hover(window, node)
            check(includes(capture(tag + "-hover"), node, MINT), "linked credit did not tint on hover")
        if pointer:
            window.click_element(node)
        else:
            window.key(" ")
        try:
            window.title(artist["name"])
            window.title("Your plays")
            window.title("2 plays")
            window.title("Discography")
            button(window, "Open " + ALBUM["name"], catalog())
        except Failure:
            capture(tag + "-navigation-failure")
            raise
        # Revisiting an exact route can render its cached projection immediately.
        check(artist["id"] in wire.details and all(id == artist["id"] for id in wire.details[before:]),
              f"wrong detail request from {tag}: {wire.details}")
        back()

    def plain(surface, tag, *, paint=False):
        node = inert(window, surface, NAME)
        hover(window, node)
        if paint:
            image = capture(tag + "-plain-hover")
            check(includes(image, node, GREY) and not includes(image, node, MINT), "unlinked text painted like a link")
        window.click_element(node)
        # The same element must remain present with its original semantics.
        inert(window, surface, NAME)

    plain(catalog(), "history", paint=True)
    window.click("Show actions for " + re.escape(TRACK["name"]))
    button(window, "Hide actions for " + TRACK["name"])
    window.absent("(Open artist|Artist|Search artists.*)", roles=("Button",))
    window.key(ESCAPE)
    direct(catalog(), 0, "history", paint=True)
    window.open_playlist(base.PLAYLIST)
    plain(catalog(), "playlist")
    direct(catalog(), 1, "playlist")
    check(not wire.searches, f"metadata issued a Search request: {wire.searches}")

    # The same name is a valid explicit Search with mixed results, including homonyms.
    query(window, NAME)
    window.search_filter()
    window.find("3 results", roles=("Text",))
    check(dict(query=[NAME], limit=["20"]) in wire.searches, "explicit Search is no longer combined")
    query(window, TRACK["name"])
    # The previous mixed response features the same track. Wait for this query.
    window.title("1 result")
    window.title("Top result")
    direct(catalog(), 0, "search")
    node = button(window, "Open artist: Manual Duo", catalog())
    move_off(window)
    image = capture("search-back-focus")
    check(includes(image, node, MINT) and includes(image, node, FOCUS), "Back did not restore exact credit focus")
    direct(catalog(), 0, "search-keyboard", pointer=False)
    inert(window, catalog(), LITERAL)
    inert(window, catalog(), "Unknown artist")
    window.click_element(button(window, "Open album for " + TRACK["name"], catalog()))
    window.title(ALBUM["name"])
    window.title("Tracks")
    hero = subtree(window, "spotlight")
    plain(hero, "album")
    direct(hero, 0, "album")
    back()

    window.click("Play queue")
    queue = subtree(window, "queue-pane")
    title = "Open album for " + TRACK["name"]
    card = element_type(window.subtree(queue, max_elements=1000), "CurrentCard")
    check(card, "missing pinned queue credits")
    plain(card, "queue-current")
    direct(card, 0, "queue-current")
    button(window, title, catalog())
    for tab in ("Up next", "Played"):
        if tab == "Played":
            window.click(tab, within=queue)
        elements = window.subtree(queue, max_elements=1000)
        check(queue_tabs(window, elements, tab)[tab] == 1, f"wrong occurrence count for {tab}")
        rows = element_id(elements, "queue-scroll")
        check(rows, f"missing {tab} rows")
        plain(rows, tab)
        direct(rows, 0, tab)
        button(window, title, catalog())

    window.click_element(button(window, title, rows))
    window.title(ALBUM["name"])
    window.click("Up next", within=queue)
    back()
    wait("Back restores Played", lambda: button(window, "Played", queue).get("accessibleChecked"))
    restored = button(window, title, subtree(window, "queue-scroll"))
    move_off(window)
    wait("Back focuses the Played album link, not its current or upcoming duplicate",
         lambda: includes(capture("queue-played-back-focus"), restored, FOCUS))
    dock = element_type(window.elements(), "PlayerBar")
    plain(dock, "dock")
    direct(dock, 0, "dock")
    window.click("Close play queue")

    waveform_path = f"/api/library/tracks/{TRACK['id']}/waveform"
    wait("waveform read for the dock outside Now Playing", lambda: waveform_path in wire.waveform_reads, 4)
    check(not wire.lyric_reads, "dock media demand opened lyrics during browsing")
    window.click("Open Now Playing")
    now = element_type(window.elements(), "NowPlaying")
    plain(now, "now-playing", paint=True)
    direct(now, 0, "now-playing", paint=True)
    resize(window, (480, 570))
    now = element_type(window.elements(), "NowPlaying")
    plain(now, "now-playing-min", paint=True)
    direct(now, 0, "now-playing-min", paint=True)
    back()
    plain(catalog(), "search-min", paint=True)
    credits = element_type(window.subtree(subtree(window, "catalog-results")), "CreditLine")
    check(credits, "missing featured track credits")
    window.reveal_credit(credits, "Open artist: Manual Duo")
    direct(credits, 0, "search-min", paint=True)
    # Start from the Search field and traverse to the first linked credit.
    # The name-only credit is visually first, but has no keyboard stop.
    window.shortcut(CONTROL, "f")
    move_off(window)
    for _ in range(20):
        window.key(TAB)
        node = button(window, "Open artist: Manual Duo", catalog())
        image = capture("search-min-keyboard-focus")
        if includes(image, node, FOCUS) and includes(image, node, MINT):
            break
    else:
        raise Failure("Tab did not reach the exact credit")
    direct(catalog(), 0, "search-min-keyboard", pointer=False)

    check(all(set(args) == {"query", "limit"} and args["query"] in [[NAME], [TRACK["name"]]]
              for args in wire.searches), f"unexpected metadata Search: {wire.searches}")
    check(not wire.commands, f"metadata sent a playback or mutation command: {wire.commands}")
    check(wire.waveform_reads == [waveform_path], f"navigation repeated the waveform read: {wire.waveform_reads}")
    print("PASS dock fetches waveform while browsing, independently of lyrics and without refetching on navigation")
    check(all(path == f"/api/library/tracks/{TRACK['id']}/audio" for path in wire.media),
          f"unexpected media request: {wire.media}")
    print("PASS rendered History, playlist, Search, Album, dock, queue and Now Playing direct credits")


def paired_api(ready):
    descriptor = ready['mobileRowCredits']
    api = Api(ready, ready)
    for id_key, artist_key, name_key in (
        ("ownedTrackId", "ownerArtistId", "ownerArtistName"),
        ("linkedTrackId", "linkedArtistId", "linkedArtistName"),
        ("metadataOnlyTrackId", "ownerArtistId", "ownerArtistName"),
    ):
        item = api.json("/api/library/tracks/" + quote(descriptor[id_key], safe=""))["item"]
        check(item["id"] == descriptor[id_key], "Go returned the wrong track")
        credits = item["artists"]
        authored_id = descriptor[artist_key] if id_key == "linkedTrackId" else ""
        check(credits[0].get("id", "") == authored_id and credits[0]["name"] == descriptor[name_key],
              f"unexpected authored credit on fixture {id_key}: {credits[0]}")
        check(item["albumArtist"] == dict(id=descriptor[artist_key], name=descriptor[name_key]),
              "Go projected the wrong separate album artist")
        if id_key == "ownedTrackId":
            check(len(credits) == 2 and not credits[1].get("id") and credits[1]["name"] == descriptor["guestArtistName"],
                  "Go inferred a guest ID or dropped the guest label")
    for artist_key, name_key in (("ownerArtistId", "ownerArtistName"), ("linkedArtistId", "linkedArtistName")):
        artist = api.json("/api/library/artists/" + quote(descriptor[artist_key], safe=""))["item"]
        check(artist["id"] == descriptor[artist_key] and artist["name"] == descriptor[name_key], "bad Go artist detail")
    return descriptor


def paired(window, descriptor, output):
    window.open_playlist(descriptor["playlistName"])
    for width in (1280, 480):
        resize(window, (width, 840 if width == 1280 else 570))
        source = subtree(window, "catalog-scroll")
        owner_label = "Open artist: " + descriptor["ownerArtistName"]
        owner = button(window, owner_label, source)
        hover(window, owner)
        check(includes(Image(window, output / f"go-{width}-playlist.png"), owner, MINT),
              "authoritative album artist did not tint on hover")

        # Check both direct routes before panning; a Back/reopen can preserve
        # the narrow strip offset and leave a button only partly visible.
        for variant in ("owner", "linked"):
            artist, album = descriptor[variant + "ArtistName"], descriptor[variant + "AlbumName"]
            source = subtree(window, "catalog-scroll")
            if width == 480:
                window.scroll_catalog(-220, within=source)
            link = button(window, "Open artist: " + artist, source)
            # Other tracks may legitimately credit the same artist.
            link_y = bounds(link)[1]
            check(sum(e.get("accessibleRole") == "Button" and
                      window.matches(e, re.escape("Open artist: " + artist)) and abs(bounds(e)[1] - link_y) < 1
                      for e in window.subtree(source, max_elements=1000)) == 1, "duplicate artist in one row")
            window.click_element(link)
            window.title(artist)
            Image(window, output / f"go-{width}-{variant}.png")
            # The owner homonyms have no releases. The expected album proves the
            # Desktop reached the owner discography, not a same-name result.
            detail = subtree(window, "catalog-scroll")
            if width == 480:
                window.scroll_catalog(-250, within=detail)
            button(window, "Open " + album, detail)
            window.shortcut(ALT, LEFT)
            button(window, owner_label, subtree(window, "catalog-scroll"))

        source = subtree(window, "catalog-scroll")
        owner = button(window, owner_label, source)

        def pan(node, target_x):
            _, top, _, bottom = bounds(node)
            window.mcp.call("drag_element", {"elementHandle": node["handle"],
                                            "target": {"x": target_x, "y": (top + bottom) / 2}})

        if width == 480:
            pan(owner, 140)
        check(not any(e.get("accessibleRole") == "Text" and
                      window.matches(e, re.escape(descriptor["ownerArtistName"]))
                      for e in window.subtree(source, max_elements=1000)), "duplicate plain owner credit")
        try:
            guest = inert(window, source, descriptor["guestArtistName"])
        except Failure:
            Image(window, output / f"go-{width}-playlist-failure.png")
            raise
        hover(window, guest)
        image = Image(window, output / f"go-{width}-guest.png")
        check(includes(image, guest, GREY) and not includes(image, guest, MINT), "guest painted like a link")
        window.click_element(guest)
        button(window, "Show actions for " + descriptor["trackName"], source)
    print("PASS real Go projected exact manual and canonical IDs and Desktop opened their discographies")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("desktop", type=Path)
    parser.add_argument("capture_dir", type=Path)
    parser.add_argument("--fixture-binary", type=Path)
    parser.add_argument("--fixture-revision")
    parser.add_argument("--temp-parent", type=Path, help="directory supporting SQLite and hard links (e.g. /dev/shm)")
    args = parser.parse_args()
    if bool(args.fixture_binary) != bool(args.fixture_revision) or (args.fixture_revision and
            not re.fullmatch(r"[0-9a-f]{40}", args.fixture_revision)):
        parser.error("--fixture-binary and its full Git --fixture-revision must be passed together")
    output = args.capture_dir.resolve()
    output.mkdir(mode=0o700, parents=True)
    wire = Wire()
    with TemporaryDirectory(prefix="credit-wayland-", dir=args.temp_parent) as temp:
        root = Path(temp)
        env = private_env(root)
        no_bus = "unix:path=" + env["XDG_RUNTIME_DIR"] + "/no-bus"
        env.update(DBUS_SESSION_BUS_ADDRESS=no_bus, DBUS_SYSTEM_BUS_ADDRESS=no_bus)
        server = (fixture(args.fixture_binary.resolve(strict=True), root, env, args.fixture_revision,
                          extra_args=("--mobile-row-credits",)) if args.fixture_binary else wire.serve())
        with server as ready:
            descriptor = paired_api(ready) if args.fixture_binary else None
            with desktop(args.desktop.resolve(strict=True), root, env, multisize=True) as window:
                resize(window, (1280, 840))
                server_label = "Server( origin| URL| address)?"
                window.fill(server_label, ready["origin"])
                window.fill("Username", ready["username"])
                window.fill("Password", ready["password"])
                check(window.find(server_label, roles=("TextInput",)).get("accessibleValue") == ready["origin"],
                      "server field did not receive the private fixture origin")
                window.click("Sign in")
                window.find("Playlists")
                close = next((e for e in window.elements() if window.matches(e, "Close play queue")), None)
                if close:
                    window.click_element(close)
                if descriptor:
                    paired(window, descriptor, output)
                else:
                    exercise(window, wire, output)


if __name__ == "__main__":
    try:
        main()
    except Failure as err:
        raise SystemExit(f"FAIL: {err}") from err
