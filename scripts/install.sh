#!/bin/sh
# Installs Polyph from a GitHub release into ~/.local, with no root needed
# (so it works on immutable systems such as Bazzite and Fedora Atomic).
#
#   curl -fsSL https://raw.githubusercontent.com/ProjectDEV-git/Polyph/Main/scripts/install.sh | sh
#
# Settings (environment):
#   POLYPH_VERSION   a tag such as v0.1.0 (default: the latest release)
#   POLYPH_PREFIX    where bin/ and share/ go (default: ~/.local)
#   POLYPH_REPO      owner/name on GitHub (default: ProjectDEV-git/Polyph)
#   POLYPH_INSTALL_BASE  a URL holding the archives and SHA256SUMS
#                    (a mirror, or a local server for testing)
set -eu

REPO=${POLYPH_REPO:-ProjectDEV-git/Polyph}
VERSION=${POLYPH_VERSION:-latest}
PREFIX=${POLYPH_PREFIX:-$HOME/.local}

# What the archive holds, relative to the prefix.
FILES='bin/polyph bin/polyph-relay share/polyph'
swapping=

say() { printf '%s\n' "$*" >&2; }
die() { say "polyph install: $*"; exit 1; }

# Puts the previous version back if the swap stopped part-way. Fails, so that
# $tmp is kept, when a file cannot go back.
undo() {
  [ -n "$swapping" ] || return 0
  swapping=
  for f in $FILES; do
    # A file still in the unpacked archive was never put in place.
    if [ ! -e "$src/$f" ] && [ -e "$PREFIX/$f" ]; then mv "$PREFIX/$f" "$tmp/failed/$f" || return 1; fi
    if [ -e "$tmp/old/$f" ]; then
      mv "$tmp/old/$f" "$PREFIX/$f" || { say "polyph install: your previous version is in $tmp/old"; return 1; }
    fi
  done
  say "polyph install: the new files could not be put in place, so nothing was changed."
}

# Everything runs from here, called on the last line, so a download that is
# cut off part-way runs nothing.
main() {
  if command -v curl >/dev/null 2>&1; then
    fetch() { curl -fsSL --retry 3 -o "$2" "$1"; }
    final_url() { curl -fsSLI -o /dev/null -w '%{url_effective}' "$1"; }
  elif command -v wget >/dev/null 2>&1; then
    fetch() { wget -q -O "$2" "$1"; }
    final_url() { wget -q --max-redirect=5 -S -O /dev/null "$1" 2>&1 | sed -n 's/^ *[Ll]ocation: *//p' | tail -n1; }
  else
    die "needs curl or wget"
  fi

  case "$(uname -s)" in
    Linux) os=unknown-linux-gnu ;;
    Darwin) os=apple-darwin ;;
    *) die "unsupported system $(uname -s); on Windows use scripts/install.ps1" ;;
  esac
  case "$(uname -m)" in
    x86_64 | amd64) arch=x86_64 ;;
    aarch64 | arm64) arch=aarch64 ;;
    *) die "unsupported processor $(uname -m); build from source instead" ;;
  esac
  if [ "$os" = unknown-linux-gnu ] && ldd --version 2>&1 | grep -qi musl; then
    die "musl-based systems (such as Alpine) need a build from source"
  fi
  target=$arch-$os

  if [ -z "${POLYPH_INSTALL_BASE:-}" ]; then
    if [ "$VERSION" = latest ]; then
      url=$(final_url "https://github.com/$REPO/releases/latest") || die "cannot reach GitHub"
      VERSION=${url##*/}
      case "$VERSION" in v*) ;; *) die "no release found at github.com/$REPO" ;; esac
    fi
    base="https://github.com/$REPO/releases/download/$VERSION"
  else
    base=$POLYPH_INSTALL_BASE
    case "$base" in
      http://*) say "Warning: $base is not encrypted, so the network can change both the files and their checksums. Use an https:// address." ;;
    esac
  fi

  # Everything is unpacked inside the prefix, so putting it in place is renames
  # only. This folder is the only thing the script deletes.
  mkdir -p "$PREFIX/bin" "$PREFIX/share"
  tmp=$(mktemp -d "$PREFIX/.polyph-install.XXXXXX")
  trap 'undo && rm -rf "${tmp:?}"' EXIT
  trap 'exit 130' HUP INT TERM

  fetch "$base/SHA256SUMS" "$tmp/SHA256SUMS" || die "cannot download $base/SHA256SUMS"
  archive=$(awk -v t="$target" '$2 ~ "^polyph-.*-" t "\\.tar\\.gz$" { print $2; exit }' "$tmp/SHA256SUMS")
  [ -n "$archive" ] || die "this release has no build for $target"
  say "Downloading $archive"
  fetch "$base/$archive" "$tmp/$archive" || die "cannot download $base/$archive"

  want=$(awk -v a="$archive" '$2 == a { print $1 }' "$tmp/SHA256SUMS")
  if command -v sha256sum >/dev/null 2>&1; then
    got=$(sha256sum "$tmp/$archive" | awk '{ print $1 }')
  else
    got=$(shasum -a 256 "$tmp/$archive" | awk '{ print $1 }')
  fi
  [ "$want" = "$got" ] || die "checksum mismatch for $archive (expected $want, got $got)"

  tar -xzf "$tmp/$archive" -C "$tmp"
  src="$tmp/${archive%.tar.gz}"
  for f in $FILES; do
    [ -e "$src/$f" ] || die "the archive has no $f"
  done
  chmod 755 "$src/bin/polyph" "$src/bin/polyph-relay"
  # A running daemon keeps its old file, and the old files stay in $tmp until
  # every new one is in place.
  mkdir -p "$tmp/old/bin" "$tmp/old/share" "$tmp/failed/bin" "$tmp/failed/share"
  swapping=1
  for f in $FILES; do
    if [ -e "$PREFIX/$f" ]; then mv "$PREFIX/$f" "$tmp/old/$f"; fi
    mv "$src/$f" "$PREFIX/$f"
  done
  swapping=

  say "Installed $("$PREFIX/bin/polyph" --version) to $PREFIX/bin"
  case ":$PATH:" in
    *":$PREFIX/bin:"*) ;;
    *) say "Add $PREFIX/bin to your PATH, for example: echo 'export PATH=\"$PREFIX/bin:\$PATH\"' >> ~/.profile" ;;
  esac
  say "If a daemon was running, restart it: polyph daemon stop"
  say "Later: polyph update to update, polyph uninstall to remove."
}

main "$@"
