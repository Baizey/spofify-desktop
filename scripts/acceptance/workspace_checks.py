"""Pointer and layout contracts for the listening workspace's native window."""
import json
import re
from time import monotonic, sleep

from fixture import Failure, check
from native import (ALT, COMPACT, CONTROL, DESKTOP, ESCAPE, F10, LEFT, OFFLINE_SWITCH, OLD_NAV, PLAYLIST,
                    RETURN, SAVED, SHIFT, TAB, TRACK, assert_disjoint, assert_dock_anchor, assert_empty_dock, bounds, contains,
                    dock_identity, element_id, element_type, named, player_bar, queue_layout_elements, queue_tabs, wait)
from wire_ui import (ALBUM_NAME, ARTIST_NAME, ENTRIES, GUEST_NAME, ID_ONLY_RELEASE,
                     LARGE_MANUAL, LARGE_PLAYLIST_COUNT, LARGE_RULE, NAME_ONLY,
                     NEGATIVE_PLAYLISTS, SINGLE_TRACK, SUMMARY, UNKNOWN_ALBUM_TRACK)


QUEUE_TITLE = "Queue"
QUEUE_CONTROLS = {"Shuffle": ("Off", "On"), "Repeat": ("Off", "Repeat track", "Repeat queue")}


def open_manual(window):
    window.open_playlist(PLAYLIST)
    manual_detail(window)


def play_manual(window):
    actions = element_id(window.elements(), "playlist-header")
    check(actions, "missing playlist actions for Play")
    window.click("Play", within=actions)


def manual_detail(window, timeout=10):
    window.title(PLAYLIST, timeout=timeout)
    wait("two distinct playlist occurrences", lambda: sum(
        window.matches(element, f"Play track: {TRACK}") and element.get("accessibleRole") == "Button"
        for element in catalog_rows(window)) >= 2, timeout=timeout)


def playlist_option(action, title):
    return re.escape(f"{action} · {title}")


def playlist_option_trigger(title):
    return re.escape(f"Show actions for {title}")


EDITORS = {"Rename": ("Rename playlist", "Playlist name"),
           "Edit rules": ("Edit playlist rules", None),
           "Delete": ("Delete “{}”?", None)}
DETAIL_ACTIONS = ("Play", "Add to queue", "Save offline", "Remove offline save",
                  "Remove from Saved", "Find in playlist", "Add songs", "Playlist actions", *EDITORS)


def row_offline_option(window, title, *, saved=False):
    action = "Remove offline save" if saved else "Save offline"
    label = playlist_option(action, title)
    item = window.find(label, roles=("Button",))
    check(item.get("accessibleCheckable") and item.get("accessibleChecked", False) == saved,
          f"wrong accessible offline state for {label}")
    window.absent(playlist_option("Save offline" if saved else "Remove offline save", title), roles=("Button",))
    return label


def detail_actions(window, expected, *, menu=(), optional=()):
    if menu:
        expected = (*expected, "Playlist actions")

    def read():
        elements = window.elements()
        header = element_id(elements, "playlist-header")
        if not header:
            return None
        children = window.subtree(header)
        toolbar = element_id(children, "tools")
        if not toolbar:
            return None
        buttons = [e for e in children if e.get("accessibleRole") == "Button"
                   and e.get("visible", True) and e.get("size", {}).get("width", 0) > 0]
        labels = [e.get("accessibleLabel") for e in buttons]
        return (elements, toolbar, buttons, labels) if all(label in labels for label in expected) else None

    elements, toolbar, buttons, labels = wait(f"direct detail actions {expected}", read)
    check(len(labels) == len(set(labels)) and set(labels) <= set(expected) | set(optional),
          f"unexpected or duplicate detail actions: {labels}")
    window.absent(r"Manage playlist|Hide playlist options", roles=("Button",))
    generic_tools = element_id(elements, "page-tools")
    if generic_tools:
        check(not any(e.get("accessibleRole") == "Button" for e in window.subtree(generic_tools)),
              "generic page tools duplicate the playlist detail actions")
    viewport = element_id(elements, "catalog-scroll")
    check(viewport, "missing playlist detail viewport")
    for label, button in zip(labels, buttons):
        check(contains(toolbar, button) and contains(viewport, button),
              f"detail action {label} is clipped: {bounds(button)}")
        if label in expected:
            check(button.get("accessibleEnabled", True), f"detail action {label} is disabled")
        if label in ("Save offline", "Remove offline save"):
            # A pending pin can be removed before its first download is committed.
            checked = button.get("accessibleChecked", False)
            check(button.get("accessibleCheckable") and (not checked or label == "Remove offline save")
                  and checked == (button.get("accessibleDescription") == "Saved on this device"),
                  f"wrong accessible offline state for direct action {label}")
    assert_disjoint(list(zip(labels, buttons)))
    if "Play" in expected:
        play = buttons[labels.index("Play")]
        check(all(bounds(play)[0] <= bounds(button)[0] for button in buttons),
              "detail Play is not the leading action")
    # Queue may still expose Edit order directly. The playlist must not.
    main = element_id(elements, "main")
    check(main and not any(window.matches(e, "Edit order") and e.get("accessibleRole") == "Button"
                           and e.get("visible", True) and contains(main, e) for e in elements),
          "playlist Edit order is exposed outside Playlist actions")
    # The playback dock can have its own Play button. The other unsuffixed
    # labels belong to the detail toolbar, not to track rows or other tools.
    for label in DETAIL_ACTIONS[1:]:
        count = sum(window.matches(e, re.escape(label)) and e.get("accessibleRole") == "Button"
                    and e.get("visible", True) for e in elements)
        check(count == labels.count(label), f"{label} is duplicated outside the detail actions")
    if menu:
        popup = window.playlist_actions()
        options = [e for e in window.subtree(popup) if e.get("accessibleRole") == "Button"]
        names = [e.get("accessibleLabel") for e in options]
        check(len(names) == len(menu) and set(names) == set(menu),
              f"expected playlist menu {menu}, got {names}")
        check(all(e.get("accessibleEnabled", True) and contains(popup, e) for e in options),
              "disabled or clipped playlist menu option")
        window.key(ESCAPE)
        window.absent("Playlist actions", roles=("List",))
    return dict(zip(labels, buttons))


def editor_actions(summary):
    caps = summary["capabilities"]
    return tuple(action for action, allowed in (("Rename", caps["editMetadata"]),
                 ("Edit rules", summary["kind"] == "derived" and caps["editDefinition"]),
                 ("Delete", caps["delete"])) if allowed)


def cancel_and_reopen_editor(window, title, action, activate):
    heading, field = EDITORS[action]
    dock = dock_identity(window)

    def opened():
        window.title(heading.format(title))
        check(dock_identity(window) == dock, f"opening {action} moved or replaced the dock")
        if action == "Edit rules":
            window.find("Add include filter", roles=("Button",))
        if field:
            item = window.find(field, roles=("TextInput",))
            if action == "Rename":
                check(item.get("accessibleValue") == title, "Rename opened for the wrong playlist")
        window.find("Cancel", roles=("Button",))

    activate()
    opened()  # Row editors open asynchronously after routing to detail.
    window.key(RETURN if action == "Delete" else ESCAPE)
    window.title(title)
    window.find("Playlist actions", roles=("Button",))
    window.absent("Cancel", roles=("Button",))
    # Return must reopen the menu from restored focus, without a trigger click.
    window.click(action, within=window.playlist_actions(keyboard=True))
    opened()
    window.key(ESCAPE)
    window.title(title)
    window.absent("Cancel", roles=("Button",))
    check(dock_identity(window) == dock, f"cancelling {action} moved or replaced the dock")


