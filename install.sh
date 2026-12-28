#!/bin/sh
# FSC installer for Linux and macOS. No administrator access is required.
set -eu

fail() { printf 'fsc: %s\n' "$*" >&2; exit 1; }
case "${1:-}" in
  -h|--help)
    printf '%s\n' 'Usage: install.sh [VERSION]' \
      'Install the latest release, or a version such as v0.1.0.' \
      'FSC_INSTALL sets the installation directory (default: ~/.fsc).' \
      'FSC_NO_MODIFY_PATH=1 leaves shell profiles unchanged.'
    exit 0 ;;
esac
[ "$#" -le 1 ] || fail 'expected at most one version argument'
version=${1:-${FSC_VERSION:-latest}}
if [ "$version" != latest ]; then
  version=${version#v}
  printf '%s\n' "$version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+([.-][A-Za-z0-9.-]+)?$' || fail 'invalid version'
  version="v$version"
fi
for tool in curl tar mktemp chmod cp mv mkdir sed awk grep; do
  command -v "$tool" >/dev/null 2>&1 || fail "required command is missing: $tool"
done
case "$(uname -s)" in
  Linux) platform=linux ;;
  Darwin) platform=macos ;;
  *) fail 'this installer supports Linux and macOS; use install.ps1 on Windows' ;;
esac
case "$(uname -m)" in
  x86_64|amd64) arch=x64 ;;
  aarch64|arm64) arch=arm64 ;;
  *) fail 'supported architectures are x64 and arm64' ;;
esac
asset="fsc-$platform-$arch.tar.gz"
base=https://github.com/soarbyte/fsc/releases
if [ "$version" = latest ]; then base="$base/latest/download"; else base="$base/download/$version"; fi
temporary=$(mktemp -d "${TMPDIR:-/tmp}/fsc-install.XXXXXXXX")
staged_binary=
cleanup() { rm -rf "$temporary"; if [ -n "$staged_binary" ]; then rm -f "$staged_binary"; fi; }
trap cleanup EXIT HUP INT TERM
download() { curl --fail --location --silent --show-error --retry 3 --proto '=https' --tlsv1.2 "$1" --output "$2"; }
printf 'Downloading FSC for %s/%s...\n' "$platform" "$arch"
download "$base/$asset" "$temporary/$asset"
download "$base/SHA256SUMS" "$temporary/SHA256SUMS"
expected=$(awk -v asset="$asset" '$2 == asset {print $1}' "$temporary/SHA256SUMS")
case "$expected" in ''|*[!0-9a-f]*) fail 'missing or invalid release checksum' ;; esac
[ "${#expected}" -eq 64 ] || fail 'invalid release checksum length'
if command -v sha256sum >/dev/null 2>&1; then
  actual=$(sha256sum "$temporary/$asset" | awk '{print $1}')
elif command -v shasum >/dev/null 2>&1; then
  actual=$(shasum -a 256 "$temporary/$asset" | awk '{print $1}')
else
  fail 'sha256sum or shasum is required'
fi
[ "$actual" = "$expected" ] || fail 'checksum mismatch; nothing was installed'
tar -xzf "$temporary/$asset" -C "$temporary" fsc
[ -f "$temporary/fsc" ] && [ ! -L "$temporary/fsc" ] || fail 'release does not contain a regular fsc binary'
install_root=${FSC_INSTALL:-"$HOME/.fsc"}
mkdir -p "$install_root/bin"
install_root=$(cd "$install_root" && pwd -P)
bin_dir="$install_root/bin"
[ ! -d "$bin_dir/fsc" ] || fail 'the installation target is a directory'
staged_binary=$(mktemp "$bin_dir/.fsc.XXXXXXXX")
cp "$temporary/fsc" "$staged_binary"
chmod 755 "$staged_binary"
# Shared hosts often mount /tmp with noexec. Validate on the destination
# filesystem before replacing an existing installation, never from /tmp.
installed_version=$("$staged_binary" --version) || fail "cannot execute the downloaded binary in $bin_dir; check execute permissions, mount options (noexec), or hosting restrictions. Any previous installation was left unchanged"
case "$installed_version" in 'fsc '*) ;; *) fail 'unexpected binary version output; any previous installation was left unchanged' ;; esac
mv -f "$staged_binary" "$bin_dir/fsc"
staged_binary=
printf '%s installed at %s\n' "$installed_version" "$bin_dir/fsc"
if [ "${FSC_NO_MODIFY_PATH:-0}" != 1 ]; then
  profile=${FSC_PROFILE:-}
  if [ -z "$profile" ]; then
    case "${SHELL:-}" in
      */zsh) profile="${ZDOTDIR:-$HOME}/.zshrc" ;;
      */bash) profile="$HOME/.bashrc" ;;
      *) profile= ;;
    esac
  fi
  if [ -n "$profile" ]; then
    quoted_bin=$(printf '%s' "$bin_dir" | sed "s/'/'\\\\''/g")
    path_line="export PATH='$quoted_bin':\"\$PATH\""
    if ! grep -Fqx "$path_line" "$profile" 2>/dev/null; then
      if printf '\n# FSC\n%s\n' "$path_line" >> "$profile"; then
        printf 'Added FSC to %s. Open a new terminal to use fsc.\n' "$profile"
      else
        printf 'Could not update %s; add %s to PATH manually.\n' "$profile" "$bin_dir" >&2
      fi
    fi
  else
    printf 'Add %s to PATH for your shell.\n' "$bin_dir"
  fi
fi
printf 'Run %s --help to get started.\n' "$bin_dir/fsc"
