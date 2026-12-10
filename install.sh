#!/bin/sh
# sergho installer: downloads a prebuilt Linux binary from GitHub releases.
# On macOS, where no binaries are published, it builds one with cargo.
#
#   curl -fsSL https://raw.githubusercontent.com/neutral-engineering/sergho/main/install.sh | sh
#
# Environment:
#   SERGHO_VERSION      release tag to install, e.g. v0.0.2, or "tip" for the
#                       newest build of main (default: latest release)
#   SERGHO_INSTALL_DIR  where to put the binary (default: ~/.local/bin);
#                       INSTALL_DIR is honoured too
#   SERGHO_ASSET        release asset to use instead of the detected one,
#                       e.g. sergho-x86_64-unknown-linux-gnu (Linux only)

set -eu

REPO="neutral-engineering/sergho"

say() { printf '%s\n' "$*"; }
die() { printf 'sergho install: %s\n' "$*" >&2; exit 1; }
need() {
  command -v "$1" >/dev/null 2>&1 ||
    die "'$1' is required but was not found"
}
fetch() {
  curl -fsSL --proto '=https' --tlsv1.2 -o "$2" "$1" ||
    die "download failed: $1"
}

# Resolve the same release as Linux's /releases/latest/download URL without
# requiring a JSON parser or an authenticated GitHub API request.
latest_release() {
  release_url="$(curl -fsSLI --proto '=https' --tlsv1.2 \
    -o /dev/null -w '%{url_effective}' \
    "https://github.com/$REPO/releases/latest")" ||
    die "could not determine the latest release"
  case "$release_url" in
    "https://github.com/$REPO/releases/tag/"?*)
      printf '%s\n' "${release_url##*/}"
      ;;
    *) die "could not determine the latest release" ;;
  esac
}

# Copy then rename, so a running sergho is replaced atomically.
install_bin() {
  mkdir -p "$install_dir"
  cp "$1" "$install_dir/.sergho.new"
  chmod 755 "$install_dir/.sergho.new"
  mv -f "$install_dir/.sergho.new" "$install_dir/sergho"
  say "Installed $install_dir/sergho"
  "$install_dir/sergho" --version 2>/dev/null || true
}

# Clones with git because cargo cannot fetch the repository's SHA-256 objects.
build_macos() {
  need curl
  need git
  need cargo
  need cmake
  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' EXIT INT TERM
  case "$version" in
    latest) ref="$(latest_release)" ;;
    *) ref="$version" ;;
  esac
  [ "$ref" != "v0.0.1" ] ||
    die "macOS requires v0.0.2 or newer; $ref has no macOS support"
  say "Building sergho from source ($ref); this takes several minutes"
  git clone --quiet --depth 1 --branch "$ref" \
    "https://github.com/$REPO" "$tmp/src" ||
    die "could not clone $ref"
  cargo install --locked --root "$tmp" --path "$tmp/src" ||
    die "build failed; see 'build from source' in the README"
  install_bin "$tmp/bin/sergho"
}

main() {
  need uname
  need mktemp

  version="${SERGHO_VERSION:-latest}"
  install_dir="${SERGHO_INSTALL_DIR:-${INSTALL_DIR:-$HOME/.local/bin}}"

  os="$(uname -s)"
  case "$os" in
    Linux) install_linux ;;
    Darwin) build_macos ;;
    *) die "no prebuilt binary for $os; build from source instead" ;;
  esac

  case ":$PATH:" in
    *":$install_dir:"*) ;;
    *)
      say ""
      say "$install_dir is not on your PATH. Add it, for example:"
      say "  export PATH=\"$install_dir:\$PATH\""
      ;;
  esac

  say ""
  say "sergho draws into Ghostty. Run it from a Ghostty window, not tmux:"
  say "  sergho"
}

install_linux() {
  need curl
  need tar

  arch="$(uname -m)"
  case "$arch" in
    x86_64 | amd64) name="sergho-x86_64-unknown-linux-gnu" ;;
    aarch64 | arm64) name="sergho-aarch64-unknown-linux-gnu" ;;
    *) die "no prebuilt binary for $arch; build from source instead" ;;
  esac
  # Arch gets a build linked against Arch's own libraries.
  if [ "$arch" = "x86_64" ] && [ -f /etc/arch-release ]; then
    name="sergho-x86_64-archlinux"
  fi
  name="${SERGHO_ASSET:-$name}"

  if [ "$version" = "latest" ]; then
    base="https://github.com/$REPO/releases/latest/download"
  else
    base="https://github.com/$REPO/releases/download/$version"
  fi

  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' EXIT INT TERM

  say "Downloading $name ($version)"
  fetch "$base/$name.tar.gz" "$tmp/$name.tar.gz"
  fetch "$base/$name.tar.gz.sha256" "$tmp/$name.tar.gz.sha256"

  if command -v sha256sum >/dev/null 2>&1; then
    (cd "$tmp" && sha256sum -c "$name.tar.gz.sha256" >/dev/null) ||
      die "checksum mismatch"
  elif command -v shasum >/dev/null 2>&1; then
    (cd "$tmp" && shasum -a 256 -c "$name.tar.gz.sha256" >/dev/null) ||
      die "checksum mismatch"
  else
    die "need sha256sum or shasum to verify the download"
  fi

  tar -xzf "$tmp/$name.tar.gz" -C "$tmp"
  install_bin "$tmp/$name/sergho"

  if command -v ldd >/dev/null 2>&1; then
    missing="$(ldd "$install_dir/sergho" 2>&1 | grep 'not found' || true)"
    if [ -n "$missing" ]; then
      say ""
      say "Some shared libraries are missing or too old on this system:"
      say "$missing"
      say "sergho needs libstdc++ and fontconfig."
      say "The generic builds also need glibc 2.39 or newer."
    fi
  fi
}

main "$@"
