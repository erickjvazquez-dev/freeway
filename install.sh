#!/bin/sh
# Installs Freeway on Linux: downloads the latest release, checks it against
# the release's checksums, and puts the one binary in place.
#
#   curl -fsSL https://raw.githubusercontent.com/erickjvazquez-dev/freeway/main/install.sh | sh
#
# FREEWAY_VERSION=v0.1.0      installs that release instead of the latest
# FREEWAY_INSTALL_DIR=/usr/local/bin   puts it there (default ~/.local/bin)
# FREEWAY_RELEASE_URL=...     takes the files from another address
set -eu

fail() { echo "freeway: $1" >&2; exit 1; }

# Everything is in a function that is called on the last line, so a download
# of this script that is cut short runs nothing.
main() {
  releases="https://github.com/erickjvazquez-dev/freeway/releases"
  if [ -n "${FREEWAY_RELEASE_URL:-}" ]; then from="$FREEWAY_RELEASE_URL"
  elif [ -n "${FREEWAY_VERSION:-}" ]; then from="$releases/download/$FREEWAY_VERSION"
  else from="$releases/latest/download"; fi
  dir="${FREEWAY_INSTALL_DIR:-$HOME/.local/bin}"

  [ "$(uname -s)" = "Linux" ] || fail "this script is for Linux. On Windows use install.ps1; on macOS build it with: cargo install --git https://github.com/erickjvazquez-dev/freeway"
  case "$(uname -m)" in
    x86_64 | amd64) arch=x86_64 ;;
    aarch64 | arm64) arch=aarch64 ;;
    *) fail "there is no build for $(uname -m)" ;;
  esac
  for tool in curl tar sha256sum; do
    command -v "$tool" >/dev/null 2>&1 || fail "this needs $tool"
  done

  file="freeway-$arch-linux.tar.gz"
  work="$(mktemp -d)"
  trap 'rm -rf "$work"' EXIT
  trap 'exit 1' HUP INT TERM
  echo "Downloading $from/$file"
  curl -fsSL --retry 3 -o "$work/$file" "$from/$file" || fail "could not download $file"
  curl -fsSL --retry 3 -o "$work/SHA256SUMS" "$from/SHA256SUMS" || fail "could not download the checksums"
  want="$(awk -v f="$file" '$2 == f { print $1 }' "$work/SHA256SUMS")"
  have="$(sha256sum "$work/$file" | awk '{ print $1 }')"
  [ -n "$want" ] || fail "the checksums do not list $file; nothing was installed"
  [ "$want" = "$have" ] || fail "the download does not match its checksum; nothing was installed"

  tar -xzf "$work/$file" -C "$work" freeway || fail "could not unpack $file"
  chmod 755 "$work/freeway"
  version="$("$work/freeway" --version)" || fail "the program does not run on this system (it needs glibc 2.28 or later); nothing was installed"
  mkdir -p "$dir" || fail "could not make $dir"
  # Written beside its final place and then renamed, so a running server is
  # not disturbed and there is never half a program there.
  { cp "$work/freeway" "$dir/.freeway-new" && mv -f "$dir/.freeway-new" "$dir/freeway"; } ||
    { rm -f "$dir/.freeway-new"; fail "could not write to $dir; set FREEWAY_INSTALL_DIR to a folder you can write to"; }
  echo "Installed $version in $dir/freeway"
  case ":$PATH:" in
    *":$dir:"*) echo "Start it with: freeway server" ;;
    *) echo "$dir is not in your PATH. Add it, or start it with: $dir/freeway server" ;;
  esac
}

main "$@"
