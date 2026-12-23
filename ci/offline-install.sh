#!/bin/sh
# Installs the built robotou with install.sh from a copied archive, as an offline machine would:
# checked against SHA256SUMS beside it, and refused when the sums do not match.
set -eu
root="$(cd "$(dirname "$0")/.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
name=robotou-x86_64-unknown-linux-gnu
binary=${ROBOTOU_TEST_EXE:-"$root/target/debug/robotou"}
sh "$root/ci/package-linux.sh" x86_64-unknown-linux-gnu "$binary" "$work/copy"
(cd "$work/copy" && sha256sum "$name.tar.gz" >SHA256SUMS)
run() {
    env -i PATH=/usr/bin:/bin TMPDIR="$work" HOME="$work/home" ROBOTOU_INSTALL_DIR="$1" ROBOTOU_NO_MODIFY_PATH=1 \
        XDG_DATA_HOME="$work/data home" ROBOTOU_NO_DESKTOP="${2:-0}" \
        sh "$root/install.sh" "$work/copy/$name.tar.gz"
}
mkdir -p "$work/home"
run "$work/good" | tee "$work/good.log"
grep -q "checked $name.tar.gz against" "$work/good.log"
"$work/good/robotou" --version
"$work/good/robotou" update --help | grep -q -- '--preview'
entry="$work/data home/applications/robotou.desktop"
icon="$work/data home/icons/hicolor/256x256/apps/robotou.png"
cmp "$icon" "$root/assets/icon/robotou.png"
grep -Fx "Exec=\"$work/good/robotou\"" "$entry"
if [ "${ROBOTOU_TEST_GUI:-}" = 1 ]; then
    ROBOTOU_TEST_DESKTOP="$entry" sh "$root/ci/desktop-linux.sh" "$work/good/robotou"
fi
special="$work/"'bin 100% $test "quoted"'
run "$special" >"$work/reinstall.log"
if command -v desktop-file-validate >/dev/null; then
    desktop-file-validate "$entry"
fi
if command -v gio >/dev/null; then
    # Exercise real desktop argument parsing without launching a personal workspace.
    mv "$special/robotou" "$special/real"
    printf '%s\n' '#!/bin/sh' 'test "$#" = 0 && echo ok >"$HOME/started"' >"$special/robotou"
    chmod +x "$special/robotou"
    env -i PATH=/usr/bin:/bin HOME="$work/home" gio launch "$entry"
    for n in 1 2 3 4 5; do [ -f "$work/home/started" ] && break; sleep 1; done
    grep -qx ok "$work/home/started"
fi
cp "$entry" "$work/before"
run "$work/headless" 1 >"$work/headless.log"
cmp "$entry" "$work/before"
echo "desktop launcher, reinstall and opt-out: ok"
# A sum that cannot match. (Editing the real one flakes: it may already have the new digit.)
printf '%064d  %s.tar.gz\n' 0 "$name" >"$work/copy/SHA256SUMS"
if run "$work/bad" >"$work/bad.log" 2>&1; then
    echo "a mismatched archive was installed" >&2
    exit 1
fi
grep -q "SHA-256 mismatch" "$work/bad.log"
[ ! -e "$work/bad/robotou" ]
echo "offline install: ok"

# Exercise online selection without using the network or an existing GitHub release.
mkdir "$work/bin"
cat >"$work/bin/curl" <<'EOF'
#!/bin/sh
set -eu
case "$*" in
    '-fsSL https://api.github.com/repos/12Tall/robotou/releases/latest')
        printf '{"tag_name":"v0.1.0","assets":[{"name":"%s","digest":"sha256:%s"}]}\n' \
            "$(basename "$FIXTURE")" "$(sha256sum "$FIXTURE" | cut -d' ' -f1)" ;;
    *)
        test "$4" = "https://github.com/12Tall/robotou/releases/download/v0.1.0/$(basename "$FIXTURE")"
        cp "$FIXTURE" "$3" ;;
esac
EOF
chmod +x "$work/bin/curl"
env -i PATH="$work/bin:/usr/bin:/bin" TMPDIR="$work" HOME="$work/home" ROBOTOU_INSTALL_DIR="$work/stable" \
    ROBOTOU_NO_MODIFY_PATH=1 FIXTURE="$work/copy/$name.tar.gz" sh "$root/install.sh"
