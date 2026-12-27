#!/usr/bin/env sh
# install.sh - drop the latest ravyra release into your home directory and put it
# on your PATH, so the next console session can just call `ravyra`.
#
#   curl -fsSL https://raw.githubusercontent.com/ToolzOfTheRaven/ravyra/main/install.sh | sh
#
# No sudo, no root, no package manager: one binary in ~/.local/bin.

set -eu

REPO="ToolzOfTheRaven/ravyra"
BIN="ravyra"
LATEST_URL="https://github.com/$REPO/releases/latest"

PREFIX="${HOME}/.local/bin"
TAG=""
ASSET=""
RELEASE_BASE=""
WORK=""

say() { printf '==> %s\n' "$1"; }
die() { printf 'error: %s\n' "$1" >&2; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }

usage() {
  printf 'install ravyra into your home directory\n\nusage: install.sh [options]\n\n'
  printf '  --prefix DIR    where to put the binary (default: $HOME/.local/bin)\n'
  printf '  --version TAG   install a specific release tag (default: latest)\n'
  printf '  -h, --help      show this help\n\n'
  printf 'environment:\n  RAVYRA_VERSION  same as --version\n'
}

# fetch URL into $2, using whichever downloader exists
fetch() {
  if have curl; then
    curl --fail --location --silent --show-error --output "$2" "$1"
  elif have wget; then
    wget --quiet --output-document="$2" "$1"
  else
    die "need curl or wget to download ravyra"
  fi
}

# Download if present; never fail the install over a missing optional file.
fetch_optional() {
  if have curl; then
    curl --fail --location --silent --show-error --output "$2" "$1" 2>/dev/null || return 1
  elif have wget; then
    wget --quiet --output-document="$2" "$1" 2>/dev/null || return 1
  fi
}

# Print the Location header of an un-followed redirect, if there is one.
redirect_location() {
  if have curl; then
    curl --silent --head --show-error "$1" | tr -d '\r' \
      | awk 'tolower($1) == "location:" { print $2; exit }'
  elif have wget; then
    wget --max-redirect=0 --server-response --spider "$1" 2>&1 \
      | tr -d '\r' | awk 'tolower($1) == "location:" { print $2; exit }'
  fi
}

# sha256 of a file, via whichever checksum tool exists (empty string if none)
checksum() {
  if have sha256sum; then
    sha256sum "$1" | awk '{print $1}'
  elif have shasum; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    printf ''
  fi
}

# ---------------------------------------------------------------- arguments

while [ $# -gt 0 ]; do
  case $1 in
    --prefix)    [ $# -ge 2 ] || die "--prefix needs a directory"; PREFIX=$2; shift 2 ;;
    --prefix=*)  PREFIX=${1#--prefix=}; shift ;;
    --version)   [ $# -ge 2 ] || die "--version needs a tag"; TAG=$2; shift 2 ;;
    --version=*) TAG=${1#--version=}; shift ;;
    -h|--help)   usage; exit 0 ;;
    *)           die "unknown option: $1 (try --help)" ;;
  esac
done

if [ -n "${RAVYRA_VERSION:-}" ]; then TAG=$RAVYRA_VERSION; fi

# ---------------------------------------------------------------- platform

detect_platform() {
  os=$(uname -s | tr 'A-Z' 'a-z')
  arch=$(uname -m | tr 'A-Z' 'a-z')

  case $os in
    linux)  os=linux ;;
    darwin) os=macos ;;
    *) die "unsupported operating system: $os" ;;
  esac

  case $arch in
    x86_64|amd64)  arch=x86_64 ;;
    aarch64|arm64) arch=aarch64 ;;
    *) die "unsupported architecture: $arch" ;;
  esac

  ASSET="${BIN}-${TAG}-${arch}-${os}"
}

# Which release do we install? Prefer the /releases/latest redirect: no JSON
# parsing, and not subject to the API's per-IP rate limit. Fall back to the API.
resolve_tag() {
  redirect=$(redirect_location "$LATEST_URL" || true)
  case $redirect in
    */releases/tag/*) TAG=${redirect##*/releases/tag/}; return ;;
  esac

  say "resolving the latest release"
  fetch "$LATEST_URL" "$WORK/latest.json" \
    || die "could not reach $LATEST_URL - pin a release with --version TAG"

  TAG=$(sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' \
    "$WORK/latest.json" | head -n 1)
  [ -n "$TAG" ] || die "no release found for $REPO"
}

