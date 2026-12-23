#!/bin/sh
# Installs the latest stable robotou release after checking its SHA-256 against GitHub.
#
#   curl -fsSL https://raw.githubusercontent.com/12Tall/robotou/main/install.sh | sh
#
# Without internet, give it a release archive copied from elsewhere (with the release's
# SHA256SUMS beside it, it is checked against that):
#
#   sh install.sh robotou-x86_64-unknown-linux-gnu.tar.gz
#
# Installs to ~/.local/bin, or to $ROBOTOU_INSTALL_DIR, puts that on PATH and installs shell
# completion (not with ROBOTOU_NO_MODIFY_PATH=1). Later, `robotou update` updates it (or
# `robotou update --from <archive>` without internet).
set -eu

repo="12Tall/robotou"
dir="${ROBOTOU_INSTALL_DIR:-$HOME/.local/bin}"

fail() {
    echo "robotou install: $*" >&2
    exit 1
}

case "$(uname -s)/$(uname -m)" in
    Darwin/x86_64) target=x86_64-apple-darwin ;;
    Darwin/arm64) target=aarch64-apple-darwin ;;
    Linux/x86_64 | Linux/amd64) target=x86_64-unknown-linux-gnu ;;
    Linux/aarch64 | Linux/arm64) target=aarch64-unknown-linux-gnu ;;
    *) fail "no build is published for $(uname -s) $(uname -m); build from source with cargo" ;;
esac
case "$target" in
    *-linux-gnu)
        if ! getconf GNU_LIBC_VERSION >/dev/null 2>&1 && ldd --version 2>&1 | grep -qi musl; then
            target="${target%-gnu}-musl"
        fi ;;
esac
asset="robotou-$target.tar.gz"
archive="${1:-}"

if command -v sha256sum >/dev/null 2>&1; then
    sha256() { sha256sum "$1" | cut -d' ' -f1; }
elif command -v shasum >/dev/null 2>&1; then
    sha256() { shasum -a 256 "$1" | cut -d' ' -f1; }
else
    fail "needs sha256sum or shasum"
fi

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT INT TERM

if [ -n "$archive" ]; then
    # A copied archive: nothing is downloaded.
    [ -f "$archive" ] || fail "no such file: $archive"
    name="$(basename "$archive")"
    case "$name" in
        robotou-*.tar.gz) ;;
        *) fail "$name is not a robotou release archive (robotou-<target>.tar.gz)" ;;
    esac
    sums="$(dirname "$archive")/SHA256SUMS"
    if [ -f "$sums" ]; then
        expected="$(awk -v n="$name" '$2 == n || $2 == "*" n { print $1; exit }' "$sums")"
        [ -n "$expected" ] || fail "$sums does not list $name; nothing installed"
        got="$(sha256 "$archive")"
        [ "$got" = "$expected" ] || fail "SHA-256 mismatch (got $got, expected $expected); nothing installed"
        echo "checked $name against $sums"
    else
        echo "note: no SHA256SUMS beside $name, so it is not checked against the release's sums"
    fi
    cp "$archive" "$work/$name"
    asset="$name"
else
    if command -v curl >/dev/null 2>&1; then
        get() { curl -fsSL "$1"; }
        save() { curl -fsSL -o "$2" "$1"; }
    elif command -v wget >/dev/null 2>&1; then
        get() { wget -qO- "$1"; }
        save() { wget -qO "$2" "$1"; }
    else
        fail "needs curl or wget (or a copied archive: sh install.sh robotou-$target.tar.gz)"
    fi

    # The digest of our asset: the first "digest" after its "name" in the release's JSON.
    release="$(get "https://api.github.com/repos/$repo/releases/latest")" ||
        fail "cannot reach GitHub (without internet: sh install.sh robotou-$target.tar.gz)"
    tag="$(printf '%s' "$release" | tr ',{}' '\n\n\n' | awk -F '"' '$2 == "tag_name" {print $4; exit}')"
    printf '%s\n' "$tag" | grep -Eq '^v[0-9]+\.[0-9]+\.[0-9]+$' || fail "invalid stable release tag"
    # Older arm64 releases only have a static build.
    if [ "$target" = aarch64-unknown-linux-gnu ] && ! printf '%s' "$release" | grep -qF "\"$asset\""; then
        asset=robotou-aarch64-unknown-linux-musl.tar.gz
    fi
    expected="$(printf '%s' "$release" | tr ',{}' '\n\n\n' | awk -v name="\"name\": *\"$asset\"" '
        $0 ~ name { found = 1 }
        found && /"digest"/ { sub(/.*"sha256:/, ""); sub(/".*/, ""); print; exit }
    ')"
    [ -n "$expected" ] || fail "the stable release has no $asset with a SHA-256"

    echo "downloading $asset..."
    save "https://github.com/$repo/releases/download/$tag/$asset" "$work/$asset" ||
        fail "download failed"
    got="$(sha256 "$work/$asset")"
    [ "$got" = "$expected" ] || fail "SHA-256 mismatch (got $got, expected $expected); nothing installed"
