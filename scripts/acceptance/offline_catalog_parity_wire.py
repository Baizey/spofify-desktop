"""Owned wire and audio fixture for offline_catalog_parity.py; never contacts Go."""
from base64 import b64encode
from collections import Counter
from contextlib import contextmanager
from email.utils import formatdate
from hashlib import sha256
import http.server
from io import BytesIO
import json
from math import pi, sin
import re
import struct
from threading import Event, RLock
from time import monotonic, time
from types import SimpleNamespace
from unittest.mock import patch
from urllib.parse import parse_qs, urlsplit
import wave

from fixture import check
from search_entity_menus import artwork
import wire_ui as base

COUNT = 108
SECONDS = 120
ARTIST = base.ARTIST
ALBUM = base.ALBUM
TITLES = ["Parity Opening", "Parity Refrain", "Parity Bridge", "Parity Closing",
          "Parity Interlude", "Parity Encore", "Parity Unsaved Coda"]
FREQUENCIES = dict(zip(TITLES, (220, 330, 440, 550, 770, 880, 660), strict=True))
TRACKS = [dict(base.TRACK, id=f"parity-track-{i}", name=title, trackNumber=i + 1,
               durationMs=SECONDS * 1000) for i, title in enumerate(TITLES)]
# Not just consecutive identical IDs: the marker between equal recordings
# exposes both reordering and a row Play that accidentally selects the first match.
ORDER = [0, 1, 2, 1, 3] + [2, 3, 0] * 34 + [1]
# Singletons outside the opening artwork window. Online jumps straight to the
# page boundary; only offline stops in the middle on the way there.
OFFLINE_SONG, ONLINE_SONG = 51, 100
ORDER[OFFLINE_SONG - 1], ORDER[ONLINE_SONG - 1] = 4, 5
MANUAL = "Parity Manual Playlist"
RULES = "Parity Rules Playlist"


def art_path(item):
    return f"/api/library/{item['kind']}s/{item['id']}/artwork"


# No HTTP response, even for the right recording, can paint a bundle color.
HTTP_COLORS = {art_path(item): bytes.fromhex(color) for item, color in zip(
    (ARTIST, ALBUM, *TRACKS),
    ("477de8", "ec7340", "dd4b88", "95b44d", "f2c842", "4272a0", "ce7cf0", "e03b24", "608d73"), strict=True)}
BUNDLE_COLORS = {track["id"]: bytes.fromhex(color) for track, color in zip(
    TRACKS, ("55d6aa", "8241da", None, "e884a9", "20bae0", "87de28", "8a92f2"), strict=True) if color}
# The album is first visited after the playlist save, so no release-specific
# image has been cached. Select the first eligible saved member by exact ID.
ALBUM_FALLBACK = BUNDLE_COLORS[min(track["id"] for track in TRACKS[:-1]
                                   if track["albumId"] == ALBUM["id"] and track["id"] in BUNDLE_COLORS)]


def playlist(key, name, kind, sequence):
    summary, rows, definition = base.playlist_case(key, name, len(sequence), kind=kind,
                                                  source="wire-parity-manual")
    for row, track in zip(rows, sequence, strict=True):
        row["track"] = TRACKS[track]
    return summary, rows, definition


PLAYLISTS = {item[0]["id"]: item for item in (
    playlist("parity-manual", MANUAL, "manual", ORDER),
    # Rule list is observed online, but intentionally not pinned; share saved
    # recordings with Manual plus one genuinely unavailable recording offline.
    playlist("parity-rules", RULES, "derived", [*ORDER[:4], len(TRACKS) - 1, *ORDER[5:]]),
)}


def wav(hz):
    rate = 8000
    period = struct.pack(f"<{rate}h", *(round(7000 * sin(2 * pi * hz * t / rate)) for t in range(rate)))
    data = BytesIO()
    with wave.open(data, "wb") as file:
        file.setparams((1, 2, rate, 0, "NONE", "not compressed"))
        file.writeframes(period * SECONDS)
    return data.getvalue()


