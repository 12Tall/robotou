#!/bin/sh
# Shared by release builds and local offline installation tests.
set -eu
target=${1:?usage: package-linux.sh TARGET BINARY OUTPUT_DIRECTORY}
binary=${2:?missing robotou executable}
output=${3:?missing output directory}
root=$(CDPATH='' cd -- "$(dirname "$0")/.." && pwd)
case "$target" in
    x86_64-unknown-linux-gnu|aarch64-unknown-linux-gnu|x86_64-unknown-linux-musl|aarch64-unknown-linux-musl) ;;
    *) echo "unsupported target: $target" >&2; exit 1 ;;
esac
name=robotou-$target
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$output" "$work/$name/assets/icon"
cp "$binary" "$work/$name/robotou"
mkdir -p "$work/$name/vendor/jx-lsp" "$work/$name/examples/jx"
cp "$root/vendor/jx-lsp/LICENSE" "$work/$name/vendor/jx-lsp/"
cp "$root/examples/jx/"*.jx "$work/$name/examples/jx/"
cp "$root/README.md" "$root/README.zh-CN.md" "$work/$name/"
cp "$root/assets/icon/robotou.png" "$work/$name/assets/icon/"
mkdir -p "$work/$name/assets/workspace"
cp "$root/assets/workspace/NOTICE.md" "$work/$name/assets/workspace/"
mkdir -p "$work/$name/assets/support"
cp "$root/assets/support/support_paypal.png" "$root/assets/support/support_alipay.jpg" "$work/$name/assets/support/"
# Keep the README gallery usable after offline extraction.
mkdir -p "$work/$name/docs/architecture"
for view in agent-ssh-review mail-body planner-month sql memo workspace-ux-preview memo-list connections; do
    cp "$root/docs/architecture/desktop-$view.png" "$work/$name/docs/architecture/"
done
tar czf "$output/$name.tar.gz" -C "$work" "$name"
