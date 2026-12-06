#!/usr/bin/env python3
"""Run the desktop calendar tests with a private synthetic or pinned Go fixture."""

import argparse
import json
from pathlib import Path
import re
import tempfile

from fixture import Failure, fixture, private_env
from history_recent import run_test


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--fixture-binary", type=Path)
    mode.add_argument("--synthetic-only", action="store_true")
    parser.add_argument("--fixture-revision", help="full Git revision reported by the Go fixture")
    parser.add_argument("--temp-parent", type=Path, help="directory supporting SQLite and hard links (e.g. /dev/shm)")
    parser.add_argument("--desktop-test-binary", type=Path, required=True)
    args = parser.parse_args()
    if args.fixture_binary and not re.fullmatch(r"(?:[0-9a-f]{40}|[0-9a-f]{64})", args.fixture_revision or ""):
        parser.error("--fixture-binary requires --fixture-revision with a full lowercase Git revision")
    if args.synthetic_only and args.fixture_revision:
        parser.error("--fixture-revision applies only to --fixture-binary")
    desktop = args.desktop_test_binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="desktop-calendar-", dir=args.temp_parent) as temp:
        root = Path(temp).resolve()
        env = private_env(root)
        env["RUST_MIN_STACK"] = str(8 * 1024 * 1024)
        if args.synthetic_only:
            env["SPOFIFY_HISTORY_CALENDAR_SYNTHETIC"] = "1"
            return run_test(desktop, root, env, "api::tests::calendar::synthetic_history_calendar_reader")
        go = args.fixture_binary.resolve(strict=True)
        with fixture(go, root, env, args.fixture_revision, extra_args=("--history-device-top",)) as ready:
            if "historyDeviceTop" not in ready:
                raise Failure("Go readiness descriptor does not contain historyDeviceTop")
            env["SPOFIFY_HISTORY_CALENDAR_FIXTURE"] = json.dumps(ready)
            return run_test(desktop, root, env, "history_calendar::tests::real_go_history_calendar")


if __name__ == "__main__":
    raise SystemExit(main())
