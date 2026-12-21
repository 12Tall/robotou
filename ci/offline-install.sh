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
