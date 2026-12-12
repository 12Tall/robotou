#!/bin/sh
# Installs the built robotou with install.sh from a copied archive, as an offline machine would:
# checked against SHA256SUMS beside it, and refused when the sums do not match.
set -eu
root="$(cd "$(dirname "$0")/.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
name=robotou-x86_64-unknown-linux-gnu
mkdir -p "$work/copy/$name"
cp "$root/target/debug/robotou" "$work/copy/$name/"
(cd "$work/copy" && tar czf "$name.tar.gz" "$name" && sha256sum "$name.tar.gz" >SHA256SUMS)
run() {
    env -i PATH=/usr/bin:/bin HOME="$work/home" ROBOTOU_INSTALL_DIR="$1" ROBOTOU_NO_MODIFY_PATH=1 \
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
