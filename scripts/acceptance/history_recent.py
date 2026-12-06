#!/usr/bin/env python3
"""Exercise the desktop Recent reader with synthetic HTTP, or the exact Go fixture."""

import argparse
import json
from pathlib import Path
import subprocess
import tempfile

from fixture import Failure, fixture, private_env

GO_REVISION = "5e8f4b16819215874e3499ffad3708758ee29408"


def run_test(desktop, root, env, name):
    result = subprocess.run([str(desktop), "--ignored", "--exact", "--color", "never", name],
                            cwd=root, env=env, timeout=45, stdout=subprocess.PIPE, text=True)
    print(result.stdout, end="", flush=True)
    if result.returncode == 0 and result.stdout.splitlines().count("running 1 test") != 1:
        raise Failure("Desktop executable did not run exactly one Recent test")
    return result.returncode


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--fixture-binary", type=Path)
    mode.add_argument("--synthetic-only", action="store_true")
    parser.add_argument("--desktop-test-binary", type=Path, required=True,
                        help="spofify_desktop-* executable from cargo test --bin spofify-desktop --no-run")
    args = parser.parse_args()
    desktop = args.desktop_test_binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="desktop-recent-") as temp:
        root = Path(temp).resolve()
        env = private_env(root)
        env["RUST_MIN_STACK"] = str(8 * 1024 * 1024)
        if args.synthetic_only:
            env["SPOFIFY_HISTORY_RECENT_SYNTHETIC"] = "1"
            return run_test(desktop, root, env, "api::tests::synthetic_history_recent_reader")
        go = args.fixture_binary.resolve(strict=True)
        with fixture(go, root, env, GO_REVISION, extra_args=("--history-recent",)) as ready:
            if "historyRecent" not in ready:
                raise Failure("Go readiness descriptor does not contain historyRecent")
            env["SPOFIFY_HISTORY_RECENT_FIXTURE"] = json.dumps(ready)
            return run_test(desktop, root, env, "history_recent::tests::real_go_history_recent")


if __name__ == "__main__":
    raise SystemExit(main())
