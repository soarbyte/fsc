#!/usr/bin/env python3
"""Local end-to-end tus upload/download benchmark; includes hashing and sync."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time


def digest(path):
    result = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(256 * 1024), b""):
            result.update(chunk)
    return result.hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/release/fsc"))
    parser.add_argument("--size-mib", type=int, default=128)
    args = parser.parse_args()
    if args.size_mib < 1:
        parser.error("--size-mib must be positive")
    binary = str(args.binary.resolve())
    with tempfile.TemporaryDirectory(prefix="fsc-bench-") as temporary:
        root = Path(temporary)
        server = root / "server"
        server.mkdir()
        env = dict(os.environ, FSC_STATE_DIR=str(root / "state"))
        source = root / "source.bin"
        block = os.urandom(1024 * 1024)
        with source.open("wb") as target:
            for _ in range(args.size_mib):
                target.write(block)
        expected = digest(source)
        runner = subprocess.Popen([binary, "runner", "create", "--name", "bench", "--transport", "tcp",
                                   "--bind", "127.0.0.1", "--port", "0", "--ttl", "120", "--root", str(server)],
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=env)
        try:
            link = runner.stdout.readline().strip()
            if not link.startswith("fsc://"):
                raise RuntimeError("runner failed: " + runner.stderr.read())
            env["FSC_LINK"] = link

            def timed(extra):
                start = time.perf_counter()
                result = subprocess.run([binary, "connect", *extra], env=env, capture_output=True, text=True, timeout=110)
                if result.returncode:
                    raise RuntimeError(result.stderr)
                return time.perf_counter() - start

            upload_seconds = timed(["--upload", str(source), "--to", "uploaded.bin"])
            download = root / "download.bin"
            download_seconds = timed(["--download", "uploaded.bin", "--output", str(download)])
            assert digest(server / "uploaded.bin") == expected == digest(download)
            print(json.dumps({"transport": "loopback tcp; tus over HTTP", "size_mib": args.size_mib,
                              "upload_seconds": round(upload_seconds, 4),
                              "upload_mib_per_second": round(args.size_mib / upload_seconds, 2),
                              "download_seconds": round(download_seconds, 4),
                              "download_mib_per_second": round(args.size_mib / download_seconds, 2),
                              "sha256_verified": True}, indent=2))
        finally:
            subprocess.run([binary, "runner", "stop", "--name", "bench"], env=env, capture_output=True, timeout=15)
            try:
                runner.wait(timeout=5)
            except subprocess.TimeoutExpired:
                runner.kill()
                runner.wait()


if __name__ == "__main__":
    main()
