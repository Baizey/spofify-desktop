#!/usr/bin/env python3
"""Run the Rust Desktop playlist parity case against a trusted Go fixture binary."""

import argparse
import json
from pathlib import Path
import subprocess
import tempfile

from fixture import Failure, fixture, private_env


GO_REVISION = "5e8f4b16819215874e3499ffad3708758ee29408"
MIX_REVISION = "fee7e065dd57f4e7e7cfdf115a8971042024163a"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fixture-binary", type=Path, required=True)
    parser.add_argument("--playlist-mix", action="store_true",
                        help="run the playlist layout and recency case against the pinned Mix fixture")
    parser.add_argument("--desktop-test-binary", type=Path, required=True,
                        help="spofify_desktop-* executable from cargo test --bin spofify-desktop --no-run")
    args = parser.parse_args()
    go = args.fixture_binary.resolve(strict=True)
    desktop = args.desktop_test_binary.resolve(strict=True)
    case = "playlist_mix::real_go_playlist_mix" if args.playlist_mix else "real_go_playlist_parity"
    with tempfile.TemporaryDirectory(prefix="desktop-playlist-parity-") as temp:
        root = Path(temp).resolve()
        env = private_env(root)
        with fixture(go, root, env, MIX_REVISION if args.playlist_mix else GO_REVISION, extra_args=("--parity",)) as ready:
            if "parity" not in ready:
                raise Failure("Go readiness descriptor does not contain parity targets")
            env["SPOFIFY_PLAYLIST_PARITY_FIXTURE"] = json.dumps(ready)
            # This opt-in debug test runs the browse controller and socket fixture in one future.
            env.setdefault("RUST_MIN_STACK", str(8 * 1024 * 1024))
            result = subprocess.run([str(desktop), "--ignored", "--exact", "--color", "never",
                                     f"playlist_parity_tests::{case}"],
                                    cwd=root, env=env, timeout=100,
                                    stdout=subprocess.PIPE, text=True)
            print(result.stdout, end="", flush=True)
        if result.returncode == 0 and result.stdout.splitlines().count("running 1 test") != 1:
            raise Failure("Desktop executable did not run exactly one parity test")
        return result.returncode


if __name__ == "__main__":
    raise SystemExit(main())