def manual_actions(window, *, capture=None):
    detail_actions(window, ("Play", "Add to queue", "Save offline", "Find in playlist", "Add songs"),
                   menu=("Rename", "Edit order", "Delete"))
    if capture:
        window.pixels(capture)
    print(f"PASS {window.dimensions()[0]:g}px manual playlist toolbar and management menu", flush=True)


def playlist_case_actions(window, summary, activate=None, *, capture=None):
    title = summary["name"]
    count = summary["trackCount"]
    ready = summary["kind"] == "manual" or summary.get("evaluationState") == "ready"
    playable = ready and summary["capabilities"]["play"] and summary["availableCount"] > 0
    window.playlist_menu(title)
    window.absent(playlist_option("Play", title), roles=("Button",))
    if ready and summary["capabilities"]["play"]:
        row_offline_option(window, title)
    else:
        window.absent(playlist_option("Save offline", title), roles=("Button",))
    row_actions = (*EDITORS, "Add to queue")
    # A derived collection requires a current detail before queueing.
    can_queue = playable and summary["kind"] == "manual"
    expected_row = set(editor_actions(summary)) | ({"Add to queue"} if can_queue else set())
    for action in row_actions:
        pattern = playlist_option(action, title)
        if action in expected_row:
            window.find(pattern, roles=("Button",))
        else:
            window.absent(pattern, roles=("Button",))
    window.key(ESCAPE)
    window.open_playlist(title)
    if not count:
        window.title("No items here yet")
    # The direct Save action is also a readiness fence for committed detail.
    direct = ["Play", "Add to queue"] if playable else []
    direct.append("Save offline")
    if count:
        direct.append("Find in playlist")
    menu = editor_actions(summary)
    if summary["kind"] == "manual" and summary["capabilities"]["editEntries"]:
        menu += ("Edit order",)
        if summary["capabilities"]["addTracks"]:
            direct.append("Add songs")
    actions = detail_actions(window, direct, menu=menu)
    if playable and summary["kind"] == "derived":
        window.playlist_menu(title)
        window.find(playlist_option("Add to queue", title), roles=("Button",))
        window.key(ESCAPE)
    if capture and window.output:
        window.pixels(capture, DESKTOP[0])
    if activate and playable:
        activate(lambda: window.click_element(actions["Play"]))
    window.back_control(enabled=False)


def synthetic_playlist_actions(window, play_requests):
    expected = play_requests()
    for summary, _, _ in (*NEGATIVE_PLAYLISTS, LARGE_MANUAL, LARGE_RULE):
        kind = "derived" if summary["kind"] == "derived" else "playlist"
        selection = dict(kind="collection", context=dict(kind=kind, id=summary["id"], name=summary["name"]))

        def activate(click):
            check(play_requests() == expected, "playlist browsing sent an unexpected Play")
            click()
            expected.append(selection)
            observed = wait("synthetic collection Play", lambda: play_requests()
                            if len(play_requests()) >= len(expected) else None)
            check(observed == expected, "playlist Play used the wrong context, ID, or number of requests")

        playlist_case_actions(window, summary, activate,
                              capture="playlist-actions-wire-large-rules" if summary == LARGE_RULE[0] else None)
    sleep(0.6)  # Drain accidental asynchronous Play from the final navigation.
    check(play_requests() == expected, "playlist navigation sent an unexpected Play")
    print("PASS sidebar permissions and detail Play context for 1,161-song manual/rule playlists; "
          "no Play for empty, no-audio, forbidden or stale cases", flush=True)


def seed_playlist_actions(api, track_id):
    """Seed only the runner-owned Go account through the supported write lane."""
    from playback import Peer

    with Peer(api, name="Disposable playlist action seeder") as writer:
        def create(name, source=None):
            fields = dict(name=f"Acceptance {name}")
            if source is not None:
                fields["definition"] = dict(version=1, sources=[dict(kind="playlist", playlistId=source["id"],
                                                                     slotId="s_" + "1".zfill(32))],
                                            duplicates="keep", sort="sourceOrder")
            writer.personal("createPlaylist", **fields)
            return writer.personal_change(lambda ch: ch.get("playlist", {}).get("name") == fields["name"])["playlist"]

        def ready_rule(rule):
            if rule.get("evaluationState") != "ready":
                rule = writer.personal_change(lambda ch: ch.get("playlist", {}).get("id") == rule["id"]
                                              and ch["playlist"].get("evaluationState") == "ready",
                                              timeout=30)["playlist"]
            return rule

        empty = create("Empty Manual")
        big = create("Large Manual")
        pid = big["id"]
        # One acknowledged change at a time avoids overrunning the Go account
        # job queue. Duplicates are real canonical occurrences, not fake counts.
        deadline = monotonic() + 120
        for count in range(1, LARGE_PLAYLIST_COUNT + 1):
            writer.personal("addEntry", playlistId=pid, trackId=track_id)
            change = writer.personal_change(lambda ch: ch.get("playlist", {}).get("id") == pid,
                                            timeout=max(0, min(8, deadline - monotonic())))
            big = change["playlist"]
            check(big["trackCount"] == count, "Go did not commit the next manual occurrence")
        cases = (empty, ready_rule(create("Empty Rules", empty)), big, ready_rule(create("Large Rules", big)))
        for summary, count in zip(cases, (0, 0, LARGE_PLAYLIST_COUNT, LARGE_PLAYLIST_COUNT)):
            detail = writer.playlist(summary["id"], timeout=30)
            check(detail["summary"] == summary and summary["trackCount"] == summary["availableCount"] == count
                  and len(detail["rows"]) == count, "canonical Go playlist action fixture did not match its case")
    return cases


def real_playlist_actions(window, api, ready):
    from playback import Peer

    window.open_section("History")
    cases = seed_playlist_actions(api, ready["duplicateTrackId"])
    for summary in cases:
        kind = "derived" if summary["kind"] == "derived" else "playlist"
        identity = "occurrenceId" if kind == "derived" else "entryId"

        def activate(click):
            with Peer(api, name="Acceptance playlist Play observer") as observer:
                click()
                frame = observer.wait_frame(lambda f: f.get("player", {}).get("queue", {}).get("kind") == "replace",
                                            timeout=20)
                delta = frame["player"]
                rows = delta["queue"]["rows"]
                check(delta["cursor"].get("desired") and len(rows) == LARGE_PLAYLIST_COUNT
                      and len({row.get(identity) for row in rows}) == LARGE_PLAYLIST_COUNT
                      and all(row.get(identity) and row.get("playbackContext", {}).get("id") == summary["id"]
                              and row["playbackContext"].get("kind") == kind for row in rows),
                      "Go Play did not use the complete canonical collection and its correct context")

        playlist_case_actions(window, summary, activate)
    print("PASS real Go 0/1,161 manual and rule playlists; detail Play queues all occurrences with canonical context",
          flush=True)


def cancel_remove_confirmation(window, title, action="Remove offline save"):
    window.click(action)
    heading = f"Remove offline save for “{title}”?" if action == "Remove offline save" else f"Remove from Saved: “{title}”?"
    window.title(heading)
    window.find(action, roles=("Button",), within=element_type(window.elements(), "Editor"))
    window.find("Cancel", roles=("Button",))
    window.key(RETURN)  # The default must cancel, never remove the pin.
    window.title(title)
    window.find(action, roles=("Button",))
    window.absent("Cancel", roles=("Button",))


