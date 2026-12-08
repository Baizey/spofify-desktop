#!/usr/bin/env python3
"""Run Desktop's offline track-content acceptance against a pinned synthetic Go fixture."""

import argparse
import json
from pathlib import Path
import subprocess
import tempfile

from fixture import Failure, fixture, private_env


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fixture-binary", type=Path, required=True)
    parser.add_argument("--fixture-revision", required=True, help="full compiled Go source revision")
    parser.add_argument("--desktop-test-binary", type=Path, required=True)
    args = parser.parse_args()
    go = args.fixture_binary.resolve(strict=True)
    desktop = args.desktop_test_binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="desktop-track-content-") as temp:
        root = Path(temp).resolve()
        env = private_env(root)
        env["SPOFIFY_OFFLINE_LYRICS"] = "1"
        with fixture(go, root, env, args.fixture_revision,
                     extra_args=("--parity", "--offline-track-content")) as ready:
            if "offlineTrackContent" not in ready:
                raise Failure("Go readiness descriptor does not contain synthetic track content")
            env.pop("SPOFIFY_OFFLINE_LYRICS")
            env["SPOFIFY_TRACK_CONTENT_FIXTURE"] = json.dumps(ready)
            env["RUST_MIN_STACK"] = str(8 * 1024 * 1024)
            result = subprocess.run([str(desktop), "--ignored", "--exact", "--color", "never",
                                     "playlist_parity_tests::real_go_offline_track_content"],
                                    cwd=root, env=env, timeout=100, stdout=subprocess.PIPE, text=True)
            print(result.stdout, end="", flush=True)
        if result.returncode == 0 and result.stdout.splitlines().count("running 1 test") != 1:
            raise Failure("Desktop executable did not run exactly one track-content fixture test")
        return result.returncode


if __name__ == "__main__":
    raise SystemExit(main())