"$work/stable/robotou" --version
test -f "$work/home/.local/share/applications/robotou.desktop"
echo "stable install: ok"

# Run the documented uninstall in a disposable home, including on both Mac runners.
(cd "$work/copy" && sha256sum "$name.tar.gz" >SHA256SUMS)
home="$work/test user's home"
dir="$home/custom bin"
mkdir -p "$home/.config/robotou"
printf 'personal settings\n' > "$home/.config/robotou/config.toml"
printf '# my shell\n# keep this # robotou: on PATH\n' > "$home/.zshrc"
cp "$home/.zshrc" "$work/expected"
install_test() {
    env -i TMPDIR="$work" PATH=/usr/bin:/bin HOME="$home" SHELL=/bin/zsh ROBOTOU_INSTALL_DIR="$dir" \
        sh -s -- "$@" < "$root/install.sh"
}
install_test "$work/copy/$name.tar.gz"
completion="$home/.local/share/robotou/completions/_robotou"
test -f "$completion"
grep -q 'robotou: completions' "$home/.zshrc"
printf 'user file\n' > "$dir/keep"
mkdir -p "$home/.config/fish/completions"
printf 'user completion\n' > "$home/.config/fish/completions/robotou.fish"
install_test --uninstall
test ! -e "$dir/robotou"
test ! -e "$completion"
grep -q 'user completion' "$home/.config/fish/completions/robotou.fish"
cmp "$work/expected" "$home/.zshrc"
grep -q 'personal settings' "$home/.config/robotou/config.toml"
grep -q 'user file' "$dir/keep"
install_test --uninstall
printf 'different program\n' > "$dir/robotou"
if install_test --uninstall; then exit 1; fi
grep -q 'different program' "$dir/robotou"
echo "uninstall: ok"

# Use a tiny stand-in to test asset selection independently of the runner's CPU and libc.
cat >"$work/bin/uname" <<'EOF'
#!/bin/sh
case "$1" in -s) echo "${OS:-Linux}" ;; -m) echo "$ARCH" ;; esac
EOF
printf '%s\n' '#!/bin/sh' 'test "$LIBC" = gnu' >"$work/bin/getconf"
printf '%s\n' '#!/bin/sh' 'echo "$LIBC"' >"$work/bin/ldd"
chmod +x "$work/bin/"*
check_asset() {
    target="$1-unknown-linux-$3"
    home="$work/$1-$2-$3"
    mkdir -p "$home"
    sh "$root/ci/package-linux.sh" "$target" /usr/bin/true "$work/copy"
    env -i PATH="$work/bin:/usr/bin:/bin" TMPDIR="$work" HOME="$home" ARCH="$1" LIBC="$2" \
        ROBOTOU_NO_MODIFY_PATH=1 FIXTURE="$work/copy/robotou-$target.tar.gz" \
        sh "$root/install.sh" >"$home/log"
    test -x "$home/.local/bin/robotou"
    launcher="$home/.local/share/applications/robotou.desktop"
    if [ "$3" = gnu ]; then test -f "$launcher"; else test ! -e "$launcher"; fi
}
check_asset aarch64 gnu gnu
check_asset aarch64 gnu musl  # older releases
check_asset aarch64 musl musl
check_asset x86_64 musl musl
echo "Linux CPU and libc selection: ok"

# A Mac must never fall back to an ARM Linux asset, even when ldd reports musl.
for machine in arm64 x86_64; do
    case "$machine" in arm64) arch=aarch64 ;; *) arch=x86_64 ;; esac
    name=robotou-$arch-apple-darwin
    home=$work/mac-$machine
    mkdir -p "$home/$name"
    cp /usr/bin/true "$home/$name/robotou"
    tar -czf "$work/copy/$name.tar.gz" -C "$home" "$name"
    env -i PATH="$work/bin:/usr/bin:/bin" TMPDIR="$work" HOME="$home" ARCH="$machine" OS=Darwin LIBC=musl \
        ROBOTOU_NO_MODIFY_PATH=1 FIXTURE="$work/copy/$name.tar.gz" \
        sh "$root/install.sh" >"$home/log"
    test -x "$home/.local/bin/robotou"
    test ! -e "$home/.local/share/applications/robotou.desktop"
done
echo "Darwin architecture selection: ok"