def real_playlist_offline_actions(window, ready, *, offline_mode):
    # Use the smaller stock rule playlist for a bounded sync. Check durable
    # intent in both menus, not completion of the background media transfer.
    target = next(t for t in ready["targets"] if t.get("playlistKind") == "derived")
    name = target["name"]
    label = re.escape(name)
    window.playlist_menu(name)
    window.click(row_offline_option(window, name))
    window.title(name)
    window.back_control(enabled=False)
    pinned = ("Play", "Add to queue", "Remove offline save", "Find in playlist")
    menu = ("Rename", "Edit rules", "Delete")
    detail_actions(window, pinned, menu=menu)  # The committed pin, not the initial click, fences navigation.

    def work_offline():
        window.click("Settings")
        window.reveal_connection()
        window.click("Work offline")
        window.find("Go online", roles=("Button",))
        window.section("Settings")

    def saved_detail_actions(remove_action, *, offline):
        buttons = detail_actions(window, (remove_action,), optional=("Play", "Add to queue", "Find in playlist"))
        playback = {label for label in ("Play", "Add to queue") if label in buttons}
        check(not playback or playback == {"Play", "Add to queue"},
              f"Saved detail exposes only one local playback action: {playback}")
        check(all(buttons[label].get("accessibleEnabled", True) for label in playback),
              "Saved detail has a disabled local playback action")
        if not offline or not playback:
            return  # Pending pins need not have usable local audio; online rows need no local menu.
        # A real downloadable occurrence has the local queue option. Exercise
        # its menu without queuing or mutating the fixture during removal checks.
        rows = window.elements()
        viewport = element_id(rows, "catalog-scroll")
        face = next((row for row in rows if row.get("accessibleRole") == "Button"
                     and (row.get("accessibleLabel") or "").startswith("Play track: ")
                     and viewport and contains(viewport, row)), None)
        check(face, "expected a visible playable Saved occurrence")
        track = face["accessibleLabel"].removeprefix("Play track: ")
        window.click(playlist_option_trigger(track))
        window.find(playlist_option("Add to queue", track), roles=("Button",))
        window.absent(rf"(?:Add to playlist|Save offline|Remove|Delete) · {re.escape(track)}", roles=("Button",))
        window.key(ESCAPE)
        window.absent(playlist_option("Add to queue", track), roles=("Button",))

    def row_toggle(saved):
        face = window.rail_playlist(name)
        status = re.sub(r"^\d+ songs?(?:, |$)", "", face.get("accessibleDescription", ""))
        check(bool(status) == saved, "incorrect sidebar download description")
        check(bool(element_type(window.subtree(face), "PlaylistListIndicator")) == saved,
              "sidebar download indicator and saved state disagree")
        window.playlist_menu(name)
        row_offline_option(window, name, saved=saved)
        if saved and window.output:
            window.pixels("playlist-actions-real-row-saved")
        window.key(ESCAPE)

    def detail_toggle(saved):
        window.open_playlist(name)
        detail_actions(window, ("Play", "Add to queue", "Remove offline save" if saved else "Save offline",
                                "Find in playlist"), menu=menu)
        if not saved and window.output:
            window.pixels("playlist-actions-real-detail-unsaved")

    window.open_saved()
    window.click(f"Open {label}")
    window.title(name)
    window.back_control(enabled=True)
    detail_actions(window, pinned, menu=menu)  # Online pins redirect to their live playlist.
    print("PASS sidebar Save created durable intent visible in Saved offline and its online detail", flush=True)
    row_toggle(saved=True)
    detail_toggle(saved=True)
    cancel_remove_confirmation(window, name)
    detail_actions(window, pinned, menu=menu)
    print("PASS online row reflects durable pin; direct detail removal asks for confirmation with Cancel first", flush=True)

    work_offline()
    window.open_saved()
    window.resize(offline_mode)
    check(window.dimensions()[0] == offline_mode[0], f"expected {offline_mode[0]} logical px for Saved detail")
    # The sidebar exposes a different menu for this same playlist.
    window.click(f"Show actions for {label}", within=element_id(window.elements(), "catalog-list"))
    row_offline_option(window, name, saved=True)
    window.key(ESCAPE)
    window.click(f"Open {label}")
    window.title(name)
    saved_detail_actions("Remove offline save", offline=True)
    print("PASS explicit Work offline keeps the checked Saved row action and direct detail removal", flush=True)
    if window.output:
        window.pixels("playlist-actions-real-offline-detail-saved")
    cancel_remove_confirmation(window, name)
    window.key(RETURN)  # Reopen from the restored direct removal action.
    window.title(f"Remove offline save for “{name}”?")
    window.click("Remove offline save", within=element_type(window.elements(), "Editor"))
    window.saved_tab()  # A successful removal returns to the listing itself.
    window.back_control(enabled=True)

    def only_independent_save_remains():
        buttons = [e for e in window.elements() if e.get("accessibleRole") == "Button"]
        return (any(window.matches(e, f"Play track: {TRACK}") for e in buttons)
                and not any(window.matches(e, f"Open {label}") for e in buttons))

    wait("offline listing drops playlist but keeps the independently saved track", only_independent_save_remains)
    print("PASS offline detail unpin removed the playlist and retained the independent track", flush=True)
    window.click("Settings")
    window.reveal_connection()
    window.click("Go online")
    window.find("Work offline", roles=("Button",))
    window.section("Settings")
    window.find("Create playlist", roles=("Button",))  # Account actions are live again.
    row_toggle(saved=False)
    detail_toggle(saved=False)
    print("PASS real Go fixture: online row/detail reflect durable Save; offline detail removes only the playlist; "
          "both online toggles return to Save offline", flush=True)

    # The Go fixture has no legacy saved playlist. Save its stock album through
    # the UI to reach the same legacy Saved Collection detail/remove path.
    album = next(t["name"] for t in ready["targets"] if t["kind"] == "album")
    album_label = re.escape(album)
    open_manual(window)
    window.click_element(track_link(window, title_link(TRACK)))
    window.title(album)
    window.click("Save offline")
    window.find(r"Saved (?:all \d+ tracks on this device\.|\d+ of \d+ tracks\. Some audio is unavailable\.)",
                roles=("Text",), timeout=60)
    window.open_saved()
    window.click(f"Open {album_label}")
    window.title(album)
    saved_detail_actions("Remove from Saved", offline=False)
    work_offline()
    window.open_saved()
    window.click(f"Open {album_label}")
    window.title(album)
    saved_detail_actions("Remove from Saved", offline=True)
    cancel_remove_confirmation(window, album, "Remove from Saved")
    window.key(RETURN)
    window.title(f"Remove from Saved: “{album}”?")
    window.click("Remove from Saved", within=element_type(window.elements(), "Editor"))
    window.saved_tab()
    window.back_control(enabled=True)
    window.find(f"Play track: {TRACK}", roles=("Button",))
    window.absent(f"Open {album_label}", roles=("Button",))
    print("PASS legacy Saved detail confirms removal and retains the independently saved track", flush=True)


