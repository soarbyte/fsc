"""Package native FSC release binaries and generate release checksums."""
import argparse
import hashlib
from pathlib import Path
import subprocess
import tarfile
import tomllib
import zipfile


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for block in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target")
    parser.add_argument("--platform", choices=("linux", "macos", "windows"))
    parser.add_argument("--arch", choices=("x64", "arm64"))
    parser.add_argument("--checksums", type=Path)
    parser.add_argument("--require-assets", type=int, default=6)
    args = parser.parse_args()
    if args.checksums:
        archives = sorted([*args.checksums.glob("fsc-*.tar.gz"), *args.checksums.glob("fsc-*.zip")])
        if len(archives) != args.require_assets:
            parser.error(f"expected {args.require_assets} archives, found {len(archives)}")
        manifest = "".join(f"{sha256(path)}  {path.name}\n" for path in archives)
        (args.checksums / "SHA256SUMS").write_text(manifest, encoding="ascii")
        print(manifest, end="")
        return
    if not all((args.target, args.platform, args.arch)):
        parser.error("--target, --platform and --arch are required when packaging")
    name = "fsc.exe" if args.platform == "windows" else "fsc"
    binary = (Path("target") / args.target / "release" / name).resolve(strict=True)
    version = tomllib.loads(Path("Cargo.toml").read_text())["package"]["version"]
    result = subprocess.run([str(binary), "--version"], capture_output=True, text=True, check=True)
    if result.stdout.strip() != f"fsc {version}":
        parser.error("binary version does not match Cargo.toml")
    output = Path("dist")
    output.mkdir(exist_ok=True)
    base = output / f"fsc-{args.platform}-{args.arch}"
    if args.platform == "windows":
        archive = base.with_suffix(".zip")
        with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED) as package:
            package.write(binary, name)
            package.write("LICENSE", "LICENSE")
    else:
        archive = base.with_suffix(".tar.gz")
        with tarfile.open(archive, "w:gz") as package:
            package.add(binary, arcname=name)
            package.add("LICENSE", arcname="LICENSE")
    print(archive)


if __name__ == "__main__":
    main()
