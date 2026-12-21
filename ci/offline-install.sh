#!/bin/sh
# Installs the built robotou with install.sh from a copied archive, as an offline machine would:
# checked against SHA256SUMS beside it, and refused when the sums do not match.
set -eu
root="$(cd "$(dirname "$0")/.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
name="robotou-${1:-x86_64-unknown-linux-gnu}"
mkdir -p "$work/copy/$name"
cp "$root/target/debug/robotou" "$work/copy/$name/"
(
    cd "$work/copy"
    COPYFILE_DISABLE=1 tar czf "$name.tar.gz" "$name"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$name.tar.gz"
    else
        shasum -a 256 "$name.tar.gz"
    fi > SHA256SUMS
)
digest="$(cut -d' ' -f1 "$work/copy/SHA256SUMS")"
run() {
    env -i TMPDIR="$work" PATH=/usr/bin:/bin HOME="$work/home" ROBOTOU_INSTALL_DIR="$1" ROBOTOU_NO_MODIFY_PATH=1 \
        sh "$root/install.sh" "$work/copy/$name.tar.gz"
}
mkdir -p "$work/home"
run "$work/good" | tee "$work/good.log"
grep -q "checked $name.tar.gz against" "$work/good.log"
"$work/good/robotou" --version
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
            "$(basename "$FIXTURE")" "$DIGEST" ;;
    *)
        test "$4" = "https://github.com/12Tall/robotou/releases/download/v0.1.0/$(basename "$FIXTURE")"
        cp "$FIXTURE" "$3" ;;
esac
EOF
chmod +x "$work/bin/curl"
env -i TMPDIR="$work" PATH="$work/bin:/usr/bin:/bin" HOME="$work/home" ROBOTOU_INSTALL_DIR="$work/stable" \
    ROBOTOU_NO_MODIFY_PATH=1 FIXTURE="$work/copy/$name.tar.gz" DIGEST="$digest" sh "$root/install.sh"
"$work/stable/robotou" --version
echo "stable install: ok"

# Run the documented uninstall in a disposable home, including on both Mac runners.
printf "%s  %s.tar.gz\n" "$digest" "$name" > "$work/copy/SHA256SUMS"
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
