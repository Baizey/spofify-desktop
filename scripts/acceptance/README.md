# Desktop acceptance tools

Use the [Rust cross-native tests](../../docs/native-listener.md) with the disposable Go fixture to verify v3 playback. `run.py` runs HTTP checks by default and also has independent `--window-only` and `--playlist-offline-only` desktop checks. The seeded offline relaunch mode and the `reorder_preview` example do not use a playback socket peer.

## Track credit interactions (v3)

Build the real app with `SLINT_EMIT_DEBUG_INFO=1 cargo build --locked --features slint/mcp --bin spofify-desktop`. Run `python3 -B scripts/acceptance/track_credit_interactions.py target/debug/spofify-desktop /path/to/new-capture-dir` with Cage, wlr-randr and ImageMagick. An owned, paused synthetic peer verifies exact detail requests, ordinary Search, and keyboard/pointer interactions on a private software-rendered Wayland display. It never serves audio.

For paired acceptance, build `cmd/offline-fixture` from the exact clean Go revision with `-ldflags "-X main.sourceRevision=$GO_REVISION"`. Run the same Desktop command with `--fixture-binary /path/to/go-fixture --fixture-revision "$GO_REVISION"` (and `--temp-parent /dev/shm` if the default temp filesystem cannot support SQLite or hard links). The runner opts into `--mobile-row-credits` and checks that the owner name appears once per row and opens its exact discography. The guest without a supplied ID stays inert.

## Offline catalog and same-track replay (v3)

Use the inspection build above with `python3 -B scripts/acceptance/offline_catalog_parity.py --desktop target/debug/spofify-desktop --capture-dir /tmp/offline_catalog_parity-new --pcm`. The private v3 peer holds album and artist manifests across navigation, checks audio reuse, and rejects requests during manual offline mode. The journey covers offline Undo, catalog links, duplicate occurrences and reconnect cancellation. With `--pcm`, a private PipeWire monitor verifies silence through reconnect and audible output on the first online Play of the same recording. Add `--keep-playing` to verify the same transition without pausing first. The example's `--in-place-fixture` mode also exercises mode changes while Search and playlist rows have focus. See the script header for prerequisites.

For artwork, run the stock command again with a fresh capture directory and `--cold-artwork` instead of `--pcm`. This starts three independent processes against the same disposable profile: initial downloads, fresh online sign-in, and remembered offline startup. It checks rendered cover and portrait pixels, rejects repeated image requests and requires a silent wire on the offline launch. It also needs the private PipeWire tools, dbus-daemon, dbus-python and PyGObject.

Use `--queue-artwork` instead to verify the current Queue card and player bar reuse a matching playlist cover, both after the player image misses and while its next response is held.

## Historical v1 wire scenarios (not working with v3)

These Python scenarios are kept for their test designs. They still speak or inspect v1 JSON; a successful HTTP upgrade does not make them compatible with the current socket. Do not use them to verify v3 playback or account state.

- The old full real-Go UI/PCM run, `--synthetic-wire-ui`, and `--playlist-actions-only` are disconnected from `run.py`. Their old playback observers and synthetic fixture remain in `native.py`, `playback.py`, and `wire_ui.py`.
- `audio_smoke.py`, `delayed_local_play.py`, `synced_lyrics.py`, and `reorder.py` use v1 playback fixtures.
- Connected `offline_session_relaunch.py`, `catalog_continuity.py`, `manual_add.py`, `quick_add_concurrency.py`, `search_bulk_add.py`, and `search_entity_menus.py` use the old synthetic account fixture. This does not affect `offline_session_relaunch.py --seeded-offline`.
- Connected assertions in `remember_login.py`, `remember_login_kwallet.py`, and `remember_login_output.py` use the v1 recorder or observer. Their independent keyring helpers do not define a playback contract.
