# Native playlist parity acceptance

This opt-in test drives Desktop's production Rust HTTP API, account WebSocket,
playlist pin actor, private download and pin stores, and local playback admission
against Go's real authenticated router. It does not open a window or an audio
output device, and does not test the Mobile app. Default Desktop CI does not
require access to the private Go repository.

Use a trusted Go `cmd/offline-fixture` binary built from clean main revision
`5e8f4b16819215874e3499ffad3708758ee29408`, with its `sourceRevision` build
stamp (see Go's `docs/native-offline-collections.md`). From the Desktop checkout:

```sh
cargo test --locked --bin spofify-desktop --no-run
python3 -B scripts/acceptance/playlist_parity.py \
  --fixture-binary /path/to/offline-fixture \
  --desktop-test-binary target/debug/deps/spofify_desktop-HASH
```

Use the executable printed by Cargo. The runner verifies the fixture revision,
keeps its synthetic credentials private, uses an isolated profile, waits for the
Go shutdown receipt, and removes fixture/client state. An outer sandbox may
require a private tmpfs for `TMPDIR` so strict file mode and mmap checks work.

The case checks the full fenced manual/derived order, duplicate identities,
metadata-only exclusion, missing published audio, stale cursor and media version
rejection, and both remote and local account isolation. Production pinning saves
A,A,B and preserves B's display-only artist label. After removing A's download,
the Desktop browse controller opens the live playlist from Saved. Returning from
an album title or Add Songs preserves Back context across the disk and cached
redirects. Work offline admits only B. After
reconnect, the controller sends live Play and Queue selections and Go selects
the second A; Desktop opens its stream without a local copy. A socket edit then
adds a published track with no file to that same playlist. Reconnect triggers the real refresh, which must not
replace the prior membership or provenance. In Work offline the pin is reopened
from disk and local playback admission verifies and selects the original second A.
Offline sign-out revokes further local admission.
