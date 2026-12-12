#!/usr/bin/env python3
"""Run exact-row Desktop recovery against a pinned disposable Go fixture."""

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
    parser.add_argument("--fixture-revision", required=True, help="exact Go Git revision")
    parser.add_argument("--desktop-test-binary", type=Path, required=True)
    parser.add_argument("--temp-parent", type=Path, help="scratch filesystem supporting SQLite (e.g. /dev/shm)")
    args = parser.parse_args()
    if not re.fullmatch(r"(?:[0-9a-f]{40}|[0-9a-f]{64})", args.fixture_revision):
        parser.error("--fixture-revision must be a full lowercase Git revision")
    desktop = args.desktop_test_binary.resolve(strict=True)
    binary = args.fixture_binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="desktop-recovery-", dir=args.temp_parent) as temp:
        root = Path(temp).resolve()
        env = private_env(root)
        env["RUST_MIN_STACK"] = str(8 * 1024 * 1024)
        with fixture(binary, root, env, args.fixture_revision) as ready:
            descriptor = root / "ready.json"
            with descriptor.open("x") as output:
                json.dump(ready, output)
            env["SPOFIFY_DEVICE_RECOVERY_FIXTURE"] = str(descriptor)
            name = "engine::cross_native_tests::desktop_recovers_the_exact_queue_row_after_go_output_loss"
            result = subprocess.run([str(desktop), "--ignored", "--exact", name],
                                    cwd=root, env=env, timeout=60, stdout=subprocess.PIPE, text=True)
            print(result.stdout, end="", flush=True)
            if result.returncode or "1 passed; 0 failed" not in result.stdout:
                raise Failure(f"Desktop recovery failed against Go fixture {args.fixture_revision}")


if __name__ == "__main__":
    main()
