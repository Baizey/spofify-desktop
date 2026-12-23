# History calendar desktop checks

Top uses only `GET /api/me/history/v1/top` with an explicit device `timeZone`, `period` (`all`, `YYYY`, or `YYYY-MM`), and `kind`. Artist detail adds `artistId` to an all-time tracks request for the listener’s five most-played tracks by that artist. Recent uses `GET /api/me/history/v1/recent` for up to 100 distinct tracks. The rail reads `GET /api/me/history/v1/week?timeZone=…` independently of the visible page. The response gives the server’s `today` in that zone and seven `counts` from oldest to newest, including every qualified repeat.

Build the desktop test executable with `cargo test --locked --bin spofify-desktop --no-run` and use the exact executable path Cargo prints as `TEST_BIN`.

```sh
"$TEST_BIN" history_calendar
python3 -B scripts/acceptance/history_calendar.py --desktop-test-binary "$TEST_BIN" \
  --temp-parent /dev/shm --synthetic-only
python3 -B scripts/acceptance/history_calendar.py --desktop-test-binary "$TEST_BIN" \
  --temp-parent /dev/shm --fixture-binary "$GO_FIXTURE" --fixture-revision "$GO_COMMIT"
python3 -B scripts/acceptance/history_recent.py --desktop-test-binary "$TEST_BIN" --synthetic-only
python3 -B scripts/acceptance/history_recent.py --desktop-test-binary "$TEST_BIN" \
  --fixture-binary "$GO_FIXTURE" --fixture-revision "$GO_COMMIT"
```

Build `cmd/offline-fixture` with `-ldflags "-X main.sourceRevision=$GO_COMMIT"` from the matched Go revision. Calendar uses `--history-device-top`; Recent uses `--history-recent --history-sync`. The latter qualifies repeated offline plays and a detached backfill, restarts the sender, and checks delivery on a connected peer, account isolation, idempotent retry, and original play dates across the weekly chart, Month, Year and Top. The tests use disposable profiles and private loopback HTTP. The Go fixture needs a filesystem that supports its storage publication operations and permission for same-call loopback.

`cargo build --locked --example history_calendar_preview` builds a no-network preview using the production `AppWindow`. Under a private software compositor, run it with an output directory and one of `960 1080`, `1920 1080`, `1920 1600`, `480 520`, or `560 520`, matching the compositor mode. The preview selects a Recent day by pointer and keyboard, visits Month, Year, and Top in the History sidebar, selects ranking categories directly and via Tab/Enter, picks February from the grid and types `2020-03` in the month jump. The compact preview checks that sidebar Month dismisses Queue, that focused rows can Play with Enter, and that scrolling a row out of view prevents it from playing by keyboard. Inspect the captured Recent, ranked, menu, and offline playback states.