def playlist_row_menu(window):
    add = f"Add to playlist · {TRACK}"
    window.absent(add, roles=("Button",))
    window.click(f"Show actions for {TRACK}")
    window.find(f"Remove · {TRACK}", timeout=3, roles=("Button",))
    window.click(add)
    window.title("Add to playlist")
    window.find(f"Add to {PLAYLIST}", roles=("Button",))
    window.click("Back")
    window.title(PLAYLIST)
    window.absent(add, roles=("Button",))
    print("PASS track overflow activates the playlist picker and is dismissed on Back", flush=True)


def rules_editor(window, capture=None):
    dock = dock_identity(window)
    window.click("Create playlist")
    window.click("New rules playlist")
    window.title("New rules playlist")
    check(dock_identity(window) == dock, "opening the new rules editor moved or replaced the dock")
    window.find("Add source", roles=("Button",))
    window.find("Add include filter", roles=("Button",))
    window.find("Add exclude filter", roles=("Button",))
    window.absent(OFFLINE_SWITCH, roles=("Button", "Checkbox"))
    window.fill("Playlist name", "Cancelled synthetic draft")
    window.click("Add include filter")
    window.fill("Genre", "Downtempo")
    window.click("Add")
    window.find("Edit Genre · Downtempo", roles=("Button",))
    window.click("Undo filter change")
    window.absent("Edit Genre · Downtempo", roles=("Button",))
    window.click("Add source")
    window.find("Search playlists", roles=("TextInput",))
    window.key(ESCAPE)
    window.find("Add source", roles=("Button",))
    if capture:
        window.pixels(capture)
    window.click("Cancel")
    manual_detail(window)
    window.find("Create playlist", roles=("Button",))
    window.absent("Add include filter")
    window.absent("Cancelled synthetic draft")
    window.absent(OFFLINE_SWITCH, roles=("Button", "Checkbox"))
    check(dock_identity(window) == dock, "cancelling the new rules editor moved or replaced the dock")
    print("PASS rules editor has no connection switch and Cancel restores the active playlist", flush=True)


def committed_playlist_edits(window, api):
    """Drive the native editor; a separate real account socket witnesses each commit."""
    from playback import Peer

    original = "Native acceptance disposable playlist"
    renamed = "Native acceptance renamed playlist"
    phase = "create"
    begin = created = updated = None
    with Peer(api, name="Acceptance mutation observer") as observer:
        try:
            begin = {p["id"] for p in observer.personal_snapshot["playlists"]}
            window.click("Create playlist")
            window.click("New playlist")
            window.title("New playlist")
            window.fill("Playlist name", original)
            window.click("Create playlist", within=element_type(window.elements(), "Editor"))
            created = observer.personal_change(lambda ch: ch.get("playlist", {}).get("name") == original)["playlist"]
            pid = created["id"]
            check(pid not in begin and created["kind"] == "manual" and created["trackCount"] == 0,
                  "native create did not commit a new empty manual playlist")
            window.title(original)
            window.absent("Cancel|Working…", roles=("Button",))

            phase = "rename"
            window.click("Rename", within=window.playlist_actions())
            window.title("Rename playlist")
            editor = wait("rename editor loaded current committed name", lambda: next((e for e in window.elements()
                          if window.matches(e, "Playlist name") and e.get("accessibleRole") == "TextInput"
                          and e.get("accessibleValue") == original), None))
            window.click_element(editor)
            window.shortcut(CONTROL, "a")
            window.key(renamed)
            window.click("Save changes")
            updated = observer.personal_change(lambda ch: ch.get("playlist", {}).get("id") == pid
                                               and ch["playlist"].get("name") == renamed)["playlist"]
            check(updated["revision"] > created["revision"], "native rename did not advance the revision")
            window.title(renamed)
            window.absent("Cancel|Working…", roles=("Button",))
            with Peer(api, name="Acceptance playlist readback") as reader:
                detail = reader.playlist(pid)
                check(detail["summary"] == updated and detail["rows"] == [],
                      "fresh real socket did not read back the renamed playlist")

            phase = "delete"
            window.click("Delete", within=window.playlist_actions())
            window.title(f"Delete “{renamed}”?")
            window.click("Delete playlist")
            observer.personal_change(lambda ch: ch.get("deleted") == pid)
            window.rail_playlist(PLAYLIST)
            window.absent(f"{renamed}|Cancel|Working…", roles=("Button",))
            with Peer(api, name="Acceptance deletion readback") as reader:
                check({p["id"] for p in reader.personal_snapshot["playlists"]} == begin,
                      "fresh real socket did not confirm deletion and unchanged peer playlists")
        except (Failure, TimeoutError) as error:
            if window.output:
                # Only synthetic name/identity/revision/count fields. No cookies,
                # admission tickets, player output handles or WebSocket frames.
                def summary(item):
                    return {k: item.get(k) for k in ("id", "name", "kind", "revision", "trackCount")} if item else None

                state = observer.personal_snapshot or {}
                evidence = {"phase": phase, "created": summary(created), "renamed": summary(updated),
                            "playlists": [summary(item) for item in state.get("playlists", [])]}
                with (window.output / "real-playlist-write-failure.json").open("x") as file:
                    json.dump(evidence, file, indent=2)
            raise Failure(f"native playlist {phase}: {error}") from error
    print("PASS native create, rename and delete closed editors; independent deltas and fresh readback confirm commits", flush=True)


def check_navigation(window):
    window.absent(OLD_NAV, roles=("Button",))
    window.absent(SAVED, roles=("Button",))
    window.rail_playlist(PLAYLIST)  # Initially expanded; no overview navigation.
    window.absent(OFFLINE_SWITCH, roles=("Button", "Checkbox"))


def search_results(window):
    window.search_filter()
    window.find("Search", roles=("List",))
    window.title("Top result")
    window.find(f"Open {ARTIST_NAME}", roles=("Button",))
    track_row(window)
    window.absent(f"Open {TRACK}", roles=("Button",))
    field = window.find("Search tracks, albums or artists", roles=("TextInput",))
    check(field.get("accessibleValue") == "Synthetic", "Back did not restore the typed search query")


def artist(window, name):
    window.title(name)
    window.title("Discography")
    window.find(f"Open {ALBUM_NAME}", roles=("Button",))
    if name == ARTIST_NAME:
        window.find(f"Open {ID_ONLY_RELEASE['name']}", roles=("Button",))
    window.absent("This item could not be opened.", roles=("Text",))


def qualified_credits(window):
    header = element_type(window.elements(), "SpotlightHeader")
    check(header, "missing album header")
    line = element_type(window.subtree(header), "CreditLine")
    check(line and contains(header, line), "missing or clipped album header credits")
    window.reveal_credit(line, f"Open artist: {GUEST_NAME}")
    window.reveal_credit(line, NAME_ONLY, "Text")
    window.absent(rf"(Open artist: )?{NAME_ONLY}", roles=("Button",))
    return window.reveal_credit(line, f"Open artist: {ARTIST_NAME}", reverse=True)


def containing_item(elements, name, target):
    x, y, right, bottom = bounds(target)
    return next((e for e in elements if element_type([e], name)
                 and bounds(e)[0] <= x < right <= bounds(e)[2]
                 and bounds(e)[1] <= y < bottom <= bounds(e)[3]), None)


def catalog_rows(window):
    elements = window.elements()
    listing = element_id(elements, "catalog-results")
    if not listing or not listing.get("visible", True):
        listing = element_id(elements, "catalog-list")
    check(listing, "missing catalog row list")
    # Scope to this subtree even when the same track is playable in the queue.
    # The large Go fixture may fill MCP's cap; callers check the fixture's
    # first occurrences rather than treating the returned rows as exhaustive.
    return window.mcp.value("get_element_tree", {
        "elementHandle": listing["handle"], "maxElements": 1000})["elements"]


