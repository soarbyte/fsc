"""Exercise the POSIX installer with release fixtures, without network or profile changes."""
import argparse
import hashlib
import os
from pathlib import Path
import platform
import subprocess
import sys
import tarfile
import tempfile
import unittest

REPO = Path(__file__).resolve().parents[1]
BINARY = None


class InstallerTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="fsc-installer-test-")
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.fixtures = self.root / "fixtures"
        self.fixtures.mkdir()
        host = "macos" if sys.platform == "darwin" else "linux"
        arch = "arm64" if platform.machine().lower() in ("arm64", "aarch64") else "x64"
        self.asset = f"fsc-{host}-{arch}.tar.gz"
        self.archive_binary(BINARY)
        mock_bin = self.root / "mock-bin"
        mock_bin.mkdir()
        curl = mock_bin / "curl"
        curl.write_text("""#!/usr/bin/env python3
import os, pathlib, shutil, sys
args = sys.argv[1:]
url = next(arg for arg in args if arg.startswith('https://'))
output = args[args.index('--output') + 1]
with open(os.environ['FSC_TEST_REQUESTS'], 'a') as log: log.write(url + '\\n')
shutil.copyfile(pathlib.Path(os.environ['FSC_TEST_FIXTURES']) / url.rsplit('/', 1)[1], output)
""")
        curl.chmod(0o755)
        self.install_root = self.root / "one's fsc with spaces"
        self.env = dict(os.environ, PATH=str(mock_bin) + os.pathsep + os.environ["PATH"],
                        FSC_INSTALL=str(self.install_root), FSC_NO_MODIFY_PATH="1",
                        FSC_TEST_FIXTURES=str(self.fixtures), FSC_TEST_REQUESTS=str(self.root / "requests"))

    def archive_binary(self, binary):
        archive = self.fixtures / self.asset
        with tarfile.open(archive, "w:gz") as target:
            target.add(binary, arcname="fsc")
        self.checksum = hashlib.sha256(archive.read_bytes()).hexdigest()
        (self.fixtures / "SHA256SUMS").write_text(f"{self.checksum}  {self.asset}\n")

    def run_installer(self, *args):
        return subprocess.run(["sh", str(REPO / "install.sh"), *args], env=self.env,
                              capture_output=True, text=True, timeout=30)

    def test_pinned_version_and_binary_installation(self):
        result = self.run_installer("0.1.0")
        self.assertEqual(result.returncode, 0, result.stderr)
        installed = self.install_root / "bin/fsc"
        self.assertEqual(hashlib.sha256(installed.read_bytes()).hexdigest(),
                         hashlib.sha256(BINARY.read_bytes()).hexdigest())
        self.assertIn("/download/v0.1.0/", (self.root / "requests").read_text())

    def test_checksum_failure_preserves_existing_installation(self):
        installed = self.install_root / "bin/fsc"
        installed.parent.mkdir(parents=True)
        installed.write_text("existing binary")
        (self.fixtures / "SHA256SUMS").write_text(f"{'0' * 64}  {self.asset}\n")
        result = self.run_installer()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("checksum mismatch", result.stderr)
        self.assertEqual(installed.read_text(), "existing binary")

    def test_validation_runs_from_install_dir_when_temporary_execution_is_denied(self):
        temporary = self.root / "noexec-temporary"
        temporary.mkdir()
        executions = self.root / "executions"
        # Model a noexec temporary directory without mounting a filesystem or
        # needing root. This fixture refuses to run from TMPDIR even after chmod.
        candidate = self.root / "candidate"
        candidate.write_text('''#!/bin/sh
printf '%s\\n' "$0" >> "$FSC_TEST_EXECUTIONS"
restricted=$(cd "$TMPDIR" && pwd -P)
case "$0" in
  "$restricted"/*|"$TMPDIR"/*) printf 'Permission denied\\n' >&2; exit 126 ;;
esac
exec "$FSC_TEST_REAL_BINARY" "$@"
''')
        candidate.chmod(0o755)
        self.archive_binary(candidate)
        self.env.update(TMPDIR=str(temporary), FSC_TEST_EXECUTIONS=str(executions),
                        FSC_TEST_REAL_BINARY=str(BINARY))
        result = self.run_installer()
        self.assertEqual(result.returncode, 0, result.stderr)
        paths = executions.read_text().splitlines()
        self.assertEqual(len(paths), 1)
        self.assertEqual(Path(paths[0]).resolve().parent, (self.install_root / "bin").resolve())
        self.assertEqual(list(temporary.iterdir()), [])
        self.assertEqual([p.name for p in (self.install_root / "bin").iterdir()], ["fsc"])

    def test_destination_execution_failure_preserves_existing_installation(self):
        installed = self.install_root / "bin/fsc"
        installed.parent.mkdir(parents=True)
        installed.write_text("existing binary")
        temporary = self.root / "temporary"
        temporary.mkdir()
        candidate = self.root / "candidate"
        candidate.write_text("#!/bin/sh\nprintf 'Permission denied\\n' >&2\nexit 126\n")
        candidate.chmod(0o755)
        self.archive_binary(candidate)
        self.env["TMPDIR"] = str(temporary)
        result = self.run_installer()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(str((self.install_root / "bin").resolve()), result.stderr)
        self.assertIn("hosting restrictions", result.stderr)
        self.assertIn("previous installation was left unchanged", result.stderr)
        self.assertEqual(installed.read_text(), "existing binary")
        self.assertEqual([p.name for p in installed.parent.iterdir()], ["fsc"])
        self.assertEqual(list(temporary.iterdir()), [])

    def test_profile_update_quotes_paths_and_is_idempotent(self):
        profile = self.root / "profile"
        self.env.update(FSC_NO_MODIFY_PATH="0", FSC_PROFILE=str(profile))
        for _ in range(2):
            result = self.run_installer()
            self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(profile.read_text().count("# FSC"), 1)
        result = subprocess.run(["sh", "-c", '. "$1"; command -v fsc', "sh", str(profile)],
                                env=self.env, capture_output=True, text=True, check=True)
        self.assertEqual(Path(result.stdout.strip()).resolve(), (self.install_root / "bin/fsc").resolve())

    def test_invalid_version_is_rejected(self):
        self.assertNotEqual(self.run_installer("../../main").returncode, 0)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path, required=True)
    args, remainder = parser.parse_known_args()
    BINARY = args.binary.resolve(strict=True)
    unittest.main(argv=[sys.argv[0], *remainder])
