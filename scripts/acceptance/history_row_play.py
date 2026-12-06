#!/usr/bin/env python3
"""Run Desktop History Play against exact disposable ordered and legacy Go fixtures."""

import argparse
import json
from pathlib import Path
import re
import subprocess
import tempfile

from fixture import Failure, fixture, private_env


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fixture-binary", type=Path, required=True)
    parser.add_argument("--fixture-revision", required=True)
    parser.add_argument("--legacy-fixture-binary", type=Path, required=True)
    parser.add_argument("--legacy-fixture-revision", required=True)
    parser.add_argument("--desktop-test-binary", type=Path, required=True,
                        help="spofify_desktop-* executable from cargo test --bin spofify-desktop --no-run")
    parser.add_argument("--temp-parent", type=Path, help="directory supporting SQLite and hard links (e.g. /dev/shm)")
    parser.add_argument("--verify-top", action="store_true", help="also play Top Tracks using the combined Go Calendar fixture")
    args = parser.parse_args()
    desktop = args.desktop_test_binary.resolve(strict=True)
    for binary, revision, flag, field in (
        (args.fixture_binary, args.fixture_revision, "--history-row-play", "historyRowPlay"),
        (args.legacy_fixture_binary, args.legacy_fixture_revision, "--history-recent", "historyRecent"),
    ):
        if not re.fullmatch(r"(?:[0-9a-f]{40}|[0-9a-f]{64})", revision):
            parser.error("fixture revisions must be full lowercase Git revisions")
        with tempfile.TemporaryDirectory(prefix="desktop-history-play-", dir=args.temp_parent) as temp:
            root = Path(temp).resolve()
            env = private_env(root)
            env["RUST_MIN_STACK"] = str(8 * 1024 * 1024)
            with fixture(binary.resolve(strict=True), root, env, revision, extra_args=(flag,)) as ready:
                if field not in ready:
                    raise Failure(f"Go readiness descriptor does not contain {field}")
                env["SPOFIFY_HISTORY_ROW_PLAY_FIXTURE"] = json.dumps(ready)
                if args.verify_top and field == "historyRowPlay":
                    env["SPOFIFY_HISTORY_ROW_PLAY_TOP"] = "1"
                name = "history_recent::tests::history_row_play_fixture::desktop_history_row_play"
                result = subprocess.run([str(desktop), "--ignored", "--exact", "--color", "never", name],
                                        cwd=root, env=env, timeout=60, stdout=subprocess.PIPE, text=True)
                print(result.stdout, end="", flush=True)
                if result.returncode or "1 passed; 0 failed" not in result.stdout:
                    raise Failure(f"Desktop History Play failed against {flag} at {revision}")
                print(f"PASS Desktop History Play against {flag} at {revision}", flush=True)


if __name__ == "__main__":
    main()