def track_row(window, title=TRACK, occurrence=0):
    def body():
        catalog = catalog_rows(window)
        matches = sorted((e for e in catalog if e.get("accessibleRole") == "Button"
                          and window.matches(e, f"Play track: {re.escape(title)}")), key=lambda e: bounds(e)[1])
        return (catalog, matches[occurrence]) if occurrence < len(matches) else None

    catalog, target = wait(f"catalog track {title}, occurrence {occurrence + 1}", body)
    row = containing_item(catalog, "MediaLine", target)
    check(row, "missing rendered MediaLine for track hit testing")
    return row, window.subtree(row)


def track_face(window, region="cover", *, title=TRACK, occurrence=0, double=False):
    row, elements = track_row(window, title, occurrence)
    # Numbered playlist and Search rows put Play on the number, not the cover.
    words = element_id(elements, "words")
    check(words, "missing track title layout")
    if region == "title":
        target = element_type(window.subtree(words), "TrackTitle")
    elif element_type(elements, "TrackCover"):
        # Saved still overlays Play on the artwork; use its bottom padding.
        region, target = "bottom padding", element_type(elements, "Divider")
    else:
        target = element_type(elements, "Cover")
    controls = [e for e in elements if e.get("accessibleRole") == "Button"
                and not window.matches(e, r"Play track: .+")]
    check(target, f"missing track {region} pointer target")
    viewport = element_id(window.elements(), "catalog-scroll")
    x, y, right, bottom = bounds(target)
    check(viewport and inside(((x + right) / 2, (y + bottom) / 2), viewport), "track hit target is outside the catalog viewport")
    point = window.pointer_position_for_click(f"track {region}", element=target, double=double)
    check(inside(point, target) and inside(point, row) and not any(inside(point, e) for e in controls),
          f"track {region} press {point} landed on a control or outside its row")


def title_link(title):
    return re.escape(f"Open album for {title}")


def track_link(window, label, *, title=TRACK, occurrence=0):
    row, elements = track_row(window, title, occurrence)
    target = named(window, elements, label)
    check(target and contains(row, target), f"track row has no usable {label}")
    return target


def search_track_targets(window, width, capture, *, check_padding):
    # typed_catalog also opens the real artist and album results, so a
    # track-only rendering cannot satisfy these assertions.
    row, children = track_row(window)
    check(named(window, children, "0:01", "Text"), "Search track duration disappeared")
    check(not named(window, children, "Track", "Text"), "numbered Search row repeats its type")
    album = named(window, children, re.escape(f"Open album: {ALBUM_NAME}"))
    check(bool(album) == (bounds(row)[2] - bounds(row)[0] > 655), "wrong Search album column for row width")
    track_face(window)
    search_results(window)
    for credit in ((ARTIST_NAME,) if check_padding else (ARTIST_NAME, GUEST_NAME)):
        window.click_element(track_link(window, re.escape(f"Open artist: {credit}")))
        artist(window, credit)
        window.click("Back")
        search_results(window)

    title = title_link(TRACK)
    window.click_element(track_link(window, title))
    window.title(ALBUM_NAME)
    window.title("Tracks")
    _, album_row = track_row(window)
    check(not named(window, album_row, title) and named(window, album_row, "0:01", "Text"),
          "album track links to its own album or lacks its duration")
    artist_link = qualified_credits(window)
    if capture:
        window.pixels(f"album-{width}", width)
    window.click_element(artist_link)
    artist(window, ARTIST_NAME)
    window.click("Back")
    window.title(ALBUM_NAME)
    window.click("Back")
    search_results(window)
    track_face(window)
    window.key(TAB)  # title link follows the row face, independently of Play
    for _ in range(2):
        window.key(RETURN)
        window.title(ALBUM_NAME)
        window.click("Back")
        search_results(window)

    if not check_padding:
        second = SINGLE_TRACK["name"]
        window.click_element(track_link(window, title_link(second), title=second))
        window.title(ID_ONLY_RELEASE["name"])
        window.click("Back")
        search_results(window)
        name = UNKNOWN_ALBUM_TRACK["name"]
        _, children = track_row(window, name)
        check(not named(window, children, title_link(name)), "display album name created a link without an ID")
        track_face(window, "title", title=name)
        search_results(window)
    print("PASS mixed Search metadata, artist credits and ID-based title links; repeated Back restores the title",
          flush=True)


def track_play_and_highlight(window, play_requests):
    # The synthetic peer observes commands and publishes a paused cursor from
    # those selections; it does not resolve media or execute playback.
    open_manual(window)
    check(not play_requests(), "browsing, credits, or overflow sent an unexpected Play")
    _, children = track_row(window, occurrence=1)
    check(named(window, children, "0:01", "Text"), "playlist track duration disappeared")
    window.click_element(track_link(window, title_link(TRACK), occurrence=1))
    for attempt in range(2):
        window.title(ALBUM_NAME)
        window.click("Back")
        manual_detail(window)
        if not attempt:
            window.key(RETURN)
    track_face(window, occurrence=1)
    sleep(0.6)  # Drain any accidental async Play and end the single-click sequence.
    window.title(PLAYLIST)
    check(not play_requests(), "single track click sent Play")

    entry = ENTRIES[1]
    selected = dict(kind="track", track=dict(id=entry["track"]["id"], entryId=entry["id"]),
                    context=dict(kind="playlist", id=SUMMARY["id"], name=PLAYLIST))
    expected = []

    def expect(selection):
        expected.append(selection)
        check(wait("native Play request", lambda: play_requests() if len(play_requests()) >= len(expected) else None)
              == expected, "native activation sent duplicate or wrong occurrence Play")

    track_face(window, occurrence=1, double=True)
    expect(selected)
    window.title(PLAYLIST)
    _, elements = track_row(window, occurrence=1)
    explicit = next((e for e in elements if window.matches(e, f"Play {TRACK}")), None)
    check(explicit, "missing explicit track Play button")
    window.click_element(explicit)
    expect(selected)
    sleep(0.6)
    _, elements = track_row(window, occurrence=1)
    explicit = next((e for e in elements if window.matches(e, f"Play {TRACK}")), None)
    check(explicit, "missing explicit track Play button after selection")
    window.pointer_position_for_click("explicit track Play", element=explicit, double=True)
    expect(selected)
    track_face(window, occurrence=1)
    window.key(RETURN)  # Only the focused row face can send this exact entry.
    expect(selected)
    window.title(PLAYLIST)

    # Keep both search rows visible above the dock when clicking the second.
    if window.window_properties()["size"]["width"] != DESKTOP[0]:
        window.resize(DESKTOP)
    window.fill("Search tracks, albums or artists", "Synthetic")
    search_results(window)
    first = f"Play track: {TRACK}"
    other = f"Play track: {re.escape(SINGLE_TRACK['name'])}"

    def state(pattern, description):
        expected = "0:01" + (f", {description}" if description else "")
        return next((e for e in catalog_rows(window) if window.matches(e, pattern)
                     and e.get("accessibleDescription") == expected), None)

    a = wait("first current recording in the new catalog", lambda: state(first, "Current track"))
    b = wait("other track without a marker", lambda: state(other, ""))
    _, elements = track_row(window, title=SINGLE_TRACK["name"])
    explicit = next((e for e in elements if window.matches(e, f"Play {re.escape(SINGLE_TRACK['name'])}")), None)
    check(explicit, "missing other recording's Play button")
    window.click_element(explicit)
    expect(dict(kind="track", track=dict(id=SINGLE_TRACK["id"])))
    a_after = wait("old current track clears", lambda: state(first, ""))
    b_after = wait("current marker moves to the new recording", lambda: state(other, "Current track"))
    check(bounds(a) == bounds(a_after) and bounds(b) == bounds(b_after), "highlight moved track hit targets")
    search_results(window)
    sleep(0.6)
    check(play_requests() == expected, "a gesture or metadata link sent more than one Play")
    print("PASS single click focuses; face double-click, explicit Play (including double-click) and Return select the same occurrence once; highlight follows recording ID",
          flush=True)