# ---------------------------------------------------------------- install

install_binary() {
  say "downloading $ASSET"
  if ! fetch "$RELEASE_BASE/$ASSET" "$WORK/$ASSET"; then
    rm -f "$WORK/$ASSET"
    die "no release asset named $ASSET - this platform may not have a build yet.
       Build from source instead: cargo build --release"
  fi

  verify_checksum

  mkdir -p "$PREFIX" || die "cannot create $PREFIX"
  chmod +x "$WORK/$ASSET" || die "chmod failed"
  mv -f "$WORK/$ASSET" "$PREFIX/$BIN" || die "cannot write $PREFIX/$BIN"
}

verify_checksum() {
  fetch_optional "$RELEASE_BASE/$ASSET.sha256" "$WORK/$ASSET.sha256" || true
  if [ ! -s "$WORK/$ASSET.sha256" ]; then
    say "no checksum published for this asset - skipping verification"
    return
  fi

  want=$(awk '{print $1; exit}' "$WORK/$ASSET.sha256")
  actual=$(checksum "$WORK/$ASSET")

  if [ -z "$actual" ]; then
    say "no sha256sum/shasum on this system - skipping verification"
    return
  fi

  if [ "$actual" != "$want" ]; then
    die "checksum mismatch for $ASSET
       want $want
       got  $actual
       refusing to install a binary that does not match its release"
  fi

  say "checksum ok"
}

# Make the next console session find it, without touching PATH by hand.
ensure_on_path() {
  case ":$PATH:" in
    *":$PREFIX:"*) return ;;
  esac

  rc=$(path_rc_file)

  if [ -z "$rc" ]; then
    say "$PREFIX is not on your PATH - add it yourself"
    return
  fi

  if [ -f "$rc" ] && grep -qs "\.local/bin" "$rc"; then
    say "$rc already mentions .local/bin - leaving it alone"
    return
  fi

  {
    printf '\n# added by ravyra install.sh\n'
    printf 'export PATH="%s:$PATH"\n' "$PREFIX"
  } >> "$rc" || { say "could not write $rc - add $PREFIX to PATH yourself"; return; }

  say "added $PREFIX to PATH in $rc"
}

path_rc_file() {
  case ${SHELL:-} in
    */zsh)  printf '%s' "$HOME/.zshrc" ;;
    */bash) printf '%s' "$HOME/.bashrc" ;;
    *)
      if [ -f "$HOME/.bashrc" ]; then
        printf '%s' "$HOME/.bashrc"
      else
        printf '%s' "$HOME/.profile"
      fi
      ;;
  esac
}

verify_install() {
  installed=$("$PREFIX/$BIN" --version 2>/dev/null) || installed=""
  if [ -n "$installed" ]; then
    say "installed $installed"
  else
    say "installed $PREFIX/$BIN (could not run --version to confirm)"
  fi
}

# ---------------------------------------------------------------- main

WORK=$(mktemp -d "${TMPDIR:-/tmp}/ravyra-install.XXXXXX") || die "mktemp failed"
trap 'rm -rf "$WORK"' EXIT INT TERM

if [ -z "$TAG" ]; then resolve_tag; fi
detect_platform

if [ "$TAG" = "latest" ]; then
  RELEASE_BASE="$LATEST_URL/download"
else
  RELEASE_BASE="https://github.com/$REPO/releases/download/$TAG"
fi

say "installing ravyra $TAG for $(uname -m) $(uname -s)"
install_binary
ensure_on_path
verify_install

case ":$PATH:" in
  *":$PREFIX:"*)
    printf '\nRun ravyra for the TUI, or ravyra "your prompt" for one shot.\n'
    ;;
  *)
    printf '\nOpen a new shell (or: export PATH="%s:$PATH") then call ravyra.\n' "$PREFIX"
    ;;
esac
