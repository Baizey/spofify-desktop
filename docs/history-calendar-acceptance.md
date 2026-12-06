# History calendar desktop checks

Build the desktop test executable with `cargo test --locked --bin spofify-desktop --no-run` and use the exact executable path Cargo prints as `TEST_BIN`.

```sh
"$TEST_BIN" history_calendar
python3 -B scripts/acceptance/history_calendar.py --desktop-test-binary "$TEST_BIN" --synthetic-only
python3 -B scripts/acceptance/history_calendar.py --desktop-test-binary "$TEST_BIN" \
  --fixture-binary "$GO_FIXTURE" --fixture-revision "$GO_COMMIT"
```

The synthetic run uses private loopback HTTP. The Go run enables `--history-calendar`, checks the full fixture revision and private readiness descriptor, and verifies shutdown over EOF. Both use a disposable profile. The Go fixture needs a filesystem that supports its storage publication operations and permission for same-call loopback.

`cargo build --locked --example history_calendar_preview` builds a no-network preview using the production `AppWindow`. Under a private software compositor, run it with an output directory and one of `480 520`, `560 520`, or `1280 800`, matching the compositor mode. Inspect the Recent, current Top, past refresh, zone search, valid empty, and unavailable frames. The preview also drives the tab, period control, zone input and Enter, short-window scrolling, and a route remount.