def dock_title_routes(window, play_requests):
    before = play_requests()
    window.resize(COMPACT)
    search_results(window)
    dock = player_bar(window)
    track = SINGLE_TRACK["name"]
    title = window.find(title_link(track), roles=("Button",), within=dock)
    now = window.find("Open Now Playing", roles=("Button",), within=dock)
    lyrics = window.find("Lyrics", roles=("Button",), within=dock)
    assert_disjoint((("title", title), ("Now Playing", now), ("Lyrics", lyrics)))
    check(not any(element_type(window.subtree(dock), kind) for kind in ("Cover", "AlbumLink")),
          "no-artwork compact dock did not use its separate Now Playing fallback")
    window.pixels("compact-no-artwork-dock", COMPACT[0])
    window.click_element(title)
    for attempt in range(2):
        window.title(ID_ONLY_RELEASE["name"])
        window.click("Back")
        search_results(window)
        if not attempt:
            window.key(RETURN)
    window.click("Open Now Playing", within=dock)
    window.title("Now playing")
    window.click("Back")
    search_results(window)
    window.click("Lyrics", within=dock)
    window.title("Lyrics")
    window.key(ESCAPE)
    search_results(window)
    check(play_requests() == before, "dock metadata, Now Playing or Lyrics sent Play")
    window.resize(DESKTOP)
    print("PASS compact artless Now Playing, Lyrics and ID-based dock title are separate; Back returns title focus",
          flush=True)


def typed_catalog(window, width, *, capture=False, via_shortcut=False, check_compact_targets=False):
    # This always originates in /search. The fixture rejects local browse text
    # queries, so a legacy catalog lookup cannot accidentally satisfy the test.
    if via_shortcut:
        window.shortcut(CONTROL, "f")
        window.key("Synthetic")
    else:
        window.fill("Search tracks, albums or artists", "Synthetic")
    search_results(window)
    search_tools = toolbar_layout(window, can_go_back=True, with_picker=True)
    if capture:
        window.pixels(f"search-{width}", width)

    window.click(f"Open {ARTIST_NAME}")
    artist(window, ARTIST_NAME)
    if capture:
        window.pixels(f"artist-{width}", width)
    window.click(f"Open {ID_ONLY_RELEASE['name']}")
    window.title(ID_ONLY_RELEASE["name"])
    window.click("Back")
    artist(window, ARTIST_NAME)
    window.click("Back")
    search_results(window)

    if check_compact_targets:
        # The mixed album grid sits below the fold on the short display.
        window.click("Albums")
        window.search_filter("Albums")
    window.click(f"Open {ALBUM_NAME}")
    window.title(ALBUM_NAME)
    window.find(f"Play track: {TRACK}", roles=("Button",))
    window.click("Back")
    if check_compact_targets:
        window.search_filter("Albums")
        window.click("All")
    search_results(window)

    restored_tools = toolbar_layout(window, can_go_back=True, with_picker=True)
    check(same_tool_bounds(search_tools, restored_tools), "Back changed the Search toolbar or destination picker bounds")
    search_track_targets(window, width, capture, check_padding=check_compact_targets)
    open_manual(window)
    print(f"PASS at {width}px: typed search, ID-only release, named credit routes and Back", flush=True)


def check_shortcut_back(window):
    window.click_element(track_link(window, title_link(TRACK)))
    window.title(ALBUM_NAME)
    window.shortcut(ALT, LEFT)
    manual_detail(window)
    window.back_control(enabled=False)


def same_tool_bounds(before, after):
    return before.keys() == after.keys() and all(
        abs(a - b) <= 1 for key in before for a, b in zip(before[key], after[key]))


def toolbar_layout(window, *, can_go_back, with_picker=False):
    back = window.back_control(enabled=can_go_back)
    elements = window.elements()
    toolbar = element_id(elements, "toolbar")
    check(toolbar, "missing rendered toolbar")
    # TextInput excludes the icon and clear affordance; measure the painted Field.
    field = element_id(elements, "search")
    playlist = element_id(elements, "playlist-header")
    if playlist and playlist.get("visible", True):
        # The panorama spans the catalog. Align the toolbar controls with the
        # inset track list, not the edge-to-edge header background.
        catalog = element_id(elements, "catalog")
        check(catalog and all(abs(bounds(playlist)[i] - bounds(catalog)[i]) <= 1 for i in (0, 2)),
              "playlist header does not span the catalog")
        content = element_id(elements, "catalog-list")
    else:
        content = element_id(elements, "header-slot")
    check(field and content, "missing rendered Search field or catalog content inset")
    input_target = window.find("Search (tracks, albums or artists|downloads)", roles=("TextInput",))
    brand = window.title("Spofify")
    tx, ty, tright, tbottom = bounds(toolbar)
    x, y, right, bottom = bounds(field)
    ix, iy, iright, ibottom = bounds(input_target)
    check(tx <= x <= ix < iright <= right <= tright and ty <= y <= iy < ibottom <= bottom <= tbottom,
          f"Search or its input leaves the toolbar: {bounds(field)}, {bounds(input_target)}, {bounds(toolbar)}")
    check(abs((y + bottom - ty - tbottom) / 2) <= 1
          and abs((y + bottom - bounds(brand)[1] - bounds(brand)[3]) / 2) <= 10,
          f"Search is not centered in the toolbar and aligned with the rail brand: {bounds(field)}")
    bx, by, br, bb = bounds(back)
    check(tx <= bx < br <= x and abs(x - br - 8) <= 1 and abs(by - y) <= 1 and abs(bb - bottom) <= 1,
          f"Back and Search do not share the toolbar row: {bounds(back)}, {bounds(field)}")
    content_left, _, content_right, _ = bounds(content)
    inset = bx - tx
    check(0 < inset <= 40 and abs(bx - content_left) <= 2,
          f"toolbar group is not aligned with the catalog gutter: {bx:g} vs {content_left:g}")
    usable_right = tright - inset
    check(abs(content_right - usable_right) <= 2,
          f"catalog content does not fill its usable width: ends at {content_right:g}, expected {usable_right:g}")
    tools = {"back": bounds(back), "search": bounds(field)}
    if with_picker:
        picker = window.find(r"Add to playlist: .+", roles=("Button",), within=toolbar)
        px, py, pr, pb = bounds(picker)
        check(abs(px - right - 8) <= 1 and abs(py - y) <= 1 and abs(pb - bottom) <= 1,
              f"Search and destination picker do not share the toolbar row: {bounds(field)}, {bounds(picker)}")
        check(abs(pr - usable_right) <= 2, "destination picker does not align with the right gutter")
        tools["picker"] = bounds(picker)
    else:
        check(abs(right - usable_right) <= 2,
              f"Search leaves unused toolbar space: field ends at {right:g}, usable edge at {usable_right:g}")
    return tools


