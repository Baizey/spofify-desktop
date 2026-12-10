# History calendar desktop checks

Top uses only `GET /api/me/history/v1/top` with an explicit device `timeZone`, `period` (`all`, `YYYY`, or `YYYY-MM`), and `kind`. Artist detail adds `artistId` to an all-time tracks request for the listener’s five most-played tracks by that artist. Recent still uses `GET /api/me/history/v1/recent`.

Build the desktop test executable with `cargo test --locked --bin spofify-desktop --no-run` and use the exact executable path Cargo prints as `TEST_BIN`.

```sh
"$TEST_BIN" history_calendar
python3 -B scripts/acceptance/history_calendar.py --desktop-test-binary "$TEST_BIN" \
  --temp-parent /dev/shm --synthetic-only
python3 -B scripts/acceptance/history_calendar.py --desktop-test-binary "$TEST_BIN" \
  --temp-parent /dev/shm --fixture-binary "$GO_FIXTURE" --fixture-revision "$GO_COMMIT"
```

The synthetic run uses private loopback HTTP. The Go run enables `--history-device-top`, checks the full fixture revision and private readiness descriptor, and verifies shutdown over EOF. Both use a disposable profile. The Go fixture needs a filesystem that supports its storage publication operations and permission for same-call loopback.

`cargo build --locked --example history_calendar_preview` builds a no-network preview using the production `AppWindow`. Under a private software compositor, run it with an output directory and one of `480 520`, `560 520`, or `1280 800`, matching the compositor mode. The preview selects Month, Year, and Top in the History sidebar, uses Down/Enter and Home/Enter in the ranking-kind menu, and types `2020-03` and presses Enter in the month jump. The compact preview checks that sidebar Month dismisses Queue, that focused rows can Play with Enter, and that scrolling a row out of view prevents it from playing by keyboard. Inspect the captured Recent, ranked, menu, and offline playback states.