fi

mkdir "$work/unpacked"
tar -xzf "$work/$asset" -C "$work/unpacked"
fresh="$(find "$work/unpacked" -type f -name robotou | head -n 1)"
[ -n "$fresh" ] || fail "no robotou in $asset"
"$fresh" --version >/dev/null 2>&1 || fail "the robotou in $asset does not run here; nothing installed"
mkdir -p "$dir"
# Replaced in one step, so a running robotou keeps its own copy.
cp "$fresh" "$dir/.robotou.new"
chmod 755 "$dir/.robotou.new"
mv -f "$dir/.robotou.new" "$dir/robotou"
echo "installed $("$dir/robotou" --version) to $dir/robotou"

# The desktop session may never source the user's shell profile. Resolve a relative
# install directory now and pass the absolute executable as one desktop Exec argument.
install_desktop() (
    data=${XDG_DATA_HOME:-"$HOME/.local/share"}
    case "$data" in /*) ;; *) data="$HOME/.local/share" ;; esac
    apps="$data/applications"
    icons="$data/icons/hicolor/256x256/apps"
    binary="$(CDPATH='' cd -- "$dir" && pwd -P)" || exit 1
    case "$binary" in *[[:cntrl:]]*) exit 1 ;; esac
    # Escape Exec quotes first, then backslashes in the Desktop Entry string.
    escaped=$(printf '%s/robotou\n' "$binary" | sed 's/[\\"$`]/\\&/g; s/\\/\\\\/g; s/%/%%/g')
    # GIO checks argv[0] for existence before expanding literal %% field codes.
    prefix=''
    case "$binary" in *%*) prefix='/usr/bin/env ' ;; esac
    mkdir -p "$apps" "$icons" || exit 1
    entry=$(mktemp "$apps/.robotou.XXXXXX") || exit 1
    image=''
    trap 'rm -f "$entry" "${image:-}"' EXIT
    image=$(mktemp "$icons/.robotou.XXXXXX") || exit 1
    cp "$icon" "$image" || exit 1
    cat >"$entry" <<EOF || exit 1
[Desktop Entry]
Type=Application
Name=robotou
Comment=Open your coding workspace
Comment[zh_CN]=打开编程工作区
Exec=$prefix"$escaped"
Icon=robotou
Terminal=false
StartupWMClass=robotou
Categories=Development;IDE;
EOF
    chmod 644 "$entry" "$image" && mv -f "$image" "$icons/robotou.png" &&
        mv -f "$entry" "$apps/robotou.desktop" || exit 1
    echo "installed desktop entry to $apps/robotou.desktop"
)
icon="$(dirname "$fresh")/assets/icon/robotou.png"
case "$asset" in
    *-linux-gnu.tar.gz)
        if [ "${ROBOTOU_NO_DESKTOP:-}" != 1 ] && [ -f "$icon" ]; then
            install_desktop || echo "note: could not install the desktop entry; run $dir/robotou"
        fi ;;
esac

# Puts $dir on PATH for new shells: one marked line in the shell's startup file, added once.
# ROBOTOU_NO_MODIFY_PATH=1 leaves the startup files alone.
on_path() {
    case ":$PATH:" in
        *":$dir:"*) return 0 ;;
    esac
    return 1
}
add_to_path() {
    marker="# robotou: on PATH"
    case "$(basename "${SHELL:-sh}")" in
        zsh) rc="$HOME/.zshrc"; line="export PATH=\"$dir:\$PATH\" $marker" ;;
        bash) rc="$HOME/.bashrc"; line="export PATH=\"$dir:\$PATH\" $marker" ;;
        fish)
            rc="$HOME/.config/fish/conf.d/robotou.fish"
            line="fish_add_path -g \"$dir\" $marker"
            mkdir -p "$(dirname "$rc")"
            ;;
        *) rc="$HOME/.profile"; line="export PATH=\"$dir:\$PATH\" $marker" ;;
    esac
    if [ -f "$rc" ] && grep -F "$marker" "$rc" | grep -qF "$dir"; then
        echo "$dir is put on PATH by $rc; open a new terminal to use robotou"
        return
    fi
    printf '\n%s\n' "$line" >>"$rc" || {
        echo "note: could not write $rc; add $dir to your PATH yourself"
        return
    }
    echo "added $dir to PATH in $rc; open a new terminal (or run: export PATH=\"$dir:\$PATH\")"
}
if on_path; then
    :
elif [ "${ROBOTOU_NO_MODIFY_PATH:-}" = 1 ]; then
    echo "note: $dir is not on your PATH (ROBOTOU_NO_MODIFY_PATH=1: startup files left alone)"
else
    add_to_path
fi
if [ "${ROBOTOU_NO_MODIFY_PATH:-}" != 1 ]; then
    "$dir/robotou" completions install ||
        echo "note: shell completion was not installed; run: robotou completions install"
fi
echo "update later with: robotou update"