class Wire:
    def __init__(self, output, port=0, *, queue_artwork=False):
        self.queue_artwork = queue_artwork
        self.next_cover = Event()
        self.release_cover = Event()
        self.port = port
        check(len(ORDER) == COUNT, "wrong offline parity fixture occurrence count")
        self.log = output / "wire.jsonl"
        self.lock = RLock()
        self.start = monotonic()
        self.phase = "online"
        self.events = []
        self.violations = []
        self.release_probe = Event()
        self.allow_replay = Event()
        self.release_catalog = Event()
        self.release_catalog.set()
        self.accept_probe = False
        self.seen_probe = False
        self.waveforms = {}
        for track in TRACKS:
            audio = wav(FREQUENCIES[track["name"]])
            self.waveforms[track["id"]] = (sha256(audio).hexdigest(), audio)

    def record(self, event, **fields):
        with self.lock:
            item = dict(seconds=round(monotonic()-self.start, 6), phase=self.phase, event=event, **fields)
            self.events.append(item)
            with self.log.open("a") as log:
                print(json.dumps(item, sort_keys=True), file=log)
            return item

    def change(self, phase):
        with self.lock:
            self.phase = phase
            self.record("phase")

    def bad(self, reason):
        with self.lock:
            self.violations.append(reason)
            self.record("violation", reason=reason)

    def matches(self, event, **fields):
        with self.lock:
            return [item for item in self.events if item["event"] == event and
                    all(item.get(key) == value for key, value in fields.items())]

    def check_downloads(self, tracks):
        # Shared recordings must not redownload descriptors or audio. Only the
        # audio-only Bridge uses the compatibility /media path during a save.
        prefix = "/api/me/offline/v1/tracks/"
        expected = Counter(f"{prefix}{track['id']}/{resource}" for track in tracks
                           for resource in ("bundle", "audio", "media")
                           if resource != "media" or track["id"] not in BUNDLE_COLORS)
        seen = Counter(e["path"] for e in self.matches("http")
                       if e["path"].startswith(prefix) or e["path"].endswith("/audio"))
        check(seen == expected, f"download requests: missing {expected - seen}, extra {seen - expected}")

    def check_artwork(self):
        seen = Counter(e["path"] for e in self.matches("http") if e["path"].endswith("/artwork"))
        local = {art_path(ALBUM), *(art_path(TRACKS[ORDER[n - 1]]) for n in (ONLINE_SONG, OFFLINE_SONG))}
        check(not local.intersection(seen), f"bundled covers requested over HTTP: {local.intersection(seen)}")
        # The Queue-only journey deliberately fails one lookup and evicts
        # the other from disk. Keep the unmodified totals in the wire log.
        expected = {art_path(track): 2 for track in TRACKS[:2]} if self.queue_artwork else {}
        duplicates = {path: count for path, count in seen.items() if count > 1}
        check(duplicates == expected, f"unexpected repeated artwork requests: {duplicates}")
        self.record("artwork-counts", requests=seen)

    def begin_probe(self):
        with self.lock:
            self.release_probe.clear()
            self.accept_probe = False
            self.seen_probe = False
            self.change("reconnecting")

    def finish_probe(self, success):
        with self.lock:
            self.accept_probe = success
            if not success:
                self.change("offline")
            self.release_probe.set()

    def manifest(self, handler, pid, args):
        summary, rows, _ = PLAYLISTS[pid]
        offset = 0
        if "cursor" in args:
            cursor = args["cursor"]
            match = re.fullmatch(r"of1_([0-9]+)", cursor[0]) if len(cursor) == 1 else None
            offset = int(match[1]) if match else -1
        if (args.get("limit") != ["20"] or set(args) - {"limit", "cursor"}
                or offset not in range(0, len(rows), 20)):
            self.bad("invalid offline playlist manifest offset")
            return handler.error(400)
        end = min(offset + 20, len(rows))
        return handler.reply(dict(version=1, playlist={key: summary[key] for key in ("id", "kind", "name", "revision")},
                                  fence="f1_" + "a" * 64, limit=20, total=len(rows), recordedAudioTotal=len(rows),
                                  nextCursor=f"of1_{end}" if end < len(rows) else None,
                                  items=[dict(occurrenceId=r["id"], position=r["position"], track=r["track"])
                                         for r in rows[offset:end]]))

    @contextmanager
    def serve(self):
        wire = self
        session = {}

        class Account(base.AccountWire):
            def frame(self, opcode, payload):
                if opcode == 1:
                    msg = json.loads(payload)
                    wire.record("server-frame", kind=msg.get("type"))
                super().frame(opcode, payload)

            def message(self):
                # Retain base framing limits, but distinguish incoming JSON from
                # socket teardown rather than treating a close frame as app traffic.
                while True:
                    opcode, size = self.read(2)
                    check(opcode in (129, 136, 137, 138) and size & 128, "invalid fixture WebSocket frame")
                    size &= 127
                    if size == 126 and opcode == 129:
                        size = struct.unpack("!H", self.read(2))[0]
                    check(size < (8192 if opcode == 129 else 126), "fixture WebSocket request exceeded bound")
                    mask = self.read(4)
                    payload = bytes(value ^ mask[i % 4] for i, value in enumerate(self.read(size)))
                    if opcode == 129:
                        msg = json.loads(payload)
                        kind = msg.get("type")
                        personal = msg.get("command") if kind == "personal" else None
                        meta = {"command": personal.get("type"), "playlist": personal.get("playlistId"),
                                "offset": personal.get("offset", 0)} if personal else {}
                        item = wire.record("client-frame", kind=kind, **meta)
                        if item["phase"] != "online":
                            wire.bad(f"{kind} WebSocket frame while {item['phase']}")
                            raise EOFError
                        return msg
                    item = wire.record("socket-control", opcode=opcode & 15)
                    if opcode == 136:
                        self.frame(8, payload)
                        raise EOFError
                    if item["phase"] != "online":
                        wire.bad(f"non-close WebSocket control while {item['phase']}")
                        raise EOFError
                    if opcode == 137:
                        self.frame(10, payload)

            def select_cover(self, index):
                track = TRACKS[index]
                key = 10 + index
                row = dict(id=track["id"], name=track["name"], artists=track["artists"], albumId=ALBUM["id"],
                           albumName=ALBUM["name"], duration=SECONDS, key=key, order=1, intent="low")
                cursor = dict(key=key, occurrence=f"cover-{index}", positionMs=0, desiredPlaying=False)
                self.snapshot.update(revision=1 + index, serverTimeMs=int(time() * 1000))
                self.snapshot["player"].update(queue=[row], cursor=cursor)

            def replay(self, command):
                track = TRACKS[1]
                action = command["action"]
                check(wire.allow_replay.is_set() and not wire.matches("replay")
                      and action["type"] == "play" and action["selection"]["kind"] == "track"
                      and action["selection"]["track"]["id"] == track["id"]
                      and command["basis"] == dict(sessionId="parity-room", generation=1, revision=1),
                      "expected exactly one first online Play of the offline recording")
                wire.record("replay", track=track["id"])
                self.replay_id = command["id"]
                row = dict(id=track["id"], name=track["name"], artists=track["artists"], albumId=ALBUM["id"],
                           albumName=ALBUM["name"], duration=SECONDS, key=9, order=1, intent="low")
                cursor = dict(key=9, occurrence="replay-visit", positionMs=0, desiredPlaying=True)
                self.snapshot["revision"] = 2
                self.snapshot["player"].update(queue=[row], cursor=cursor)
                self.send(dict(type="state", generation=1, revision=2, command=command,
                               delta=dict(queue=dict(kind="replace", rows=[row]), cursor=cursor)))

            def serve(self):
                # AccountWire provides framing and personal parts, but its
                # historical v1 player snapshot is not a valid Desktop session.
                wire.record("socket-open")
                try:
                    hello = self.message()
                    check(hello.get("type") == "hello" and self.consume_ticket(hello["ticket"]),
                          "invalid parity hello")
                    device = {key: hello[key] for key in ("deviceId", "name", "canPlay")}
                    owner = dict(generation=1)
                    if device["canPlay"]:
                        owner["deviceId"] = device["deviceId"]
                    self.snapshot = dict(type="snapshot", sessionId="parity-room", connectionId=self.connection,
                                         revision=1, owner=owner, devices=[device], serverTimeMs=int(time() * 1000),
                                         player=dict(queue=[], repeat="off", shuffle=False,
                                                     cursor=dict(key=0, positionMs=0, desiredPlaying=False)))
                    if wire.queue_artwork:
                        self.select_cover(0)
                    self.initial()
                    self.replay_id = None
                    while True:
                        msg = self.message()
                        kind = msg["type"]
                        if wire.next_cover.is_set():
                            wire.next_cover.clear()
                            self.select_cover(1)
                            self.send(self.snapshot)
                        if kind == "ping":
                            self.send(dict(type="pong", clientTimeMs=msg["clientTimeMs"], serverTimeMs=int(time() * 1000)))
                        elif kind == "sync":
                            self.snapshot["serverTimeMs"] = int(time() * 1000)
                            self.initial()
                        elif kind == "personal" and msg["command"]["type"] == "syncPlaylist":
                            self.playlist(msg["command"])
                        elif kind == "command":
                            self.replay(msg)
                        elif kind == "report" and self.replay_id:
                            for outcome in msg.get("settlements", []):
                                check(outcome["id"] == self.replay_id and outcome["status"] == "applied",
                                      "unexpected replay settlement")
                                wire.record("replay-applied")
                                self.send(dict(type="result", id=self.replay_id, status="applied", revision=2))
                            observation = msg["observation"]
                            if (observation.get("occurrence") == "replay-visit" and observation["status"] == "playing"
                                    and observation["positionMs"] > 0):
                                wire.record("replay-playing", position=observation["positionMs"])
                        elif kind not in ("refresh", "report"):
                            wire.bad(f"unexpected online command: {kind}")
                            return
                finally:
                    wire.record("socket-close")

        class Server(http.server.ThreadingHTTPServer):
            def __init__(self, address, handler):
                class Handler(handler):
                    def setup(self):
                        super().setup()
                        self.connection.settimeout(30)

                    def parse_request(self):
                        if not super().parse_request():
                            return False
                        path = urlsplit(self.path).path  # no credential, query or ticket data in artifacts
                        method = self.command
                        with wire.lock:
                            item = wire.record("http", method=method, path=path)
                            if item["phase"] == "online":
                                return True
                            if (item["phase"] == "reconnecting" and method == "GET" and
                                    path == "/api/auth/session" and self.path == path and
                                    self.headers.get("Cache-Control") == "no-cache, no-store" and not wire.seen_probe):
                                wire.seen_probe = True
                                return True
                            wire.bad(f"unexpected {method} {path} while {item['phase']}")
                        self.error(403)
                        return False

                    def reply(self, value=None, status=200, headers=None):
                        if self.path == "/api/auth/login" and status == 200:
                            mode = "X-Spofify-Session-Mode"
                            if self.headers.get(mode) == "rolling-v1":
                                headers = dict(headers, **{mode: "rolling-v1"})
                                headers["Set-Cookie"] += "; Expires=" + formatdate(time() + 3600, usegmt=True)
                                value = dict(value, sessionMode="rolling-v1")
                            session.update(value)
                        return super().reply(value, status, headers)

                    def binary(self, mime, body, etag=None):
                        self.close_connection = True
                        self.send_response(200)
                        self.send_header("Content-Type", mime)
                        self.send_header("Content-Length", str(len(body)))
                        self.send_header("Connection", "close")
                        if etag:
                            self.send_header("ETag", f'"{etag}"')
                        try:
                            self.end_headers()
                            self.wfile.write(body)
                        except OSError:
                            pass

                    def do_GET(self):
                        route = urlsplit(self.path)
                        args = parse_qs(route.query, keep_blank_values=True)
                        path = route.path
                        if path.endswith("/artwork"):
                            if not (self.trusted() and self.owned()):
                                return
                            if path not in HTTP_COLORS or self.path != path:
                                wire.bad("unexpected catalog artwork request")
                                return self.error(404)
                            if wire.queue_artwork:
                                reads = len(wire.matches("http", path=path))
                                if path == art_path(TRACKS[0]) and reads == 1:
                                    wire.record("player-cover-missed")
                                    return self.error(404)
                                if path == art_path(TRACKS[1]) and reads == 2:
                                    wire.record("player-cover-held")
                                    if not wire.release_cover.wait(20):
                                        wire.bad("cover was not shown before the player read completed")
                                        return self.error(504)
                            return self.binary("image/png", artwork(HTTP_COLORS[path]))
                        if path == "/api/me/history/v1/recent":
                            if self.trusted() and self.owned():
                                return self.reply(dict(items=[]))
                            return
                        if path == "/api/auth/session" and self.headers.get("Cache-Control") == "no-cache, no-store":
                            if not (self.trusted() and self.owned()):
                                return
                            wire.record("probe-held")
                            opened = wire.release_probe.wait(3.8)
                            with wire.lock:
                                if opened and wire.accept_probe and wire.phase == "reconnecting":
                                    self.reply(session)
                                    wire.record("probe-response", status=200)
                                    wire.change("online")
                                else:
                                    self.reply(status=503)
                                    wire.record("probe-response", status=503)
                            return
                        if path == "/api/me/history/v1/top" and args.get("artistId") == [ARTIST["id"]]:
                            if not (self.trusted() and self.owned()):
                                return
                            check(args == dict(artistId=[ARTIST["id"]], period=["all"], kind=["tracks"], timeZone=["UTC"]),
                                  "unexpected artist play query")
                            rank = dict(id=TRACKS[0]["id"], name=TITLES[0], plays=2, item=TRACKS[0])
                            return self.reply(dict(artistId=ARTIST["id"], period="all", kind="tracks", timeZone="UTC",
                                                   asOf=base.DATE, totalPlays=2, items=[rank]))
                        match = re.fullmatch(r"/api/me/offline/v1/(playlists|tracks|albums|artists)/([a-z0-9-]+)/(manifest|bundle|media|audio)", path)
                        if match:
                            if not (self.trusted() and self.owned()):
                                return
                            kind, ident, resource = match.groups()
                            if kind == "playlists" and ident in PLAYLISTS and resource == "manifest":
                                return wire.manifest(self, ident, args)
                            target = {"albums": ALBUM, "artists": ARTIST}.get(kind)
                            if target and ident == target["id"] and resource == "manifest" and args == {"limit": ["20"]}:
                                if not wire.release_catalog.is_set():
                                    wire.record("catalog-held", kind=kind)
                                    if not wire.release_catalog.wait(8):
                                        wire.bad("navigation did not finish during catalog transfer")
                                        return self.error(503)
                                return self.reply(dict(version=1, fence="f1_" + "b" * 64, limit=20,
                                                       collection={k: target[k] for k in ("id", "kind", "name")},
                                                       total=len(TRACKS), recordedAudioTotal=len(TRACKS), nextCursor=None,
                                                       items=[dict(occurrenceId=f"row-{i}", position=i, track=track)
                                                              for i, track in enumerate(TRACKS)]))
                            if kind == "tracks" and ident in wire.waveforms:
                                digest, audio = wire.waveforms[ident]
                                version = "sha256:" + digest
                                media = dict(version=1, trackId=ident, sha256=digest, mediaVersion=version,
                                             format="wav", contentType="audio/wav", byteLength=len(audio))
                                if resource == "bundle" and not args:
                                    if ident not in BUNDLE_COLORS:
                                        return self.error(501)  # Exercise the supported media/audio fallback.
                                    png = artwork(BUNDLE_COLORS[ident])
                                    art = dict(contentType="image/png", base64=b64encode(png).decode("ascii"))
                                    return self.reply(dict(media=media, content=dict(artwork=art)))
                                if resource == "media" and not args:
                                    return self.reply(media)
                                if resource == "audio" and args == {"version": [version]}:
                                    return self.binary("audio/wav", audio, etag=version)
                            wire.bad("unexpected offline transfer request")
                            return self.error(404)
                        if path == "/api/library" and args.get("artistId") == [ARTIST["id"]]:
                            if not (self.trusted() and self.owned()):
                                return
                            check(args.get("kind") == ["albums"], "artist requested wrong catalog kind")
                            return self.reply(dict(items=[dict(ALBUM, relation="release")], total=1,
                                                   offset=0, limit=int(args["limit"][0]), revision=base.REVISION))
                        if path == "/api/library" and args.get("albumId") == [ALBUM["id"]]:
                            if not (self.trusted() and self.owned()):
                                return
                            check(args.get("kind") == ["tracks"], "album route requested the wrong catalog kind")
                            offset = int(args.get("offset", ["0"])[0])
                            limit = int(args.get("limit", ["40"])[0])
                            return self.reply(dict(items=TRACKS[offset:offset + limit], total=len(TRACKS),
                                                   offset=offset, limit=limit, revision=base.REVISION))
                        return super().do_GET()

                check(address == ("127.0.0.1", 0), "fixture listeners must be worker-local only")
                super().__init__((address[0], wire.port), Handler)

        items = (ARTIST, base.GUEST, ALBUM, *TRACKS)
        facade = SimpleNamespace(server=SimpleNamespace(BaseHTTPRequestHandler=http.server.BaseHTTPRequestHandler,
                                                         ThreadingHTTPServer=Server))
        with (patch.object(base, "http", facade), patch.object(base, "AccountWire", Account),
              patch.object(base, "PLAYLISTS", PLAYLISTS), patch.object(base, "ITEMS", items),
              base.wire_fixture() as ready):
            try:
                yield ready
                check(not ready["play_requests"](), "fixture received an ordinary online Play during a local playback scenario")
            finally:
                wire.release_probe.set()
                print("WIRE", json.dumps(Counter(item["event"] for item in self.events), sort_keys=True), flush=True)
        check(not self.violations, "; ".join(self.violations))
