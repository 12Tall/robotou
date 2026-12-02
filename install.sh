#!/bin/sh
# Installs robotou from the rolling `nightly` release (a build of the newest commit on main that
# passed CI), after checking its SHA-256 against the digest GitHub lists for it.
#
#   curl -fsSL https://raw.githubusercontent.com/12Tall/robotou/main/install.sh | sh
#
# Installs to ~/.local/bin, or to $ROBOTOU_INSTALL_DIR. Later, `robotou update` updates it.
set -eu

repo="12Tall/robotou"
dir="${ROBOTOU_INSTALL_DIR:-$HOME/.local/bin}"

fail() {
    echo "robotou install: $*" >&2
    exit 1
}

case "$(uname -s)/$(uname -m)" in
    Linux/x86_64 | Linux/amd64) target="x86_64-unknown-linux-gnu" ;;
    Darwin/arm64 | Darwin/aarch64) target="aarch64-apple-darwin" ;;
    *) fail "no build is published for $(uname -s) $(uname -m); build from source with cargo" ;;
esac
asset="robotou-$target.tar.gz"

if command -v curl >/dev/null 2>&1; then
    get() { curl -fsSL "$1"; }
    save() { curl -fsSL -o "$2" "$1"; }
elif command -v wget >/dev/null 2>&1; then
    get() { wget -qO- "$1"; }
    save() { wget -qO "$2" "$1"; }
else
    fail "needs curl or wget"
fi
if command -v sha256sum >/dev/null 2>&1; then
    sha256() { sha256sum "$1" | cut -d' ' -f1; }
elif command -v shasum >/dev/null 2>&1; then
    sha256() { shasum -a 256 "$1" | cut -d' ' -f1; }
else
    fail "needs sha256sum or shasum"
fi

# The digest of our asset: the first "digest" after its "name" in the release's JSON.
release="$(get "https://api.github.com/repos/$repo/releases/tags/nightly")" ||
    fail "cannot reach GitHub"
expected="$(printf '%s' "$release" | tr ',{}' '\n\n\n' | awk -v name="\"name\": *\"$asset\"" '
    $0 ~ name { found = 1 }
    found && /"digest"/ { sub(/.*"sha256:/, ""); sub(/".*/, ""); print; exit }
')"
[ -n "$expected" ] || fail "the nightly release has no $asset with a SHA-256"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT INT TERM
echo "downloading $asset..."
save "https://github.com/$repo/releases/download/nightly/$asset" "$work/$asset" ||
    fail "download failed"
got="$(sha256 "$work/$asset")"
[ "$got" = "$expected" ] || fail "SHA-256 mismatch (got $got, expected $expected); nothing installed"

tar -xzf "$work/$asset" -C "$work"
mkdir -p "$dir"
# Replaced in one step, so a running robotou keeps its own copy.
cp "$work/robotou-$target/robotou" "$dir/.robotou.new"
chmod 755 "$dir/.robotou.new"
mv -f "$dir/.robotou.new" "$dir/robotou"
echo "installed $("$dir/robotou" --version) to $dir/robotou"

case ":$PATH:" in
    *":$dir:"*) ;;
    *) echo "note: $dir is not on your PATH; add it, e.g. echo 'export PATH=\"$dir:\$PATH\"' >> ~/.profile" ;;
esac
echo "update later with: robotou update"