def pane_layout(window, *, wide, queue_open=None, can_go_back=False):
    def settled_panes():
        elements = window.elements()
        toolbar = element_id(elements, "toolbar")
        catalog = element_id(elements, "catalog-scroll")
        if toolbar and catalog and abs(bounds(catalog)[1] - bounds(toolbar)[3]) <= 1:
            return elements

    elements = wait("catalog viewport directly below the toolbar", settled_panes)
    work = element_id(elements, "work")
    rail = element_id(elements, "rail")
    toolbar = element_id(elements, "toolbar")
    catalog = element_id(elements, "catalog-scroll")
    queue = element_id(elements, "queue-pane")
    dock = assert_dock_anchor(window, elements)
    check(work and rail and toolbar and catalog, "missing work area, navigation rail, toolbar or catalog viewport")
    width, height = window.dimensions()
    x, y, right, bottom = bounds(catalog)
    check(0 <= x < right <= width and 0 <= y < bottom <= height, "catalog viewport leaves client window")
    wx, wy, wright, wbottom = bounds(work)
    rx, ry, rright, rbottom = bounds(rail)
    check(wx == rx == wy == ry == 0 and wright == width
          and abs(rright - x) <= 2 and abs(rbottom - bottom) <= 2 and abs(wbottom - bottom) <= 2,
          f"navigation rail and workspace do not line up: {bounds(rail)}, {bounds(work)}, {bounds(catalog)}")
    check(abs(bottom - bounds(dock)[1]) <= 1, "catalog viewport does not meet the dock")
    tx, ty, tright, _ = bounds(toolbar)
    check(ty == 0 and abs(tx - x) <= 1 and abs(tright - right) <= 1,
          f"toolbar and catalog have different edges: {bounds(toolbar)}, {bounds(catalog)}")
    tools = toolbar_layout(window, can_go_back=can_go_back)
    if queue_open is None:
        queue_open = wide
    check(bool(queue) == queue_open, "queue pane visibility does not match the requested layout")
    if not queue:
        check(abs(width - right) <= 2 and right - x >= 0.72 * width,
              f"workspace does not fill the space to the right of the rail: {bounds(catalog)}")
    else:
        qx, qy, qright, qbottom = bounds(queue)
        check(right <= qx < qright <= width and abs(qbottom - bottom) <= 2 and qy == wy,
              f"overlapping or clipped catalog/queue: {bounds(catalog)}, {bounds(queue)}")
        check(right - x >= 0.55 * width and 245 <= qright - qx <= 0.35 * width,
              f"unusable pane widths: catalog {right - x:g}, queue {qright - qx:g}, window {width:g}")
        check(abs(width - qright) <= 2 and abs(qx - right) <= 2 and x <= 0.2 * width,
              "desktop wastes space outside its panes")
    return tools


def disabled_back_input(window):
    # Settings is the last rail control, immediately before the toolbar.
    window.click("Settings")
    window.section("Settings")
    window.click_element(window.back_control(enabled=False))
    window.shortcut(ALT, LEFT)
    window.key(ESCAPE)
    window.section("Settings")
    window.find("Player & device", roles=("Button",))
    window.click("Settings")  # Re-anchor focus before counting Tab stops.
    window.key(TAB)
    window.key("Synthetic")
    field = window.find("Search tracks, albums or artists", roles=("TextInput",))
    check(field.get("accessibleValue") == "Synthetic", "Tab from the rail did not skip disabled Back and reach Search")
    window.back_control(enabled=True)  # Wait for the probe's navigation before leaving Search.
    print("PASS disabled Back ignores pointer and shortcuts and is skipped by Tab", flush=True)


def root_navigation(window, *, wide):
    disabled_back_input(window)
    window.open_section("History")
    expected_tools = pane_layout(window, wide=wide)
    dock = assert_empty_dock(window)
    for label in ("Settings", SAVED, "Back", "History"):
        if label == SAVED:
            window.open_saved()
        elif label == "Back":
            window.click(label)
            window.section("Settings")
        else:
            window.open_section(label)
        actual_tools = pane_layout(window, wide=wide, can_go_back=label == SAVED)
        check(dock_identity(window) == dock, f"{label} moved or replaced the empty dock")
        check(same_tool_bounds(expected_tools, actual_tools),
              f"toolbar moved on {label}: {actual_tools} vs {expected_tools}")
    print(f"PASS {window.dimensions()[0]:g}px rail roots and Settings tabs preserve dock and toolbar geometry",
          flush=True)


def playlist_root(window, *, wide):
    before = pane_layout(window, wide=wide)
    dock = dock_identity(window)
    open_manual(window)
    detail = pane_layout(window, wide=wide)
    check(same_tool_bounds(before, detail), "playlist root shifted the toolbar")
    window.shortcut(ALT, LEFT)
    manual_detail(window)
    check(window.rail_playlist(PLAYLIST).get("accessibleChecked"), "current playlist not selected in sidebar")
    check(dock_identity(window) == dock, "opening the playlist root moved or replaced the dock")
    print(f"PASS {window.dimensions()[0]:g}px playlist detail is a root with Back disabled", flush=True)


def playlist_editor_actions(window, rule_title):
    for title, actions in ((PLAYLIST, ("Rename", "Delete")), (rule_title, ("Edit rules",))):
        for action in actions:
            window.playlist_menu(title)
            cancel_and_reopen_editor(window, title, action, lambda: window.click(playlist_option(action, title)))
            window.back_control(enabled=False)
        window.open_playlist(title)
        if title == PLAYLIST:
            manual_actions(window)
        else:
            detail_actions(window, ("Save offline",), menu=("Rename", "Edit rules", "Delete"))
        for action in actions:
            cancel_and_reopen_editor(window, title, action, lambda: window.click(action, within=window.playlist_actions()))
        window.back_control(enabled=False)
    print(f"PASS {window.dimensions()[0]:g}px sidebar and detail editors open, cancel and restore Playlist actions",
          flush=True)


def inside(point, element):
    x, y, right, bottom = bounds(element)
    return x <= point[0] < right and y <= point[1] < bottom


def playlist_hit_checks(window):
    window.open_section("History")
    window.rail_playlist(PLAYLIST)
    heading = window.find("Playlists", roles=("Button",))
    create = window.find("Create playlist", roles=("Button",))
    assert_disjoint([("Playlists", heading), ("Create playlist", create)])
    window.click_element(heading)
    window.absent(PLAYLIST, roles=("Button",))
    window.section("History")
    window.click("Playlists")
    window.playlist_menu(PLAYLIST)
    save = row_offline_option(window, PLAYLIST)
    width, height = window.dimensions()
    for action in ("Add to queue", "Save offline", "Rename", "Delete"):
        label = playlist_option(action, PLAYLIST)
        button = window.find(label, roles=("Button",))
        x, y, right, bottom = bounds(button)
        check(0 <= x < right <= width + 1 and 0 <= y < bottom <= height + 1,
              f"playlist row action {label} is clipped: {bounds(button)}")
    window.absent(playlist_option("Edit rules", PLAYLIST), roles=("Button",))
    window.key(ESCAPE)
    window.section("History")
    window.absent(save, roles=("Button",))
    window.shortcut(SHIFT, F10)
    window.find(save, roles=("Button",))
    window.key(ESCAPE)
    window.absent(save, roles=("Button",))
    target = window.rail_playlist(PLAYLIST)
    point = window.pointer_position_for_click("playlist name", element=target)
    check(inside(point, target), "press missed the playlist name")
    manual_detail(window)
    window.back_control(enabled=False)
    window.absent("Open Now Playing", roles=("Button",))
    print(f"PASS {width:g}px playlist toggle, right-click, keyboard menu and direct root navigation", flush=True)


def empty_devices(window, restore, *, wide, observer=False, capture=None):
    dock = assert_empty_dock(window)
    switch = window.find("Playback devices", roles=("Button",), within=player_bar(window))
    window.click_element(switch)
    window.title("Playback devices")
    window.back_control(enabled=False)
    window.absent("Manage devices|Deselect", roles=("Button",))
    restore()
    if observer:
        selected = next((e for e in window.elements() if e.get("accessibleDescription") == "Selected output"), None)
        check(selected, "real Go output is not shown as selected")
        rename = window.find("Rename device: " + re.escape(selected["accessibleLabel"]), roles=("Button",))
        check(rename.get("accessibleEnabled"), "the selected desktop output must still offer rename")
        peer = window.find("Select output: Acceptance observer", roles=("Button",))
        check(not peer.get("accessibleEnabled") and peer.get("accessibleDescription") == "Cannot play audio",
              "real Go observer must be present and not selectable for audio")
    pane_layout(window, wide=wide)
    if capture:
        window.pixels(capture)
    window.key(ESCAPE)
    window.absent("Close playback devices", roles=("Button",))
    window.key(RETURN)
    window.title("Playback devices")
    window.click("Close playback devices")
    restore()
    window.back_control(enabled=False)
    check(dock_identity(window) == dock, "opening and dismissing devices moved or replaced the empty dock")
    print(f"PASS {window.dimensions()[0]:g}px empty-dock device popup preserves page and focus", flush=True)


def queue_state(window, populated):
    window.title(QUEUE_TITLE)
    pane = element_id(window.elements(), "queue-pane")
    check(pane, "missing queue pane")
    elements = queue_layout_elements(window, pane)
    close = named(window, elements, "Close play queue")
    check(close and close.get("accessibleEnabled"), "missing or disabled Close play queue")
    for label, modes in QUEUE_CONTROLS.items():
        control = named(window, elements, label)
        if populated:
            check(control and control.get("accessibleEnabled"), f"missing or disabled queue {label}")
            check(control.get("accessibleDescription") in modes, f"queue {label} does not announce its mode")
            check(bounds(control)[2] <= bounds(close)[0] and bounds(control)[1] < bounds(close)[3],
                  f"queue {label} is not in the header before Close")
        else:
            check(not control, f"empty queue pane exposes {label}")
    if populated:
        counts = queue_tabs(window, elements)
        card = element_type(elements, "CurrentCard")
        check(card, "missing current queue card")
        window.find("Now playing", roles=("Text",), within=card)
        window.find(r"(Open album for )?Synthetic Tone \d{3}", roles=("Text", "Button"), within=card)
        clear = named(window, elements, "Clear upcoming")
        edit = named(window, elements, "Edit order")
        if counts["Up next"]:
            scroll = element_id(elements, "queue-scroll")
            check(clear and clear.get("accessibleEnabled") and scroll and bounds(clear)[1] >= bounds(scroll)[3],
                  "Clear upcoming missing or outside the queue footer")
            grip = named(window, elements, r"Move Synthetic Tone \d{3}")
            if counts["Up next"] > 1:
                check(edit and edit.get("accessibleEnabled") and bounds(edit)[1] >= bounds(scroll)[3]
                      and bounds(edit)[2] <= bounds(clear)[0], "Edit order must precede Clear upcoming in the footer")
                check(grip and grip.get("accessibleEnabled") and contains(scroll, grip), "missing direct queue grip")
            else:
                check(not edit and not grip, "single upcoming track exposes reorder controls")
        else:
            check(not edit and not clear, "empty Up next still exposes footer actions")
    else:
        window.find(r"The queue is empty\..*", roles=("Text",), within=pane)


def wide_queue_toggle(window, restore, *, populated=False, can_go_back=False):
    before = window.elements()
    dock = dock_identity(window, before)
    catalog = element_id(before, "catalog-scroll")
    queue = element_id(before, "queue-pane")
    check(catalog and queue, "wide queue toggle requires both panes")
    window.click("Close play queue")
    restore()
    closed = window.elements()
    check(not element_id(closed, "queue-pane"), "desktop queue stays visible after Close play queue")
    resized = element_id(closed, "catalog-scroll")
    check(resized and abs(bounds(resized)[2] - bounds(queue)[2]) <= 2,
          "closing the desktop queue does not give its width back to the catalog")
    expanded = pane_layout(window, wide=True, queue_open=False, can_go_back=can_go_back)["search"]
    check(dock_identity(window) == dock, "closing the wide queue moved or replaced the dock")
    window.click("Play queue", within=player_bar(window))
    restore()
    narrowed = pane_layout(window, wide=True, can_go_back=can_go_back)["search"]
    check(dock_identity(window) == dock, "restoring the wide queue moved or replaced the dock")
    queue_left, _, queue_right, _ = bounds(queue)
    # Each pane uses its own responsive gutter on both sides. Account for
    # that change, not just the width released by the queue pane.
    gutter_delta = expanded[0] - narrowed[0]
    width_delta = (expanded[2] - expanded[0]) - (narrowed[2] - narrowed[0])
    check(width_delta > 0 and abs(width_delta + 2 * gutter_delta - (queue_right - queue_left)) <= 2,
          f"Search and catalog do not expand and contract together: {expanded} vs {narrowed}")
    queue_state(window, populated)
    print("PASS desktop queue toggles independently and returns its width to Search and the catalog", flush=True)


def compact_queue(window, restore, *, capture=None, populated=False, can_go_back=False):
    dock = dock_identity(window)
    back_before = bounds(window.back_control(enabled=can_go_back))
    window.click("Play queue", within=player_bar(window))
    queue_state(window, populated)
    check(bounds(window.back_control(enabled=False)) == back_before, "compact Queue moved the toolbar Back control")
    elements = window.elements()
    check(dock_identity(window, elements) == dock, "opening the compact queue moved or replaced the dock")
    queue = element_id(elements, "queue-pane")
    work = element_id(elements, "work")
    toolbar = element_id(elements, "toolbar")
    check(queue and work and toolbar, "compact queue is missing its pane, workspace or toolbar")
    qx, qy, qr, qb = bounds(queue)
    tx, _, tr, tb = bounds(toolbar)
    check(abs(qx - tx) <= 1 and abs(qy - tb) <= 1 and abs(qr - tr) <= 1 and abs(qb - bounds(work)[3]) <= 1,
          f"compact queue does not fill the workspace below the toolbar: {bounds(queue)}")
    if capture:
        window.pixels(capture)
    window.click("Play queue", within=player_bar(window))
    restore()
    window.absent("Close play queue", roles=("Button",))
    window.click("Play queue", within=player_bar(window))
    window.title(QUEUE_TITLE)
    window.click("Close play queue")
    restore()
    window.absent("Close play queue", roles=("Button",))
    check(bounds(window.back_control(enabled=can_go_back)) == back_before, "closing compact Queue moved toolbar Back")
    check(dock_identity(window) == dock, "closing the compact queue moved or replaced the dock")
    print("PASS compact queue opens and closes by pointer without losing the catalog route", flush=True)
